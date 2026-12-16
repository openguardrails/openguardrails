use std::sync::Arc;

use anyhow::Context as _;
use axum::Router;
use axum::serve::ListenerExt as _;
use ogr_core::Engine;
use ogr_framework::{appdir, config::ConfigFile, configstore::ConfigStore, db};
use tower_http::trace::TraceLayer;

use crate::state::{AppState, SharedState};
use crate::{Args, handlers, ui};

pub async fn run(args: Args) -> anyhow::Result<()> {
    let app_dir = appdir::resolve(Some(&args.app_dir));
    std::fs::create_dir_all(&app_dir)
        .with_context(|| format!("creating app dir {}", app_dir.display()))?;
    let config = ConfigFile::load(&app_dir)?;
    match &config {
        Some(c) => tracing::info!(path = %c.path.display(), "loaded config"),
        None => {
            tracing::info!(app_dir = %app_dir.display(), "no config.json, starting with zero config")
        }
    }

    let base_path = normalize_base_path(
        args.base_path
            .as_deref()
            .or_else(|| config.as_ref().and_then(|c| c.base_path())),
    );

    let db = db::open(&app_dir.join("config.db"))
        .await
        .context("opening config store")?;

    let engine = Arc::new(Engine::default());
    let store = ConfigStore::new(db.clone())
        .await
        .context("initializing config store")?;
    let governance = ogr_governance::Governance::new(store.clone())
        .await
        .context("initializing governance")?;
    let catalog = ogr_modelcatalog::ModelCatalog::new(Some(store.clone()), Some(app_dir.clone()));
    let state: SharedState = Arc::new(AppState {
        catalog,
        app_dir: app_dir.clone(),
        config,
        mcp: Arc::new(ogr_mcp::McpManager::new(engine.clone(), Some(db.clone()))),
        guardrails: ogr_guardrails_gateway::GuardrailService::new(db.clone()),
        relays: ogr_relays::RelayService::new(db.clone()),
        webhooks: ogr_webhooks::WebhookService::new(db.clone()),
        async_jobs: ogr_webhooks::AsyncJobs::new(db.clone()),
        edge: ogr_edge_control::EdgeService::new(db.clone()),
        sandboxes: Default::default(),
        rss: handlers::rss::RssService::new(db.clone()),
        db,
        engine: engine.clone(),
        observability: Default::default(),
        plugins: crate::plugins::PluginManager::new(engine.clone(), store.clone()),
        store,
        governance,
        agents: Default::default(),
        adaptive: Default::default(),
        cluster: Default::default(),
        responses: Default::default(),
    });
    bootstrap(&state).await?;
    handlers::responses::spawn_purge(state.clone());

    let app = router(state.clone());
    // Clustering runs writes forwarded by peers through `app`.
    crate::cluster::start(&state, app.clone())
        .await
        .context("starting cluster")?;
    let app = match &base_path {
        Some(p) => Router::new().nest(p, app),
        None => app,
    };

    let addr = format!("{}:{}", args.host, args.port);
    // TCP_NODELAY: axum 0.8 no longer sets it. Without it, Nagle holds the first
    // SSE frame behind the unacked response headers until the client's delayed
    // ACK (~40 ms on Linux), inflating time-to-first-token on every stream.
    let listener = bind(&addr)
        .await
        .with_context(|| format!("binding {addr}"))?
        .tap_io(|tcp| {
            if let Err(err) = tcp.set_nodelay(true) {
                tracing::trace!(%err, "failed to set TCP_NODELAY");
            }
        });
    tracing::info!(%addr, base_path = base_path.as_deref().unwrap_or("/"), "ogr gateway listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    if let Some(c) = state.cluster.get() {
        c.shutdown(true).await;
    }
    Ok(())
}

/// Accept-queue length. tokio's `TcpListener::bind` fixes it at 1024; a burst
/// of new connections (a thousand clients arriving at once) then overflows it
/// while the accept loop shares the workers with in-flight streams, and every
/// dropped SYN costs that client a 1 s retransmit. The kernel caps the value
/// at `net.core.somaxconn` (4096 by default on current Linux, as Go servers use).
const LISTEN_BACKLOG: u32 = 4096;

/// Bind like `TcpListener::bind` (first resolved address that works), with
/// [`LISTEN_BACKLOG`].
async fn bind(addr: &str) -> std::io::Result<tokio::net::TcpListener> {
    let mut last_err = None;
    for sa in tokio::net::lookup_host(addr).await? {
        let socket = if sa.is_ipv4() {
            tokio::net::TcpSocket::new_v4()?
        } else {
            tokio::net::TcpSocket::new_v6()?
        };
        // As std/tokio's bind does on Unix: allow a quick restart over TIME_WAIT.
        #[cfg(unix)]
        socket.set_reuseaddr(true)?;
        match socket.bind(sa).and_then(|()| socket.listen(LISTEN_BACKLOG)) {
            Ok(l) => return Ok(l),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "address resolved to nothing",
        )
    }))
}

#[cfg(test)]
mod bind_tests {
    #[tokio::test]
    async fn binds_with_hostname_and_accepts() {
        let l = super::bind("localhost:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (c, a) = tokio::join!(tokio::net::TcpStream::connect(addr), l.accept());
        assert!(c.is_ok() && a.is_ok());
    }
}

/// Initialize subsystems in order: schemas, config.json bootstrap, engine wiring.
/// Each subsystem adds one call in its slot. Plugin registration order is the
/// pre-hook order (post-hooks run in reverse): logging → governance →
/// prompts → guardrails → semantic_cache → compat → mocker → JSON parser → MCP tools.
/// Logging is first so its post-hook runs last: it sees
/// the final (guardrailed) output, and requests denied by later plugins are
/// still logged with their guardrail results.
async fn bootstrap(state: &SharedState) -> anyhow::Result<()> {
    // 0. logging plugin (logstore, metrics, OTel)
    let obs = ogr_logging::Observability::init(
        &state.app_dir,
        ogr_logging::LoggingConfig::from_json(state.config.as_ref().map(|c| &c.raw)),
    )
    .await
    .context("opening log store")?;
    obs.register(&state.engine);
    state.observability.set(obs);
    // 1. configstore + providers (loads providers into the engine)
    if let Some(cfg) = &state.config
        && let Some(report) = state
            .store
            .seed_if_empty(&cfg.raw)
            .await
            .context("seeding config store from config.json")?
    {
        tracing::info!(?report, "seeded config store from config.json");
    }
    // Ngila-Judge answers routing and guardrails by default: its provider is
    // always there, with or without a key yet.
    if state
        .store
        .ensure_ngila_provider()
        .await
        .context("adding the Ngila provider")?
    {
        tracing::info!("added the built-in Ngila provider (key: env.NGILA_API_KEY)");
    }
    handlers::providers::reload_providers(state)
        .await
        .context("loading providers")?;
    // 2. governance plugin (system roles + config.json org first)
    crate::adaptive_routing::bootstrap(state).await;
    handlers::rbac::bootstrap(state)
        .await
        .context("bootstrapping roles and organization")?;
    crate::handlers::projects::bootstrap(state).await;
    state
        .governance
        .reload()
        .await
        .context("loading governance")?;
    state
        .governance
        .spawn_flusher(std::time::Duration::from_secs(10));
    // 2a. model catalog (pricing, datasheet overrides) → governance cost; routing
    state
        .catalog
        .load()
        .await
        .context("loading model catalog")?;
    state.catalog.spawn_sync_loop();
    state.governance.set_catalog(state.catalog.clone());
    state.governance.set_engine(Arc::downgrade(&state.engine));
    state.engine.add_plugin(state.governance.clone());
    // 2a'. catalog resolver + session affinity (after governance picked the route)
    state
        .engine
        .add_plugin(ogr_governance::affinity::RoutingPlugin::new(
            Arc::downgrade(&state.engine),
            state.catalog.clone(),
        ));
    // 2c. skills repository (+ skills_registry reconciliation from config.json)
    handlers::skills::bootstrap(state)
        .await
        .context("initializing skills repository")?;
    // Only authenticated dashboard operators can review live calls.
    let auth_store = state.store.clone();
    state
        .guardrails
        .approvals
        .set_access(move || auth_store.auth_config().is_some_and(|a| a.is_enabled));
    // 3. guardrails plugin (LLM + MCP)
    state
        .guardrails
        .bootstrap(state.config.as_ref().map(|c| &c.raw), &state.engine)
        .await
        .context("loading guardrails")?;
    // 3a. guardrails and signals share the System-1 model and calls
    wire_system_one(state);
    // 4. MCP clients
    state
        .mcp
        .bootstrap(state.config.as_ref().and_then(|c| c.raw.get("mcp")))
        .await
        .context("loading MCP clients")?;
    state
        .engine
        .add_plugin(Arc::new(ogr_mcp::McpToolsPlugin::new(Arc::downgrade(
            &state.mcp,
        ))));
    // 4a. the answer side (escalation, response-stage signals): last, so its
    //     post-hook runs first and the others see the served answer.
    let looper = ogr_looper::Looper::new(state.governance.clone());
    looper.set_engine(Arc::downgrade(&state.engine));
    state.engine.add_plugin(looper);
    // 5. relays (+ relay logs) and their governance hook
    handlers::relays::bootstrap(state)
        .await
        .context("loading relays")?;
    // 6. webhooks, async inference jobs, news feeds
    handlers::webhooks::bootstrap(state)
        .await
        .context("loading webhooks")?;
    handlers::async_inference::bootstrap(state)
        .await
        .context("starting async inference")?;
    handlers::rss::bootstrap(state)
        .await
        .context("loading news feeds")?;
    handlers::sandboxes::bootstrap(state).await?;
    // 6a. edge control plane (devices, policy, CA)
    handlers::edge::bootstrap(state)
        .await
        .context("initializing edge control plane")?;
    // 5. Agent Gateway (A2A registrations, push relay, agent logs)
    handlers::agents::bootstrap(state)
        .await
        .context("loading agent gateway")?;
    // 5. managed plugins (vector store, semantic_cache, compat, mocker, JSON parser),
    //    spliced in before the MCP tools plugin.
    state
        .plugins
        .bootstrap(state.config.as_ref().map(|c| &c.raw))
        .await
        .context("loading plugins")?;
    Ok(())
}

/// `system-one` guardrails without a model use the gateway's System-1 model,
/// and the signals stage asks the input guardrails' questions on its call.
pub(crate) fn wire_system_one(state: &AppState) {
    let store = state.store.clone();
    state
        .guardrails
        .engine()
        .set_system_one_model(Arc::new(move || {
            ogr_governance::signals::system_one_model(&store.client_config())
        }));
    state.governance.set_question_planner(Arc::new(
        ogr_guardrails_gateway::plugin::InputPlanner::new(state.guardrails.engine().clone()),
    ));
}

pub fn router(state: SharedState) -> Router {
    let store = state.store.clone();
    state
        .mcp
        .set_client_config_source(move || store.client_config());
    handlers::routes()
        .fallback(ui::serve)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            handlers::session::auth_middleware,
        ))
        // Clustering: config writes go to the leader (a no-op otherwise).
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::cluster::forward::middleware,
        ))
        .with_state(state)
        .layer(TraceLayer::new_for_http())
}

/// `None` and `"/"` mean the domain root; otherwise ensure a leading and no trailing slash.
fn normalize_base_path(p: Option<&str>) -> Option<String> {
    let p = p?.trim().trim_end_matches('/');
    if p.is_empty() {
        return None;
    }
    Some(if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/{p}")
    })
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::normalize_base_path;

    #[test]
    fn base_path_normalization() {
        assert_eq!(normalize_base_path(None), None);
        assert_eq!(normalize_base_path(Some("/")), None);
        assert_eq!(normalize_base_path(Some("ogr/")), Some("/ogr".into()));
        assert_eq!(normalize_base_path(Some("/a/b")), Some("/a/b".into()));
    }
}
