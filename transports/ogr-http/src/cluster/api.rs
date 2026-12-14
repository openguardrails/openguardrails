//! Cluster management API: status (health), topology, diagnostics and the
//! effective config. RBAC resource `Cluster`.

use axum::Router;
use axum::extract::State;
use axum::routing::get;
use serde_json::{Value, json};

use super::config::{ClusterConfig, DISCOVERY_TYPES, PHASE2_DISCOVERY};
use crate::handlers::config::{ApiResult, err, ok};
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/cluster/status", get(status))
        .route("/api/cluster/nodes", get(nodes))
        .route(
            "/api/cluster/diagnostics",
            get(diagnostics).post(run_diagnostics),
        )
        .route("/api/cluster/config", get(config))
}

fn standalone(state: &SharedState) -> Value {
    let configured = ClusterConfig::from_json(state.config.as_ref().map(|c| &c.raw))
        .ok()
        .flatten()
        .is_some_and(|c| c.enabled);
    let reason = if configured {
        "clustering is starting"
    } else {
        "clustering is not configured (cluster_config.enabled in config.json)"
    };
    json!({
        "enabled": false,
        "configured": configured,
        "mode": "standalone",
        "cluster_health": "STANDALONE",
        "members": 1,
        "healthy_members": 1,
        "reason": reason,
    })
}

/// `GET /api/cluster/status`: health summary of this node's view.
async fn status(State(state): State<SharedState>) -> ApiResult {
    ok(match state.cluster.get() {
        Some(c) => c.status_json(),
        None => standalone(&state),
    })
}

/// `GET /api/cluster/nodes`: every known node and its state.
async fn nodes(State(state): State<SharedState>) -> ApiResult {
    ok(match state.cluster.get() {
        Some(c) => {
            let mut v = c.nodes_json();
            v["status"] = c.status_json();
            v
        }
        None => json!({"nodes": [], "seeds": [], "status": standalone(&state)}),
    })
}

/// `GET /api/cluster/diagnostics`: replication, usage sharing, discovery,
/// leader tasks, recent events and the last probe.
async fn diagnostics(State(state): State<SharedState>) -> ApiResult {
    ok(match state.cluster.get() {
        Some(c) => c.diagnostics_json().await,
        None => json!({"status": standalone(&state)}),
    })
}

/// `POST /api/cluster/diagnostics`: probe every peer now.
async fn run_diagnostics(State(state): State<SharedState>) -> ApiResult {
    match state.cluster.get() {
        Some(c) => ok(c.run_diagnostics().await),
        None => Err(err(409, "clustering is not running on this node")),
    }
}

/// `GET /api/cluster/config`: the `cluster_config` block (secret redacted)
/// and the values in effect.
async fn config(State(state): State<SharedState>) -> ApiResult {
    let mut v = match state.cluster.get() {
        Some(c) => c.config_json(),
        None => {
            let raw = ClusterConfig::from_json(state.config.as_ref().map(|c| &c.raw))
                .ok()
                .flatten()
                .map(|c| c.redacted());
            json!({"config": raw, "status": standalone(&state)})
        }
    };
    v["supported_discovery"] = json!(DISCOVERY_TYPES);
    v["planned_discovery"] = json!(PHASE2_DISCOVERY);
    ok(v)
}
