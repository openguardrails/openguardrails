//! Clustering: a peer-to-peer mesh of gateway
//! nodes. See docs/design/clustering.md.
//!
//! * membership and failure detection: heartbeats on the cluster port
//!   ([`membership`]), seeded by a static list, DNS or Kubernetes
//!   ([`discovery`]);
//! * config replication: SQLite change capture, last-writer-wins per row,
//!   anti-entropy (`ogr_framework::replication`); management writes are
//!   forwarded to the leader ([`forward`]);
//! * budgets and rate limits: usage deltas plus periodic counter states
//!   (`ogr_governance::shared_usage`);
//! * leader election (smallest live node id; also per region) and
//!   leader-only tasks (pricing sync);
//! * a status / topology / diagnostics API ([`api`]).
//!
//! Nothing here runs on the request path: with clustering off the gateway
//! pays one `OnceLock` check per management write.

pub mod api;
pub mod config;
pub mod discovery;
pub mod forward;
pub mod membership;
#[cfg(test)]
mod tests;
pub mod transport;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::Engine as _;
use futures::future::join_all;
use ogr_framework::replication::{Change as RowChange, Replicator, TABLES, Version};
use ogr_governance::shared_usage::{CounterKind, CounterState, UsageDelta};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::config::{ClusterConfig, Settings};
use self::discovery::{Cidr, Source};
use self::membership::{Membership, NodeInfo, Peer, State as MState, Thresholds};
use self::transport::{PeerClient, PeerError, PeerId};
use crate::state::{AppState, SharedState};

/// Cluster protocol version (bumped only for incompatible changes; features
/// are negotiated with [`CAPABILITIES`]).
pub const PROTOCOL: u32 = 1;

/// Features this build speaks. A message goes only to peers that advertise
/// its capability, so older nodes are skipped instead of failing.
pub const CAPABILITIES: &[&str] = &[
    "heartbeat:v1",
    "ack:v1",
    "replicate:v1",
    "sync:v1",
    "usage:v1",
    "reset:v1",
    "forward:v1",
    "catalog:v1",
    "topics:v1",
];

// Internal endpoints on the cluster port (consts: not part of the public API).
const P_HEALTH: &str = "/cluster/v1/health";
const P_HEARTBEAT: &str = "/cluster/v1/heartbeat";
const P_LEAVE: &str = "/cluster/v1/leave";
const P_REPLICATE: &str = "/cluster/v1/replicate";
const P_SYNC: &str = "/cluster/v1/sync";
const P_ROWS: &str = "/cluster/v1/sync/rows";
const P_USAGE: &str = "/cluster/v1/usage";
const P_RESET: &str = "/cluster/v1/reset";
const P_ACK: &str = "/cluster/v1/ack";
const P_FORWARD: &str = "/cluster/v1/forward";
const P_CATALOG: &str = "/cluster/v1/catalog";
const P_TOPIC: &str = "/cluster/v1/topic";

const EVENT_LOG: usize = 200;

/// The cluster runtime on [`AppState`] (empty when clustering is off).
#[derive(Default)]
pub struct ClusterSlot {
    cluster: OnceLock<Arc<Cluster>>,
}

impl ClusterSlot {
    pub fn get(&self) -> Option<&Arc<Cluster>> {
        self.cluster.get()
    }

    /// Whether this node should run once-per-cluster work: the cluster
    /// leader, or any node that is not clustered.
    pub fn is_leader(&self) -> bool {
        self.get().is_none_or(|c| c.is_leader())
    }
}

/// A feature's state shared between nodes over a named topic (e.g. adaptive
/// routing's key holds). Messages are JSON, at-most-once, best effort; a
/// node that joins (or comes back) gets every topic's [`Topic::snapshot`]
/// from each peer, which repairs anything it missed.
pub trait Topic: Send + Sync {
    /// A message a peer published.
    fn apply(&self, from: &str, msg: Value);
    /// State to hand a node that just joined (`None`: nothing to seed).
    fn snapshot(&self) -> Option<Vec<Value>> {
        None
    }
}

/// Router learning's counts (`ogr_governance::learning`): each outcome a node records
/// is published; a joining node gets every count, merged per count by maximum.
struct LearningTopic(std::sync::Weak<ogr_governance::Governance>);

impl Topic for LearningTopic {
    fn apply(&self, _from: &str, msg: Value) {
        if let Some(g) = self.0.upgrade() {
            g.learning().apply_remote(&msg);
        }
    }

    fn snapshot(&self) -> Option<Vec<Value>> {
        Some(self.0.upgrade()?.learning().snapshot())
    }
}

fn join_learning(g: &Arc<ogr_governance::Governance>, c: &Arc<Cluster>) {
    c.register_topic(
        ogr_governance::learning::TOPIC,
        Arc::new(LearningTopic(Arc::downgrade(g))),
    );
    let w = Arc::downgrade(c);
    g.learning().set_publisher(Box::new(move |m| {
        if let Some(c) = w.upgrade() {
            c.publish(ogr_governance::learning::TOPIC, m);
        }
    }));
}

#[derive(Debug, Serialize, Deserialize)]
struct TopicMsg {
    topic: String,
    #[serde(default)]
    messages: Vec<Value>,
}

// ----------------------------------------------------------------- messages

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Heartbeat {
    #[serde(default)]
    proto: u32,
    from: NodeInfo,
    #[serde(default)]
    members: Vec<Peer>,
    #[serde(default)]
    leader: String,
    /// The sender's last pricing sync, when it ran one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Leave {
    node_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Replicate {
    changes: Vec<RowChange>,
    /// Reload before answering (a forwarded write waits for it).
    #[serde(default)]
    wait_reload: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ReplicateResp {
    #[serde(default)]
    applied: usize,
    #[serde(default)]
    stale: usize,
    #[serde(default)]
    conflicts: usize,
    #[serde(default)]
    unknown: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct SyncReq {
    digest: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct SyncResp {
    digest: String,
    #[serde(default)]
    versions: Option<Vec<Version>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RowsReq {
    keys: Vec<Version>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RowsResp {
    changes: Vec<RowChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireCounter {
    kind: String,
    id: String,
    #[serde(default)]
    window: String,
    #[serde(default)]
    amount: f64,
}

#[derive(Debug, Serialize, Deserialize)]
struct UsageMsg {
    at: String,
    #[serde(default)]
    deltas: Vec<WireCounter>,
    #[serde(default)]
    states: Vec<WireCounter>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ResetMsg {
    #[serde(default)]
    budgets: Vec<String>,
    #[serde(default)]
    rate_limits: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AckReq {
    probe: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct AckResp {
    node_id: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    digest: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ForwardReq {
    pub method: String,
    pub uri: String,
    pub headers: Vec<(String, String)>,
    /// Base64.
    pub body: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ForwardResp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CatalogResp {
    source: String,
    datasheet: String,
    #[serde(default)]
    params: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Ack {
    #[serde(default)]
    ok: bool,
}

// --------------------------------------------------------------- the runtime

#[derive(Default)]
struct Stats {
    rows_out: AtomicU64,
    rows_in: AtomicU64,
    stale: AtomicU64,
    conflicts: AtomicU64,
    ship_failures: AtomicU64,
    forwarded: AtomicU64,
    forward_failures: AtomicU64,
    usage_sent: AtomicU64,
    usage_received: AtomicU64,
    states_merged: AtomicU64,
    anti_entropy_runs: AtomicU64,
    anti_entropy_repairs: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub at: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize)]
struct TaskStat {
    runs: u64,
    last_run: Option<String>,
    last_error: Option<String>,
    skipped_as_follower: u64,
}

pub struct Cluster {
    raw: ClusterConfig,
    s: Settings,
    members: Mutex<Membership>,
    /// `(cluster leader, regional leader)`.
    leaders: Mutex<(String, Option<String>)>,
    is_leader: AtomicBool,
    repl: Replicator,
    client: PeerClient,
    state: Weak<AppState>,
    app: OnceLock<Router>,
    sources: Vec<Box<dyn Source>>,
    allowed: Vec<Cidr>,
    local_addr: SocketAddr,
    started: Instant,
    events: Mutex<VecDeque<Event>>,
    stats: Stats,
    stop: tokio::sync::watch::Sender<bool>,
    ship_lock: tokio::sync::Mutex<()>,
    reload_tx: tokio::sync::mpsc::UnboundedSender<BTreeSet<String>>,
    discovery: Mutex<Value>,
    last_discovery: Mutex<Option<Instant>>,
    last_sync: Mutex<Value>,
    last_diag: Mutex<Option<Value>>,
    last_states: Mutex<Option<Instant>>,
    /// Counters reset recently: their peers' states are ignored for a while.
    reset_quiet: Mutex<HashMap<String, Instant>>,
    ae_cursor: AtomicUsize,
    tasks: Mutex<BTreeMap<String, TaskStat>>,
    catalog_installed: Mutex<Option<String>>,
    catalog_fetching: AtomicBool,
    duplicates_seen: Mutex<HashMap<String, Instant>>,
    topics: Mutex<BTreeMap<String, Arc<dyn Topic>>>,
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn version() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// Start clustering if config.json asks for it (after bootstrap; `app` is
/// the gateway router, which runs writes forwarded to this node).
pub async fn start(state: &SharedState, app: Router) -> anyhow::Result<()> {
    start_with(state, app, state.config.as_ref().map(|c| &c.raw)).await
}

/// [`start`] with an explicit config.json document.
pub async fn start_with(
    state: &SharedState,
    app: Router,
    config: Option<&Value>,
) -> anyhow::Result<()> {
    let raw = ClusterConfig::from_json(config).map_err(anyhow::Error::msg)?;
    let Some(raw) = raw.filter(|c| c.enabled) else {
        // Clustering off: drop capture triggers a previous run left behind.
        ogr_framework::replication::Replicator::uninstall(&state.db).await?;
        return Ok(());
    };
    let s = raw.settings().map_err(anyhow::Error::msg)?;
    if let Some(grpc_port) = raw.grpc.port {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                grpc_port,
                gossip_port = s.port,
                "cluster_config.grpc.port is ignored: all cluster traffic uses gossip.port"
            );
        });
    }
    let bind = discovery::join_host_port(&s.bind_address, s.port);
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|e| anyhow::anyhow!("binding the cluster port {bind}: {e}"))?;
    let sources = discovery::sources(&s.peers, s.discovery.as_ref(), s.port)?;
    let c = Cluster::launch(state, app, raw, s, listener, sources).await?;
    tracing::info!(node_id = %c.s.node_id, region = %c.s.region, addr = %c.local_addr, "cluster node started");
    Ok(())
}

impl Cluster {
    /// Start a node on `listener` (tests pass ephemeral ports and their own sources).
    pub async fn launch(
        state: &SharedState,
        app: Router,
        raw: ClusterConfig,
        s: Settings,
        listener: tokio::net::TcpListener,
        sources: Vec<Box<dyn Source>>,
    ) -> anyhow::Result<Arc<Self>> {
        let local_addr = listener.local_addr()?;
        let port = local_addr.port();
        let addr = if !s.advertise_address.is_empty() {
            discovery::join_host_port(&s.advertise_address, port)
        } else if !matches!(s.bind_address.as_str(), "0.0.0.0" | "::" | "[::]") {
            discovery::join_host_port(&s.bind_address, port)
        } else {
            // Peers fill in the address they see us at.
            format!(":{port}")
        };
        let me = NodeInfo {
            node_id: s.node_id.clone(),
            region: s.region.clone(),
            version: version(),
            capabilities: CAPABILITIES.iter().map(|c| c.to_string()).collect(),
            addr,
            instance: uuid::Uuid::new_v4().to_string(),
            started_at: now_rfc3339(),
        };
        let repl = Replicator::install(state.db.clone(), &s.node_id, TABLES).await?;
        let client = PeerClient::new(&s.node_id, &s.secret, s.dial_timeout, s.tls.as_ref())?;
        let tls = s.tls.as_ref().map(transport::server_tls).transpose()?;
        let allowed = s
            .discovery
            .as_ref()
            .map(|d| {
                d.allowed_address_space
                    .iter()
                    .filter_map(|c| Cidr::parse(c))
                    .collect()
            })
            .unwrap_or_default();
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let (reload_tx, reload_rx) = tokio::sync::mpsc::unbounded_channel();
        let th = Thresholds {
            success: s.success_threshold,
            failure: s.failure_threshold,
            dead_after: s.dead_after,
        };
        let c = Arc::new(Self {
            members: Mutex::new(Membership::new(me.clone(), th)),
            leaders: Mutex::new((me.node_id.clone(), Some(me.node_id.clone()))),
            is_leader: AtomicBool::new(true),
            repl,
            client,
            state: Arc::downgrade(state),
            app: OnceLock::new(),
            sources,
            allowed,
            local_addr,
            started: Instant::now(),
            events: Mutex::new(VecDeque::new()),
            stats: Stats::default(),
            stop,
            ship_lock: tokio::sync::Mutex::new(()),
            reload_tx,
            discovery: Mutex::new(Value::Null),
            last_discovery: Mutex::new(None),
            last_sync: Mutex::new(Value::Null),
            last_diag: Mutex::new(None),
            last_states: Mutex::new(None),
            reset_quiet: Mutex::new(HashMap::new()),
            ae_cursor: AtomicUsize::new(0),
            tasks: Mutex::new(BTreeMap::new()),
            catalog_installed: Mutex::new(None),
            catalog_fetching: AtomicBool::new(false),
            duplicates_seen: Mutex::new(HashMap::new()),
            topics: Mutex::new(BTreeMap::new()),
            raw,
            s,
        });
        let _ = c.app.set(app);
        tokio::spawn(transport::serve(
            listener,
            c.internal_router(),
            tls,
            stop_rx,
        ));
        tokio::spawn(reload_worker(Arc::downgrade(&c), reload_rx));

        state.governance.share_usage();
        let w = Arc::downgrade(&c);
        state.governance.on_usage_reset(move |b, r| {
            if let Some(c) = w.upgrade() {
                c.spawn_reset(b.to_vec(), r.to_vec());
            }
        });
        let w = Arc::downgrade(&c);
        state
            .catalog
            .gate_sync(move || w.upgrade().is_none_or(|c| c.is_leader()));

        let s = &c.s;
        c.every(Duration::ZERO, s.heartbeat, |c| async move {
            c.heartbeat_round().await
        });
        // Discovery polls fast while this node has no peers, then at its interval.
        let fast = (s.heartbeat * 5).clamp(Duration::from_millis(100), Duration::from_secs(5));
        c.every(
            Duration::ZERO,
            fast.min(s.discovery_interval),
            |c| async move { c.discovery_round().await },
        );
        c.every(s.replicate_interval, s.replicate_interval, |c| async move {
            c.ship().await
        });
        c.every(s.anti_entropy, s.anti_entropy, |c| async move {
            c.anti_entropy_round().await
        });
        c.every(s.usage_interval, s.usage_interval, |c| async move {
            c.usage_round().await
        });
        let id = c.s.node_id.clone();
        c.event(
            "started",
            Some(id),
            format!("node started (cluster port {})", c.local_addr.port()),
        );
        crate::adaptive_routing::join_cluster(&state.adaptive, &c);
        join_learning(&state.governance, &c);
        let _ = state.cluster.cluster.set(c.clone());
        Ok(c)
    }

    /// Run `f` every `period` (after `delay`) until the node stops.
    fn every<F, Fut>(self: &Arc<Self>, delay: Duration, period: Duration, f: F)
    where
        F: Fn(Arc<Cluster>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let w = Arc::downgrade(self);
        let mut stop = self.stop.subscribe();
        tokio::spawn(async move {
            let start = tokio::time::Instant::now() + delay;
            let mut t = tokio::time::interval_at(start, period.max(Duration::from_millis(10)));
            t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = t.tick() => {}
                    _ = stop.wait_for(|s| *s) => break,
                }
                let Some(c) = w.upgrade() else { break };
                if *c.stop.borrow() {
                    break;
                }
                f(c).await;
            }
        });
    }

    pub fn node_id(&self) -> &str {
        &self.s.node_id
    }

    pub fn is_leader(&self) -> bool {
        self.is_leader.load(Ordering::Relaxed)
    }

    pub fn leader(&self) -> String {
        self.leaders.lock().unwrap().0.clone()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    /// Stop this node. `graceful`: tell peers first (they mark it `left`
    /// at once instead of waiting for the failure detector).
    pub async fn shutdown(&self, graceful: bool) {
        if self.stopped() {
            return;
        }
        if graceful {
            let msg = Leave {
                node_id: self.s.node_id.clone(),
            };
            let peers = self.live_peers("heartbeat:v1");
            join_all(peers.iter().map(|p| {
                self.client
                    .post::<_, Ack>(&p.addr, P_LEAVE, &msg, Duration::from_secs(1))
            }))
            .await;
        }
        let _ = self.stop.send(true);
    }

    fn event(&self, kind: &str, node: Option<String>, message: String) {
        tracing::info!(
            cluster_event = kind,
            node = node.as_deref().unwrap_or(""),
            "{message}"
        );
        let mut e = self.events.lock().unwrap();
        if e.len() >= EVENT_LOG {
            e.pop_front();
        }
        e.push_back(Event {
            at: now_rfc3339(),
            kind: kind.into(),
            node,
            message,
        });
    }

    /// Live peers that speak `cap`.
    fn live_peers(&self, cap: &str) -> Vec<NodeInfo> {
        self.members
            .lock()
            .unwrap()
            .live()
            .filter(|m| m.info.can(cap) && !m.info.addr.starts_with(':') && !m.info.addr.is_empty())
            .map(|m| m.info.clone())
            .collect()
    }

    fn peer_addr(&self, node: &str) -> Option<String> {
        self.members
            .lock()
            .unwrap()
            .members
            .get(node)
            .map(|m| m.info.addr.clone())
            .filter(|a| !a.starts_with(':'))
    }

    fn timeout(&self) -> Duration {
        (self.s.heartbeat * 2)
            .max(Duration::from_millis(500))
            .min(self.s.dead_after.max(Duration::from_millis(500)))
    }

    fn heartbeat_msg(&self) -> Heartbeat {
        let m = self.members.lock().unwrap();
        Heartbeat {
            proto: PROTOCOL,
            from: m.me.clone(),
            members: m.summary(),
            leader: self.leaders.lock().unwrap().0.clone(),
            catalog: self.catalog_stamp(),
        }
    }

    /// This node's pricing sync, when it fetched one itself.
    fn catalog_stamp(&self) -> Option<String> {
        let st = self.state.upgrade()?.catalog.status();
        let synced = st.source.starts_with("http");
        synced.then_some(st.last_sync).flatten()
    }

    // ------------------------------------------------------------ membership

    async fn heartbeat_round(self: Arc<Self>) {
        let hb = self.heartbeat_msg();
        let targets = self.members.lock().unwrap().targets();
        let timeout = self.timeout();
        let results = join_all(targets.into_iter().map(|(id, addr)| {
            let c = self.clone();
            let hb = &hb;
            async move {
                let t0 = Instant::now();
                let r: Result<Heartbeat, PeerError> =
                    c.client.post(&addr, P_HEARTBEAT, hb, timeout).await;
                (id, addr, r, t0.elapsed().as_millis() as u64)
            }
        }))
        .await;
        let mut changes = Vec::new();
        let mut catalog = None;
        {
            let mut m = self.members.lock().unwrap();
            for (id, addr, r, rtt) in results {
                match r {
                    Ok(mut resp) => {
                        if resp.from.addr.starts_with(':') || resp.from.addr.is_empty() {
                            resp.from.addr = addr.clone();
                        }
                        if resp.catalog.is_some() {
                            catalog = Some((resp.from.node_id.clone(), resp.catalog.clone()));
                        }
                        changes.extend(m.contact(resp.from, Some(&addr), Some(rtt)));
                        m.learn(&resp.members);
                    }
                    Err(e) => {
                        if let Some(id) = id {
                            changes.extend(m.failed(&id, e.to_string()));
                        }
                    }
                }
            }
            changes.extend(m.tick(Instant::now()));
            reap(&mut m, self.s.dead_after);
        }
        self.after_changes(changes);
        if let Some((from, stamp)) = catalog {
            self.maybe_fetch_catalog(&from, stamp);
        }
    }

    fn after_changes(self: &Arc<Self>, changes: Vec<membership::Change>) {
        for ch in changes {
            match ch {
                membership::Change::State { node, from, to } => {
                    let msg = match (from, to) {
                        (None, _) => format!("discovered {node}"),
                        (Some(f), t) => format!("{node}: {} → {}", f.as_str(), t.as_str()),
                    };
                    let kind = match to {
                        MState::Alive => "node_alive",
                        MState::Suspect => "node_suspect",
                        MState::Dead => "node_dead",
                        MState::Left => "node_left",
                        MState::Joining => "node_joining",
                    };
                    if to == MState::Suspect || to == MState::Dead {
                        tracing::warn!(node = %node, state = to.as_str(), "cluster peer is unhealthy");
                    }
                    self.event(kind, Some(node.clone()), msg);
                    if to == MState::Alive {
                        // Catch the newcomer up now rather than at the next round.
                        let c = self.clone();
                        tokio::spawn(async move {
                            if let Some(info) = c
                                .live_peers("sync:v1")
                                .into_iter()
                                .find(|p| p.node_id == node)
                            {
                                let _ = c.sync_with(&info).await;
                            }
                            if let Some(info) = c
                                .live_peers("topics:v1")
                                .into_iter()
                                .find(|p| p.node_id == node)
                            {
                                c.send_snapshots(&info).await;
                            }
                            *c.last_states.lock().unwrap() = None;
                        });
                    }
                }
                membership::Change::Duplicate { node } => {
                    let mut seen = self.duplicates_seen.lock().unwrap();
                    let due = seen
                        .get(&node)
                        .is_none_or(|t| t.elapsed() > Duration::from_secs(60));
                    if due {
                        seen.insert(node.clone(), Instant::now());
                        drop(seen);
                        tracing::error!(node = %node, "another node uses this node_id; set a unique cluster_config.node_id");
                        self.event(
                            "duplicate_node_id",
                            Some(node),
                            "another process uses this node_id".into(),
                        );
                    }
                }
            }
        }
        self.refresh_leaders();
    }

    fn refresh_leaders(self: &Arc<Self>) {
        let (l, rl) = {
            let m = self.members.lock().unwrap();
            (m.leader(), m.regional_leader(&self.s.region))
        };
        let mut cur = self.leaders.lock().unwrap();
        let changed = cur.0 != l;
        if cur.0 == l && cur.1 == rl {
            return;
        }
        let old = std::mem::replace(&mut *cur, (l.clone(), rl.clone()));
        drop(cur);
        self.is_leader.store(l == self.s.node_id, Ordering::Relaxed);
        if changed {
            self.event(
                "leader_changed",
                Some(l.clone()),
                format!("cluster leader: {} → {l}", old.0),
            );
            // As the topology view does in Bifrost: check reachability after a transition.
            let c = self.clone();
            tokio::spawn(async move {
                c.run_diagnostics().await;
            });
        }
        if old.1 != rl {
            self.event(
                "regional_leader_changed",
                rl.clone(),
                format!(
                    "leader of region {}: {}",
                    self.s.region,
                    rl.as_deref().unwrap_or("-")
                ),
            );
        }
    }

    async fn discovery_round(self: Arc<Self>) {
        {
            let alone = self.members.lock().unwrap().live().next().is_none();
            let mut last = self.last_discovery.lock().unwrap();
            if !alone && last.is_some_and(|t| t.elapsed() < self.s.discovery_interval) {
                return;
            }
            *last = Some(Instant::now());
        }
        let mut found = BTreeSet::new();
        let mut errors = Vec::new();
        for s in &self.sources {
            match s.discover().await {
                Ok(a) => found.extend(a),
                Err(e) => {
                    tracing::warn!(method = s.kind(), error = %e, "discovery failed");
                    errors.push(format!("{}: {e}", s.kind()));
                }
            }
        }
        let found = discovery::filter_allowed(found.into_iter().collect(), &self.allowed);
        self.members.lock().unwrap().add_seeds(found.clone());
        *self.discovery.lock().unwrap() = json!({
            "methods": self.sources.iter().map(|s| s.kind()).collect::<Vec<_>>(),
            "last_run": now_rfc3339(),
            "found": found,
            "errors": errors,
        });
    }

    // ----------------------------------------------------------- replication

    /// Send local config changes to every live peer. Peers reload the
    /// affected subsystems before they answer, so once this returns a write
    /// is visible everywhere that was reachable (read-your-writes for
    /// forwarded writes, whichever ship round picked the change up).
    async fn ship(self: &Arc<Self>) {
        let _g = self.ship_lock.lock().await;
        loop {
            let changes = match self.repl.collect(500).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "collecting config changes failed");
                    return;
                }
            };
            if changes.is_empty() {
                return;
            }
            let n = changes.len() as u64;
            let msg = Replicate {
                changes,
                wait_reload: true,
            };
            let peers = self.live_peers("replicate:v1");
            let results = join_all(peers.iter().map(|p| {
                self.client.post::<_, ReplicateResp>(
                    &p.addr,
                    P_REPLICATE,
                    &msg,
                    Duration::from_secs(10),
                )
            }))
            .await;
            for (p, r) in peers.iter().zip(results) {
                if let Err(e) = r {
                    // Anti-entropy repairs it.
                    self.stats.ship_failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(peer = %p.node_id, error = %e, "replicating config changes failed");
                }
            }
            self.stats.rows_out.fetch_add(n, Ordering::Relaxed);
        }
    }

    async fn apply(
        &self,
        changes: &[RowChange],
        wait_reload: bool,
    ) -> anyhow::Result<ReplicateResp> {
        let rep = self.repl.apply(changes).await?;
        self.stats
            .rows_in
            .fetch_add(rep.applied as u64, Ordering::Relaxed);
        self.stats
            .stale
            .fetch_add(rep.stale as u64, Ordering::Relaxed);
        self.stats
            .conflicts
            .fetch_add(rep.conflicts as u64, Ordering::Relaxed);
        if rep.conflicts > 0 {
            self.event(
                "replication_conflict",
                None,
                format!("{} replicated row(s) refused by the local database (e.g. a name already taken)", rep.conflicts),
            );
        }
        if !rep.groups.is_empty() {
            if wait_reload {
                if let Some(state) = self.state.upgrade() {
                    reload(&state, &rep.groups).await;
                }
            } else {
                let _ = self.reload_tx.send(rep.groups.clone());
            }
        }
        Ok(ReplicateResp {
            applied: rep.applied,
            stale: rep.stale,
            conflicts: rep.conflicts,
            unknown: rep.unknown,
        })
    }

    async fn anti_entropy_round(self: Arc<Self>) {
        let peers = self.live_peers("sync:v1");
        if peers.is_empty() {
            return;
        }
        let i = self.ae_cursor.fetch_add(1, Ordering::Relaxed) % peers.len();
        let _ = self.sync_with(&peers[i]).await;
    }

    /// Compare config with one peer and exchange whatever differs.
    async fn sync_with(&self, p: &NodeInfo) -> Result<(usize, usize), String> {
        self.stats.anti_entropy_runs.fetch_add(1, Ordering::Relaxed);
        let res = async {
            let digest = self.repl.digest().await.map_err(|e| e.to_string())?;
            let r: SyncResp = self
                .client
                .post(
                    &p.addr,
                    P_SYNC,
                    &SyncReq {
                        digest: digest.clone(),
                    },
                    Duration::from_secs(10),
                )
                .await
                .map_err(|e| e.to_string())?;
            if r.digest == digest {
                return Ok((0, 0));
            }
            let versions = r.versions.unwrap_or_default();
            let (pull, push) = self.repl.diff(&versions).await.map_err(|e| e.to_string())?;
            let (np, nq) = (pull.len(), push.len());
            if !pull.is_empty() {
                let rows: RowsResp = self
                    .client
                    .post(
                        &p.addr,
                        P_ROWS,
                        &RowsReq { keys: pull },
                        Duration::from_secs(30),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                self.apply(&rows.changes, false)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            if !push.is_empty() {
                let changes = self.repl.rows(&push).await.map_err(|e| e.to_string())?;
                let _: ReplicateResp = self
                    .client
                    .post(
                        &p.addr,
                        P_REPLICATE,
                        &Replicate {
                            changes,
                            wait_reload: false,
                        },
                        Duration::from_secs(30),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok((np, nq))
        }
        .await;
        let mut ls = self.last_sync.lock().unwrap();
        match &res {
            Ok((pulled, pushed)) => {
                if pulled + pushed > 0 {
                    self.stats
                        .anti_entropy_repairs
                        .fetch_add(1, Ordering::Relaxed);
                }
                *ls = json!({"peer": p.node_id, "at": now_rfc3339(), "in_sync": pulled + pushed == 0,
                             "pulled": pulled, "pushed": pushed});
            }
            Err(e) => {
                *ls = json!({"peer": p.node_id, "at": now_rfc3339(), "error": e});
            }
        }
        res
    }

    // ----------------------------------------------------------------- usage

    async fn usage_round(self: Arc<Self>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let deltas = state.governance.take_usage();
        let states_due = {
            let mut l = self.last_states.lock().unwrap();
            let due = l.is_none_or(|t| t.elapsed() >= self.s.state_interval);
            if due {
                *l = Some(Instant::now());
            }
            due
        };
        let states = if states_due {
            state.governance.counter_states()
        } else {
            Vec::new()
        };
        if deltas.is_empty() && states.is_empty() {
            return;
        }
        let msg = UsageMsg {
            at: now_rfc3339(),
            deltas: deltas
                .iter()
                .map(|d| WireCounter {
                    kind: d.kind.as_str().into(),
                    id: d.id.clone(),
                    window: String::new(),
                    amount: d.amount,
                })
                .collect(),
            states: states
                .iter()
                .map(|s| WireCounter {
                    kind: s.kind.as_str().into(),
                    id: s.id.clone(),
                    window: s.window.clone(),
                    amount: s.usage,
                })
                .collect(),
        };
        let peers = self.live_peers("usage:v1");
        let t = self.timeout().max(Duration::from_secs(2));
        join_all(
            peers
                .iter()
                .map(|p| self.client.post::<_, Ack>(&p.addr, P_USAGE, &msg, t)),
        )
        .await;
        self.stats
            .usage_sent
            .fetch_add(msg.deltas.len() as u64, Ordering::Relaxed);
    }

    fn receive_usage(&self, msg: UsageMsg) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let at = chrono::DateTime::parse_from_rfc3339(&msg.at)
            .map(|t| t.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now());
        let deltas: Vec<UsageDelta> = msg
            .deltas
            .iter()
            .filter_map(|w| {
                Some(UsageDelta {
                    kind: CounterKind::parse(&w.kind)?,
                    id: w.id.clone(),
                    amount: w.amount,
                })
            })
            .collect();
        self.stats
            .usage_received
            .fetch_add(deltas.len() as u64, Ordering::Relaxed);
        state.governance.add_remote_usage(at, &deltas);
        if !msg.states.is_empty() {
            let quiet_for = self.s.state_interval * 2 + self.s.usage_interval;
            let quiet: BTreeSet<String> = {
                let mut q = self.reset_quiet.lock().unwrap();
                q.retain(|_, t| t.elapsed() < quiet_for);
                q.keys().cloned().collect()
            };
            let states: Vec<CounterState> = msg
                .states
                .iter()
                .filter(|w| !quiet.contains(&w.id))
                .filter_map(|w| {
                    Some(CounterState {
                        kind: CounterKind::parse(&w.kind)?,
                        id: w.id.clone(),
                        window: w.window.clone(),
                        usage: w.amount,
                    })
                })
                .collect();
            let n = state.governance.merge_counter_states(&states);
            self.stats
                .states_merged
                .fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    fn quiet(&self, ids: impl IntoIterator<Item = String>) {
        let mut q = self.reset_quiet.lock().unwrap();
        for id in ids {
            q.insert(id, Instant::now());
        }
    }

    fn spawn_reset(self: &Arc<Self>, budgets: Vec<String>, rate_limits: Vec<String>) {
        self.quiet(budgets.iter().chain(&rate_limits).cloned());
        let c = self.clone();
        tokio::spawn(async move {
            let msg = ResetMsg {
                budgets,
                rate_limits,
            };
            let peers = c.live_peers("reset:v1");
            join_all(peers.iter().map(|p| {
                c.client
                    .post::<_, Ack>(&p.addr, P_RESET, &msg, Duration::from_secs(5))
            }))
            .await;
            c.event("usage_reset", None, "usage reset sent to peers".into());
        });
    }

    // ---------------------------------------------------------------- topics

    /// Receive messages published on `topic` (one handler per topic).
    pub fn register_topic(&self, topic: &str, handler: Arc<dyn Topic>) {
        self.topics
            .lock()
            .unwrap()
            .insert(topic.to_string(), handler);
    }

    /// Send `msg` on `topic` to every live peer (in the background).
    pub fn publish(self: &Arc<Self>, topic: &str, msg: Value) {
        let c = self.clone();
        let m = TopicMsg {
            topic: topic.to_string(),
            messages: vec![msg],
        };
        tokio::spawn(async move {
            let peers = c.live_peers("topics:v1");
            let t = c.timeout().max(Duration::from_secs(2));
            join_all(
                peers
                    .iter()
                    .map(|p| c.client.post::<_, Ack>(&p.addr, P_TOPIC, &m, t)),
            )
            .await;
        });
    }

    async fn send_snapshots(&self, p: &NodeInfo) {
        let snaps: Vec<TopicMsg> = self
            .topics
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, h)| {
                Some(TopicMsg {
                    topic: name.clone(),
                    messages: h.snapshot()?,
                })
            })
            .collect();
        for m in snaps.iter().filter(|m| !m.messages.is_empty()) {
            let _ = self
                .client
                .post::<_, Ack>(&p.addr, P_TOPIC, m, Duration::from_secs(10))
                .await;
        }
    }

    // ---------------------------------------------------------- leader tasks

    /// Run `f` every `period`, on the cluster leader only (once per cluster).
    pub fn leader_task<F, Fut>(self: &Arc<Self>, name: &str, period: Duration, f: F)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = anyhow::Result<()>> + Send,
    {
        let name = name.to_string();
        self.tasks
            .lock()
            .unwrap()
            .insert(name.clone(), TaskStat::default());
        let f = Arc::new(f);
        self.every(period, period, move |c| {
            let f = f.clone();
            let name = name.clone();
            async move {
                if !c.is_leader() {
                    if let Some(t) = c.tasks.lock().unwrap().get_mut(&name) {
                        t.skipped_as_follower += 1;
                    }
                    return;
                }
                let r = f().await;
                let mut tasks = c.tasks.lock().unwrap();
                let t = tasks.entry(name).or_default();
                t.runs += 1;
                t.last_run = Some(now_rfc3339());
                t.last_error = r.err().map(|e| e.to_string());
            }
        });
    }

    /// Followers take the leader's pricing sync instead of fetching it.
    fn maybe_fetch_catalog(self: &Arc<Self>, from: &str, stamp: Option<String>) {
        let Some(stamp) = stamp else { return };
        if self.is_leader() || from != self.leader() {
            return;
        }
        if self.catalog_installed.lock().unwrap().as_deref() == Some(stamp.as_str()) {
            return;
        }
        if self.catalog_fetching.swap(true, Ordering::AcqRel) {
            return;
        }
        let c = self.clone();
        let from = from.to_string();
        tokio::spawn(async move {
            let r = async {
                let addr = c
                    .peer_addr(&from)
                    .ok_or_else(|| anyhow::anyhow!("leader address unknown"))?;
                let bytes = c
                    .client
                    .get_bytes(&addr, P_CATALOG, Duration::from_secs(60))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let cat: CatalogResp = serde_json::from_slice(&bytes)?;
                let state = c
                    .state
                    .upgrade()
                    .ok_or_else(|| anyhow::anyhow!("stopping"))?;
                let n = state
                    .catalog
                    .install_synced(
                        &cat.datasheet,
                        cat.params.as_deref(),
                        &format!("cluster:{from} ({})", cat.source),
                    )
                    .await?;
                anyhow::Ok(n)
            }
            .await;
            match r {
                Ok(n) => {
                    *c.catalog_installed.lock().unwrap() = Some(stamp);
                    c.event(
                        "catalog_synced",
                        Some(from),
                        format!("installed {n} datasheet rows from the leader"),
                    );
                }
                Err(e) => tracing::warn!(error = %e, "taking the leader's pricing sync failed"),
            }
            c.catalog_fetching.store(false, Ordering::Release);
        });
    }

    // ------------------------------------------------------------- reporting

    fn counts(&self) -> (usize, usize) {
        let m = self.members.lock().unwrap();
        let members = 1 + m
            .members
            .values()
            .filter(|x| x.state != MState::Left)
            .count();
        let healthy = 1 + m
            .members
            .values()
            .filter(|x| x.state == MState::Alive)
            .count();
        (members, healthy)
    }

    pub fn health(&self) -> &'static str {
        let (members, healthy) = self.counts();
        if healthy == members {
            "HEALTHY"
        } else if healthy * 2 > members {
            "DEGRADED"
        } else {
            "NOT_HEALTHY"
        }
    }

    pub fn status_json(&self) -> Value {
        let (members, healthy) = self.counts();
        let (leader, regional) = self.leaders.lock().unwrap().clone();
        json!({
            "enabled": true,
            "mode": "mesh",
            "node_id": self.s.node_id,
            "local_node": self.s.node_id,
            "region": self.s.region,
            "version": version(),
            "protocol": PROTOCOL,
            "cluster_health": self.health(),
            "members": members,
            "healthy_members": healthy,
            "leader": leader,
            "regional_leader": regional,
            "is_leader": self.is_leader(),
            "is_regional_leader": regional.as_deref() == Some(self.s.node_id.as_str()),
            "cluster_port": self.local_addr.port(),
            "uptime_seconds": self.started.elapsed().as_secs(),
        })
    }

    pub fn nodes_json(&self) -> Value {
        let m = self.members.lock().unwrap();
        let (leader, _) = self.leaders.lock().unwrap().clone();
        let regional = |region: &str| m.regional_leader(region);
        let mut nodes = vec![json!({
            "node_id": m.me.node_id,
            "region": m.me.region,
            "address": if m.me.addr.starts_with(':') { self.local_addr.to_string() } else { m.me.addr.clone() },
            "state": "alive",
            "version": m.me.version,
            "capabilities": m.me.capabilities,
            "started_at": m.me.started_at,
            "last_seen": now_rfc3339(),
            "rtt_ms": Value::Null,
            "is_self": true,
            "is_leader": leader == m.me.node_id,
            "is_regional_leader": regional(&m.me.region).as_deref() == Some(m.me.node_id.as_str()),
        })];
        for x in m.members.values() {
            nodes.push(json!({
                "node_id": x.info.node_id,
                "region": x.info.region,
                "address": x.info.addr,
                "state": x.state.as_str(),
                "state_since": x.since.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "version": x.info.version,
                "capabilities": x.info.capabilities,
                "started_at": x.info.started_at,
                "last_seen": x.last_ok_at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                "rtt_ms": x.rtt_ms,
                "last_error": x.last_error,
                "is_self": false,
                "is_leader": leader == x.info.node_id,
                "is_regional_leader": regional(&x.info.region).as_deref() == Some(x.info.node_id.as_str()),
            }));
        }
        json!({ "nodes": nodes, "seeds": m.seeds.iter().collect::<Vec<_>>() })
    }

    pub async fn diagnostics_json(&self) -> Value {
        let s = &self.stats;
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let digest = self.repl.digest().await.unwrap_or_default();
        let backlog = self.repl.backlog().await.unwrap_or(-1);
        json!({
            "node_id": self.s.node_id,
            "last_run": self.last_diag.lock().unwrap().clone(),
            "events": self.events.lock().unwrap().iter().rev().cloned().collect::<Vec<_>>(),
            "replication": {
                "tables": self.repl.tables(),
                "digest": digest,
                "backlog": backlog,
                "rows_sent": ld(&s.rows_out),
                "rows_applied": ld(&s.rows_in),
                "rows_stale": ld(&s.stale),
                "conflicts": ld(&s.conflicts),
                "send_failures": ld(&s.ship_failures),
                "anti_entropy_runs": ld(&s.anti_entropy_runs),
                "anti_entropy_repairs": ld(&s.anti_entropy_repairs),
                "last_sync": self.last_sync.lock().unwrap().clone(),
            },
            "usage": {
                "deltas_sent": ld(&s.usage_sent),
                "deltas_received": ld(&s.usage_received),
                "states_merged": ld(&s.states_merged),
                "usage_interval_ms": self.s.usage_interval.as_millis() as u64,
                "state_interval_seconds": self.s.state_interval.as_secs(),
            },
            "forwarding": {
                "enabled": self.s.forward_writes,
                "forwarded": ld(&s.forwarded),
                "failures": ld(&s.forward_failures),
            },
            "discovery": self.discovery.lock().unwrap().clone(),
            "leader_tasks": self.tasks.lock().unwrap().clone(),
        })
    }

    /// Probe every live peer end to end (signed round trip + config digest).
    pub async fn run_diagnostics(&self) -> Value {
        let probe = uuid::Uuid::new_v4().to_string();
        let digest = self.repl.digest().await.unwrap_or_default();
        let peers: Vec<(NodeInfo, MState)> = self
            .members
            .lock()
            .unwrap()
            .members
            .values()
            .filter(|m| m.state != MState::Left)
            .map(|m| (m.info.clone(), m.state))
            .collect();
        let results = join_all(peers.iter().map(|(p, st)| {
            let probe = probe.clone();
            let digest = digest.clone();
            async move {
                let base = json!({"node_id": p.node_id, "address": p.addr, "state": st.as_str(), "version": p.version});
                let mut v = base;
                if !p.can("ack:v1") {
                    v["skipped"] = json!("peer does not advertise ack:v1 (older version)");
                    return v;
                }
                if p.addr.starts_with(':') || p.addr.is_empty() {
                    v["ok"] = json!(false);
                    v["error"] = json!("address unknown");
                    return v;
                }
                let t0 = Instant::now();
                let r: Result<AckResp, PeerError> =
                    self.client.post(&p.addr, P_ACK, &AckReq { probe }, Duration::from_secs(5)).await;
                match r {
                    Ok(a) => {
                        v["ok"] = json!(true);
                        v["rtt_ms"] = json!(t0.elapsed().as_millis() as u64);
                        v["version"] = json!(a.version);
                        v["config_in_sync"] = json!(a.digest == digest);
                    }
                    Err(e) => {
                        v["ok"] = json!(false);
                        v["error"] = json!(e.to_string());
                    }
                }
                v
            }
        }))
        .await;
        let acked = results.iter().filter(|r| r["ok"] == true).count();
        let failed = results.iter().filter(|r| r["ok"] == false).count();
        let skipped = results.len() - acked - failed;
        let out = json!({
            "probe_id": probe,
            "ran_at": now_rfc3339(),
            "node_id": self.s.node_id,
            "leader": self.leader(),
            "results": results,
            "summary": {"peers": results.len(), "acked": acked, "failed": failed, "skipped": skipped},
        });
        *self.last_diag.lock().unwrap() = Some(out.clone());
        out
    }

    pub fn config_json(&self) -> Value {
        json!({
            "config": self.raw.redacted(),
            "effective": {
                "node_id": self.s.node_id,
                "region": self.s.region,
                "port": self.local_addr.port(),
                "bind_address": self.s.bind_address,
                "advertise_address": self.s.advertise_address,
                "peers": self.s.peers,
                "discovery": self.s.discovery.as_ref().map(|d| d.kind.clone()),
                "heartbeat_ms": self.s.heartbeat.as_millis() as u64,
                "dead_after_seconds": self.s.dead_after.as_secs(),
                "success_threshold": self.s.success_threshold,
                "failure_threshold": self.s.failure_threshold,
                "tls": self.s.tls.is_some(),
                "mutual_tls": self.s.tls.as_ref().is_some_and(|t| !t.ca_file.is_empty()),
                "forward_writes": self.s.forward_writes,
                "usage_interval_ms": self.s.usage_interval.as_millis() as u64,
                "state_interval_seconds": self.s.state_interval.as_secs(),
                "replicate_interval_ms": self.s.replicate_interval.as_millis() as u64,
                "anti_entropy_seconds": self.s.anti_entropy.as_secs(),
            },
            "capabilities": CAPABILITIES,
            "replicated_tables": self.repl.tables(),
        })
    }

    // --------------------------------------------------- cluster-port server

    fn internal_router(self: &Arc<Self>) -> Router {
        let secret: Arc<str> = Arc::from(self.s.secret.as_str());
        Router::new()
            .route(P_HEARTBEAT, post(h_heartbeat))
            .route(P_LEAVE, post(h_leave))
            .route(P_REPLICATE, post(h_replicate))
            .route(P_SYNC, post(h_sync))
            .route(P_ROWS, post(h_rows))
            .route(P_USAGE, post(h_usage))
            .route(P_RESET, post(h_reset))
            .route(P_ACK, post(h_ack))
            .route(P_FORWARD, post(h_forward))
            .route(P_CATALOG, get(h_catalog))
            .route(P_TOPIC, post(h_topic))
            .route_layer(axum::middleware::from_fn(move |req, next| {
                transport::authenticate(secret.clone(), req, next)
            }))
            .route(P_HEALTH, get(h_health))
            .layer(DefaultBodyLimit::max(transport::MAX_BODY))
            .with_state(self.clone())
    }
}

/// Forget peers that have been dead or gone for a while.
fn reap(m: &mut Membership, dead_after: Duration) {
    let after = chrono::Duration::from_std((dead_after * 6).max(Duration::from_secs(60)))
        .unwrap_or_default();
    let now = chrono::Utc::now();
    m.members
        .retain(|_, x| !matches!(x.state, MState::Dead | MState::Left) || now - x.since < after);
}

/// Reload the subsystems whose tables a peer changed.
pub async fn reload(state: &AppState, groups: &BTreeSet<String>) {
    let has = |g: &str| groups.contains(g);
    let warn = |what: &str, e: &dyn std::fmt::Display| tracing::warn!(error = %e, "reloading {what} after a cluster change failed");
    if has("config")
        && let Err(e) = state.store.refresh_caches().await
    {
        warn("client config", &e);
    }
    if has("config") {
        state.adaptive.reload_settings(state).await;
    }
    if has("providers") {
        // Also reloads governance.
        if let Err(e) = crate::handlers::providers::reload_providers(state).await {
            warn("providers", &e);
        }
    } else if (has("governance") || has("config"))
        && let Err(e) = state.governance.reload().await
    {
        warn("governance", &e);
    }
    if has("governance")
        && let Err(e) = state.catalog.load().await
    {
        warn("model catalog", &e);
    }
    if has("guardrails")
        && let Err(e) = state.guardrails.reload().await
    {
        warn("guardrails", &e);
    }
    if has("mcp")
        && let Err(e) = state.mcp.reload_from_store().await
    {
        warn("MCP clients", &e);
    }
    if has("relays")
        && let Err(e) = state.relays.reload().await
    {
        warn("relays", &e);
    }
    if has("agents")
        && let Err(e) = state.agents.reload_if_started().await
    {
        warn("agents", &e);
    }
}

/// Reloads coalesced over a short window (a burst of changes, one reload).
async fn reload_worker(
    c: Weak<Cluster>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<BTreeSet<String>>,
) {
    while let Some(mut groups) = rx.recv().await {
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(more) = rx.try_recv() {
            groups.extend(more);
        }
        let Some(state) = c.upgrade().and_then(|c| c.state.upgrade()) else {
            break;
        };
        reload(&state, &groups).await;
    }
}

type Shared = State<Arc<Cluster>>;

async fn h_health(State(c): Shared) -> Json<Value> {
    Json(json!({"status": "ok", "node_id": c.s.node_id, "cluster_health": c.health()}))
}

async fn h_heartbeat(
    State(c): Shared,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    Json(mut hb): Json<Heartbeat>,
) -> Json<Heartbeat> {
    if let Some(port) = hb.from.addr.strip_prefix(':') {
        hb.from.addr =
            discovery::join_host_port(&remote.ip().to_string(), port.parse().unwrap_or(0));
    }
    let catalog = hb.catalog.clone().map(|s| (hb.from.node_id.clone(), s));
    let changes = {
        let mut m = c.members.lock().unwrap();
        let ch = m.contact(hb.from, None, None);
        m.learn(&hb.members);
        ch
    };
    c.after_changes(changes);
    if let Some((from, stamp)) = catalog {
        c.maybe_fetch_catalog(&from, Some(stamp));
    }
    Json(c.heartbeat_msg())
}

async fn h_leave(
    State(c): Shared,
    Extension(peer): Extension<PeerId>,
    Json(l): Json<Leave>,
) -> Json<Ack> {
    if l.node_id == peer.0 {
        let ch = c.members.lock().unwrap().left(&l.node_id);
        c.after_changes(ch);
    }
    Json(Ack { ok: true })
}

async fn h_replicate(
    State(c): Shared,
    Json(r): Json<Replicate>,
) -> Result<Json<ReplicateResp>, (axum::http::StatusCode, String)> {
    c.apply(&r.changes, r.wait_reload)
        .await
        .map(Json)
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn h_sync(
    State(c): Shared,
    Json(r): Json<SyncReq>,
) -> Result<Json<SyncResp>, (axum::http::StatusCode, String)> {
    let e500 = |e: ogr_framework::db::sqlx::Error| {
        (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    };
    let digest = c.repl.digest().await.map_err(e500)?;
    let versions = if digest == r.digest {
        None
    } else {
        Some(c.repl.versions().await.map_err(e500)?)
    };
    Ok(Json(SyncResp { digest, versions }))
}

async fn h_rows(
    State(c): Shared,
    Json(r): Json<RowsReq>,
) -> Result<Json<RowsResp>, (axum::http::StatusCode, String)> {
    c.repl
        .rows(&r.keys)
        .await
        .map(|changes| Json(RowsResp { changes }))
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn h_usage(State(c): Shared, Json(m): Json<UsageMsg>) -> Json<Ack> {
    c.receive_usage(m);
    Json(Ack { ok: true })
}

async fn h_reset(State(c): Shared, Json(m): Json<ResetMsg>) -> Json<Ack> {
    if let Some(state) = c.state.upgrade() {
        state
            .governance
            .reset_usage_local(&m.budgets, &m.rate_limits);
    }
    c.quiet(m.budgets.into_iter().chain(m.rate_limits));
    Json(Ack { ok: true })
}

async fn h_ack(State(c): Shared, Json(_): Json<AckReq>) -> Json<AckResp> {
    Json(AckResp {
        node_id: c.s.node_id.clone(),
        version: version(),
        digest: c.repl.digest().await.unwrap_or_default(),
    })
}

async fn h_forward(
    State(c): Shared,
    Extension(peer): Extension<PeerId>,
    Json(f): Json<ForwardReq>,
) -> Result<Json<ForwardResp>, (axum::http::StatusCode, String)> {
    let bad = |e: String| (axum::http::StatusCode::BAD_REQUEST, e);
    let app = c
        .app
        .get()
        .cloned()
        .ok_or_else(|| bad("not ready".into()))?;
    let body = base64::engine::general_purpose::STANDARD
        .decode(&f.body)
        .map_err(|e| bad(e.to_string()))?;
    let mut b = axum::http::Request::builder()
        .method(f.method.as_str())
        .uri(&f.uri);
    for (k, v) in &f.headers {
        b = b.header(k, v);
    }
    let req = b
        .header(forward::FORWARDED_HEADER, &peer.0)
        .body(axum::body::Body::from(body))
        .map_err(|e| bad(e.to_string()))?;
    let resp = tower::ServiceExt::oneshot(app, req)
        .await
        .unwrap_or_else(|e| match e {});
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, transport::MAX_BODY)
        .await
        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e.to_string()))?;
    // Replicate the write now: peers apply and reload it before we answer,
    // so the caller reads its own write on whichever node it asks next.
    if f.method != "GET" {
        c.ship().await;
    }
    Ok(Json(ForwardResp {
        status: parts.status.as_u16(),
        headers: forward::copy_headers(&parts.headers),
        body: base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

async fn h_topic(
    State(c): Shared,
    Extension(peer): Extension<PeerId>,
    Json(m): Json<TopicMsg>,
) -> Json<Ack> {
    // Unknown topics (a feature this build lacks) are ignored.
    let h = c.topics.lock().unwrap().get(&m.topic).cloned();
    if let Some(h) = h {
        for msg in m.messages {
            h.apply(&peer.0, msg);
        }
    }
    Json(Ack { ok: true })
}

async fn h_catalog(
    State(c): Shared,
) -> Result<Json<CatalogResp>, (axum::http::StatusCode, String)> {
    let state = c.state.upgrade().ok_or((
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "stopping".into(),
    ))?;
    let st = state.catalog.status();
    let (datasheet, params) = state.catalog.synced_datasheet().await.ok_or((
        axum::http::StatusCode::NOT_FOUND,
        "no synced datasheet".into(),
    ))?;
    Ok(Json(CatalogResp {
        source: st.source,
        datasheet,
        params,
    }))
}
