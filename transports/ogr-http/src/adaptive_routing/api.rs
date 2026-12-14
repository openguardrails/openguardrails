//! `/api/adaptive-routing/*` (RBAC resource `AdaptiveRouter`).
//!
//! - `GET|PUT /config`: the settings (`PUT` replaces every setting).
//! - `GET /state`: providers per model and their keys, now.
//! - `GET /holds`, `POST /conditions/clear`: held keys and releasing them.
//! - `GET /dashboard`, `GET /score`: figures and health over time.
//! - `GET /incidents`, `GET /incidents/{id}`.

use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    routing::{get, post},
};
use serde_json::{Value, json};

use super::health::{self, State as Health};
use super::history::ViewQuery;
use super::holds;
use super::settings::Settings;
use crate::handlers::config::{ApiResult, err, ok, parse_object};
use crate::handlers::identity::Caller;
use crate::handlers::org::audit;
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/adaptive-routing/config",
            get(get_config).put(put_config),
        )
        .route("/api/adaptive-routing/state", get(state_view))
        .route("/api/adaptive-routing/holds", get(list_holds))
        .route("/api/adaptive-routing/conditions/clear", post(clear))
        .route("/api/adaptive-routing/dashboard", get(dashboard))
        .route("/api/adaptive-routing/score", get(score))
        .route("/api/adaptive-routing/incidents", get(incidents))
        .route("/api/adaptive-routing/incidents/{id}", get(incident))
}

async fn get_config(State(state): State<SharedState>) -> ApiResult {
    ok(state.adaptive.settings().to_json())
}

async fn put_config(State(state): State<SharedState>, caller: Caller, body: Bytes) -> ApiResult {
    let body = parse_object(&body)?;
    let s = Settings::from_put(&body).map_err(|e| err(400, e))?;
    state
        .adaptive
        .save_settings(&state, s.clone())
        .await
        .map_err(|e| err(500, e))?;
    audit(
        &state,
        &caller,
        "adaptive_routing.config_updated",
        "adaptive_routing",
        "config",
        s.to_json(),
    )
    .await;
    ok(s.to_json())
}

async fn state_view(State(state): State<SharedState>) -> ApiResult {
    let ar = &state.adaptive;
    let reg = state.engine.providers();
    let now = ar.now();
    let routes = ar.routes.load();
    let hm = ar.holds.load();
    let names = ar.history.lock().unwrap().key_names.clone();
    let mut providers = Vec::new();
    let dirs = ar.directions.load();
    let mut pairs: Vec<(&String, &String)> = dirs
        .iter()
        .flat_map(|(p, ms)| ms.keys().map(move |m| (p, m)))
        .collect();
    pairs.sort();
    for (p, m) in pairs {
        let d = &dirs[p][m];
        let mut keys = Vec::new();
        let mut held_keys = 0;
        let serving: Vec<ogr_core::Key> = reg
            .get(p)
            .map(|e| {
                e.config
                    .keys
                    .iter()
                    .filter(|k| k.serves(m))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let weights: Vec<u32> = serving
            .iter()
            .map(|k| {
                if holds::applicable(&hm, p, &k.id, m).is_some() {
                    return 0;
                }
                match routes
                    .get(p)
                    .and_then(|ks| ks.get(&k.id))
                    .and_then(|ms| ms.get(m))
                {
                    Some(r) => r.weight(),
                    None => health::UNMEASURED_WEIGHT,
                }
            })
            .collect();
        let total: u64 = weights.iter().map(|w| *w as u64).sum();
        for (k, w) in serving.iter().zip(&weights) {
            let hold = holds::applicable(&hm, p, &k.id, m);
            if hold.is_some() {
                held_keys += 1;
            }
            let route = routes
                .get(p)
                .and_then(|ks| ks.get(&k.id))
                .and_then(|ms| ms.get(m));
            let calc = route.map(|r| r.calc());
            let st = match (hold, route) {
                (Some(_), _) => Health::Failed,
                (None, Some(r)) => r.state(),
                (None, None) => Health::Unknown,
            };
            keys.push(json!({
                "key_id": k.id,
                "key_name": if k.name.is_empty() { names.get(&(p.clone(), k.id.clone())).cloned().unwrap_or_else(|| k.id.clone()) } else { k.name.clone() },
                "state": st,
                "score": calc.as_ref().map(|c| c.score.score).unwrap_or(100),
                "share": if total == 0 { 0.0 } else { *w as f64 / total as f64 },
                "held": hold.map(|h| h.view(now)),
                "requests": calc.as_ref().map(|c| c.window_ok + c.window_err).unwrap_or(0),
                "errors": calc.as_ref().map(|c| c.window_err).unwrap_or(0),
                "latency_ms": calc.as_ref().map(|c| c.lat_ewma_ms).filter(|l| *l > 0.0),
                "inflight": route.map(|r| r.inflight.load(Relaxed)).unwrap_or(0),
            }));
        }
        providers.push(json!({
            "provider": p,
            "model": m,
            "state": d.state(),
            "score": (d.weight() / 10).min(100),
            "held_keys": held_keys,
            "keys": keys,
        }));
    }
    ok(json!({
        "node": {"id": ar.node.id, "region": ar.node.region},
        "generated_at": now,
        "providers": providers,
        "holds": ar.holds_now().iter().map(|h| h.view(now)).collect::<Vec<_>>(),
    }))
}

async fn list_holds(State(state): State<SharedState>) -> ApiResult {
    let now = state.adaptive.now();
    let mut holds: Vec<Value> = state
        .adaptive
        .holds_now()
        .iter()
        .map(|h| h.view(now))
        .collect();
    holds.sort_by_key(|h| h["since"].as_u64());
    ok(json!({ "holds": holds }))
}

async fn clear(State(state): State<SharedState>, caller: Caller, body: Bytes) -> ApiResult {
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        serde_json::Map::new()
    } else {
        parse_object(&body)?
    };
    let field = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let (provider, key_id, model) = (field("provider"), field("key_id"), field("model"));
    if key_id.is_some() && provider.is_none() {
        return Err(err(400, "provider is required with key_id"));
    }
    if model.is_some() && key_id.is_none() {
        return Err(err(400, "key_id is required with model"));
    }
    let released = state.adaptive.release(
        provider.as_deref(),
        key_id.as_deref(),
        model.as_deref(),
        "released by an operator",
        true,
    );
    audit(
        &state,
        &caller,
        "adaptive_routing.holds_released",
        "adaptive_routing",
        key_id.as_deref().unwrap_or("all"),
        json!({"provider": provider, "key_id": key_id, "model": model, "released": released}),
    )
    .await;
    let message = match released {
        0 => "Nothing was held".to_string(),
        1 => "Released 1 hold".to_string(),
        n => format!("Released {n} holds"),
    };
    ok(json!({ "released": released, "message": message }))
}

fn view_query(state: &SharedState, q: &HashMap<String, String>) -> ViewQuery {
    let ar = &state.adaptive;
    let now = ar.now();
    let retention = ar.settings().history_retention_days * 24 * 3_600_000;
    let num = |k: &str| q.get(k).and_then(|v| v.parse::<u64>().ok());
    let s = |k: &str| q.get(k).filter(|v| !v.is_empty()).cloned();
    let to = num("to").unwrap_or(now).min(now);
    let from = num("from")
        .unwrap_or(to.saturating_sub(3_600_000))
        .max(now.saturating_sub(retention))
        .min(to.saturating_sub(1));
    ViewQuery {
        from,
        to,
        buckets: num("buckets").unwrap_or(60),
        provider: s("provider"),
        model: s("model"),
        held_only: q.get("held_only").is_some_and(|v| v == "true" || v == "1"),
        status: s("status"),
        reason: s("reason"),
        scope: s("scope"),
        worst_state: s("worst_state"),
        q: s("q"),
        sort: s("sort"),
    }
}

async fn dashboard(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let vq = view_query(&state, &q);
    let v = state
        .adaptive
        .history
        .lock()
        .unwrap()
        .dashboard(&state.adaptive, &vq);
    ok(v)
}

async fn score(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let vq = view_query(&state, &q);
    let (Some(p), Some(m)) = (vq.provider.clone(), vq.model.clone()) else {
        return Err(err(400, "provider and model are required"));
    };
    let key = q.get("key_id").filter(|k| !k.is_empty()).cloned();
    let v = state
        .adaptive
        .history
        .lock()
        .unwrap()
        .score(&(p, m, key), vq.from, vq.to);
    ok(v)
}

async fn incidents(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let mut vq = view_query(&state, &q);
    if !q.contains_key("from") {
        // The incident list defaults to the last 24 hours.
        vq.from = vq.to.saturating_sub(24 * 3_600_000);
    }
    let v = state
        .adaptive
        .history
        .lock()
        .unwrap()
        .incidents_view(&state.adaptive, &vq);
    ok(v)
}

async fn incident(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let v = state
        .adaptive
        .history
        .lock()
        .unwrap()
        .incident(&state.adaptive, &id);
    v.map(Json).ok_or_else(|| err(404, "Incident not found"))
}
