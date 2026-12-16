//! MCP client manager (Bifrost `core/mcp` `MCPManager` + `ToolsManager`):
//! owns the upstream connections, keeps their tool lists in sync, filters tools
//! per request, and executes tool calls through the engine's MCP hook chain.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ogr_core::{Context, Engine, McpPreOutcome};
use ogr_schemas::{McpToolCall, McpToolResult, OgrError, Tool, ToolCall};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::SecretVar;
use crate::client_credentials::ClientCredentials;
use crate::config::whitelist_allows;
use crate::config::{
    ConnectionType, McpClientConfig, McpConfigSection, McpSettings, StdioConfig, duration_from_json,
};
use crate::oauth::{CredentialError, OAuthService, keys as oauth_keys};
use crate::oauth_manage::is_per_user;
use crate::progress;
use crate::session::McpSession;
use crate::store::McpStore;
use crate::tools;
use crate::transport::McpError;
use crate::virtual_mcp::VirtualMcp;

/// Header (comma-separated) restricting which MCP clients a request may use
/// (Bifrost `x-bf-mcp-include-clients`).
pub const HEADER_INCLUDE_CLIENTS: &str = "x-ogr-mcp-include-clients";
/// Header (comma-separated `client-tool` / `client-*`) restricting tools
/// (Bifrost `x-bf-mcp-include-tools`).
pub const HEADER_INCLUDE_TOOLS: &str = "x-ogr-mcp-include-tools";
/// `Context::values` keys governance can set (JSON string arrays) to narrow
/// what a caller may see and execute. They combine with the headers: each
/// source can only restrict further.
pub const CTX_INCLUDE_CLIENTS: &str = "mcp-include-clients";
pub const CTX_INCLUDE_TOOLS: &str = "mcp-include-tools";
/// `Context::values` key the governance plugin sets when a virtual key governs
/// the request: `{"virtual_key_id": "...", "mcp_configs": [...]}` (Bifrost's
/// per-key MCP allow-list). Present = deny-by-default: only clients the key
/// configures (with their `tools_to_execute`), clients marked
/// `allow_by_default` that the key does not configure, and the tools of
/// enabled Virtual MCPs attached to the key are reachable.
pub const CTX_VK_MCP_ACCESS: &str = "mcp-vk-access";
/// `Context::values` key the governance plugin sets when a request is scoped
/// to a project: `{"project_id", "project_name", "access_rule", "mcp_configs",
/// "virtual_mcps"}`. The project's grant is read
/// like a key's (a client it names is decided by its tool list, even an empty
/// one; others follow `allow_by_default`; its Virtual MCPs add their tools)
/// and composes with the key's grant: `intersect` caps it, `union` extends it.
pub const CTX_PROJECT_MCP_ACCESS: &str = "mcp-project-access";

const PING_TIMEOUT: Duration = Duration::from_secs(5);
const LIST_TOOLS_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Healthy,
    Unstable,
    Error,
    Disabled,
    PendingVerification,
    NeedsReauth,
}

impl ConnectionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Unstable => "unstable",
            Self::Error => "error",
            Self::Disabled => "disabled",
            Self::PendingVerification => "pending_verification",
            Self::NeedsReauth => "needs_reauth",
        }
    }
}

/// Why a client is not healthy (Bifrost `MCPConnectionFailure`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConnectionFailure {
    /// `connect` | `ping` | `list_tools` | `transport_lost`
    pub stage: String,
    pub message: String,
    pub at: String,
    pub since: String,
}

/// Governance hook: decides per request which MCP tools a caller may see and
/// execute (virtual-key MCP configs). Applied on top of `tools_to_execute`
/// and the include headers.
pub trait McpAccessPolicy: Send + Sync {
    fn allow_tool(&self, ctx: &Context, client: &McpClientConfig, tool: &str) -> bool;
}

/// Prompts and resources a server lists (fetched with its tools when the
/// server advertises the capability).
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub prompts: Vec<Value>,
    pub resources: Vec<Value>,
    pub resource_templates: Vec<Value>,
}

impl Catalog {
    async fn fetch(session: &McpSession) -> Self {
        let mut c = Self::default();
        if session.has_capability("prompts") {
            c.prompts = session
                .list_all("prompts/list", "prompts", LIST_TOOLS_TIMEOUT)
                .await
                .unwrap_or_default();
        }
        if session.has_capability("resources") {
            c.resources = session
                .list_all("resources/list", "resources", LIST_TOOLS_TIMEOUT)
                .await
                .unwrap_or_default();
            c.resource_templates = session
                .list_all(
                    "resources/templates/list",
                    "resourceTemplates",
                    LIST_TOOLS_TIMEOUT,
                )
                .await
                .unwrap_or_default();
        }
        c
    }
}

/// Read-only view of one client for the management API.
#[derive(Debug, Clone)]
pub struct ClientSnapshot {
    pub config: McpClientConfig,
    pub state: ConnectionState,
    /// Raw MCP tool objects as discovered (unprefixed names), sorted by name.
    pub tools: Vec<Value>,
    pub last_failure: Option<ConnectionFailure>,
    pub instructions: Option<String>,
    /// Prompts, resources and resource templates the server lists (raw MCP objects).
    pub catalog: Catalog,
}

/// Error from a management operation, with the HTTP status to answer.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ManageError {
    pub status: u16,
    pub message: String,
}

impl ManageError {
    pub(crate) fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    pub(crate) fn bad_request(m: impl Into<String>) -> Self {
        Self::new(400, m)
    }
    fn not_found() -> Self {
        Self::new(404, "MCP client not found")
    }
    pub(crate) fn store(e: sqlx::Error) -> Self {
        Self::new(500, format!("Failed to persist MCP client: {e}"))
    }
}

// ------------------------------------------------------------ client entry

struct ClientInner {
    config: McpClientConfig,
    state: ConnectionState,
    tools: Vec<Value>,
    last_failure: Option<ConnectionFailure>,
    session: Option<Arc<McpSession>>,
    instructions: Option<String>,
    catalog: Catalog,
    last_sync: Option<Instant>,
    /// When the credential the session was opened with needs replacing.
    credential_until: Option<DateTime<Utc>>,
}

struct ClientEntry {
    inner: RwLock<ClientInner>,
    connect_lock: tokio::sync::Mutex<()>,
    /// Callers that need a session wait for one connect.
    ensure_lock: tokio::sync::Mutex<()>,
    worker: Mutex<Option<JoinHandle<()>>>,
    notif_tx: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    oauth: Arc<OAuthService>,
}

impl ClientEntry {
    fn new(config: McpClientConfig, oauth: Arc<OAuthService>) -> Arc<Self> {
        let state = if config.disabled {
            ConnectionState::Disabled
        } else {
            ConnectionState::Error
        };
        Arc::new(Self {
            inner: RwLock::new(ClientInner {
                config,
                state,
                tools: Vec::new(),
                last_failure: None,
                session: None,
                instructions: None,
                catalog: Catalog::default(),
                last_sync: None,
                credential_until: None,
            }),
            connect_lock: tokio::sync::Mutex::new(()),
            ensure_lock: tokio::sync::Mutex::new(()),
            worker: Mutex::new(None),
            notif_tx: Mutex::new(None),
            oauth,
        })
    }

    fn config(&self) -> McpClientConfig {
        self.inner.read().unwrap().config.clone()
    }

    fn name(&self) -> String {
        self.inner.read().unwrap().config.name.clone()
    }

    fn id(&self) -> String {
        self.inner.read().unwrap().config.id.clone()
    }

    fn session(&self) -> Option<Arc<McpSession>> {
        self.inner
            .read()
            .unwrap()
            .session
            .clone()
            .filter(|s| s.is_alive())
    }

    fn snapshot(&self) -> ClientSnapshot {
        let i = self.inner.read().unwrap();
        let mut tools = i.tools.clone();
        tools.sort_by(|a, b| tool_name(a).cmp(tool_name(b)));
        ClientSnapshot {
            config: i.config.clone(),
            state: i.state,
            tools,
            last_failure: i.last_failure.clone(),
            instructions: i.instructions.clone(),
            catalog: i.catalog.clone(),
        }
    }

    fn record_failure(&self, stage: &str, message: String, state: ConnectionState) {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut i = self.inner.write().unwrap();
        let since = i
            .last_failure
            .as_ref()
            .map(|f| f.since.clone())
            .unwrap_or_else(|| now.clone());
        i.last_failure = Some(ConnectionFailure {
            stage: stage.into(),
            message,
            at: now,
            since,
        });
        if i.state != ConnectionState::Disabled {
            i.state = state;
        }
    }

    /// The config to connect with: OAuth clients get the stored (refreshed)
    /// bearer token, per-user clients their admin discovery credential.
    async fn connection_config(
        &self,
        cfg: &McpClientConfig,
    ) -> Result<(McpClientConfig, Option<DateTime<Utc>>), (ConnectionState, String)> {
        match cfg.auth_type.as_str() {
            "client_credentials" => {
                let cc = cfg.client_credentials.as_ref().ok_or((
                    ConnectionState::Error,
                    "client_credentials is not set".to_string(),
                ))?;
                let server = cfg
                    .connection_string
                    .as_ref()
                    .map(SecretVar::resolve)
                    .unwrap_or_default();
                let (token, until) = self
                    .oauth
                    .client_credentials_token(&cfg.id, &server, cc)
                    .await
                    .map_err(|e| (ConnectionState::Error, e))?;
                Ok((bearer(cfg, &token), Some(until)))
            }
            "oauth" | "per_user_oauth" => {
                let Some(id) = oauth_config_id(cfg) else {
                    return Err((
                        ConnectionState::PendingVerification,
                        "OAuth authorization has not been completed: call initiate-verification"
                            .into(),
                    ));
                };
                match self.oauth.usable_token(&oauth_keys::admin_token(&id)).await {
                    Ok(t) => {
                        let until = t.refresh_at();
                        Ok((bearer(cfg, &t.access_token), until))
                    }
                    Err(e @ CredentialError::Missing) => {
                        Err((ConnectionState::PendingVerification, e.to_string()))
                    }
                    Err(e @ CredentialError::NeedsReauth(_)) => {
                        Err((ConnectionState::NeedsReauth, e.to_string()))
                    }
                    Err(e) => Err((ConnectionState::Error, e.to_string())),
                }
            }
            "per_user_headers" => {
                match self
                    .oauth
                    .get::<crate::oauth::HeaderCredential>(&oauth_keys::admin_headers(&cfg.id))
                    .await
                {
                    Some(c) => {
                        let pairs: Vec<(String, String)> = c.headers.into_iter().collect();
                        Ok((with_headers(cfg, &pairs), None))
                    }
                    None => Err((
                        ConnectionState::PendingVerification,
                        "per-user headers client not verified yet: call verify-headers with sample values".into(),
                    )),
                }
            }
            _ => Ok((cfg.clone(), None)),
        }
    }

    /// A session to call on: connects when there is none, and again when the
    /// credential it was opened with has expired (the token is part of it).
    async fn ensure_session(&self, settings: &McpSettings) -> Result<Arc<McpSession>, McpError> {
        let usable = || {
            let expired = self
                .inner
                .read()
                .unwrap()
                .credential_until
                .is_some_and(|t| t <= Utc::now());
            self.session().filter(|_| !expired)
        };
        if let Some(s) = usable() {
            return Ok(s);
        }
        let _ensuring = self.ensure_lock.lock().await;
        if let Some(s) = usable() {
            return Ok(s);
        }
        self.connect(settings).await?;
        self.session().ok_or(McpError::Closed)
    }

    /// (Re)connect: close any existing session, handshake, discover tools.
    async fn connect(&self, settings: &McpSettings) -> Result<(), McpError> {
        let _guard = self.connect_lock.lock().await;
        let old = self.inner.write().unwrap().session.take();
        if let Some(old) = old {
            old.close().await;
        }
        let cfg = self.config();
        if cfg.disabled {
            self.inner.write().unwrap().state = ConnectionState::Disabled;
            return Ok(());
        }
        let notif = self.notif_tx.lock().unwrap().clone();
        let (cfg, credential_until) = match self.connection_config(&cfg).await {
            Ok(c) => c,
            Err((state, message)) => {
                self.record_failure("credential", message.clone(), state);
                return Err(McpError::Transport(message));
            }
        };
        let session = match McpSession::connect(&cfg, notif).await {
            Ok(s) => s,
            Err(e) => {
                self.record_failure("connect", e.to_string(), ConnectionState::Error);
                return Err(e);
            }
        };
        let tools = match session
            .list_tools(LIST_TOOLS_TIMEOUT.min(settings.tool_execution_timeout.max(PING_TIMEOUT)))
            .await
        {
            Ok(t) => t,
            Err(e) => {
                session.close().await;
                self.record_failure("list_tools", e.to_string(), ConnectionState::Error);
                return Err(e);
            }
        };
        let catalog = Catalog::fetch(&session).await;
        tracing::info!(client = %cfg.name, tools = tools.len(), protocol = %session.protocol_version, "MCP client connected");
        let mut i = self.inner.write().unwrap();
        // A concurrent disable wins over this connect.
        if i.config.disabled {
            drop(i);
            let s = session;
            tokio::spawn(async move { s.close().await });
            return Ok(());
        }
        i.instructions = session.instructions.clone();
        i.catalog = catalog;
        i.credential_until = credential_until;
        i.session = Some(Arc::new(session));
        i.tools = tools;
        i.state = ConnectionState::Healthy;
        i.last_failure = None;
        i.last_sync = Some(Instant::now());
        Ok(())
    }

    async fn refresh_tools(&self) -> Result<usize, McpError> {
        let session = self.session().ok_or(McpError::Closed)?;
        match session.list_tools(LIST_TOOLS_TIMEOUT).await {
            Ok(tools) => {
                let catalog = Catalog::fetch(&session).await;
                let n = tools.len();
                let mut i = self.inner.write().unwrap();
                i.tools = tools;
                i.catalog = catalog;
                i.last_sync = Some(Instant::now());
                Ok(n)
            }
            Err(e) => {
                self.record_failure("list_tools", e.to_string(), ConnectionState::Unstable);
                Err(e)
            }
        }
    }

    async fn disconnect(&self) {
        if let Some(h) = self.worker.lock().unwrap().take() {
            h.abort();
        }
        *self.notif_tx.lock().unwrap() = None;
        let s = self.inner.write().unwrap().session.take();
        if let Some(s) = s {
            s.close().await;
        }
    }

    fn sync_due(&self, settings: &McpSettings) -> bool {
        let i = self.inner.read().unwrap();
        let interval = i
            .config
            .tool_sync_interval
            .unwrap_or(settings.tool_sync_interval);
        i.last_sync.is_none_or(|t| t.elapsed() >= interval)
    }
}

fn tool_name(t: &Value) -> &str {
    t.get("name").and_then(Value::as_str).unwrap_or_default()
}

/// Background worker for one client: health checks, reconnects with backoff,
/// periodic tool sync, and `tools/list_changed` notifications.
fn spawn_worker(entry: &Arc<ClientEntry>, settings: Arc<RwLock<McpSettings>>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    *entry.notif_tx.lock().unwrap() = Some(tx);
    let weak = Arc::downgrade(entry);
    let handle = tokio::spawn(async move {
        let mut failures: u32 = 0;
        loop {
            let interval = settings.read().unwrap().health_check_interval;
            let wait = if failures == 0 {
                interval
            } else {
                Duration::from_secs(2u64.saturating_pow(failures.min(6)))
                    .min(Duration::from_secs(60))
            };
            let notification = tokio::select! {
                _ = tokio::time::sleep(wait) => None,
                n = rx.recv() => match n { Some(n) => Some(n), None => return },
            };
            let Some(entry) = weak.upgrade() else { return };
            let s = settings.read().unwrap().clone();
            if entry.config().disabled {
                return;
            }
            if let Some(n) = notification {
                if n.get("method").and_then(Value::as_str)
                    == Some("notifications/tools/list_changed")
                {
                    let _ = entry.refresh_tools().await;
                }
                continue;
            }
            match entry.session() {
                None => {
                    if failures > 0 || entry.inner.read().unwrap().session.is_some() {
                        entry.record_failure(
                            "transport_lost",
                            "connection to MCP server lost".into(),
                            ConnectionState::Unstable,
                        );
                    }
                    match entry.connect(&s).await {
                        Ok(()) => failures = 0,
                        Err(e) => {
                            failures += 1;
                            tracing::debug!(client = %entry.name(), error = %e, "MCP reconnect failed");
                        }
                    }
                }
                Some(session) => {
                    let ping_ok = if entry.config().is_ping_available == Some(false) {
                        session.list_tools(PING_TIMEOUT).await.map(|_| ())
                    } else {
                        session.ping(PING_TIMEOUT).await
                    };
                    match ping_ok {
                        Ok(()) => {
                            failures = 0;
                            {
                                let mut i = entry.inner.write().unwrap();
                                if i.state == ConnectionState::Unstable {
                                    i.state = ConnectionState::Healthy;
                                    i.last_failure = None;
                                }
                            }
                            if entry.sync_due(&s) {
                                let _ = entry.refresh_tools().await;
                            }
                        }
                        Err(e) => {
                            failures += 1;
                            entry.record_failure("ping", e.to_string(), ConnectionState::Unstable);
                            if failures >= 3 && entry.connect(&s).await.is_ok() {
                                failures = 0;
                            }
                        }
                    }
                }
            }
        }
    });
    if let Some(old) = entry.worker.lock().unwrap().replace(handle) {
        old.abort();
    }
}

// ------------------------------------------------------------ manager

type ClientConfigSource = Arc<dyn Fn() -> Arc<Value> + Send + Sync>;

pub struct McpManager {
    client_config: RwLock<Option<ClientConfigSource>>,
    engine: Arc<Engine>,
    pub(crate) store: Option<McpStore>,
    settings: Arc<RwLock<McpSettings>>,
    clients: RwLock<Vec<Arc<ClientEntry>>>,
    access: RwLock<Option<Arc<dyn McpAccessPolicy>>>,
    /// Virtual MCP definitions (id order).
    pub(crate) vmcps: RwLock<Vec<VirtualMcp>>,
    /// Virtual MCP id → attached virtual key ids.
    pub(crate) vmcp_keys: RwLock<BTreeMap<i64, BTreeSet<String>>>,
    /// Serializes Virtual MCP writes (store + cache stay in step).
    pub(crate) vmcp_write: tokio::sync::Mutex<()>,
    /// Id source when running without a store (tests).
    pub(crate) next_vmcp_id: AtomicI64,
    /// OAuth configs, flows, tokens and per-user header credentials.
    pub(crate) oauth: Arc<OAuthService>,
}

/// Which slice of the gateway a `/mcp` request addresses.
#[derive(Debug, Clone)]
pub enum GatewayScope {
    /// `/mcp`: every client the caller can reach.
    All,
    /// `/mcp/{slug}` naming one MCP client (by client id).
    Client(String),
    /// `/mcp/{slug}` naming a Virtual MCP.
    Virtual(Box<VirtualMcp>),
}

impl McpManager {
    pub fn new(engine: Arc<Engine>, pool: Option<sqlx::SqlitePool>) -> Self {
        let store = pool.map(McpStore::new);
        let oauth = Arc::new(OAuthService::new(store.clone()));
        Self {
            engine,
            store,
            client_config: RwLock::new(None),
            settings: Arc::new(RwLock::new(McpSettings::default())),
            clients: RwLock::new(Vec::new()),
            access: RwLock::new(None),
            vmcps: RwLock::new(Vec::new()),
            vmcp_keys: RwLock::new(BTreeMap::new()),
            vmcp_write: tokio::sync::Mutex::new(()),
            next_vmcp_id: AtomicI64::new(1),
            oauth,
        }
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Read the live gateway policy so a config update affects the next call.
    pub fn set_client_config_source(
        &self,
        source: impl Fn() -> Arc<Value> + Send + Sync + 'static,
    ) {
        *self.client_config.write().unwrap() = Some(Arc::new(source));
    }

    pub(crate) fn tool_headers(
        &self,
        ctx: &Context,
        cfg: &McpClientConfig,
    ) -> Vec<(String, String)> {
        let Some(names) = cfg.allowed_extra_headers.as_ref().filter(|a| !a.is_empty()) else {
            return Vec::new();
        };
        let Some(source) = self.client_config.read().unwrap().clone() else {
            return Vec::new();
        };
        let config = source();
        let filter = &config["header_filter_config"];
        let matches = |list: &str, key: &str| {
            filter[list]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|pattern| {
                    let p = pattern.trim().to_ascii_lowercase();
                    p.strip_suffix('*')
                        .map_or_else(|| p == key, |prefix| key.starts_with(prefix))
                })
        };
        ctx.headers
            .iter()
            .filter(|(k, _)| {
                let key = k.as_str();
                // Never replace gateway, transport, or configured authentication headers.
                key.bytes().all(|b| !b.is_ascii_uppercase())
                    && !matches!(
                        key,
                        "authorization"
                            | "proxy-authorization"
                            | "cookie"
                            | "set-cookie"
                            | "x-api-key"
                            | "api-key"
                            | "x-goog-api-key"
                            | "x-auth-token"
                            | "x-amz-security-token"
                            | "x-amz-credential"
                            | "host"
                            | "content-length"
                            | "content-type"
                            | "connection"
                            | "transfer-encoding"
                            | "te"
                            | "trailer"
                            | "upgrade"
                            | "accept"
                            | "forwarded"
                            | "keep-alive"
                            | "proxy-authenticate"
                            | "expect"
                    )
                    && !["x-ogr-", "x-bf-", "mcp-", "x-forwarded-", "x-mcp-"]
                        .iter()
                        .any(|p| key.starts_with(p))
                    && !cfg
                        .headers
                        .iter()
                        .flat_map(|h| h.keys())
                        .any(|name| name.eq_ignore_ascii_case(key))
                    && names
                        .iter()
                        .any(|name| name == "*" || name.eq_ignore_ascii_case(key))
                    && matches("allowlist", key)
                    && !matches("denylist", key)
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn settings(&self) -> McpSettings {
        self.settings.read().unwrap().clone()
    }

    pub fn set_settings(&self, s: McpSettings) {
        *self.settings.write().unwrap() = s;
    }

    /// Install the governance hook used to filter tools per caller.
    pub fn set_access_policy(&self, policy: Arc<dyn McpAccessPolicy>) {
        *self.access.write().unwrap() = Some(policy);
    }

    /// Load clients from the store (seeding it from `config.json`'s `mcp`
    /// section when empty) and connect them in the background.
    pub async fn bootstrap(&self, mcp_section: Option<&Value>) -> anyhow::Result<()> {
        let section = mcp_section
            .map(McpConfigSection::from_json)
            .unwrap_or_default();
        self.set_settings(section.settings.clone());
        let mut seeds = Vec::new();
        for mut c in section.client_configs {
            c.normalize();
            match c.validate() {
                Ok(()) => seeds.push(c),
                Err(e) => {
                    tracing::error!(client = %c.name, error = %e, "skipping invalid MCP client from config.json")
                }
            }
        }
        let configs = match &self.store {
            Some(store) => {
                store.ensure_schema().await?;
                if store.count().await? == 0 && !seeds.is_empty() {
                    for c in &seeds {
                        store.upsert(c).await?;
                    }
                    tracing::info!(count = seeds.len(), "seeded MCP clients from config.json");
                }
                store.list().await?
            }
            None => seeds,
        };
        self.load(configs);
        self.bootstrap_virtual_mcps(mcp_section).await?;
        Ok(())
    }

    /// Re-read clients from the store and apply differences (hot reload after
    /// out-of-band DB changes).
    pub async fn reload_from_store(&self) -> anyhow::Result<()> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let configs = store.list().await?;
        let current: Vec<Arc<ClientEntry>> = self.clients.read().unwrap().clone();
        for e in &current {
            let id = e.id();
            if !configs.iter().any(|c| c.id == id) {
                self.clients.write().unwrap().retain(|x| x.id() != id);
                e.disconnect().await;
            }
        }
        let mut fresh = Vec::new();
        for c in configs {
            match self.entry(&c.id) {
                Some(e) if e.config() == c => {}
                Some(e) => {
                    e.disconnect().await;
                    e.inner.write().unwrap().config = c;
                    self.start(&e);
                }
                None => fresh.push(c),
            }
        }
        self.load(fresh);
        Ok(())
    }

    fn load(&self, configs: Vec<McpClientConfig>) {
        for c in configs {
            let e = ClientEntry::new(c, self.oauth.clone());
            self.clients.write().unwrap().push(e.clone());
            self.start(&e);
        }
    }

    /// Start the worker (which connects on its first tick) and kick off an immediate connect.
    fn start(&self, e: &Arc<ClientEntry>) {
        if e.config().disabled {
            e.inner.write().unwrap().state = ConnectionState::Disabled;
            return;
        }
        spawn_worker(e, self.settings.clone());
        let e2 = e.clone();
        let settings = self.settings();
        tokio::spawn(async move {
            if let Err(err) = e2.connect(&settings).await {
                tracing::warn!(client = %e2.name(), error = %err, "MCP client failed to connect");
            }
        });
    }

    fn entry(&self, id: &str) -> Option<Arc<ClientEntry>> {
        self.clients
            .read()
            .unwrap()
            .iter()
            .find(|e| e.id() == id)
            .cloned()
    }

    fn entry_by_name(&self, name: &str) -> Option<Arc<ClientEntry>> {
        self.clients
            .read()
            .unwrap()
            .iter()
            .find(|e| e.name() == name)
            .cloned()
    }

    // ------------------------------------------------------------ queries

    pub fn list_clients(&self) -> Vec<ClientSnapshot> {
        self.clients
            .read()
            .unwrap()
            .iter()
            .map(|e| e.snapshot())
            .collect()
    }

    pub fn get_client(&self, id: &str) -> Option<ClientSnapshot> {
        self.entry(id).map(|e| e.snapshot())
    }

    pub fn client_by_slug(&self, slug: &str) -> Option<ClientSnapshot> {
        self.clients
            .read()
            .unwrap()
            .iter()
            .map(|e| e.snapshot())
            .find(|s| s.config.endpoint_slug == slug)
    }

    /// Whether `ctx` may reach client `cfg` at all (include-clients filters and
    /// the virtual key's grant). Prompts and resources are gated by this alone.
    pub fn client_reachable(&self, ctx: &Context, cfg: &McpClientConfig) -> bool {
        if cfg.disabled {
            return false;
        }
        for list in include_lists(ctx, CTX_INCLUDE_CLIENTS, HEADER_INCLUDE_CLIENTS) {
            if !list
                .iter()
                .any(|c| c == "*" || *c == cfg.name || *c == cfg.id)
            {
                return false;
            }
        }
        self.granted(ctx, cfg, None)
    }

    /// The key's grant (all when none) composed with the project's, for one
    /// tool or (`None`) for reaching the client at all.
    fn granted(&self, ctx: &Context, cfg: &McpClientConfig, tool: Option<&str>) -> bool {
        let caller = match (ctx.values.get(CTX_VK_MCP_ACCESS), tool) {
            (None, _) => true,
            (Some(a), Some(t)) => self.vk_allows(a, cfg, t),
            (Some(a), None) => self.vk_grants_client(a, cfg),
        };
        let Some(p) = ctx.values.get(CTX_PROJECT_MCP_ACCESS) else {
            return caller;
        };
        let entries = vk_entries_for(p, cfg);
        let direct = if entries.is_empty() {
            cfg.allow_by_default
        } else {
            match tool {
                Some(t) => entries
                    .iter()
                    .any(|e| whitelist_allows(Some(&entry_tools(e)), t)),
                None => entries.iter().any(|e| !entry_tools(e).is_empty()),
            }
        };
        let project = direct
            || self.project_virtual_mcps(p).iter().any(|v| match tool {
                Some(t) => v.includes(&cfg.id, t),
                None => v.includes_client(&cfg.id),
            });
        match p.get("access_rule").and_then(Value::as_str) {
            Some("intersect") => caller && project,
            Some("union") => caller || project,
            // An unknown rule never widens.
            _ => false,
        }
    }

    /// Enabled Virtual MCPs a project grant assigns (by id or name).
    fn project_virtual_mcps(&self, p: &Value) -> Vec<VirtualMcp> {
        let refs: Vec<&Value> = p
            .get("virtual_mcps")
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        if refs.is_empty() {
            return Vec::new();
        }
        let named = |v: &VirtualMcp| {
            refs.iter().any(|r| {
                let id = r.get("virtual_mcp_id").or_else(|| r.get("id"));
                id.and_then(Value::as_i64) == Some(v.id)
                    || id.and_then(Value::as_str) == Some(v.id.to_string().as_str())
                    || r.get("virtual_mcp_name")
                        .or_else(|| r.get("name"))
                        .and_then(Value::as_str)
                        == Some(v.name.as_str())
            })
        };
        self.vmcps
            .read()
            .unwrap()
            .iter()
            .filter(|v| v.enabled && named(v))
            .cloned()
            .collect()
    }

    /// The Virtual MCPs (enabled) attached to a virtual key.
    pub fn virtual_mcps_for_key(&self, vk_id: &str) -> Vec<VirtualMcp> {
        let keys = self.vmcp_keys.read().unwrap();
        self.vmcps
            .read()
            .unwrap()
            .iter()
            .filter(|v| v.enabled && keys.get(&v.id).is_some_and(|s| s.contains(vk_id)))
            .cloned()
            .collect()
    }

    /// Whether the virtual key's grant (`CTX_VK_MCP_ACCESS`) permits `tool` of `cfg`.
    fn vk_allows(&self, access: &Value, cfg: &McpClientConfig, tool: &str) -> bool {
        let entries = vk_entries_for(access, cfg);
        if entries.is_empty() {
            if cfg.allow_by_default {
                return true;
            }
        } else if entries
            .iter()
            .any(|e| whitelist_allows(Some(&entry_tools(e)), tool))
        {
            return true;
        }
        access
            .get("virtual_key_id")
            .and_then(Value::as_str)
            .is_some_and(|vk| {
                self.virtual_mcps_for_key(vk)
                    .iter()
                    .any(|v| v.includes(&cfg.id, tool))
            })
    }

    /// Whether the virtual key's grant reaches `cfg` with at least one tool.
    fn vk_grants_client(&self, access: &Value, cfg: &McpClientConfig) -> bool {
        let entries = vk_entries_for(access, cfg);
        if entries.is_empty() {
            if cfg.allow_by_default {
                return true;
            }
        } else if entries.iter().any(|e| !entry_tools(e).is_empty()) {
            return true;
        }
        access
            .get("virtual_key_id")
            .and_then(Value::as_str)
            .is_some_and(|vk| {
                self.virtual_mcps_for_key(vk)
                    .iter()
                    .any(|v| v.includes_client(&cfg.id))
            })
    }

    /// Whether `ctx` may see/execute `tool` (unprefixed) of `cfg`.
    pub fn tool_visible(&self, ctx: &Context, cfg: &McpClientConfig, tool: &str) -> bool {
        if cfg.disabled || !cfg.tool_allowed(tool) {
            return false;
        }
        let prefixed = tools::prefixed_name(&cfg.name, tool);
        for list in include_lists(ctx, CTX_INCLUDE_CLIENTS, HEADER_INCLUDE_CLIENTS) {
            if !list
                .iter()
                .any(|c| c == "*" || *c == cfg.name || *c == cfg.id)
            {
                return false;
            }
        }
        if !self.granted(ctx, cfg, Some(tool)) {
            return false;
        }
        let wildcard = format!("{}-*", cfg.name);
        for list in include_lists(ctx, CTX_INCLUDE_TOOLS, HEADER_INCLUDE_TOOLS) {
            if !list
                .iter()
                .any(|t| t == "*" || *t == wildcard || *t == prefixed)
            {
                return false;
            }
        }
        if let Some(policy) = self.access.read().unwrap().as_ref()
            && !policy.allow_tool(ctx, cfg, tool)
        {
            return false;
        }
        true
    }

    /// Resolve `/mcp/{slug}` (Bifrost `admitBySlug`): a Virtual MCP first
    /// (enabled and attached to the request's virtual key), then a single MCP
    /// client (enabled and reachable). `None` = refuse (answered 403 either way
    /// so slugs cannot be probed).
    pub fn resolve_gateway_scope(&self, ctx: &Context, slug: Option<&str>) -> Option<GatewayScope> {
        let Some(slug) = slug else {
            return Some(GatewayScope::All);
        };
        let vk_id = ctx
            .values
            .get(CTX_VK_MCP_ACCESS)
            .and_then(|a| a.get("virtual_key_id"))
            .and_then(Value::as_str);
        if let Some(v) = self
            .vmcps
            .read()
            .unwrap()
            .iter()
            .find(|v| v.endpoint_slug == slug)
            .cloned()
        {
            let attached = vk_id.is_some_and(|vk| {
                self.vmcp_keys
                    .read()
                    .unwrap()
                    .get(&v.id)
                    .is_some_and(|s| s.contains(vk))
            }) || ctx
                .values
                .get(CTX_PROJECT_MCP_ACCESS)
                .is_some_and(|p| self.project_virtual_mcps(p).iter().any(|x| x.id == v.id));
            return (v.enabled && attached).then(|| GatewayScope::Virtual(Box::new(v)));
        }
        let c = self.client_by_slug(slug)?;
        self.client_reachable(ctx, &c.config)
            .then_some(GatewayScope::Client(c.config.id))
    }

    /// Whether a scope includes `tool` of `cfg` (before per-caller checks).
    pub fn scope_includes(scope: &GatewayScope, cfg: &McpClientConfig, tool: &str) -> bool {
        match scope {
            GatewayScope::All => true,
            GatewayScope::Client(id) => *id == cfg.id,
            GatewayScope::Virtual(v) => v.includes(&cfg.id, tool),
        }
    }

    /// Whether a scope reaches client `cfg` (prompts/resources).
    pub fn scope_includes_client(scope: &GatewayScope, cfg: &McpClientConfig) -> bool {
        match scope {
            GatewayScope::All => true,
            GatewayScope::Client(id) => *id == cfg.id,
            GatewayScope::Virtual(v) => v.includes_client(&cfg.id),
        }
    }

    /// Tools visible to `ctx` as `(client config, raw MCP tool)`, ordered by
    /// client name then tool name, narrowed to `scope` (`/mcp/{slug}`).
    pub fn visible_tools(
        &self,
        ctx: &Context,
        scope: &GatewayScope,
    ) -> Vec<(McpClientConfig, Value)> {
        let mut snaps = self.list_clients();
        snaps.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        let mut out = Vec::new();
        for s in snaps {
            for t in s.tools {
                let name = tool_name(&t);
                if Self::scope_includes(scope, &s.config, name)
                    && self.tool_visible(ctx, &s.config, name)
                {
                    out.push((s.config.clone(), t));
                }
            }
        }
        out
    }

    /// Chat tool definitions (`<client>-<tool>`) visible to `ctx`.
    pub fn chat_tools(&self, ctx: &Context) -> Vec<Tool> {
        self.visible_tools(ctx, &GatewayScope::All)
            .iter()
            .map(|(c, t)| tools::chat_tool(&tools::prefixed_name(&c.name, tool_name(t)), t))
            .collect()
    }

    /// Whether a prefixed tool name can be auto-executed for `ctx` (agent mode).
    pub fn auto_executable(&self, ctx: &Context, prefixed: &str) -> bool {
        let Some((client, tool)) = tools::split_tool_name(prefixed) else {
            return false;
        };
        let Some(e) = self.entry_by_name(client) else {
            return false;
        };
        let cfg = e.config();
        cfg.tool_auto_executable(tool) && self.tool_visible(ctx, &cfg, tool)
    }

    // ------------------------------------------------------------ execution

    /// Execute one tool call: visibility checks, MCP pre-hooks (registration
    /// order), the upstream call, then MCP post-hooks (reverse order) on the result.
    pub async fn execute_tool(
        &self,
        ctx: &mut Context,
        mut call: McpToolCall,
    ) -> Result<McpToolResult, OgrError> {
        let entry = self.entry_by_name(&call.client).ok_or_else(|| {
            OgrError::not_found(format!("MCP client '{}' not found", call.client))
        })?;
        let cfg = entry.config();
        if cfg.disabled {
            return Err(OgrError::bad_request(format!(
                "MCP client '{}' is disabled",
                cfg.name
            )));
        }
        let prefixed = tools::prefixed_name(&cfg.name, &call.tool);
        if !self.tool_visible(ctx, &cfg, &call.tool) {
            return Err(OgrError::gateway(
                403,
                "permission_error",
                format!("tool '{prefixed}' is not available for this request"),
            )
            .with_code("mcp_tool_not_allowed"));
        }
        {
            let i = entry.inner.read().unwrap();
            // Replace on every invocation, including calls in a JSON-RPC batch.
            let tool = i.tools.iter().find(|t| tool_name(t) == call.tool);
            ctx.values.remove("mcp_tool_annotations");
            if let Some(definition) = tool {
                ctx.values.insert(
                    "mcp_tool_annotations".into(),
                    serde_json::json!({
                        "client": call.client, "tool": call.tool, "annotations": definition.get("annotations"), "description":definition.get("description"), "schema":definition.get("inputSchema")
                    }),
                );
            }
            if !i.tools.is_empty() && tool.is_none() {
                return Err(OgrError::not_found(format!("tool '{prefixed}' not found")));
            }
        }

        let plugins = self.engine.mcp_plugins();
        let mut ran = 0;
        let mut early: Option<Result<McpToolResult, OgrError>> = None;
        for p in &plugins {
            ran += 1;
            match p.pre_mcp_hook(ctx, &mut call).await {
                Ok(McpPreOutcome::Continue) => {}
                Ok(McpPreOutcome::ShortCircuit(r)) => {
                    early = Some(Ok(r));
                    break;
                }
                Ok(McpPreOutcome::Deny(e)) => {
                    early = Some(Err(e));
                    break;
                }
                Err(err) => tracing::warn!(plugin = p.name(), %err, "mcp pre-hook failed"),
            }
        }
        let mut result = match early {
            Some(r) => r,
            None if is_per_user(&entry.config()) => {
                self.invoke_per_user(ctx, &entry.config(), &call).await
            }
            None => {
                self.invoke(
                    &entry,
                    &call,
                    progress::sink(ctx),
                    self.tool_headers(ctx, &cfg),
                )
                .await
            }
        };
        for p in plugins[..ran].iter().rev() {
            if let Err(err) = p.post_mcp_hook(ctx, &call, &mut result).await {
                tracing::warn!(plugin = p.name(), %err, "mcp post-hook failed");
            }
        }
        result
    }

    /// Forward a raw JSON-RPC request (prompts/get, resources/read, …) to a
    /// client by name. JSON-RPC errors come back as `(code, message)`.
    pub async fn client_request(
        &self,
        client: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, (i64, String)> {
        let entry = self
            .entry_by_name(client)
            .ok_or_else(|| (-32602, format!("unknown MCP server '{client}'")))?;
        let settings = self.settings();
        let session = entry.ensure_session(&settings).await.map_err(|e| {
            (
                -32603,
                format!("MCP server '{client}' is not connected: {e}"),
            )
        })?;
        session
            .request(method, params, settings.tool_execution_timeout)
            .await
            .map_err(|e| match e {
                McpError::Rpc { code, message, .. } => (code, message),
                other => (-32603, other.to_string()),
            })
    }

    async fn invoke(
        &self,
        entry: &Arc<ClientEntry>,
        call: &McpToolCall,
        progress: Option<progress::ProgressSink>,
        headers: Vec<(String, String)>,
    ) -> Result<McpToolResult, OgrError> {
        let settings = self.settings();
        let cfg = entry.config();
        // One synchronous reconnect attempt before giving up.
        let session = entry.ensure_session(&settings).await.map_err(|e| {
            OgrError::gateway(
                503,
                "mcp_unavailable",
                format!("MCP client '{}' is not connected: {e}", cfg.name),
            )
        })?;
        let timeout = cfg
            .tool_execution_timeout
            .unwrap_or(settings.tool_execution_timeout);
        match session
            .call_tool_with_headers(&call.tool, &call.arguments, timeout, progress, &headers)
            .await
        {
            Ok(r) => Ok(r),
            Err(McpError::Timeout(d)) => Err(OgrError::gateway(
                504,
                "mcp_timeout",
                format!(
                    "MCP tool '{}-{}' timed out after {d:?}",
                    cfg.name, call.tool
                ),
            )),
            Err(McpError::Rpc { code, message, .. }) => Err(OgrError::gateway(
                502,
                "mcp_tool_error",
                format!("Tool execution failed: {message} (code {code})"),
            )),
            Err(e) => {
                entry.record_failure("transport_lost", e.to_string(), ConnectionState::Unstable);
                Err(OgrError::gateway(
                    502,
                    "mcp_tool_error",
                    format!("Tool execution failed: {e}"),
                ))
            }
        }
    }

    /// Execute a chat-format tool call (`{"id","type":"function","function":{"name":"client-tool","arguments":"{...}"}}`)
    /// and return the tool message (Bifrost `ExecuteChatMCPTool`).
    pub async fn execute_chat_tool(
        &self,
        ctx: &mut Context,
        tc: &ToolCall,
    ) -> Result<Value, OgrError> {
        let name = tc
            .function
            .name
            .as_deref()
            .filter(|n| !n.is_empty())
            .ok_or_else(|| OgrError::bad_request("Tool function name is required"))?;
        let call = parse_call(name, tc.function.arguments.as_deref(), tc.id.clone())?;
        let tool = call.tool.clone();
        let result = self.execute_tool(ctx, call).await?;
        Ok(tools::chat_tool_message(tc.id.as_deref(), &result, &tool))
    }

    /// Execute a responses-format tool call (`{"type":"function_call","call_id","name","arguments"}`)
    /// and return the `function_call_output` item (Bifrost `ExecuteResponsesMCPTool`).
    pub async fn execute_responses_tool(
        &self,
        ctx: &mut Context,
        item: &Value,
    ) -> Result<Value, OgrError> {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| OgrError::bad_request("Tool function name is required"))?;
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .map(String::from);
        let args = match item.get("arguments") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Object(o)) => Some(Value::Object(o.clone()).to_string()),
            _ => None,
        };
        let call = parse_call(name, args.as_deref(), call_id.clone())?;
        let tool = call.tool.clone();
        let result = self.execute_tool(ctx, call).await?;
        Ok(tools::responses_tool_message(
            call_id.as_deref(),
            &result,
            &tool,
        ))
    }

    // ------------------------------------------------------------ management

    /// Register, connect and persist a new client. A client that cannot connect
    /// is not saved (Bifrost rolls back a failed create).
    pub async fn add_client(&self, mut cfg: McpClientConfig) -> Result<(), ManageError> {
        cfg.normalize();
        cfg.validate().map_err(ManageError::bad_request)?;
        self.check_unique(&cfg, None)?;
        let entry = ClientEntry::new(cfg.clone(), self.oauth.clone());
        if !cfg.disabled {
            spawn_worker(&entry, self.settings.clone());
            if let Err(e) = entry.connect(&self.settings()).await
                && entry.inner.read().unwrap().state != ConnectionState::PendingVerification
            {
                entry.disconnect().await;
                return Err(ManageError::new(
                    500,
                    format!("Failed to connect MCP client: {e}"),
                ));
            }
        }
        if let Some(store) = &self.store
            && let Err(e) = store.upsert(&cfg).await
        {
            entry.disconnect().await;
            return Err(ManageError::store(e));
        }
        self.clients.write().unwrap().push(entry);
        Ok(())
    }

    fn check_unique(&self, cfg: &McpClientConfig, except: Option<&str>) -> Result<(), ManageError> {
        if self
            .vmcps
            .read()
            .unwrap()
            .iter()
            .any(|v| !cfg.endpoint_slug.is_empty() && v.endpoint_slug == cfg.endpoint_slug)
        {
            return Err(ManageError::new(
                409,
                format!(
                    "MCP client with endpoint_slug '{}' already exists",
                    cfg.endpoint_slug
                ),
            ));
        }
        for s in self.list_clients() {
            if Some(s.config.id.as_str()) == except {
                continue;
            }
            if s.config.id == cfg.id {
                return Err(ManageError::new(
                    409,
                    format!("MCP client with id '{}' already exists", cfg.id),
                ));
            }
            if s.config.name == cfg.name {
                return Err(ManageError::new(
                    409,
                    format!("MCP client with name '{}' already exists", cfg.name),
                ));
            }
            if !cfg.endpoint_slug.is_empty() && s.config.endpoint_slug == cfg.endpoint_slug {
                return Err(ManageError::new(
                    409,
                    format!(
                        "MCP client with endpoint_slug '{}' already exists",
                        cfg.endpoint_slug
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Apply a Bifrost `MCPClientUpdateRequest` (JSON). Omitted fields keep
    /// their values. Returns a human-readable status message.
    pub async fn update_client(&self, id: &str, patch: &Value) -> Result<String, ManageError> {
        let entry = self.entry(id).ok_or_else(ManageError::not_found)?;
        let old = entry.config();
        let mut cfg = old.clone();
        apply_update(&mut cfg, patch).map_err(ManageError::bad_request)?;
        cfg.normalize();
        cfg.validate().map_err(ManageError::bad_request)?;
        self.check_unique(&cfg, Some(id))?;
        if let Some(store) = &self.store {
            store.upsert(&cfg).await.map_err(ManageError::store)?;
        }
        entry.inner.write().unwrap().config = cfg.clone();

        let connection_changed = old.connection_string != cfg.connection_string
            || old.stdio_config != cfg.stdio_config
            || old.headers != cfg.headers
            || old.client_credentials != cfg.client_credentials
            || old.extra.get("tls_config") != cfg.extra.get("tls_config")
            || old.extra.get("openapi_config") != cfg.extra.get("openapi_config");
        let mut message = "MCP client updated successfully".to_string();
        if cfg.disabled && !old.disabled {
            entry.disconnect().await;
            let mut i = entry.inner.write().unwrap();
            i.state = ConnectionState::Disabled;
            i.last_failure = None;
        } else if !cfg.disabled && (old.disabled || connection_changed) {
            spawn_worker(&entry, self.settings.clone());
            if let Err(e) = entry.connect(&self.settings()).await {
                message = format!(
                    "MCP client updated successfully. However, establishing the connection failed: {e}. The connection checker will keep retrying automatically."
                );
            }
        }
        Ok(message)
    }

    pub async fn remove_client(&self, id: &str) -> Result<(), ManageError> {
        let entry = self.entry(id).ok_or_else(ManageError::not_found)?;
        if let Some(store) = &self.store {
            store.delete(id).await.map_err(ManageError::store)?;
        }
        self.clients.write().unwrap().retain(|e| e.id() != id);
        entry.disconnect().await;
        self.forget_client_credentials(&entry.config()).await;
        Ok(())
    }

    pub async fn reconnect_client(&self, id: &str) -> Result<(), ManageError> {
        let entry = self.entry(id).ok_or_else(ManageError::not_found)?;
        if entry.config().disabled {
            return Err(ManageError::bad_request(
                "cannot reconnect a disabled MCP client: enable the client first",
            ));
        }
        if entry.worker.lock().unwrap().is_none() {
            spawn_worker(&entry, self.settings.clone());
        }
        entry
            .connect(&self.settings())
            .await
            .map_err(|e| ManageError::new(500, format!("Failed to reconnect MCP client: {e}")))
    }

    /// Re-discover tools now. Returns the tool count.
    pub async fn refresh_client_tools(&self, id: &str) -> Result<usize, ManageError> {
        let entry = self.entry(id).ok_or_else(ManageError::not_found)?;
        if entry.config().disabled {
            return Err(ManageError::bad_request(
                "cannot refresh the tools of a disabled MCP client: enable the client first",
            ));
        }
        if entry.session().is_none() {
            entry.connect(&self.settings()).await.map_err(|e| {
                ManageError::new(500, format!("Failed to refresh MCP client tools: {e}"))
            })?;
            return Ok(entry.inner.read().unwrap().tools.len());
        }
        entry
            .refresh_tools()
            .await
            .map_err(|e| ManageError::new(500, format!("Failed to refresh MCP client tools: {e}")))
    }

    /// Close every connection (shutdown).
    pub async fn shutdown(&self) {
        let all: Vec<_> = self.clients.read().unwrap().clone();
        for e in all {
            e.disconnect().await;
        }
    }
}

fn parse_call(
    name: &str,
    args: Option<&str>,
    call_id: Option<String>,
) -> Result<McpToolCall, OgrError> {
    let (client, tool) = tools::split_tool_name(name).ok_or_else(|| {
        OgrError::bad_request(format!(
            "invalid MCP tool name '{name}': expected '<client>-<tool>'"
        ))
    })?;
    let arguments = tools::parse_arguments(args).map_err(OgrError::bad_request)?;
    Ok(McpToolCall {
        client: client.to_string(),
        tool: tool.to_string(),
        arguments,
        call_id,
    })
}

/// The OAuth config id an OAuth client is bound to.
pub fn oauth_config_id(cfg: &McpClientConfig) -> Option<String> {
    cfg.extra
        .get("oauth_config_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn bearer(cfg: &McpClientConfig, token: &str) -> McpClientConfig {
    with_headers(cfg, &[("Authorization".into(), format!("Bearer {token}"))])
}

/// Copy of `cfg` with extra headers (replacing same-named ones, case-insensitively).
pub fn with_headers(cfg: &McpClientConfig, extra: &[(String, String)]) -> McpClientConfig {
    let mut c = cfg.clone();
    let h = c.headers.get_or_insert_with(Default::default);
    for (k, v) in extra {
        h.retain(|name, _| !name.eq_ignore_ascii_case(k));
        h.insert(
            k.clone(),
            SecretVar {
                value: v.clone(),
                reference: String::new(),
            },
        );
    }
    c
}

/// The per-user identity of a request: its virtual key, else its MCP session id.
pub fn caller_identity(ctx: &Context) -> Option<(String, String)> {
    if let Some(vk) = &ctx.virtual_key_id {
        return Some(("vk".into(), vk.clone()));
    }
    ctx.header("x-ogr-mcp-session-id")
        .or_else(|| ctx.header("mcp-session-id"))
        .filter(|s| !s.is_empty())
        .map(|s| ("session".into(), s.to_string()))
}

/// The virtual key's `mcp_configs` entries that name `cfg` (by
/// `mcp_client_name`, `mcp_client_id`, or a rendered `mcp_client` object).
fn vk_entries_for<'a>(access: &'a Value, cfg: &McpClientConfig) -> Vec<&'a Value> {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    access
        .get("mcp_configs")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|e| {
                    s(e.get("mcp_client_name")).is_some_and(|n| n == cfg.name)
                        || s(e.get("mcp_client_id")).is_some_and(|n| n == cfg.id)
                        || s(e.pointer("/mcp_client/name")).is_some_and(|n| n == cfg.name)
                        || s(e.pointer("/mcp_client/client_id")).is_some_and(|n| n == cfg.id)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `tools_to_execute` of a virtual key MCP entry (absent = none).
fn entry_tools(e: &Value) -> Vec<String> {
    e.get("tools_to_execute")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Include lists from governance (`ctx.values`) and from request headers.
fn include_lists(ctx: &Context, value_key: &str, header: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    if let Some(Value::Array(a)) = ctx.values.get(value_key) {
        out.push(
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
        );
    }
    if let Some(h) = ctx.header(header) {
        out.push(
            h.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
        );
    }
    out
}

/// Merge an `openapi_config` patch onto the stored block: omitted fields keep
/// their value, a redacted credential keeps the stored secret, an empty
/// `base_url` / `spec_url` removes it, `security_credentials` replaces the set.
/// A new `spec` re-stamps the document metadata.
fn merge_openapi_config(cfg: &mut McpClientConfig, patch: &Value) -> Result<(), String> {
    use crate::openapi::{OpenApi, OpenApiConfig, OpenApiCredential, parse_document};
    let p = patch
        .as_object()
        .ok_or("Invalid openapi_config: expected an object")?;
    let mut cur = OpenApiConfig::from_client(cfg).unwrap_or_default();
    let str_field = |k: &str| p.get(k).map(|v| v.as_str().unwrap_or("").to_string());
    if let Some(s) = str_field("spec").filter(|s| !s.trim().is_empty()) {
        cur.spec = Some(s);
    }
    if let Some(s) = str_field("spec_url") {
        cur.spec_url = Some(s).filter(|s| !s.is_empty());
    }
    if let Some(s) = str_field("base_url") {
        cur.base_url = Some(s).filter(|s| !s.is_empty());
    }
    if let Some(b) = p.get("include_deprecated").and_then(Value::as_bool) {
        cur.include_deprecated = b;
    }
    if let Some(n) = p.get("max_response_bytes").and_then(Value::as_u64) {
        cur.max_response_bytes = Some(n as usize).filter(|n| *n > 0);
    }
    if let Some(c) = p.get("security_credentials") {
        let new: std::collections::BTreeMap<String, OpenApiCredential> =
            serde_json::from_value(c.clone())
                .map_err(|e| format!("Invalid openapi_config.security_credentials: {e}"))?;
        let old = std::mem::take(&mut cur.security_credentials);
        for (name, mut cred) in new {
            if let Some(prev) = old.get(&name) {
                let keep = |n: &mut Option<SecretVar>, o: &Option<SecretVar>| {
                    if n.as_ref().is_some_and(SecretVar::is_redacted) {
                        *n = o.clone();
                    }
                };
                keep(&mut cred.value, &prev.value);
                keep(&mut cred.username, &prev.username);
                keep(&mut cred.password, &prev.password);
            }
            cur.security_credentials.insert(name, cred);
        }
    }
    if let Some(text) = cur.spec.clone() {
        let doc = parse_document(&text)?;
        let api = OpenApi::build(
            &doc,
            cur.spec_url.as_deref(),
            cur.base_url.as_deref(),
            cur.include_deprecated,
            Some(&cfg.name),
        )?;
        cur.stamp_metadata(&text, &api);
    }
    cfg.extra.insert(
        "openapi_config".into(),
        serde_json::to_value(cur).map_err(|e| e.to_string())?,
    );
    Ok(())
}

/// Merge an update request into a config. Mirrors Bifrost's
/// `MCPClientUpdateRequest`; numbers for `tool_sync_interval` are minutes and
/// for `tool_execution_timeout` seconds. Redacted header values keep the
/// stored secret. `connection_string` / `stdio_config` are accepted as an
/// extension (Bifrost requires delete + recreate to change the target).
fn apply_update(cfg: &mut McpClientConfig, patch: &Value) -> Result<(), String> {
    let p = patch
        .as_object()
        .ok_or_else(|| "Invalid request payload".to_string())?;
    fn de<T: serde::de::DeserializeOwned>(field: &str, v: &Value) -> Result<T, String> {
        serde_json::from_value(v.clone()).map_err(|e| format!("Invalid {field}: {e}"))
    }
    for (k, v) in p {
        if v.is_null() && !matches!(k.as_str(), "prompts_to_expose" | "resources_to_expose") {
            continue;
        }
        match k.as_str() {
            "name" => cfg.name = de(k, v)?,
            "disabled" => cfg.disabled = de(k, v)?,
            "allow_by_default" => cfg.allow_by_default = de(k, v)?,
            "allow_on_all_virtual_keys" if !p.contains_key("allow_by_default") => {
                cfg.allow_by_default = de(k, v)?
            }
            "is_code_mode_client" => cfg.is_code_mode_client = de(k, v)?,
            "is_ping_available" => cfg.is_ping_available = Some(de(k, v)?),
            "tools_to_execute" => cfg.tools_to_execute = Some(de(k, v)?),
            "tools_to_auto_execute" => cfg.tools_to_auto_execute = Some(de(k, v)?),
            "prompts_to_expose" => cfg.prompts_to_expose = de(k, v)?,
            "resources_to_expose" => cfg.resources_to_expose = de(k, v)?,
            "allowed_extra_headers" => cfg.allowed_extra_headers = Some(de(k, v)?),
            "tool_pricing" => cfg.tool_pricing = Some(de(k, v)?),
            "tool_sync_interval" => {
                let d = duration_from_json(v, Duration::from_secs(60)).ok_or_else(|| {
                    "Invalid tool_sync_interval: expected minutes or a duration string".to_string()
                })?;
                cfg.tool_sync_interval = Some(d).filter(|d| !d.is_zero());
            }
            "tool_execution_timeout" => {
                let d = duration_from_json(v, Duration::from_secs(1)).ok_or_else(|| {
                    "Invalid tool_execution_timeout: expected seconds or a duration string"
                        .to_string()
                })?;
                cfg.tool_execution_timeout = Some(d).filter(|d| !d.is_zero());
            }
            "headers" => {
                let new: std::collections::BTreeMap<String, SecretVar> = de(k, v)?;
                let old = cfg.headers.clone().unwrap_or_default();
                let merged = new
                    .into_iter()
                    .map(|(name, val)| {
                        if val.is_redacted()
                            && let Some(prev) = old.get(&name)
                        {
                            return (name, prev.clone());
                        }
                        (name, val)
                    })
                    .collect();
                cfg.headers = Some(merged);
            }
            "connection_string" => {
                let s: SecretVar = de(k, v)?;
                if !s.is_redacted() {
                    cfg.connection_string = Some(s);
                }
            }
            "client_credentials" => {
                let new: ClientCredentials = de(k, v)?;
                let old = cfg.client_credentials.take().unwrap_or_default();
                cfg.client_credentials = Some(old.updated(new));
            }
            "stdio_config" => cfg.stdio_config = Some(de::<StdioConfig>(k, v)?),
            "openapi_config" => merge_openapi_config(cfg, v)?,
            "connection_type" => {
                let t: ConnectionType = de(k, v)?;
                if t != cfg.connection_type {
                    return Err(
                        "connection_type cannot be changed; delete and recreate the client".into(),
                    );
                }
            }
            "auth_type" => {
                let t: String = de(k, v)?;
                if !t.is_empty() && t != cfg.auth_type {
                    return Err(
                        "auth_type cannot be changed; delete and recreate the client".into(),
                    );
                }
            }
            // Governance-owned (virtual key assignments): accepted and ignored here.
            "vk_configs" | "client_id" | "endpoint_slug" => {}
            "max_protocol_version"
            | "max_instructions_length"
            | "tls_config"
            | "needs_session_stickiness"
            | "per_user_header_keys"
            | "oauth_config_id" => {
                cfg.extra.insert(k.clone(), v.clone());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Convert a create request body to a config. Numeric `tool_sync_interval` is
/// minutes on the API (Bifrost `MCPSyncInterval`); config.json/DB use nanoseconds.
pub fn config_from_create_request(body: &Value) -> Result<McpClientConfig, String> {
    let mut body = body.clone();
    if let Some(obj) = body.as_object_mut() {
        if let Some(n) = obj.get("tool_sync_interval").and_then(Value::as_f64) {
            obj.insert("tool_sync_interval".into(), Value::from((n * 60e9) as u64));
        }
        // Fields that only exist on the request.
        for k in ["oauth_config", "user_headers", "vk_configs"] {
            obj.remove(k);
        }
    }
    let cfg: McpClientConfig =
        serde_json::from_value(body).map_err(|e| format!("Invalid request payload: {e}"))?;
    Ok(cfg)
}
