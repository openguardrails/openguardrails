use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use ogr_core::Engine;
use ogr_framework::config::ConfigFile;
use ogr_framework::db::SqlitePool;

/// Shared state for all HTTP handlers.
///
/// Subsystems add their own fields here (keep one field per subsystem so
/// parallel work merges cleanly).
pub struct AppState {
    pub app_dir: PathBuf,
    /// `config.json` as loaded at startup (bootstrap source; the DB is the live source).
    pub config: Option<ConfigFile>,
    /// Config store database (`<app_dir>/config.db`).
    pub db: SqlitePool,
    /// Inference engine: providers + plugin pipeline.
    pub engine: Arc<Engine>,
    /// MCP client manager + gateway (`ogr-mcp`).
    pub mcp: Arc<ogr_mcp::McpManager>,
    /// Guardrails engine, persistence and approvals (`ogr-guardrails`).
    pub guardrails: Arc<ogr_guardrails_gateway::GuardrailService>,
    /// Request logs, metrics, traces and the live-update websocket hub.
    pub observability: ObservabilityState,
    /// Config store: providers, keys, client/auth config, governance entities.
    pub store: Arc<ogr_framework::configstore::ConfigStore>,
    /// Governance plugin (virtual keys, budgets, rate limits); also registered on the engine.
    pub governance: Arc<ogr_governance::Governance>,
    /// Relays (`/relay/{name}/…` passthrough) and Relay Logs (`ogr-relays`).
    pub relays: Arc<ogr_relays::RelayService>,
    /// Webhook endpoints and signed deliveries (`ogr-webhooks`).
    pub webhooks: Arc<ogr_webhooks::WebhookService>,
    /// Edge control plane: devices, policy, CA (`ogr-edge-control`).
    pub edge: Arc<ogr_edge_control::EdgeService>,
    pub sandboxes: crate::handlers::sandboxes::Manager,
    /// Async inference job store (`/v1/async/*`).
    pub async_jobs: Arc<ogr_webhooks::AsyncJobs>,
    /// News (RSS) feeds behind the Console's news panel.
    pub rss: Arc<crate::handlers::rss::RssService>,
    /// Agent Gateway (A2A) runtime, created on first use (`ogr-a2a`).
    pub agents: crate::handlers::agents::AgentsState,
    /// Runtime plugin management (semantic cache, compat, mocker, JSON parser) + vector store.
    pub plugins: Arc<crate::plugins::PluginManager>,
    /// Model catalog: datasheet, datasheet overrides, pricing and cost.
    pub catalog: Arc<ogr_modelcatalog::ModelCatalog>,
    /// Adaptive routing: provider/key health, held keys, incidents.
    pub adaptive: Arc<crate::adaptive_routing::AdaptiveRouting>,
    /// Clustering, when this node runs in a cluster.
    pub cluster: crate::cluster::ClusterSlot,
    /// Responses store (local `previous_response_id`), opened on first use.
    pub responses: crate::handlers::responses::ResponsesSlot,
}

/// Observability handles. The log store/metrics are set once in bootstrap
/// slot 5; the websocket hub exists from startup so any subsystem can
/// broadcast `store_update` events.
#[derive(Default)]
pub struct ObservabilityState {
    inner: OnceLock<Arc<ogr_logging::Observability>>,
    pub ws: crate::handlers::ws::Hub,
}

impl ObservabilityState {
    pub fn get(&self) -> Option<&Arc<ogr_logging::Observability>> {
        self.inner.get()
    }

    pub fn set(&self, o: Arc<ogr_logging::Observability>) {
        let _ = self.inner.set(o);
    }
}

/// Minimal state for handler tests, with an optional log store.
#[cfg(test)]
pub async fn test_state(logs: Option<ogr_framework::logstore::LogStore>) -> SharedState {
    let db = ogr_framework::db::open_memory().await.unwrap();
    let engine = Arc::new(Engine::default());
    let store = ogr_framework::configstore::ConfigStore::new(db.clone())
        .await
        .unwrap();
    let governance = ogr_governance::Governance::new(store.clone())
        .await
        .unwrap();
    let catalog = ogr_modelcatalog::ModelCatalog::new(Some(store.clone()), None);
    governance.set_catalog(catalog.clone());
    let state = Arc::new(AppState {
        catalog,
        app_dir: std::env::temp_dir(),
        config: None,
        guardrails: ogr_guardrails_gateway::GuardrailService::new(db.clone()),
        mcp: Arc::new(ogr_mcp::McpManager::new(engine.clone(), Some(db.clone()))),
        relays: ogr_relays::RelayService::new(db.clone()),
        webhooks: ogr_webhooks::WebhookService::new(db.clone()),
        async_jobs: ogr_webhooks::AsyncJobs::new(db.clone()),
        edge: ogr_edge_control::EdgeService::new(db.clone()),
        sandboxes: Default::default(),
        rss: crate::handlers::rss::RssService::new(db.clone()),
        db,
        engine: engine.clone(),
        observability: ObservabilityState::default(),
        plugins: crate::plugins::PluginManager::new(engine.clone(), store.clone()),
        store,
        governance,
        agents: Default::default(),
        adaptive: Default::default(),
        cluster: Default::default(),
        responses: Default::default(),
    });
    state
        .observability
        .set(Arc::new(ogr_logging::Observability::with_store(
            logs,
            ogr_logging::LoggingConfig::default(),
        )));
    state
}

pub type SharedState = Arc<AppState>;
