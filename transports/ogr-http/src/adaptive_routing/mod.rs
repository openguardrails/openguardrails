//! Adaptive routing: pick the provider and key of every request
//! from live health, hold keys a provider refuses, and record what it did.
//!
//! - `router`: the [`ogr_core::AdaptiveRouter`] the engine calls per request.
//! - `health`: key ("route") and provider ("direction") state machines.
//! - `holds`: held keys, their wait ladder and check slot.
//! - `history`: health over time, figures and incidents.
//! - `api`: `/api/adaptive-routing/*`.
//!
//! Health is per node. Holds are shared: every change to a hold goes through
//! [`ClusterSync::publish`], and [`AdaptiveRouting::apply_remote`] /
//! [`AdaptiveRouting::hold_records`] take holds from other nodes. On a
//! cluster node [`join_cluster`] wires both to the cluster topic
//! [`CLUSTER_TOPIC`]; otherwise the hook is a no-op.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use arc_swap::{ArcSwap, ArcSwapOption};
use ogr_core::{FailureClass, ProviderRegistry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cluster::{Cluster, Topic};
use crate::state::AppState;

pub mod api;
pub mod health;
pub mod history;
pub mod holds;
pub mod router;
pub mod settings;
#[cfg(test)]
mod tests;

use health::{Direction, Route, State, TickInput};
use history::{Change, History, PendingEvent};
use holds::{Hold, HoldMap, HoldRecord};
pub use settings::Settings;

/// How often health is recalculated.
pub const TICK: Duration = Duration::from_secs(2);
const KV_SETTINGS: &str = "ee.adaptive_routing.config";
const KV_SNAPSHOT: &str = "ee.adaptive_routing.snapshot";

/// provider → key id → model → route.
pub type RouteMap = HashMap<String, HashMap<String, HashMap<String, Arc<Route>>>>;
/// provider → model → direction.
pub type DirMap = HashMap<String, HashMap<String, Arc<Direction>>>;

/// A change to a hold, for other nodes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HoldEvent {
    /// Placed or moved up the ladder.
    Held(HoldRecord),
    Released {
        provider: Option<String>,
        key_id: Option<String>,
        model: Option<String>,
    },
}

/// Shares holds across a cluster. The default does nothing.
pub trait ClusterSync: Send + Sync {
    fn publish(&self, event: &HoldEvent);
}

struct SyncSlot(Arc<dyn ClusterSync>);

/// The cluster topic hold changes travel on.
pub const CLUSTER_TOPIC: &str = "adaptive_routing";

/// Publishes this node's hold changes on [`CLUSTER_TOPIC`].
struct ClusterPublisher(Weak<Cluster>);

impl ClusterSync for ClusterPublisher {
    fn publish(&self, event: &HoldEvent) {
        if let (Some(c), Ok(v)) = (self.0.upgrade(), serde_json::to_value(event)) {
            c.publish(CLUSTER_TOPIC, v);
        }
    }
}

/// Applies other nodes' hold changes, and seeds a joining node with ours.
struct HoldTopic(Weak<AdaptiveRouting>);

impl Topic for HoldTopic {
    fn apply(&self, from: &str, msg: Value) {
        let Some(ar) = self.0.upgrade() else { return };
        match serde_json::from_value::<HoldEvent>(msg) {
            Ok(ev) => ar.apply_remote(ev),
            Err(e) => {
                tracing::debug!(node = %from, error = %e, "ignoring an adaptive routing message")
            }
        }
    }

    fn snapshot(&self) -> Option<Vec<Value>> {
        let ar = self.0.upgrade()?;
        Some(
            ar.hold_records()
                .into_iter()
                .filter_map(|r| serde_json::to_value(HoldEvent::Held(r)).ok())
                .collect(),
        )
    }
}

/// Share holds across `cluster`: publish this node's changes and apply the
/// peers'. Called when the cluster node starts.
pub fn join_cluster(ar: &Arc<AdaptiveRouting>, cluster: &Arc<Cluster>) {
    cluster.register_topic(CLUSTER_TOPIC, Arc::new(HoldTopic(Arc::downgrade(ar))));
    ar.set_cluster_sync(Some(Arc::new(ClusterPublisher(Arc::downgrade(cluster)))));
}

/// Where this node runs.
#[derive(Debug, Clone)]
pub struct Node {
    pub id: String,
    pub region: Option<String>,
}

impl Node {
    fn from_env() -> Self {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        Self {
            id: env("OGR_NODE_ID")
                .or_else(|| env("HOSTNAME"))
                .unwrap_or_else(|| "local".into()),
            region: env("OGR_REGION"),
        }
    }
}

/// Request decisions counted for the dashboard (index = position).
pub const PROVIDER_DECISIONS: [&str; 10] = [
    "selected",
    "recheck",
    "pinned",
    "pinned_rerouted",
    "pinned_kept_failed",
    "pinned_no_alternative",
    "pinned_recheck",
    "session_affinity",
    "no_candidates",
    "disabled",
];
pub const KEY_DECISIONS: [&str; 8] = [
    "weighted",
    "probe",
    "recheck",
    "failover",
    "rule_pinned",
    "caller_pinned",
    "static",
    "single",
];

pub fn decision_index(list: &[&str], d: &str) -> usize {
    list.iter().position(|x| *x == d).unwrap_or(0)
}

/// Counters for the current minute (request path: atomics only).
pub struct Counters {
    pub total: AtomicU64,
    pub chosen: AtomicU64,
    pub saved: AtomicU64,
    pub failed: AtomicU64,
    pub kept: AtomicU64,
    pub failed_by_class: [AtomicU64; FailureClass::ALL.len()],
    pub provider_decisions: [AtomicU64; PROVIDER_DECISIONS.len()],
    pub key_decisions: [AtomicU64; KEY_DECISIONS.len()],
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            total: AtomicU64::new(0),
            chosen: AtomicU64::new(0),
            saved: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            kept: AtomicU64::new(0),
            failed_by_class: std::array::from_fn(|_| AtomicU64::new(0)),
            provider_decisions: std::array::from_fn(|_| AtomicU64::new(0)),
            key_decisions: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

pub struct AdaptiveRouting {
    pub(crate) settings: ArcSwap<Settings>,
    pub(crate) routes: ArcSwap<RouteMap>,
    pub(crate) holds: ArcSwap<HoldMap>,
    pub(crate) directions: ArcSwap<DirMap>,
    /// Smoothed latency (µs, 0 = none) of served attempts without a stored
    /// key, by `(provider, model)`: a keyless provider's only measurement.
    keyless_latency: ArcSwap<HashMap<(String, String), Arc<AtomicU64>>>,
    /// Serializes copy-on-write changes to `routes`, `holds` and `directions`.
    write: Mutex<()>,
    pub(crate) counters: Counters,
    pub(crate) history: Mutex<History>,
    pending: Mutex<Vec<PendingEvent>>,
    sync: ArcSwapOption<SyncSlot>,
    pub node: Node,
    /// Added to the wall clock (tests move time forward).
    skew_ms: AtomicU64,
    /// Ladder jitter (off in tests, for exact waits).
    jitter: AtomicBool,
}

impl Default for AdaptiveRouting {
    fn default() -> Self {
        Self {
            settings: ArcSwap::from_pointee(Settings::default()),
            routes: ArcSwap::from_pointee(RouteMap::new()),
            holds: ArcSwap::from_pointee(HoldMap::new()),
            directions: ArcSwap::from_pointee(DirMap::new()),
            keyless_latency: ArcSwap::from_pointee(HashMap::new()),
            write: Mutex::new(()),
            counters: Counters::default(),
            history: Mutex::new(History::default()),
            pending: Mutex::new(Vec::new()),
            sync: ArcSwapOption::empty(),
            node: Node::from_env(),
            skew_ms: AtomicU64::new(0),
            jitter: AtomicBool::new(true),
        }
    }
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl AdaptiveRouting {
    pub fn now(&self) -> u64 {
        wall_ms() + self.skew_ms.load(Relaxed)
    }

    /// Move this instance's clock forward (tests).
    pub fn advance(&self, d: Duration) {
        self.skew_ms.fetch_add(d.as_millis() as u64, Relaxed);
    }

    pub fn set_jitter(&self, on: bool) {
        self.jitter.store(on, Relaxed);
    }

    pub fn jitter(&self) -> bool {
        self.jitter.load(Relaxed)
    }

    pub fn settings(&self) -> Arc<Settings> {
        self.settings.load_full()
    }

    /// Install a cluster hook that receives every hold change.
    pub fn set_cluster_sync(&self, sync: Option<Arc<dyn ClusterSync>>) {
        self.sync.store(sync.map(|s| Arc::new(SyncSlot(s))));
    }

    fn publish(&self, ev: HoldEvent) {
        if let Some(s) = self.sync.load().as_ref() {
            s.0.publish(&ev);
        }
    }

    // ------------------------------------------------------------ routes

    pub fn route(&self, provider: &str, key_id: &str, model: &str) -> Option<Arc<Route>> {
        self.routes
            .load()
            .get(provider)?
            .get(key_id)?
            .get(model)
            .cloned()
    }

    /// The route, created on first use (copy-on-write, rare).
    pub fn route_or_insert(&self, provider: &str, key_id: &str, model: &str) -> Arc<Route> {
        if let Some(r) = self.route(provider, key_id, model) {
            return r;
        }
        let _w = self.write.lock().unwrap();
        if let Some(r) = self.route(provider, key_id, model) {
            return r;
        }
        let r = Arc::new(Route::new(provider, key_id, model));
        let mut m = (**self.routes.load()).clone();
        m.entry(provider.to_string())
            .or_default()
            .entry(key_id.to_string())
            .or_default()
            .insert(model.to_string(), r.clone());
        self.routes.store(Arc::new(m));
        r
    }

    /// Fold a keyless attempt's latency into its `(provider, model)` average
    /// (an EWMA, weight 0.2 for the new sample; the first sample sets it).
    pub(crate) fn record_keyless(&self, provider: &str, model: &str, latency: Duration) {
        let us = (latency.as_micros() as u64).max(1);
        let k = (provider.to_string(), model.to_string());
        let slot = match self.keyless_latency.load().get(&k) {
            Some(s) => s.clone(),
            None => {
                let _w = self.write.lock().unwrap();
                let mut m = (**self.keyless_latency.load()).clone();
                let s = m.entry(k).or_default().clone();
                self.keyless_latency.store(Arc::new(m));
                s
            }
        };
        let _ = slot.try_update(Relaxed, Relaxed, |old| {
            Some(if old == 0 {
                us
            } else {
                ((old as f64) * 0.8 + (us as f64) * 0.2) as u64
            })
        });
    }

    /// The smoothed latency of keyless attempts on `(provider, model)`.
    pub(crate) fn keyless_latency_ms(&self, provider: &str, model: &str) -> Option<f64> {
        let m = self.keyless_latency.load();
        let us = m
            .get(&(provider.to_string(), model.to_string()))?
            .load(Relaxed);
        (us > 0).then_some(us as f64 / 1000.0)
    }

    pub fn direction(&self, provider: &str, model: &str) -> Option<Arc<Direction>> {
        self.directions.load().get(provider)?.get(model).cloned()
    }

    /// The provider's state for a model (`Healthy` until measured).
    pub fn direction_state(&self, provider: &str, model: &str) -> State {
        self.directions
            .load()
            .get(provider)
            .and_then(|m| m.get(model))
            .map(|d| d.state())
            .unwrap_or(State::Healthy)
    }

    // ------------------------------------------------------------- holds

    pub fn hold_for(&self, provider: &str, key_id: &str, model: &str) -> Option<Arc<Hold>> {
        holds::applicable(&self.holds.load(), provider, key_id, model).cloned()
    }

    pub fn holds_now(&self) -> Vec<Arc<Hold>> {
        holds::all(&self.holds.load()).cloned().collect()
    }

    /// Every hold, for a node joining the cluster.
    pub fn hold_records(&self) -> Vec<HoldRecord> {
        self.holds_now().iter().map(|h| h.record()).collect()
    }

    pub(crate) fn event(&self, ev: PendingEvent) {
        self.pending.lock().unwrap().push(ev);
    }

    fn mark_routes_failed(&self, h: &Hold, now: u64) {
        if let Some(keys) = self.routes.load().get(&h.provider)
            && let Some(models) = keys.get(&h.key_id)
        {
            for (m, r) in models {
                if h.model.as_ref().is_none_or(|hm| hm == m) {
                    r.force_failed(now);
                }
            }
        }
    }

    /// Hold a key the provider refused (or a new rung of an existing hold).
    #[allow(clippy::too_many_arguments)]
    pub fn hold(
        &self,
        provider: &str,
        key_id: &str,
        key_name: &str,
        model: &str,
        reason: FailureClass,
        message: &str,
        hint_ms: Option<u64>,
    ) -> Arc<Hold> {
        let now = self.now();
        let scope_model = (!holds::whole_key(reason)).then_some(model);
        // A key held again for the same reason soon after a release resumes its rung.
        let rung =
            self.history
                .lock()
                .unwrap()
                .resume_rung(provider, key_id, scope_model, reason, now);
        let wait = holds::wait_ms(reason, rung, hint_ms, self.jitter());
        let h = Arc::new(Hold::new(
            provider,
            key_id,
            key_name,
            scope_model,
            reason,
            message,
            now,
            rung,
            wait,
            false,
        ));
        {
            let _w = self.write.lock().unwrap();
            let mut m = (**self.holds.load()).clone();
            holds::insert(&mut m, h.clone());
            self.holds.store(Arc::new(m));
        }
        self.mark_routes_failed(&h, now);
        let hinted = hint_ms
            .filter(|ms| *ms < holds::MIN_HINT_MS)
            .map(|ms| {
                format!(
                    " It asked for {}s; holding that key back for 10s, which is the shortest hold adaptive routing applies.",
                    ms.div_ceil(1000)
                )
            })
            .unwrap_or_default();
        self.event(PendingEvent::new(
            now,
            &h,
            "held",
            format!(
                "Held {} ({}) for {}s: {}{hinted}",
                h.key_name_or_id(),
                reason.as_str(),
                wait.0 / 1000,
                h.message
            ),
        ));
        self.publish(HoldEvent::Held(h.record()));
        h
    }

    /// A check failed (or a refusal came after the wait): hold again.
    pub fn rehold(
        &self,
        h: &Hold,
        climb: bool,
        hint_ms: Option<u64>,
        refused_again: bool,
        detail: &str,
    ) {
        let now = self.now();
        h.rehold(now, climb, hint_ms, self.jitter());
        h.checks.fetch_add(1, Relaxed);
        if climb {
            h.failed_checks.fetch_add(1, Relaxed);
        }
        if refused_again {
            h.refused_again.fetch_add(1, Relaxed);
        }
        self.mark_routes_failed(h, now);
        let what = if refused_again {
            "Refused again"
        } else {
            "Check failed"
        };
        self.event(PendingEvent::new(
            now,
            h,
            "check",
            format!(
                "{what}: {detail}; next check in {}s",
                h.wait.load(Relaxed) / 1000
            ),
        ));
        self.publish(HoldEvent::Held(h.record()));
    }

    /// Release holds. `operator`: an operator or a key edit released them, so
    /// the ladder starts again at the bottom. Returns how many were released.
    pub fn release(
        &self,
        provider: Option<&str>,
        key_id: Option<&str>,
        model: Option<&str>,
        why: &str,
        operator: bool,
    ) -> usize {
        let removed = self.release_local(provider, key_id, model, why, operator);
        if removed > 0 {
            self.publish(HoldEvent::Released {
                provider: provider.map(String::from),
                key_id: key_id.map(String::from),
                model: model.map(String::from),
            });
        }
        removed
    }

    fn release_local(
        &self,
        provider: Option<&str>,
        key_id: Option<&str>,
        model: Option<&str>,
        why: &str,
        operator: bool,
    ) -> usize {
        let now = self.now();
        let removed = {
            let _w = self.write.lock().unwrap();
            let mut m = (**self.holds.load()).clone();
            let removed = holds::remove(&mut m, provider, key_id, model);
            if !removed.is_empty() {
                self.holds.store(Arc::new(m));
            }
            removed
        };
        let holds_now = self.holds.load();
        for h in &removed {
            self.history
                .lock()
                .unwrap()
                .remember_release(h, now, operator);
            // Its routes earn their traffic back (unless another hold still covers them).
            if let Some(models) = self
                .routes
                .load()
                .get(&h.provider)
                .and_then(|k| k.get(&h.key_id))
            {
                for (m, r) in models {
                    if h.model.as_ref().is_none_or(|hm| hm == m)
                        && holds::applicable(&holds_now, &h.provider, &h.key_id, m).is_none()
                    {
                        r.start_recovery();
                    }
                }
            }
            self.event(PendingEvent::new(
                now,
                h,
                "released",
                format!("Released {}: {why}", h.key_name_or_id()),
            ));
        }
        removed.len()
    }

    /// Apply a hold change another node published.
    pub fn apply_remote(&self, ev: HoldEvent) {
        match ev {
            HoldEvent::Held(r) => {
                let Some(h) = Hold::from_record(&r, true) else {
                    return;
                };
                let now = self.now();
                let h = Arc::new(h);
                {
                    let _w = self.write.lock().unwrap();
                    let mut m = (**self.holds.load()).clone();
                    holds::insert(&mut m, h.clone());
                    self.holds.store(Arc::new(m));
                }
                self.mark_routes_failed(&h, now);
                self.event(PendingEvent::new(
                    now,
                    &h,
                    "held",
                    format!(
                        "Held {} because another node saw it refused",
                        h.key_name_or_id()
                    ),
                ));
            }
            HoldEvent::Released {
                provider,
                key_id,
                model,
            } => {
                self.release_local(
                    provider.as_deref(),
                    key_id.as_deref(),
                    model.as_deref(),
                    "released on another node",
                    false,
                );
            }
        }
    }

    // -------------------------------------------------------------- tick

    /// Recalculate health from the last window, roll up providers, release
    /// holds of edited keys, forget deleted ones, and record history.
    pub fn tick(&self, registry: &ProviderRegistry) {
        let now = self.now();
        let settings = self.settings();
        self.reconcile_keys(registry, now);

        let routes = self.routes.load_full();
        let holds_now = self.holds.load_full();
        // Peer figures per provider/model.
        let mut peers: HashMap<(&str, &str), (Vec<f64>, f64, usize)> = HashMap::new();
        for (p, keys) in routes.iter() {
            for models in keys.values() {
                for (m, r) in models {
                    let c = r.calc();
                    let e = peers.entry((p.as_str(), m.as_str())).or_default();
                    if c.lat_ewma_ms > 0.0 {
                        e.0.push(c.lat_ewma_ms);
                    }
                    e.1 += r.inflight.load(Relaxed).max(0) as f64;
                    e.2 += 1;
                }
            }
        }
        let mut transitions = Vec::new();
        let mut windows: HashMap<(String, String, String), (u64, u64)> = HashMap::new();
        for (p, keys) in routes.iter() {
            for (k, models) in keys {
                for (m, r) in models {
                    let (lats, inflight, n) = peers
                        .get(&(p.as_str(), m.as_str()))
                        .cloned()
                        .unwrap_or_default();
                    let out = r.tick(TickInput {
                        now,
                        held: holds::applicable(&holds_now, p, k, m).is_some(),
                        peer_latency_ms: median(lats),
                        peer_inflight: if n > 0 { inflight / n as f64 } else { 0.0 },
                    });
                    if out.before != out.after {
                        transitions.push((p.clone(), k.clone(), m.clone(), out.before, out.after));
                    }
                    windows.insert((p.clone(), k.clone(), m.clone()), (out.ok, out.err));
                }
            }
        }
        self.roll_up_directions(registry, &routes, &holds_now);

        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        let mut h = self.history.lock().unwrap();
        h.observe(
            self,
            registry,
            &settings,
            now,
            &transitions,
            &windows,
            pending,
        );
    }

    /// Provider state per model, rolled up from the keys that can serve it.
    fn roll_up_directions(
        &self,
        registry: &ProviderRegistry,
        routes: &RouteMap,
        holds_now: &HoldMap,
    ) {
        let mut pairs: HashSet<(String, String)> = HashSet::new();
        for (p, keys) in routes {
            for models in keys.values() {
                for m in models.keys() {
                    pairs.insert((p.clone(), m.clone()));
                }
            }
        }
        let current = self.directions.load_full();
        let mut next = DirMap::new();
        let mut changed = false;
        for (p, m) in pairs {
            let Some(entry) = registry.get(&p) else {
                changed = true;
                continue;
            };
            let mut states = Vec::new();
            let mut weights = Vec::new();
            for key in entry.config.keys.iter().filter(|k| k.serves(&m)) {
                let held = holds::applicable(holds_now, &p, &key.id, &m).is_some();
                let route = routes
                    .get(&p)
                    .and_then(|ks| ks.get(&key.id))
                    .and_then(|ms| ms.get(&m));
                let st = match (held, route) {
                    (true, _) => Some(State::Failed),
                    (false, Some(r)) => Some(r.state()),
                    (false, None) => None,
                };
                if st != Some(State::Failed) {
                    weights.push(
                        route
                            .map(|r| r.weight())
                            .unwrap_or(health::UNMEASURED_WEIGHT),
                    );
                }
                states.push(st);
            }
            let state = health::roll_up(&states);
            let weight = if weights.is_empty() {
                0
            } else {
                (weights.iter().map(|w| *w as u64).sum::<u64>() / weights.len() as u64) as u32
            };
            let d = match current.get(&p).and_then(|ms| ms.get(&m)) {
                Some(d) => d.clone(),
                None => {
                    changed = true;
                    Arc::new(Direction::default())
                }
            };
            d.publish(state, weight);
            next.entry(p).or_default().insert(m, d);
        }
        let count = |d: &DirMap| d.values().map(HashMap::len).sum::<usize>();
        if changed || count(&next) != count(&current) {
            let _w = self.write.lock().unwrap();
            self.directions.store(Arc::new(next));
        }
    }

    /// Release holds of edited keys; forget keys and providers that are gone.
    fn reconcile_keys(&self, registry: &ProviderRegistry, now: u64) {
        let mut seen: HashMap<(String, String), (u64, String)> = HashMap::new();
        for p in registry.names() {
            let Some(entry) = registry.get(&p) else {
                continue;
            };
            for k in &entry.config.keys {
                seen.insert((p.clone(), k.id.clone()), (fingerprint(k), k.name.clone()));
            }
        }
        let (edited, removed) = self.history.lock().unwrap().diff_keys(&seen, registry, now);
        for (p, k, name) in edited {
            self.release(
                Some(&p),
                Some(&k),
                None,
                &format!("key {name} was edited"),
                true,
            );
        }
        if removed.is_empty() {
            return;
        }
        let gone: HashSet<(String, String)> = removed.into_iter().collect();
        let _w = self.write.lock().unwrap();
        let mut routes = (**self.routes.load()).clone();
        for (p, keys) in routes.iter_mut() {
            keys.retain(|k, _| !gone.contains(&(p.clone(), k.clone())));
        }
        routes.retain(|_, keys| !keys.is_empty());
        self.routes.store(Arc::new(routes));
        let mut hm = (**self.holds.load()).clone();
        for (p, k) in &gone {
            holds::remove(&mut hm, Some(p), Some(k), None);
        }
        self.holds.store(Arc::new(hm));
    }

    // ------------------------------------------------------- persistence

    fn snapshot(&self) -> Value {
        let h = self.history.lock().unwrap();
        json!({
            "holds": self.hold_records(),
            "incidents": h.incidents,
            "changes": h.changes,
            "saved_at": self.now(),
        })
    }

    fn restore(&self, v: &Value) {
        let records: Vec<HoldRecord> = v
            .get("holds")
            .and_then(|x| serde_json::from_value(x.clone()).ok())
            .unwrap_or_default();
        {
            let _w = self.write.lock().unwrap();
            let mut m = HoldMap::new();
            for r in &records {
                if let Some(h) = Hold::from_record(r, false) {
                    holds::insert(&mut m, Arc::new(h));
                }
            }
            self.holds.store(Arc::new(m));
        }
        let mut h = self.history.lock().unwrap();
        if let Some(i) = v
            .get("incidents")
            .and_then(|x| serde_json::from_value(x.clone()).ok())
        {
            h.incidents = i;
        }
        if let Some(c) = v
            .get("changes")
            .and_then(|x| serde_json::from_value::<Vec<Change>>(x.clone()).ok())
        {
            h.changes = c.into();
        }
        h.after_restore();
    }

    /// Take settings another node saved (replicated `config_kv`).
    pub async fn reload_settings(&self, state: &AppState) {
        let Some(s) = state
            .store
            .kv_get(KV_SETTINGS)
            .await
            .ok()
            .flatten()
            .as_ref()
            .and_then(Settings::from_stored)
        else {
            return;
        };
        let before = self.settings();
        if *before != s {
            self.settings.store(Arc::new(s.clone()));
            self.history
                .lock()
                .unwrap()
                .record_change(Change::settings(self.now(), &before, &s));
        }
    }

    pub async fn save_settings(&self, state: &AppState, s: Settings) -> Result<(), String> {
        state
            .store
            .kv_set(KV_SETTINGS, &s.to_json())
            .await
            .map_err(|e| e.to_string())?;
        let before = self.settings();
        self.settings.store(Arc::new(s.clone()));
        if *before != s {
            self.history
                .lock()
                .unwrap()
                .record_change(Change::settings(self.now(), &before, &s));
        }
        Ok(())
    }
}

impl Hold {
    pub fn key_name_or_id(&self) -> &str {
        if self.key_name.is_empty() {
            &self.key_id
        } else {
            &self.key_name
        }
    }
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(v[v.len() / 2])
}

/// What identifies a key's credential: a change means the key was edited.
fn fingerprint(k: &ogr_core::Key) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    k.value.hash(&mut h);
    k.enabled.hash(&mut h);
    k.models.hash(&mut h);
    serde_json::to_string(&k.extra)
        .unwrap_or_default()
        .hash(&mut h);
    h.finish()
}

/// Install adaptive routing: settings (database, else `config.json`
/// `load_balancer_config`), saved holds and incidents, the engine hook, and
/// the background tick.
pub async fn bootstrap(state: &Arc<AppState>) {
    let ar = state.adaptive.clone();
    let stored = state.store.kv_get(KV_SETTINGS).await.ok().flatten();
    let settings = stored
        .as_ref()
        .and_then(Settings::from_stored)
        .or_else(|| {
            let block = state
                .config
                .as_ref()?
                .raw
                .get("load_balancer_config")?
                .as_object()?;
            Some(Settings::from_config_file(block))
        })
        .unwrap_or_default();
    ar.settings.store(Arc::new(settings));
    if let Ok(Some(snap)) = state.store.kv_get(KV_SNAPSHOT).await {
        ar.restore(&snap);
    }
    state.engine.set_router(Some(ar.clone()));
    let state = state.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(TICK);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_save = ar.now();
        loop {
            every.tick().await;
            ar.tick(&state.engine.providers());
            let interval = ar.settings().snapshot_persist_interval_seconds * 1000;
            // One node saves the shared holds (the cluster leader, or this
            // node when standalone); the key is not replicated.
            if ar.now().saturating_sub(last_save) >= interval && state.cluster.is_leader() {
                last_save = ar.now();
                if let Err(e) = state.store.kv_set(KV_SNAPSHOT, &ar.snapshot()).await {
                    tracing::warn!(error = %e, "cannot save the adaptive routing state");
                }
            }
        }
    });
}
