//! Semantic cache management (Bifrost `handlers/cache.go`):
//!
//! - `DELETE /api/cache/clear/{cacheId}` — delete one entry (the `cache_id` of
//!   `cache_debug` / `x-ogr-cache-id`). Missing ids succeed.
//! - `DELETE /api/cache/clear-by-key/{cacheKey}` — delete every entry written
//!   under a cache key (URL-encoded), across identities.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::delete,
};
use serde_json::{Value, json};

use super::config::{ApiErr, err};
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/cache/clear/{cacheId}", delete(clear_cache))
        .route(
            "/api/cache/clear-by-key/{cacheKey}",
            delete(clear_cache_by_key),
        )
}

fn not_loaded() -> ApiErr {
    err(400, "semantic_cache plugin is not loaded")
}

async fn clear_cache(
    State(state): State<SharedState>,
    Path(cache_id): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    let cache = state.plugins.semantic_cache().ok_or_else(not_loaded)?;
    if cache_id.is_empty() {
        return Err(err(400, "Invalid cache ID"));
    }
    cache.clear_for_id(&cache_id).await.map_err(|e| {
        tracing::warn!(error = %e, %cache_id, "failed to clear cache entry");
        err(500, "Failed to clear cache")
    })?;
    Ok(Json(json!({ "message": "Cache cleared successfully" })))
}

/// The path extractor already percent-decodes `{cache_key}`.
async fn clear_cache_by_key(
    State(state): State<SharedState>,
    Path(cache_key): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    let cache = state.plugins.semantic_cache().ok_or_else(not_loaded)?;
    cache.clear_for_key(&cache_key).await.map_err(|e| {
        tracing::warn!(error = %e, %cache_key, "failed to clear cache key");
        err(500, "Failed to clear cache")
    })?;
    Ok(Json(json!({ "message": "Cache cleared successfully" })))
}

#[cfg(test)]
#[path = "plugins_tests.rs"]
mod plugins_tests;
