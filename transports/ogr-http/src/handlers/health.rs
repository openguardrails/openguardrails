use axum::{Json, Router, extract::State, routing::get};
use serde_json::{Value, json};

use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new().route("/health", get(health))
}

async fn health(State(state): State<SharedState>) -> Json<Value> {
    let db_ok = ogr_framework::db::sqlx::query("SELECT 1")
        .execute(&state.db)
        .await
        .is_ok();
    let mut v = if db_ok {
        json!({ "status": "ok" })
    } else {
        json!({ "status": "degraded", "errors": ["config store not available"] })
    };
    if let Some(c) = state.cluster.get() {
        v["cluster_health"] = json!(c.health());
        v["node_id"] = json!(c.node_id());
    }
    Json(v)
}
