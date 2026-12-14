//! Model catalog, datasheet editor, pricing sync and complexity router
//! management API (Bifrost `handlers/providers.go` model endpoints,
//! `handlers/config.go` pricing sync, `handlers/routing.go` complexity).
//!
//! - `GET /api/models/details|parameters|base`, `PUT /api/models/catalog`
//! - `GET /api/models/datasheet`, `GET /api/models/datasheet/entry`,
//!   `PUT /api/models/datasheet/overrides`, `DELETE /api/models/datasheet/overrides/{id}`
//! - `POST /api/pricing/force-sync`, `GET /api/pricing/status`
//! - `/api/routing/complexity-analyzer-{config,status}` (+ deprecated
//!   `/api/governance/…` aliases for the config endpoints)

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use axum::{
    Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use ogr_core::Context;
use ogr_governance::complexity;
use ogr_modelcatalog::{CatalogError, EntryQuery, SaveOverrideRequest};
use ogr_schemas::RequestType;
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok};
use crate::state::{AppState, SharedState};

type Q = Query<HashMap<String, String>>;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/models/details", get(list_model_details))
        .route("/api/models/parameters", get(model_parameters))
        .route("/api/models/base", get(list_base_models))
        .route("/api/models/catalog", put(upsert_catalog_entries))
        .route("/api/models/datasheet", get(list_datasheet))
        .route("/api/models/datasheet/entry", get(datasheet_entry))
        .route(
            "/api/models/datasheet/overrides",
            put(save_datasheet_override),
        )
        .route(
            "/api/models/datasheet/overrides/{id}",
            delete(delete_datasheet_override),
        )
        .route("/api/pricing/force-sync", post(force_pricing_sync))
        .route("/api/pricing/status", get(pricing_status))
        .route(
            "/api/routing/complexity-analyzer-status",
            get(complexity_status),
        )
        .route(
            "/api/routing/complexity-analyzer-status/retry",
            post(complexity_retry),
        )
        .route(
            "/api/routing/complexity-analyzer-config",
            get(get_complexity_config).put(update_complexity_config),
        )
        .route(
            "/api/routing/complexity-analyzer-config/reset",
            post(reset_complexity_config),
        )
        // Deprecated Bifrost v1 paths.
        .route(
            "/api/governance/complexity-analyzer-config",
            get(get_complexity_config).put(update_complexity_config),
        )
        .route(
            "/api/governance/complexity-analyzer-config/reset",
            post(reset_complexity_config),
        )
}

fn catalog_err(e: CatalogError) -> ApiErr {
    match e {
        CatalogError::Invalid(m) => err(400, m),
        CatalogError::NotFound(m) => err(404, m),
        CatalogError::Conflict(m) => err(409, m),
        CatalogError::Store(m) => err(500, m),
    }
}

// ------------------------------------------------------- model listing

/// One listed model: `(name, provider, keys that can serve it)`.
pub struct ListedModel {
    pub name: String,
    pub provider: String,
    pub keys: Vec<String>,
    pub deprecated: bool,
}

pub struct ListQuery {
    pub provider: Option<String>,
    pub query: String,
    pub keys: Vec<String>,
    pub unfiltered: bool,
    pub include_deprecated: bool,
}

impl ListQuery {
    pub fn from_params(q: &HashMap<String, String>) -> Self {
        let flag = |k: &str| q.get(k).is_some_and(|v| v == "true" || v == "1");
        Self {
            provider: q.get("provider").filter(|p| !p.is_empty()).cloned(),
            query: q.get("query").map(|s| s.to_lowercase()).unwrap_or_default(),
            keys: q
                .get("keys")
                .map(|k| {
                    k.split(',')
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            unfiltered: flag("unfiltered"),
            include_deprecated: flag("include_deprecated"),
        }
    }
}

fn blacklisted(k: &ogr_framework::configstore::StoredKey, model: &str) -> bool {
    k.data
        .get("blacklisted_models")
        .and_then(Value::as_array)
        .is_some_and(|a| {
            a.iter().any(|m| {
                m.as_str()
                    .is_some_and(|m| m == "*" || m.eq_ignore_ascii_case(model))
            })
        })
}

fn key_serves(models: &[String], model: &str) -> bool {
    models.is_empty()
        || models
            .iter()
            .any(|m| m == "*" || m.eq_ignore_ascii_case(model))
}

/// Models per configured provider: key-declared models, the provider's live
/// listing (bounded by a short timeout) and, for built-in providers, the
/// datasheet's models. Unless `unfiltered`, a provider whose keys all name explicit
/// model lists only lists those. Deprecated datasheet models are hidden
/// unless searched for or `include_deprecated` is set.
pub async fn management_models(
    state: &AppState,
    q: &ListQuery,
) -> Result<Vec<ListedModel>, ApiErr> {
    let keys = state.store.list_keys(q.provider.as_deref()).await?;
    let providers = state.store.list_providers().await?;
    let catalog = &state.catalog;
    let mut out = Vec::new();
    for provider in &providers {
        let p = &provider.name;
        if q.provider.as_ref().is_some_and(|name| name != p) {
            continue;
        }
        let pkeys: Vec<_> = keys
            .iter()
            .filter(|k| &k.provider == p && k.enabled())
            .filter(|k| q.keys.is_empty() || q.keys.contains(&k.id))
            .collect();
        let restricted = !q.unfiltered
            && !pkeys.is_empty()
            && pkeys
                .iter()
                .all(|k| !k.models().is_empty() && !k.models().iter().any(|m| m == "*"));
        let mut order: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut push = |m: String, order: &mut Vec<String>| {
            if !m.is_empty() && m != "*" && seen.insert(m.to_lowercase()) {
                order.push(m);
            }
        };
        for k in &pkeys {
            for m in k.models() {
                push(m, &mut order);
            }
        }
        if !restricted {
            let ctx = Context::new(RequestType::ListModels);
            if let Ok(list) = tokio::time::timeout(
                Duration::from_secs(3),
                state.engine.list_models(&ctx, Some(p)),
            )
            .await
            {
                for m in list.data {
                    let id =
                        m.id.strip_prefix(&format!("{p}/"))
                            .unwrap_or(&m.id)
                            .to_string();
                    push(id, &mut order);
                }
            }
            if !provider
                .config
                .get("custom_provider_config")
                .is_some_and(Value::is_object)
            {
                let with_deprecated = q.include_deprecated || !q.query.is_empty();
                for m in catalog.models_for_provider(p, with_deprecated) {
                    push(m, &mut order);
                }
            }
        }
        for m in order {
            if !q.query.is_empty() && !m.to_lowercase().contains(&q.query) {
                continue;
            }
            let serving: Vec<String> = pkeys
                .iter()
                .filter(|k| key_serves(&k.models(), &m) && !blacklisted(k, &m))
                .map(|k| k.id.clone())
                .collect();
            let deprecated = catalog.is_deprecated(p, &m);
            out.push(ListedModel {
                name: m,
                provider: p.clone(),
                keys: serving,
                deprecated,
            });
        }
    }
    // Deprecated models sort below live ones.
    out.sort_by_key(|m| m.deprecated);
    Ok(out)
}

fn page(q: &HashMap<String, String>, default: usize) -> (usize, usize) {
    let limit = q
        .get("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(default);
    let offset = q.get("offset").and_then(|l| l.parse().ok()).unwrap_or(0);
    (limit, offset)
}

fn changed(base: Option<f64>, patched: Option<f64>) -> Option<f64> {
    match (base, patched) {
        (_, None) => None,
        (Some(b), Some(p)) if b == p => None,
        (_, p) => p,
    }
}

/// GET /api/models/details — the model catalog tab.
async fn list_model_details(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let lq = ListQuery::from_params(&q);
    let all = management_models(&state, &lq).await?;
    let total = all.len();
    let (limit, offset) = page(&q, 20);
    let catalog = &state.catalog;
    let mut index = Map::new();
    let models: Vec<Value> = all
        .into_iter()
        .skip(offset)
        .take(if limit == 0 { usize::MAX } else { limit })
        .map(|m| {
            let mut v = json!({"name": m.name, "provider": m.provider});
            if !m.keys.is_empty() {
                v["accessible_by_keys"] = json!(m.keys);
            }
            let row = catalog.capability_row(&m.provider, &m.name);
            let mut mode = "chat".to_string();
            if let Some(r) = &row {
                mode = r.mode.clone();
                for (out, k) in [
                    ("context_length", "context_length"),
                    ("max_input_tokens", "max_input_tokens"),
                    ("max_output_tokens", "max_output_tokens"),
                    ("input_cost_per_token", "input_cost_per_token"),
                    ("output_cost_per_token", "output_cost_per_token"),
                    (
                        "cache_creation_input_token_cost",
                        "cache_creation_input_token_cost",
                    ),
                    ("cache_read_input_token_cost", "cache_read_input_token_cost"),
                    ("architecture", "architecture"),
                ] {
                    if let Some(x) = r.data.get(k) {
                        v[out] = x.clone();
                    }
                }
                if v.get("context_length").is_none()
                    && let Some(x) = r.data.get("max_input_tokens")
                {
                    v["context_length"] = x.clone();
                }
                if r.is_deprecated() {
                    v["is_deprecated"] = json!(true);
                }
            }
            if let Some(attrs) = catalog.attributes(&m.provider, &m.name) {
                v["additional_attributes"] = Value::Object(attrs);
            }
            let (applied, matching) = catalog.catalog_overrides(&m.name, &m.provider, &mode);
            if !matching.is_empty() {
                v["pricing_override_ids"] =
                    json!(matching.iter().map(|o| &o.id).collect::<Vec<_>>());
                for o in &matching {
                    index.entry(o.id.clone()).or_insert_with(|| o.summary());
                }
            }
            if let Some(o) = applied {
                let base = |k: &str| row.as_ref().and_then(|r| r.f(k));
                let patched = |k: &str| o.patch.get(k).and_then(Value::as_f64);
                let mut over = Map::new();
                for k in [
                    "input_cost_per_token",
                    "output_cost_per_token",
                    "cache_creation_input_token_cost",
                    "cache_read_input_token_cost",
                ] {
                    if let Some(x) = changed(base(k), patched(k)) {
                        over.insert(k.into(), json!(x));
                    }
                }
                if !over.is_empty() {
                    v["overridden_pricing"] = Value::Object(over);
                    v["applied_override_id"] = json!(o.id);
                }
            }
            v
        })
        .collect();
    let mut resp = json!({"models": models, "total": total});
    if !index.is_empty() {
        resp["pricing_overrides"] = Value::Object(index);
    }
    ok(resp)
}

/// GET /api/models/parameters?model= — the model-parameters datasheet row.
async fn model_parameters(
    State(state): State<SharedState>,
    Query(q): Q,
) -> Result<Response, ApiErr> {
    let model = q.get("model").map(|s| s.trim()).unwrap_or("");
    if model.is_empty() {
        return Err(err(400, "model query parameter is required"));
    }
    match state.catalog.model_parameters(model) {
        Some(v) => Ok((StatusCode::OK, axum::Json(v)).into_response()),
        None => Err(err(404, format!("no parameters found for model {model}"))),
    }
}

/// GET /api/models/base — distinct base model names.
async fn list_base_models(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let query = q.get("query").map(|s| s.to_lowercase()).unwrap_or_default();
    let limit: usize = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(20);
    let models: Vec<String> = state
        .catalog
        .base_models()
        .into_iter()
        .filter(|m| query.is_empty() || m.to_lowercase().contains(&query))
        .collect();
    let total = models.len();
    let models: Vec<String> = if limit > 0 {
        models.into_iter().take(limit).collect()
    } else {
        models
    };
    ok(json!({"models": models, "total": total}))
}

/// PUT /api/models/catalog — editorial attributes on existing pricing rows.
async fn upsert_catalog_entries(
    State(state): State<SharedState>,
    body: Bytes,
) -> Result<Response, ApiErr> {
    let Ok(Value::Array(items)) = serde_json::from_slice::<Value>(&body) else {
        return Err(err(400, "Invalid request payload"));
    };
    let mut entries = Vec::new();
    for it in items {
        let s = |k: &str| {
            it.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let (model, provider) = (s("model"), s("provider"));
        if model.is_empty() || provider.is_empty() {
            return Err(err(
                400,
                "model and provider are required for every catalog entry",
            ));
        }
        let attrs = match it.get("additional_attributes") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) if m.values().all(Value::is_string) => m.clone(),
            Some(_) => return Err(err(400, "additional_attributes must be a map of strings")),
        };
        entries.push((model, provider, attrs));
    }
    state
        .catalog
        .upsert_attributes(&entries)
        .await
        .map_err(catalog_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ---------------------------------------------------------- datasheet

async fn list_datasheet(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .filter(|l| *l > 0)
        .unwrap_or(50)
        .min(500);
    let offset = q.get("offset").and_then(|l| l.parse().ok()).unwrap_or(0);
    let (entries, total) = state.catalog.list_entries(&EntryQuery {
        search: q.get("query").cloned().unwrap_or_default(),
        provider: q.get("provider").cloned().unwrap_or_default(),
        overridden_only: q
            .get("overridden_only")
            .is_some_and(|v| v == "true" || v == "1"),
        limit,
        offset,
    });
    ok(
        json!({"entries": entries, "count": entries.len(), "total_count": total, "limit": limit, "offset": offset}),
    )
}

async fn datasheet_entry(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let g = |k: &str| q.get(k).map(|s| s.trim().to_string()).unwrap_or_default();
    let (provider, model, mode) = (g("provider"), g("model"), g("mode"));
    if provider.is_empty() || model.is_empty() {
        return Err(err(400, "provider and model query parameters are required"));
    }
    match state.catalog.entry_detail(&provider, &model, &mode) {
        Some(v) => ok(v),
        None => Err(err(
            404,
            format!("no datasheet entry for {provider}/{model} ({mode})"),
        )),
    }
}

async fn save_datasheet_override(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let req: SaveOverrideRequest = serde_json::from_slice(&body)
        .map_err(|e| err(400, format!("Invalid request payload: {e}")))?;
    match state
        .catalog
        .save_override(req)
        .await
        .map_err(catalog_err)?
    {
        Some(o) => ok(json!({"message": "Datasheet override saved", "override": o})),
        None => ok(json!({"message": "Datasheet override removed", "override": null})),
    }
}

async fn delete_datasheet_override(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult {
    state
        .catalog
        .delete_override(&id)
        .await
        .map_err(catalog_err)?;
    ok(json!({"message": "Datasheet override deleted"}))
}

// ------------------------------------------------------------- pricing

/// POST /api/pricing/force-sync — re-fetch `framework_config.pricing_url`
/// (or re-install the embedded snapshot when none is configured).
async fn force_pricing_sync(State(state): State<SharedState>) -> ApiResult {
    match state.catalog.sync().await {
        Ok(msg) => ok(
            json!({"status": "success", "message": "pricing synced successfully", "detail": msg}),
        ),
        Err(e) => Err(err(502, format!("pricing sync failed: {e}"))),
    }
}

async fn pricing_status(State(state): State<SharedState>) -> ApiResult {
    ok(serde_json::to_value(state.catalog.status()).unwrap_or(Value::Null))
}

// ---------------------------------------------------------- complexity

async fn get_complexity_config(State(state): State<SharedState>) -> ApiResult {
    ok(state.governance.complexity().config().as_ref().clone())
}

async fn update_complexity_config(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let v: Value =
        serde_json::from_slice(&body).map_err(|_| err(400, "Invalid request payload"))?;
    let cfg = complexity::normalize(v).map_err(|m| err(400, m))?;
    state.store.kv_set(complexity::KV_KEY, &cfg).await?;
    state.governance.complexity().set_config(cfg.clone());
    ok(cfg)
}

async fn reset_complexity_config(State(state): State<SharedState>) -> ApiResult {
    // Keep the classifier/model settings; restore the shipped phrases.
    let mut cfg = state.governance.complexity().config().as_ref().clone();
    let defaults = complexity::default_config();
    cfg["keywords"] = defaults["keywords"].clone();
    cfg["tier_boundaries"] = defaults["tier_boundaries"].clone();
    if let Some(d) = cfg.get_mut("decision").and_then(Value::as_object_mut) {
        d.remove("criteria");
    }
    let cfg = complexity::normalize(cfg).map_err(|m| err(400, m))?;
    state.store.kv_set(complexity::KV_KEY, &cfg).await?;
    state.governance.complexity().set_config(cfg.clone());
    ok(cfg)
}

async fn complexity_status(State(state): State<SharedState>) -> ApiResult {
    ok(state.governance.complexity().status())
}

async fn complexity_retry(State(state): State<SharedState>) -> ApiResult {
    state.governance.complexity().warm();
    ok(state.governance.complexity().status())
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;
