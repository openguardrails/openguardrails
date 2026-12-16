//! The Agent Gateway runtime (Bifrost `core/agent.Manager`): registrations,
//! card discovery, upstream interface selection with failover, the A2A plugin
//! pipeline, push-notification relay and Agent Logs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use ogr_core::{A2aPreOutcome, Context, Engine};
use ogr_schemas::{A2aRequest, OgrError, RequestType};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::card::{self, Interface};
use crate::config::{
    AgentRegistration, CreateRequest, InspectRequest, UpdateRequest, origin_of, validated_http_url,
};
use crate::logs::AgentLogStore;
use crate::net::{self, TokenCache};
use crate::oplog::{Caller, OpLog, ids_of};
use crate::protocol::{A2aError, Binding, Method, Operation};
use crate::store::{
    AgentStore, DELIVERY_DEAD, DELIVERY_DELIVERED, DELIVERY_PENDING, PushConfig, PushDelivery,
};
use crate::upstream::{self, CallError, EventStream};

/// Live gateway settings (read from `client_config` on every use).
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// Public base URL (`a2a_external_client_url`); empty disables protocol routes.
    pub external_url: String,
    /// `a2a_private_allowlist`.
    pub private_allowlist: Vec<String>,
    /// `a2a_store_raw_request_response`.
    pub store_raw: bool,
    /// `enforce_auth_on_inference`.
    pub enforce_auth: bool,
    /// `disable_content_logging`.
    pub disable_content_logging: bool,
}

pub type SettingsProvider = Arc<dyn Fn() -> Settings + Send + Sync>;

/// Management error with an HTTP status.
#[derive(Debug, Clone, PartialEq)]
pub struct ManageError {
    pub status: u16,
    pub message: String,
}

impl ManageError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    fn bad(m: impl Into<String>) -> Self {
        Self::new(400, m)
    }
    fn internal(e: impl std::fmt::Display) -> Self {
        tracing::error!(error = %e, "agent gateway store error");
        Self::new(500, "agent operation failed")
    }
}

/// Result of a protocol operation.
pub enum Outcome {
    Unary(Result<Value, A2aError>),
    Stream(EventStream),
}

const CARD_TTL: Duration = Duration::from_secs(300);
/// Push deliveries are attempted this many times.
pub const MAX_DELIVERY_ATTEMPTS: i64 = 6;
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);
/// Header carrying the push notification token.
pub const NOTIFICATION_TOKEN_HEADER: &str = "a2a-notification-token";

struct CardState {
    card: Value,
    candidates: Vec<Interface>,
    fetched: Instant,
}

/// One registration's live state.
struct Runtime {
    reg: AgentRegistration,
    card: tokio::sync::Mutex<Option<CardState>>,
    current: AtomicUsize,
    discovery_client: reqwest::Client,
    runtime_client: reqwest::Client,
}

impl Runtime {
    fn new(reg: AgentRegistration) -> Result<Self, String> {
        Ok(Self {
            discovery_client: net::build_client(reg.discovery_auth.as_ref())
                .map_err(|e| format!("discovery_auth: {e}"))?,
            runtime_client: net::build_client(reg.runtime_auth.as_ref())
                .map_err(|e| format!("runtime_auth: {e}"))?,
            reg,
            card: tokio::sync::Mutex::new(None),
            current: AtomicUsize::new(0),
        })
    }

    fn cred_id(&self, phase: &str) -> String {
        format!("{}/{phase}", self.reg.name)
    }
}

pub struct AgentGateway {
    store: AgentStore,
    logs: RwLock<Option<AgentLogStore>>,
    engine: Arc<Engine>,
    settings: SettingsProvider,
    runtimes: RwLock<HashMap<String, Arc<Runtime>>>,
    tokens: TokenCache,
    push_http: reqwest::Client,
    push_wake: Arc<tokio::sync::Notify>,
    allow_private_push_callbacks: AtomicBool,
    write_lock: tokio::sync::Mutex<()>,
}

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn mint_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Request headers never forwarded to an agent.
const BLOCKED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "content-type",
    "accept",
    "accept-encoding",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "cookie",
    "x-ogr-vk",
    "origin",
    "referer",
];

/// Caller headers eligible for forwarding upstream: hop-by-hop headers, the
/// gateway credential (`consumed`) and `x-ogr-vk` are removed.
pub fn forwardable_headers(
    headers: &[(String, String)],
    consumed: Option<&str>,
) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .filter(|(k, _)| {
            !BLOCKED_HEADERS.contains(&k.as_str())
                && consumed.is_none_or(|c| !c.eq_ignore_ascii_case(k))
        })
        .collect()
}

fn a2a_to_ogr(e: &A2aError) -> OgrError {
    let mut o = OgrError::gateway(e.http_status, "a2a_error", e.message.clone());
    o.extra_fields = Some(json!({"a2a_code": e.code}));
    o
}

fn ogr_to_a2a(e: &OgrError) -> A2aError {
    if let Some(code) = e
        .extra_fields
        .as_ref()
        .and_then(|x| x.get("a2a_code"))
        .and_then(Value::as_i64)
    {
        return A2aError::new(code, e.error.message.clone()).with_status(e.status());
    }
    let code = match e.status() {
        401 => -31401,
        403 => -31403,
        400 | 422 => -32602,
        _ => -32603,
    };
    A2aError::new(code, e.error.message.clone()).with_status(e.status())
}

/// Find the push-config object (the one carrying `url`) in params or a result.
fn push_target_mut(v: &mut Value, method: Method) -> Option<&mut serde_json::Map<String, Value>> {
    let path: &[&str] = match method {
        Method::SendMessage | Method::SendStreamingMessage => {
            if v.pointer("/configuration/pushNotificationConfig").is_some() {
                &["configuration", "pushNotificationConfig"]
            } else if v
                .pointer("/configuration/taskPushNotificationConfig")
                .is_some()
            {
                &["configuration", "taskPushNotificationConfig"]
            } else {
                return None;
            }
        }
        _ => {
            if v.get("url").is_some() {
                &[]
            } else if v
                .get("pushNotificationConfig")
                .is_some_and(Value::is_object)
            {
                &["pushNotificationConfig"]
            } else if v.pointer("/config/url").is_some() {
                &["config"]
            } else if v.pointer("/config/pushNotificationConfig").is_some() {
                &["config", "pushNotificationConfig"]
            } else {
                return None;
            }
        }
    };
    let mut cur = v;
    for k in path {
        cur = cur.get_mut(*k)?;
    }
    cur.as_object_mut()
}

/// Client callback settings taken out of a push config before it goes upstream.
#[derive(Debug, Clone)]
struct ClientCallback {
    config_id: String,
    url: String,
    token: String,
    scheme: String,
    credentials: String,
    ingress_token: String,
}

impl AgentGateway {
    pub async fn new(
        db: ogr_framework::db::SqlitePool,
        engine: Arc<Engine>,
        settings: SettingsProvider,
    ) -> anyhow::Result<Arc<Self>> {
        let store = AgentStore::new(db).await?;
        let push_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let gw = Arc::new(Self {
            store,
            logs: RwLock::new(None),
            engine,
            settings,
            runtimes: RwLock::new(HashMap::new()),
            tokens: TokenCache::default(),
            push_http,
            push_wake: Arc::new(tokio::sync::Notify::new()),
            allow_private_push_callbacks: AtomicBool::new(false),
            write_lock: tokio::sync::Mutex::new(()),
        });
        gw.reload().await?;
        Ok(gw)
    }

    pub fn store(&self) -> &AgentStore {
        &self.store
    }

    pub fn settings(&self) -> Settings {
        (self.settings)()
    }

    pub fn set_logs(&self, logs: AgentLogStore) {
        *self.logs.write().unwrap() = Some(logs);
    }

    pub fn logs(&self) -> Option<AgentLogStore> {
        self.logs.read().unwrap().clone()
    }

    /// Allow push delivery to private/loopback callbacks (development only;
    /// `server.a2a_allow_private_push_callbacks` in config.json).
    pub fn set_allow_private_push_callbacks(&self, on: bool) {
        self.allow_private_push_callbacks
            .store(on, Ordering::Relaxed);
    }

    /// Rebuild every runtime from the store.
    pub async fn reload(&self) -> anyhow::Result<()> {
        let regs = self.store.list().await?;
        let mut map = HashMap::new();
        for reg in regs {
            match Runtime::new(reg.clone()) {
                Ok(rt) => {
                    map.insert(reg.name.clone(), Arc::new(rt));
                }
                Err(e) => {
                    tracing::warn!(agent = %reg.name, error = %e, "agent runtime not started")
                }
            }
        }
        *self.runtimes.write().unwrap() = map;
        Ok(())
    }

    /// Seed registrations from config.json `agents` (missing names only; the
    /// database is the live source afterwards).
    pub async fn bootstrap(&self, agents: Option<&Value>) -> anyhow::Result<usize> {
        let Some(list) = agents.and_then(Value::as_array) else {
            return Ok(0);
        };
        let mut added = 0;
        for a in list {
            let req: CreateRequest = match serde_json::from_value(a.clone()) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(error = %e, "skipping invalid agents entry in config.json");
                    continue;
                }
            };
            let name = req.name.clone();
            if self.store.get(&name).await?.is_some() {
                continue;
            }
            match req.into_registration() {
                Ok(reg) => {
                    self.store.insert(&reg).await?;
                    added += 1;
                }
                Err(e) => tracing::warn!(agent = %name, error = %e, "skipping agents entry"),
            }
        }
        if added > 0 {
            self.reload().await?;
        }
        Ok(added)
    }

    fn runtime(&self, name: &str) -> Option<Arc<Runtime>> {
        self.runtimes.read().unwrap().get(name).cloned()
    }

    /// The registration serving protocol traffic (enabled only).
    pub fn enabled(&self, name: &str) -> Option<AgentRegistration> {
        self.runtime(name)
            .filter(|r| r.reg.enabled)
            .map(|r| r.reg.clone())
    }

    // ------------------------------------------------------- management

    pub async fn list(&self) -> Result<Vec<AgentRegistration>, ManageError> {
        self.store.list().await.map_err(ManageError::internal)
    }

    pub async fn get(&self, name: &str) -> Result<AgentRegistration, ManageError> {
        self.store
            .get(name)
            .await
            .map_err(ManageError::internal)?
            .ok_or_else(|| ManageError::new(404, "agent not found"))
    }

    async fn fetch_card(
        &self,
        client: &reqwest::Client,
        card_url: &str,
        auth: Option<&crate::config::UpstreamAuth>,
        cred_id: &str,
        allowlist: &[String],
    ) -> Result<Value, String> {
        let u = validated_http_url(card_url)?;
        net::check_destination(&u, allowlist)
            .await
            .map_err(|b| b.0)?;
        let headers = net::auth_headers(auth, cred_id, &self.tokens, client, allowlist)
            .await
            .map_err(|e| format!("resolve agent card authentication: {e}"))?;
        let resp = client
            .get(u)
            .headers(headers)
            .header("accept", "application/json")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| format!("fetch upstream agent card: {e}"))?;
        let status = resp.status();
        if status.as_u16() != 200 {
            return Err(format!(
                "fetch upstream agent card: unexpected HTTP status {status}"
            ));
        }
        let mut body = Vec::new();
        let mut s = resp.bytes_stream();
        while let Some(c) = s.next().await {
            let c = c.map_err(|e| format!("read upstream agent card: {e}"))?;
            body.extend_from_slice(&c);
            if body.len() > card::MAX_CARD_BYTES {
                return Err("upstream agent card is too large".into());
            }
        }
        let v: Value =
            serde_json::from_slice(&body).map_err(|e| format!("parse upstream agent card: {e}"))?;
        if !v.is_object() {
            return Err("upstream agent card is not a JSON object".into());
        }
        Ok(card::normalize(v))
    }

    /// Fetch and validate the card a registration points at.
    async fn validate_upstream(&self, rt: &Runtime) -> Result<(), ManageError> {
        let s = self.settings();
        let card = self
            .fetch_card(
                &rt.discovery_client,
                &rt.reg.agent_card_url,
                rt.reg.discovery_auth.as_ref(),
                &rt.cred_id("discovery"),
                &s.private_allowlist,
            )
            .await
            .map_err(ManageError::bad)?;
        if card::interfaces(&card, &rt.reg.agent_card_url).is_empty() {
            return Err(ManageError::bad(
                "upstream agent card has no A2A v1 interface the gateway can proxy (JSON-RPC or HTTP+JSON)",
            ));
        }
        card::validate_auth_match(&card, rt.reg.runtime_auth.as_ref()).map_err(ManageError::bad)?;
        Ok(())
    }

    fn install(&self, reg: AgentRegistration) -> Result<Arc<Runtime>, ManageError> {
        let rt = Arc::new(Runtime::new(reg.clone()).map_err(ManageError::bad)?);
        self.tokens.invalidate(&rt.cred_id("discovery"));
        self.tokens.invalidate(&rt.cred_id("runtime"));
        self.runtimes
            .write()
            .unwrap()
            .insert(reg.name.clone(), rt.clone());
        Ok(rt)
    }

    pub async fn create(&self, req: CreateRequest) -> Result<AgentRegistration, ManageError> {
        self.create_as(req, None).await
    }

    pub async fn create_as(
        &self,
        req: CreateRequest,
        creator: Option<String>,
    ) -> Result<AgentRegistration, ManageError> {
        let _w = self.write_lock.lock().await;
        let mut reg = req.into_registration().map_err(ManageError::bad)?;
        reg.created_by = creator;
        if self
            .store
            .get(&reg.name)
            .await
            .map_err(ManageError::internal)?
            .is_some()
        {
            return Err(ManageError::new(
                409,
                format!("agent {:?} already exists", reg.name),
            ));
        }
        let rt = Runtime::new(reg.clone()).map_err(ManageError::bad)?;
        self.validate_upstream(&rt).await?;
        if !self
            .store
            .insert(&reg)
            .await
            .map_err(ManageError::internal)?
        {
            return Err(ManageError::new(
                409,
                format!("agent {:?} already exists", reg.name),
            ));
        }
        self.install(reg.clone())?;
        Ok(reg)
    }

    pub async fn update(
        &self,
        name: &str,
        req: UpdateRequest,
    ) -> Result<(AgentRegistration, AgentRegistration), ManageError> {
        self.update_if(name, req, |_| true).await
    }

    pub async fn update_if(
        &self,
        name: &str,
        req: UpdateRequest,
        visible: impl FnOnce(&AgentRegistration) -> bool,
    ) -> Result<(AgentRegistration, AgentRegistration), ManageError> {
        let _w = self.write_lock.lock().await;
        let prev = self.get(name).await?;
        if !visible(&prev) {
            return Err(ManageError::new(404, "agent not found"));
        }
        let reg = req.apply(&prev).map_err(ManageError::bad)?;
        let rt = Runtime::new(reg.clone()).map_err(ManageError::bad)?;
        self.validate_upstream(&rt).await?;
        if !self
            .store
            .update(&reg)
            .await
            .map_err(ManageError::internal)?
        {
            return Err(ManageError::new(404, "agent not found"));
        }
        self.install(reg.clone())?;
        Ok((prev, reg))
    }

    pub async fn delete(&self, name: &str) -> Result<AgentRegistration, ManageError> {
        self.delete_if(name, |_| true).await
    }

    pub async fn delete_if(
        &self,
        name: &str,
        visible: impl FnOnce(&AgentRegistration) -> bool,
    ) -> Result<AgentRegistration, ManageError> {
        let _w = self.write_lock.lock().await;
        let prev = self.get(name).await?;
        if !visible(&prev) {
            return Err(ManageError::new(404, "agent not found"));
        }
        self.store
            .delete(name)
            .await
            .map_err(ManageError::internal)?;
        self.runtimes.write().unwrap().remove(name);
        Ok(prev)
    }

    /// `POST /api/agents/inspect`.
    pub async fn inspect(&self, req: InspectRequest) -> Result<Value, ManageError> {
        validated_http_url(&req.agent_card_url).map_err(ManageError::bad)?;
        if let Some(a) = &req.discovery_auth {
            a.validate("discovery_auth").map_err(ManageError::bad)?;
        }
        let client = net::build_client(req.discovery_auth.as_ref()).map_err(ManageError::bad)?;
        let s = self.settings();
        let card = self
            .fetch_card(
                &client,
                &req.agent_card_url,
                req.discovery_auth.as_ref(),
                &format!("inspect/{}", req.agent_card_url),
                &s.private_allowlist,
            )
            .await
            .map_err(ManageError::bad)?;
        let mut out = card::inspect(&card, &req.agent_card_url);
        let foreign = card::foreign_origins(&card, &req.agent_card_url, &[]);
        if !foreign.is_empty() {
            let w = out
                .as_object_mut()
                .unwrap()
                .entry("warnings")
                .or_insert_with(|| json!([]));
            if let Some(a) = w.as_array_mut() {
                for o in foreign {
                    a.push(json!(format!(
                        "interface origin {o} differs from the card origin; allow it under Additional agent endpoints"
                    )));
                }
            }
        }
        Ok(out)
    }

    // --------------------------------------------------------- protocol

    fn context(&self, caller: &Caller) -> Context {
        let mut ctx = Context::new(RequestType::ChatCompletion);
        ctx.request_id = caller.request_id.clone();
        for (k, v) in &caller.headers {
            ctx.headers.insert(k.clone(), v.clone());
        }
        ctx.virtual_key_id = caller.virtual_key_id.clone();
        ctx.team = caller.team_id.clone();
        ctx.customer = caller.customer_id.clone();
        ctx.integration = Some("a2a".into());
        ctx
    }

    /// Run the A2A pre-hooks. Returns the (possibly rewritten) request or a denial.
    async fn pre_hooks(&self, ctx: &mut Context, req: &mut A2aRequest) -> Result<(), A2aError> {
        for p in self.engine.a2a_plugins() {
            match p.pre_a2a_hook(ctx, req).await {
                Ok(A2aPreOutcome::Continue) => {}
                Ok(A2aPreOutcome::Deny(e)) => return Err(ogr_to_a2a(&e)),
                Err(e) => tracing::warn!(plugin = p.name(), error = %e, "a2a pre-hook failed"),
            }
        }
        Ok(())
    }

    async fn post_hooks(
        &self,
        ctx: &mut Context,
        req: &A2aRequest,
        result: Result<Value, A2aError>,
    ) -> Result<Value, A2aError> {
        let plugins = self.engine.a2a_plugins();
        if plugins.is_empty() {
            return result;
        }
        let mut r = result.map_err(|e| a2a_to_ogr(&e));
        for p in plugins.iter().rev() {
            if let Err(e) = p.post_a2a_hook(ctx, req, &mut r).await {
                tracing::warn!(plugin = p.name(), error = %e, "a2a post-hook failed");
            }
        }
        r.map_err(|e| ogr_to_a2a(&e))
    }

    fn oplog(&self, agent: &str, operation: &str, caller: &Caller, downstream: &str) -> OpLog {
        let s = self.settings();
        OpLog::new(
            self.logs(),
            agent,
            operation,
            caller,
            downstream,
            !s.disable_content_logging,
            s.store_raw,
        )
    }

    /// Eligible upstream interfaces (cached card, refreshed after `CARD_TTL`).
    async fn candidates(
        &self,
        rt: &Runtime,
        refresh: bool,
    ) -> Result<(Value, Vec<Interface>), A2aError> {
        let mut guard = rt.card.lock().await;
        if !refresh
            && let Some(c) = guard.as_ref()
            && c.fetched.elapsed() < CARD_TTL
        {
            return Ok((c.card.clone(), c.candidates.clone()));
        }
        let s = self.settings();
        let card = self
            .fetch_card(
                &rt.discovery_client,
                &rt.reg.agent_card_url,
                rt.reg.discovery_auth.as_ref(),
                &rt.cred_id("discovery"),
                &s.private_allowlist,
            )
            .await
            .map_err(|e| A2aError::bad_gateway(format!("agent card unavailable: {e}")))?;
        let card_origin = Url::parse(&rt.reg.agent_card_url)
            .map(|u| origin_of(&u))
            .unwrap_or_default();
        let all = card::interfaces(&card, &rt.reg.agent_card_url);
        let candidates: Vec<Interface> = all
            .iter()
            .filter(|i| {
                Url::parse(&i.url).is_ok_and(|u| {
                    let o = origin_of(&u);
                    o == card_origin || rt.reg.credential_origins.contains(&o)
                })
            })
            .cloned()
            .collect();
        if candidates.is_empty() {
            return Err(A2aError::bad_gateway(if all.is_empty() {
                "agent card advertises no A2A v1 JSON-RPC or HTTP+JSON interface".to_string()
            } else {
                format!(
                    "agent endpoint {} is outside the card origin; allow its origin under Additional agent endpoints",
                    all[0].url
                )
            }));
        }
        *guard = Some(CardState {
            card: card.clone(),
            candidates: candidates.clone(),
            fetched: Instant::now(),
        });
        Ok((card, candidates))
    }

    async fn invalidate_card(&self, rt: &Runtime) {
        *rt.card.lock().await = None;
    }

    async fn upstream_headers(&self, rt: &Runtime, caller: &Caller) -> Result<HeaderMap, A2aError> {
        let s = self.settings();
        let managed = net::auth_headers(
            rt.reg.runtime_auth.as_ref(),
            &rt.cred_id("runtime"),
            &self.tokens,
            &rt.runtime_client,
            &s.private_allowlist,
        )
        .await
        .map_err(|e| A2aError::bad_gateway(format!("resolving agent credentials: {e}")))?;
        let mut h = HeaderMap::new();
        for (k, v) in &caller.headers {
            if let (Ok(n), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) && !managed.contains_key(&n)
            {
                h.append(n, val);
            }
        }
        for (k, v) in managed.iter() {
            h.insert(k.clone(), v.clone());
        }
        if rt.reg.forward_accepted_credential
            && let Some((hk, hv)) = &caller.accepted_credential
            && let (Ok(n), Ok(val)) = (
                HeaderName::from_bytes(hk.as_bytes()),
                HeaderValue::from_str(hv),
            )
            && (!managed.contains_key(&n) || rt.reg.forward_accepted_credential_overrides_auth)
        {
            h.insert(n, val);
        }
        Ok(h)
    }

    /// One unary call with failover across eligible interfaces.
    async fn forward_unary(
        &self,
        rt: &Runtime,
        op: &Operation,
        caller: &Caller,
        log: &mut OpLog,
    ) -> Result<Value, A2aError> {
        let (_, cands) = self.candidates(rt, false).await?;
        let headers = self.upstream_headers(rt, caller).await?;
        let allowlist = self.settings().private_allowlist;
        let start = rt.current.load(Ordering::Relaxed) % cands.len();
        let mut last: Option<CallError> = None;
        for step in 0..cands.len() {
            let idx = (start + step) % cands.len();
            let iface = &cands[idx];
            if let Ok(u) = Url::parse(&iface.url)
                && let Err(b) = net::check_destination(&u, &allowlist).await
            {
                last = Some(CallError::NotDelivered(b.0));
                continue;
            }
            let t = Instant::now();
            let (r, ex) = upstream::unary(&rt.runtime_client, iface, &headers, op).await;
            log.upstream(iface.binding.as_str(), t.elapsed().as_secs_f64() * 1000.0);
            log.exchange(&ex);
            match r {
                Ok(v) => {
                    rt.current.store(idx, Ordering::Relaxed);
                    return Ok(v);
                }
                Err(e) => {
                    if matches!(e, CallError::Stale(..)) {
                        self.invalidate_card(rt).await;
                    }
                    if e.advance() {
                        rt.current.store((idx + 1) % cands.len(), Ordering::Relaxed);
                    }
                    let retry = e.retry_next();
                    last = Some(e);
                    if !retry {
                        break;
                    }
                }
            }
        }
        Err(last
            .map(CallError::into_a2a)
            .unwrap_or_else(|| A2aError::bad_gateway("no agent endpoint available")))
    }

    /// Record an operation the transport refused before dispatch (access denial).
    pub fn log_refused(
        &self,
        name: &str,
        operation: &str,
        op: Option<&Operation>,
        caller: &Caller,
        downstream: &str,
        err: &A2aError,
    ) {
        let mut log = self.oplog(name, operation, caller, downstream);
        if let Some(op) = op {
            log.request(op);
        }
        log.error(err);
        log.finish();
    }

    /// Serve the gateway agent card (fresh upstream fetch, rewritten).
    pub async fn card(&self, name: &str, caller: &Caller) -> Result<Value, A2aError> {
        let Some(rt) = self.runtime(name).filter(|r| r.reg.enabled) else {
            return Err(A2aError::new(-32001, "agent not found").with_status(404));
        };
        let mut log = self.oplog(name, "GetAgentCard", caller, "http");
        let mut ctx = self.context(caller);
        let mut req = A2aRequest {
            agent_name: name.into(),
            operation: "GetAgentCard".into(),
            params: json!({}),
            ..Default::default()
        };
        if let Err(e) = self.pre_hooks(&mut ctx, &mut req).await {
            log.error(&e);
            return Err(e);
        }
        let s = self.settings();
        let t = Instant::now();
        let fetched = self
            .fetch_card(
                &rt.discovery_client,
                &rt.reg.agent_card_url,
                rt.reg.discovery_auth.as_ref(),
                &rt.cred_id("discovery"),
                &s.private_allowlist,
            )
            .await;
        log.upstream("http", t.elapsed().as_secs_f64() * 1000.0);
        let result = fetched
            .map_err(|e| A2aError::bad_gateway(format!("agent card unavailable: {e}")))
            .and_then(|c| {
                card::gateway_card(&c, &s.external_url, name, s.enforce_auth, true)
                    .map_err(A2aError::bad_gateway)
            });
        let result = self.post_hooks(&mut ctx, &req, result).await;
        match &result {
            Ok(v) => {
                if !s.disable_content_logging {
                    log.row.response_body = Some(v.to_string());
                }
            }
            Err(e) => log.error(e),
        }
        result
    }

    /// Execute one protocol operation for agent `name` (already authorized).
    pub async fn execute(
        self: &Arc<Self>,
        name: &str,
        op: Operation,
        caller: Caller,
        downstream: Binding,
    ) -> Outcome {
        let Some(rt) = self.runtime(name).filter(|r| r.reg.enabled) else {
            return Outcome::Unary(Err(
                A2aError::new(-32001, "agent not found").with_status(404)
            ));
        };
        let mut log = self.oplog(name, op.method.name(), &caller, downstream.as_str());
        let mut ctx = self.context(&caller);
        let mut req = A2aRequest {
            agent_name: name.into(),
            operation: op.method.name().into(),
            task_id: op.task_id(),
            context_id: op.context_id(),
            message_id: op.message_id(),
            params: op.params.clone(),
        };
        if let Err(e) = self.pre_hooks(&mut ctx, &mut req).await {
            log.request(&op);
            log.error(&e);
            return Outcome::Unary(Err(e));
        }
        let op = Operation::new(op.method, req.params.clone());
        log.request(&op);
        if op.method.is_streaming() {
            return self.execute_stream(rt, op, caller, log, ctx, req).await;
        }
        let result = match op.method {
            Method::GetPushConfig | Method::ListPushConfigs => self.read_push(&rt, &op).await,
            Method::CreatePushConfig | Method::SendMessage => {
                self.forward_with_push(&rt, &op, &caller, &mut log).await
            }
            Method::DeletePushConfig => {
                let r = self.forward_unary(&rt, &op, &caller, &mut log).await;
                if r.is_ok()
                    && let (Some(t), Some(c)) = (op.task_id(), op.push_config_id())
                    && let Err(e) = self.store.delete_push_config(name, &t, &c).await
                {
                    tracing::warn!(error = %e, "deleting local push config failed");
                }
                r
            }
            _ => self.forward_unary(&rt, &op, &caller, &mut log).await,
        };
        let result = self.post_hooks(&mut ctx, &req, result).await;
        log.result(&result);
        log.finish();
        Outcome::Unary(result)
    }

    async fn execute_stream(
        self: &Arc<Self>,
        rt: Arc<Runtime>,
        op: Operation,
        caller: Caller,
        mut log: OpLog,
        ctx: Context,
        req: A2aRequest,
    ) -> Outcome {
        let fail = |mut log: OpLog, e: A2aError| {
            log.error(&e);
            log.finish();
            Outcome::Unary(Err(e))
        };
        if op.method == Method::SendStreamingMessage
            && push_target_mut(&mut op.params.clone(), op.method).is_some()
        {
            return fail(
                log,
                A2aError::push_not_supported(
                    "inline push notification configs are not supported on streaming messages; use CreateTaskPushNotificationConfig",
                ),
            );
        }
        let (_, cands) = match self.candidates(&rt, false).await {
            Ok(c) => c,
            Err(e) => return fail(log, e),
        };
        let headers = match self.upstream_headers(&rt, &caller).await {
            Ok(h) => h,
            Err(e) => return fail(log, e),
        };
        let idx = rt.current.load(Ordering::Relaxed) % cands.len();
        let iface = cands[idx].clone();
        if let Ok(u) = Url::parse(&iface.url)
            && let Err(b) = net::check_destination(&u, &self.settings().private_allowlist).await
        {
            return fail(log, A2aError::bad_gateway(b.0));
        }
        let t = Instant::now();
        let (r, ex) = upstream::stream(&rt.runtime_client, &iface, &headers, &op).await;
        log.upstream(iface.binding.as_str(), t.elapsed().as_secs_f64() * 1000.0);
        log.exchange(&ex);
        let events = match r {
            Ok((events, _)) => events,
            Err(e) => {
                if matches!(e, CallError::Stale(..)) {
                    self.invalidate_card(&rt).await;
                }
                if e.advance() {
                    rt.current.store((idx + 1) % cands.len(), Ordering::Relaxed);
                }
                return fail(log, e.into_a2a());
            }
        };
        let plugins = self.engine.a2a_plugins();
        let s = async_stream::stream! {
            let mut log = log;
            let mut events = events;
            while let Some(ev) = events.next().await {
                match ev {
                    Ok(v) => {
                        for p in &plugins {
                            p.on_a2a_stream_event(&ctx, &req, &v);
                        }
                        log.event(&v);
                        yield Ok(v);
                    }
                    Err(e) => {
                        log.error(&e);
                        yield Err(e);
                        break;
                    }
                }
            }
            log.finish();
        };
        Outcome::Stream(Box::pin(s))
    }

    // ------------------------------------------------------------ push

    fn callback_url(&self, name: &str) -> String {
        format!(
            "{}/agents/a2a/{name}/push/callback",
            self.settings().external_url.trim_end_matches('/')
        )
    }

    /// Replace the client's callback with the gateway's before forwarding.
    fn rewrite_push(
        &self,
        name: &str,
        params: &mut Value,
        method: Method,
    ) -> Result<Option<ClientCallback>, A2aError> {
        let callback = self.callback_url(name);
        let Some(t) = push_target_mut(params, method) else {
            return if method == Method::CreatePushConfig {
                Err(A2aError::invalid_params(
                    "push notification config url is required",
                ))
            } else {
                Ok(None)
            };
        };
        let url = t
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        validated_http_url(&url)
            .map_err(|e| A2aError::invalid_params(format!("push notification url: {e}")))?;
        let token = t
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let auth = t.get("authentication").cloned().unwrap_or(Value::Null);
        let scheme = auth
            .get("scheme")
            .and_then(Value::as_str)
            .or_else(|| {
                auth.get("schemes")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
            })
            .unwrap_or_default()
            .to_string();
        let credentials = auth
            .get("credentials")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !scheme.is_empty() {
            if !scheme.eq_ignore_ascii_case("bearer") && !scheme.eq_ignore_ascii_case("basic") {
                return Err(A2aError::invalid_params(
                    "push notification authentication supports the Basic and Bearer schemes",
                ));
            }
            if credentials.is_empty() {
                return Err(A2aError::invalid_params(
                    "push notification authentication requires credentials",
                ));
            }
        }
        let config_id = t
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let ingress = mint_token();
        t.insert("id".into(), json!(config_id));
        t.insert("url".into(), json!(callback));
        t.insert("token".into(), json!(ingress));
        t.remove("authentication");
        Ok(Some(ClientCallback {
            config_id,
            url,
            token,
            scheme,
            credentials,
            ingress_token: ingress,
        }))
    }

    /// Restore the client's view of a push config in a response.
    fn present_push(v: &mut Value, cb: &ClientCallback) {
        if v.get("task").is_some() || v.get("message").is_some() {
            return;
        }
        if let Some(t) = push_target_mut(v, Method::CreatePushConfig) {
            t.insert("url".into(), json!(cb.url));
            t.remove("token");
            if cb.scheme.is_empty() {
                t.remove("authentication");
            } else {
                t.insert("authentication".into(), json!({"scheme": cb.scheme}));
            }
        }
    }

    /// Forward SendMessage / CreateTaskPushNotificationConfig, relaying any
    /// push config through the gateway.
    async fn forward_with_push(
        &self,
        rt: &Runtime,
        op: &Operation,
        caller: &Caller,
        log: &mut OpLog,
    ) -> Result<Value, A2aError> {
        let name = rt.reg.name.clone();
        let mut out = op.clone();
        let cb = self.rewrite_push(&name, &mut out.params, op.method)?;
        let Some(cb) = cb else {
            return self.forward_unary(rt, op, caller, log).await;
        };
        let mut result = self.forward_unary(rt, &out, caller, log).await?;
        let ids = ids_of(&result);
        let task_id = op.task_id().or(ids.task_id).or_else(|| {
            result
                .get("taskId")
                .and_then(Value::as_str)
                .map(String::from)
        });
        let config_id = push_target_mut(&mut result.clone(), Method::CreatePushConfig)
            .and_then(|t| t.get("id").and_then(Value::as_str).map(String::from))
            .unwrap_or_else(|| cb.config_id.clone());
        let Some(task_id) = task_id else {
            tracing::warn!(agent = %name, "push config not stored: no task id in request or response");
            return Ok(result);
        };
        let now = chrono::Utc::now();
        let cfg = PushConfig {
            agent_name: name.clone(),
            task_id: task_id.clone(),
            config_id: config_id.clone(),
            tenant: op
                .params
                .get("tenant")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            url: cb.url.clone(),
            token: cb.token.clone(),
            auth_scheme: cb.scheme.clone(),
            auth_credentials: cb.credentials.clone(),
            ingress_token_hash: sha256_hex(cb.ingress_token.as_bytes()),
            created_at: now,
            updated_at: now,
        };
        if let Err(e) = self.store.put_push_config(&cfg).await {
            tracing::error!(error = %e, "storing push config failed; removing upstream registration");
            let del = Operation::new(
                Method::DeletePushConfig,
                json!({"taskId": task_id, "id": config_id}),
            );
            let _ = self.forward_unary(rt, &del, caller, log).await;
            return Err(A2aError::internal(
                "failed to store push notification config",
            ));
        }
        log.row.push_config_id = Some(config_id);
        Self::present_push(&mut result, &cb);
        Ok(result)
    }

    fn push_view(c: &PushConfig) -> Value {
        let mut v = json!({"taskId": c.task_id, "id": c.config_id, "url": c.url});
        if !c.auth_scheme.is_empty() {
            v["authentication"] = json!({"scheme": c.auth_scheme});
        }
        if !c.tenant.is_empty() {
            v["tenant"] = json!(c.tenant);
        }
        v
    }

    /// Get/List read the gateway's stored configs (no upstream call).
    async fn read_push(&self, rt: &Runtime, op: &Operation) -> Result<Value, A2aError> {
        let Some(task) = op.task_id() else {
            return Err(A2aError::invalid_params("taskId is required"));
        };
        if op.method == Method::GetPushConfig {
            let Some(id) = op.push_config_id() else {
                return Err(A2aError::invalid_params("id is required"));
            };
            return match self.store.get_push_config(&rt.reg.name, &task, &id).await {
                Ok(Some(c)) => Ok(Self::push_view(&c)),
                Ok(None) => Err(A2aError::task_not_found(
                    "push notification config not found",
                )),
                Err(e) => Err(A2aError::internal(format!("reading push config: {e}"))),
            };
        }
        match self.store.task_push_configs(&rt.reg.name, &task).await {
            Ok(list) => {
                Ok(json!({"configs": list.iter().map(Self::push_view).collect::<Vec<_>>()}))
            }
            Err(e) => Err(A2aError::internal(format!("listing push configs: {e}"))),
        }
    }

    /// Accept one push notification from the upstream agent
    /// (`POST /agents/a2a/{name}/push/callback`). Returns the HTTP status.
    pub async fn accept_push(
        &self,
        name: &str,
        token: Option<&str>,
        body: &[u8],
    ) -> Result<u16, (u16, String)> {
        if self.runtime(name).filter(|r| r.reg.enabled).is_none() {
            return Err((404, "agent not found".into()));
        }
        let caller = Caller {
            request_id: uuid::Uuid::new_v4().to_string(),
            ..Default::default()
        };
        let mut log = self.oplog(name, "push_notification", &caller, "http");
        log.raw_request(body);
        let fail = |mut log: OpLog, status: u16, msg: &str| -> Result<u16, (u16, String)> {
            log.error(
                &A2aError::new(if status == 401 { -31401 } else { -32602 }, msg)
                    .with_status(status),
            );
            log.finish();
            Err((status, msg.to_string()))
        };
        let Some(token) = token.filter(|t| !t.is_empty()) else {
            return fail(log, 401, "missing notification token");
        };
        let Ok(event) = serde_json::from_slice::<Value>(body) else {
            return fail(log, 400, "malformed push notification");
        };
        if !self.settings().disable_content_logging {
            log.row.request_body = Some(event.to_string());
        }
        let ids = ids_of(&event);
        log.row.context_id = ids.context_id.clone();
        log.row.task_state = ids.task_state.clone();
        let Some(task_id) = ids.task_id else {
            return fail(log, 400, "push notification has no task id");
        };
        log.row.task_id = Some(task_id.clone());
        let configs = match self.store.task_push_configs(name, &task_id).await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "reading push configs failed");
                return fail(log, 500, "failed to accept push notification");
            }
        };
        let hash = sha256_hex(token.as_bytes());
        let Some(cfg) = configs.into_iter().find(|c| c.ingress_token_hash == hash) else {
            return fail(log, 401, "invalid notification token");
        };
        let payload = event.to_string();
        let id = sha256_hex(
            format!("{name}\u{0}{task_id}\u{0}{}\u{0}{payload}", cfg.config_id).as_bytes(),
        )[..32]
            .to_string();
        let d = PushDelivery {
            id: id.clone(),
            agent_name: name.into(),
            task_id: task_id.clone(),
            config_id: cfg.config_id.clone(),
            payload,
            status: DELIVERY_PENDING.into(),
            attempts: 0,
        };
        if let Err(e) = self.store.enqueue_delivery(&d).await {
            tracing::error!(error = %e, "queueing push delivery failed");
            return fail(log, 500, "failed to accept push notification");
        }
        log.row.push_config_id = Some(cfg.config_id);
        log.row.delivery_id = Some(id);
        log.finish();
        self.push_wake.notify_one();
        Ok(202)
    }

    /// Start the background push-delivery worker.
    pub fn spawn_push_worker(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let wake = self.push_wake.clone();
        tokio::spawn(async move {
            loop {
                let Some(gw) = weak.upgrade() else {
                    break;
                };
                gw.deliver_due().await;
                drop(gw);
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
    }

    /// Attempt every due delivery once.
    pub async fn deliver_due(&self) {
        let due = match self.store.due_deliveries(50).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "reading push outbox failed");
                return;
            }
        };
        for d in due {
            self.deliver(d).await;
        }
    }

    async fn deliver(&self, d: PushDelivery) {
        let attempt = d.attempts + 1;
        let caller = Caller {
            request_id: uuid::Uuid::new_v4().to_string(),
            ..Default::default()
        };
        let mut log = self.oplog(&d.agent_name, "push_delivery", &caller, "http");
        log.row.task_id = Some(d.task_id.clone());
        log.row.push_config_id = Some(d.config_id.clone());
        log.row.delivery_id = Some(d.id.clone());
        log.row.attempt_id = Some(format!("{}-{attempt}", d.id));
        if !self.settings().disable_content_logging {
            log.row.request_body = Some(d.payload.clone());
        }
        let now = chrono::Utc::now();
        let cfg = match self
            .store
            .get_push_config(&d.agent_name, &d.task_id, &d.config_id)
            .await
        {
            Ok(Some(c)) => c,
            Ok(None) => {
                let _ = self
                    .store
                    .record_attempt(
                        &d.id,
                        DELIVERY_DEAD,
                        d.attempts,
                        now,
                        "push configuration deleted",
                    )
                    .await;
                log.error(&A2aError::task_not_found("push configuration deleted"));
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "reading push config failed");
                return;
            }
        };
        let t = Instant::now();
        let outcome = self.post_callback(&cfg, &d.payload).await;
        log.upstream("http", t.elapsed().as_secs_f64() * 1000.0);
        match outcome {
            Ok(()) => {
                let _ = self
                    .store
                    .record_attempt(&d.id, DELIVERY_DELIVERED, attempt, now, "")
                    .await;
            }
            Err(msg) => {
                let (status, next) = if attempt >= MAX_DELIVERY_ATTEMPTS {
                    (DELIVERY_DEAD, now)
                } else {
                    let backoff = 2_i64.pow(attempt as u32).min(300);
                    (DELIVERY_PENDING, now + chrono::Duration::seconds(backoff))
                };
                let _ = self
                    .store
                    .record_attempt(&d.id, status, attempt, next, &msg)
                    .await;
                log.error(&A2aError::bad_gateway(msg));
            }
        }
    }

    async fn post_callback(&self, cfg: &PushConfig, payload: &str) -> Result<(), String> {
        let u = validated_http_url(&cfg.url)?;
        if !self.allow_private_push_callbacks.load(Ordering::Relaxed) {
            net::check_destination(&u, &[]).await.map_err(|b| b.0)?;
        }
        let mut rb = self
            .push_http
            .post(u)
            .header("content-type", "application/a2a+json")
            .body(payload.to_string())
            .timeout(DELIVERY_TIMEOUT);
        if !cfg.token.is_empty() {
            rb = rb.header("A2A-Notification-Token", &cfg.token);
        }
        if !cfg.auth_scheme.is_empty() {
            let scheme = if cfg.auth_scheme.eq_ignore_ascii_case("basic") {
                "Basic"
            } else {
                "Bearer"
            };
            rb = rb.header(
                "authorization",
                format!("{scheme} {}", cfg.auth_credentials),
            );
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| format!("callback delivery failed: {e}"))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!("callback returned HTTP {}", resp.status()))
        }
    }
}
