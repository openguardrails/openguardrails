//! Provider management (Bifrost `handlers/providers.go`, `provider_keys.go`):
//! `/api/providers` CRUD, `/api/providers/{p}/keys` CRUD, `/api/keys`,
//! `/api/models`. Every provider or key mutation hot-reloads the engine's
//! provider registry.

use std::collections::HashMap;

use axum::{
    Router,
    body::Bytes,
    extract::{Path, Query, State},
    routing::{get, post},
};
use ogr_core::{ProviderConfig, ProviderRegistry};
use ogr_framework::configstore::providers::{
    NGILA_PROVIDER, engine_config, normalize_key, normalize_provider_config, provider_response,
    redact_key, restore_redacted,
};
use ogr_framework::configstore::{ConfigStore, StoredKey};
use serde_json::{Map, Value, json};

use super::config::{ApiResult, err, ok, parse_object};
use crate::state::{AppState, SharedState};

/// Bifrost's built-in provider names (`schemas.StandardProviders`).
pub const STANDARD_PROVIDERS: &[&str] = &[
    "anthropic",
    "azure",
    "bedrock",
    "bedrock_mantle",
    "sagemaker",
    "cerebras",
    "cohere",
    "deepseek",
    "gemini",
    "groq",
    "huggingface",
    "mistral",
    "ollama",
    "opencode-go",
    "opencode-zen",
    "openai",
    "openrouter",
    "parasail",
    "elevenlabs",
    "perplexity",
    "sgl",
    "vertex",
    "nebius",
    "xai",
    "replicate",
    "vllm",
    "runway",
    "runware",
    "fireworks",
    "sarvam",
    "wafer",
    "minimax",
    "byteplus",
    "baseten",
    "databricks",
    "cloudflare",
    "github-copilot",
    "typesafe",
    // Ngila-Judge (api.ngila.ai) and Xiangxin (api.xiangxinai.cn): the Ngila
    // System One contract.
    "ngila",
    "xiangxin",
    "together",
    "lmstudio",
];

/// Base types a custom provider may speak (`schemas.SupportedBaseProviders`).
pub const BASE_PROVIDERS: &[&str] = &[
    "anthropic",
    "bedrock",
    "cohere",
    "gemini",
    "openai",
    "huggingface",
    "replicate",
    "typesafe",
    "ngila",
];

/// Providers whose keys may have an empty value.
const KEYLESS_OK: &[&str] = &["ollama", "sgl", "vllm", "vertex", "bedrock", "azure"];

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/providers", get(list_providers).post(add_provider))
        .route(
            "/api/providers/{provider}",
            get(get_provider)
                .put(update_provider)
                .delete(delete_provider),
        )
        .route(
            "/api/providers/{provider}/keys",
            get(list_provider_keys).post(create_provider_key),
        )
        .route(
            "/api/providers/{provider}/keys/{key_id}",
            get(get_provider_key)
                .put(update_provider_key)
                .delete(delete_provider_key),
        )
        .route(
            "/api/providers/{provider}/refresh-models",
            post(refresh_provider_models),
        )
        .route(
            "/api/providers/{provider}/keys/{key_id}/refresh-models",
            post(refresh_key_models),
        )
        .route(
            "/api/providers/ngila/api-key",
            get(ngila_key_status).put(set_ngila_key),
        )
        .route("/api/keys", get(list_all_keys))
        .route("/api/models", get(list_models))
}

/// Whether the built-in Ngila provider can call Ngila-Judge, and where its
/// key comes from: `env` (`env.NGILA_API_KEY`, set), `pasted`, or `none`.
async fn ngila_key_status(State(state): State<SharedState>) -> ApiResult {
    let keys = state.store.list_keys(Some(NGILA_PROVIDER)).await?;
    let usable = |k: &&StoredKey| {
        k.enabled()
            && k.data
                .get("value")
                .and_then(Value::as_str)
                .is_some_and(|v| {
                    !ogr_framework::configstore::secret::resolve(v)
                        .trim()
                        .is_empty()
                })
    };
    let source = match keys.iter().find(usable) {
        None => "none",
        Some(k)
            if k.data
                .get("value")
                .and_then(Value::as_str)
                .is_some_and(ogr_framework::configstore::secret::is_ref) =>
        {
            "env"
        }
        Some(_) => "pasted",
    };
    ok(json!({
        "provider": NGILA_PROVIDER,
        "model": "ngila/ngila-judge",
        "model_name": ogr_providers::ngila::MODEL_DISPLAY_NAME,
        "ready": source != "none",
        "key_source": source,
        "console_url": ogr_providers::ngila::CONSOLE_URL,
    }))
}

/// PUT /api/providers/ngila/api-key — `{"value": "<Ngila API key>"}`: the
/// key the Ngila console issued. Replaces the built-in key's value (adding the
/// provider or key when missing); an empty value goes back to
/// `env.NGILA_API_KEY`.
async fn set_ngila_key(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let payload = parse_object(&body)?;
    let value = payload
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if value.chars().any(char::is_whitespace) {
        return Err(err(400, "An Ngila API key has no spaces; paste it again"));
    }
    let value = if value.is_empty() {
        ogr_framework::configstore::providers::NGILA_KEY_ENV.to_string()
    } else {
        value
    };
    state.store.ensure_ngila_provider().await?;
    {
        let _w = state.store.write_lock.lock().await;
        let keys = state.store.list_keys(Some(NGILA_PROVIDER)).await?;
        let target = keys
            .iter()
            .find(|k| k.id == ogr_framework::configstore::providers::NGILA_KEY_ID)
            .or_else(|| keys.first());
        match target {
            Some(k) => {
                let mut data = k.data.clone();
                data.insert("value".into(), json!(value));
                data.insert("enabled".into(), json!(true));
                state.store.update_key(NGILA_PROVIDER, &k.id, &data).await?;
            }
            None => {
                let mut data = Map::new();
                data.insert(
                    "id".into(),
                    json!(ogr_framework::configstore::providers::NGILA_KEY_ID),
                );
                data.insert("name".into(), json!("Ngila API key"));
                data.insert("value".into(), json!(value));
                data.insert("models".into(), json!([]));
                data.insert("weight".into(), json!(1.0));
                data.insert("enabled".into(), json!(true));
                state.store.insert_key(NGILA_PROVIDER, &data).await?;
            }
        }
    }
    reload_or_warn(&state).await;
    ngila_key_status(State(state)).await
}

/// Rebuild the engine's provider registry from the store. Providers whose
/// implementation cannot be created are logged and skipped (status `error`).
pub async fn reload_providers(state: &AppState) -> anyhow::Result<()> {
    let registry = build_registry(&state.store).await?;
    tracing::info!(providers = ?registry.names(), "provider registry reloaded");
    state.engine.set_providers(registry);
    state.governance.reload().await?;
    Ok(())
}

pub async fn build_registry(store: &ConfigStore) -> anyhow::Result<ProviderRegistry> {
    let providers = store.list_providers().await?;
    let keys = store.list_keys(None).await?;
    let mut reg = ProviderRegistry::default();
    for p in providers {
        let pk: Vec<StoredKey> = keys
            .iter()
            .filter(|k| k.provider == p.name)
            .cloned()
            .collect();
        let mut cfg: ProviderConfig = match serde_json::from_value(engine_config(&p, &pk)) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(provider = %p.name, error = %e, "invalid provider config, skipping");
                continue;
            }
        };
        // A fresh store seeds env.NGILA_API_KEY even when it is unset. Avoid
        // sending guardrail data to an unconfigured reviewer. A deliberately
        // keyless custom provider remains usable with an empty key list.
        if p.name == NGILA_PROVIDER {
            cfg.keys.retain(|key| !key.value.trim().is_empty());
        }
        match ogr_providers::create(&p.name, &cfg) {
            Ok(imp) => reg.insert(p.name.clone(), imp, cfg),
            Err(e) => tracing::warn!(provider = %p.name, error = %e, "provider not initialized"),
        }
    }
    Ok(reg)
}

async fn reload_or_warn(state: &AppState) {
    if let Err(e) = reload_providers(state).await {
        tracing::warn!(error = %e, "provider reload failed");
    }
}

fn status_of(state: &AppState, name: &str) -> &'static str {
    if state.engine.providers().get(name).is_some() {
        "active"
    } else {
        "error"
    }
}

fn is_keyless(cfg: &Map<String, Value>) -> bool {
    cfg.get("custom_provider_config")
        .and_then(|c| c.get("is_key_less"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn base_type(name: &str, cfg: &Map<String, Value>) -> String {
    cfg.get("custom_provider_config")
        .and_then(|c| c.get("base_provider_type"))
        .and_then(Value::as_str)
        .unwrap_or(name)
        .to_string()
}

fn validate_provider_config(cfg: &Map<String, Value>) -> Result<(), super::config::ApiErr> {
    if let Some(pc) = cfg.get("prompt_cache") {
        ogr_core::promptcache::validate(pc).map_err(|m| super::config::err(400, m))?;
    }
    if let Some(c) = cfg
        .get("concurrency_and_buffer_size")
        .filter(|v| v.is_object())
    {
        let conc = c.get("concurrency").and_then(Value::as_i64).unwrap_or(0);
        let buf = c.get("buffer_size").and_then(Value::as_i64).unwrap_or(0);
        if conc <= 0 {
            return Err(err(400, "Concurrency must be greater than 0"));
        }
        if buf <= 0 {
            return Err(err(400, "Buffer size must be greater than 0"));
        }
        if conc > buf {
            return Err(err(
                400,
                "Concurrency must be less than or equal to buffer size",
            ));
        }
    }
    if let Some(url) = cfg
        .get("network_config")
        .and_then(|n| n.get("base_url"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        let ok_scheme = url.starts_with("http://") || url.starts_with("https://");
        if !ok_scheme || url.contains(['?', '#']) || url.contains('@') {
            return Err(err(
                400,
                "Invalid base URL: must be http(s) without credentials, a query, or a fragment",
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------- providers

async fn list_providers(State(state): State<SharedState>) -> ApiResult {
    let providers: Vec<Value> = state
        .store
        .list_providers()
        .await?
        .iter()
        .map(|p| provider_response(p, status_of(&state, &p.name)))
        .collect();
    ok(json!({ "total": providers.len(), "providers": providers }))
}

async fn get_provider(State(state): State<SharedState>, Path(provider): Path<String>) -> ApiResult {
    let p = state
        .store
        .get_provider(&provider)
        .await?
        .ok_or_else(|| err(404, format!("Provider not found: {provider}")))?;
    ok(provider_response(&p, status_of(&state, &provider)))
}

/// POST /api/providers — add a provider (keys are managed via `/keys`, but an
/// initial `keys` array is accepted for agent convenience).
async fn add_provider(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let payload = parse_object(&body)?;
    let name = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return Err(err(400, "Missing provider"));
    }
    if let Some(cpc) = payload
        .get("custom_provider_config")
        .filter(|v| !v.is_null())
    {
        if STANDARD_PROVIDERS.contains(&name.as_str()) {
            return Err(err(
                400,
                "Custom provider cannot be same as a standard provider",
            ));
        }
        let base = cpc
            .get("base_provider_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if base.is_empty() {
            return Err(err(
                400,
                "BaseProviderType is required when CustomProviderConfig is provided",
            ));
        }
        if !BASE_PROVIDERS.contains(&base) {
            return Err(err(400, "BaseProviderType must be a standard provider"));
        }
    } else if !STANDARD_PROVIDERS.contains(&name.as_str()) {
        return Err(err(
            400,
            format!(
                "Unknown provider {name}: set custom_provider_config.base_provider_type for a custom provider"
            ),
        ));
    }
    let cfg = normalize_provider_config(&payload);
    validate_provider_config(&cfg)?;
    {
        let _w = state.store.write_lock.lock().await;
        state.store.insert_provider(&name, &cfg).await?;
        for (i, k) in payload
            .get("keys")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let mut data = normalize_key(k, None);
            if !data
                .get("name")
                .is_some_and(|n| n.as_str().is_some_and(|s| !s.is_empty()))
            {
                data.insert("name".into(), json!(format!("{name}-key-{}", i + 1)));
            }
            data.entry("weight").or_insert(json!(1.0));
            data.entry("enabled").or_insert(json!(true));
            if let Err(e) = state.store.insert_key(&name, &data).await {
                let _ = state.store.delete_provider(&name).await;
                return Err(e.into());
            }
        }
    }
    reload_or_warn(&state).await;
    let p = state
        .store
        .get_provider(&name)
        .await?
        .expect("just inserted");
    ok(provider_response(&p, status_of(&state, &name)))
}

/// PUT /api/providers/{provider} — upsert provider-level config. Blocks the
/// request omits are left unchanged; an explicit null clears them.
async fn update_provider(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
    body: Bytes,
) -> ApiResult {
    let payload = parse_object(&body)?;
    if payload
        .get("keys")
        .and_then(Value::as_array)
        .is_some_and(|k| !k.is_empty())
    {
        return Err(err(
            400,
            "keys are not accepted on this endpoint; use POST/PUT /api/providers/{provider}/keys[/{key_id}] to manage keys",
        ));
    }
    {
        let _w = state.store.write_lock.lock().await;
        let existing = state.store.get_provider(&provider).await?;
        if existing.is_none()
            && !STANDARD_PROVIDERS.contains(&provider.as_str())
            && payload
                .get("custom_provider_config")
                .is_none_or(Value::is_null)
        {
            return Err(err(404, format!("Provider not found: {provider}")));
        }
        let mut cfg = existing.map(|p| p.config).unwrap_or_default();
        for (k, v) in &payload {
            if matches!(k.as_str(), "keys" | "provider" | "name" | "provider_status") {
                continue;
            }
            if v.is_null() {
                cfg.remove(k);
                continue;
            }
            let restored = restore_redacted(v, cfg.get(k));
            cfg.insert(k.clone(), restored);
        }
        let cfg = normalize_provider_config(&cfg);
        if let Some(cpc) = cfg.get("custom_provider_config")
            && !BASE_PROVIDERS.contains(
                &cpc.get("base_provider_type")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
        {
            return Err(err(400, "BaseProviderType must be a standard provider"));
        }
        validate_provider_config(&cfg)?;
        state.store.upsert_provider(&provider, &cfg).await?;
    }
    reload_or_warn(&state).await;
    let p = state
        .store
        .get_provider(&provider)
        .await?
        .expect("upserted");
    ok(provider_response(&p, status_of(&state, &provider)))
}

async fn delete_provider(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
) -> ApiResult {
    if provider == NGILA_PROVIDER {
        return Err(err(
            400,
            "The Ngila provider is built in: routing and guardrails ask Ngila-Judge. Change or remove its key instead.",
        ));
    }
    {
        let _w = state.store.write_lock.lock().await;
        if !state.store.delete_provider(&provider).await? {
            return Err(err(404, format!("Provider not found: {provider}")));
        }
    }
    reload_or_warn(&state).await;
    ok(json!({ "name": provider }))
}

// --------------------------------------------------------------- keys

async fn require_provider(
    state: &AppState,
    provider: &str,
) -> Result<Map<String, Value>, super::config::ApiErr> {
    Ok(state
        .store
        .get_provider(provider)
        .await?
        .ok_or_else(|| err(404, format!("Provider not found: {provider}")))?
        .config)
}

async fn list_provider_keys(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
) -> ApiResult {
    require_provider(&state, &provider).await?;
    let keys: Vec<Value> = state
        .store
        .list_keys(Some(&provider))
        .await?
        .iter()
        .map(redact_key)
        .collect();
    ok(json!({ "keys": keys, "total": keys.len() }))
}

async fn get_provider_key(
    State(state): State<SharedState>,
    Path((provider, key_id)): Path<(String, String)>,
) -> ApiResult {
    require_provider(&state, &provider).await?;
    let k = state
        .store
        .get_key(&provider, &key_id)
        .await?
        .ok_or_else(|| err(404, format!("Provider key not found: {key_id}")))?;
    ok(redact_key(&k))
}

/// Service tiers a key or alias may set, by base provider (Bifrost `keyServiceTiers`).
fn service_tiers(base: &str) -> &'static [&'static str] {
    match base {
        "openai" => &["auto", "default", "flex", "priority", "fast", "ultrafast"],
        "azure" => &["auto", "default", "flex", "priority"],
        "anthropic" => &["auto", "default"],
        _ => &[],
    }
}

fn validate_key(data: &Map<String, Value>, base: &str) -> Result<(), super::config::ApiErr> {
    let value = data.get("value").and_then(Value::as_str).unwrap_or("");
    let has_cfg = data.keys().any(|k| k.ends_with("_key_config"));
    if value.is_empty() && !has_cfg && !KEYLESS_OK.contains(&base) {
        return Err(err(400, "Key value must not be empty"));
    }
    if let Some(w) = data.get("weight")
        && !w.is_null()
    {
        let w = w
            .as_f64()
            .ok_or_else(|| err(400, "Invalid weight: must be a number"))?;
        if !(0.0..=1000.0).contains(&w) {
            return Err(err(400, "Invalid weight: must be between 0 and 1000"));
        }
    }
    let aliases = data.get("aliases").and_then(Value::as_object);
    let models: Vec<String> = data
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str().map(String::from))
        .collect();
    ogr_core::provider::validate_patterns(&models, aliases.unwrap_or(&Map::new()))
        .map_err(|e| err(400, e))?;
    let tiers = service_tiers(base);
    let alias_tiers = aliases
        .into_iter()
        .flatten()
        .filter_map(|(_, a)| a.get("service_tier"));
    for t in data.get("service_tier").into_iter().chain(alias_tiers) {
        if !t.is_null() && !t.as_str().is_some_and(|t| tiers.contains(&t)) {
            return Err(err(
                400,
                format!("Invalid service_tier {t}: {base} keys accept {tiers:?}"),
            ));
        }
    }
    for f in ["models", "blacklisted_models"] {
        if let Some(v) = data.get(f)
            && !v.is_null()
            && !v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
        {
            return Err(err(
                400,
                format!("Invalid {f}: must be an array of strings"),
            ));
        }
    }
    Ok(())
}

async fn create_provider_key(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
    body: Bytes,
) -> ApiResult {
    let payload = Value::Object(parse_object(&body)?);
    let key = {
        let _w = state.store.write_lock.lock().await;
        let cfg = require_provider(&state, &provider).await?;
        if is_keyless(&cfg) {
            return Err(err(400, "Cannot add keys to a keyless provider"));
        }
        let mut data = normalize_key(&payload, None);
        if !data
            .get("name")
            .is_some_and(|n| n.as_str().is_some_and(|s| !s.is_empty()))
        {
            let n = state.store.list_keys(Some(&provider)).await?.len() + 1;
            data.insert("name".into(), json!(format!("{provider}-key-{n}")));
        }
        data.entry("weight").or_insert(json!(1.0));
        data.entry("enabled").or_insert(json!(true));
        validate_key(&data, &base_type(&provider, &cfg))?;
        state.store.insert_key(&provider, &data).await?
    };
    reload_or_warn(&state).await;
    ok(redact_key(&key))
}

async fn update_provider_key(
    State(state): State<SharedState>,
    Path((provider, key_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult {
    let payload = parse_object(&body)?;
    let key = {
        let _w = state.store.write_lock.lock().await;
        let cfg = require_provider(&state, &provider).await?;
        let existing = state
            .store
            .get_key(&provider, &key_id)
            .await?
            .ok_or_else(|| err(404, format!("Provider key not found: {key_id}")))?;
        // Fields the request omits keep their stored values.
        let mut merged = existing.data.clone();
        for (k, v) in &payload {
            merged.insert(k.clone(), v.clone());
        }
        let data = normalize_key(&Value::Object(merged), Some(&existing));
        validate_key(&data, &base_type(&provider, &cfg))?;
        state.store.update_key(&provider, &key_id, &data).await?
    };
    reload_or_warn(&state).await;
    ok(redact_key(&key))
}

async fn delete_provider_key(
    State(state): State<SharedState>,
    Path((provider, key_id)): Path<(String, String)>,
) -> ApiResult {
    let key = {
        let _w = state.store.write_lock.lock().await;
        require_provider(&state, &provider).await?;
        let k = state
            .store
            .get_key(&provider, &key_id)
            .await?
            .ok_or_else(|| err(404, format!("Provider key not found: {key_id}")))?;
        state.store.delete_key(&provider, &key_id).await?;
        k
    };
    reload_or_warn(&state).await;
    ok(redact_key(&key))
}

async fn refresh_provider_models(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
) -> ApiResult {
    require_provider(&state, &provider).await?;
    reload_or_warn(&state).await;
    let keys: Vec<Value> = state
        .store
        .list_keys(Some(&provider))
        .await?
        .iter()
        .map(redact_key)
        .collect();
    ok(json!({ "keys": keys, "total": keys.len() }))
}

async fn refresh_key_models(
    State(state): State<SharedState>,
    Path((provider, key_id)): Path<(String, String)>,
) -> ApiResult {
    get_provider_key(State(state), Path((provider, key_id))).await
}

/// GET /api/keys — every key across providers (Bifrost `TableKey` shape, redacted).
async fn list_all_keys(State(state): State<SharedState>) -> ApiResult {
    let keys: Vec<Value> = state
        .store
        .list_keys(None)
        .await?
        .iter()
        .map(|k| {
            let red = redact_key(k);
            json!({
                "key_id": k.id,
                "name": k.name,
                "provider": k.provider,
                "provider_id": k.provider,
                "value": red["value"],
                "models": red["models"],
                "blacklisted_models": red["blacklisted_models"],
                "weight": red["weight"],
                "enabled": red["enabled"],
                "created_at": k.created_at,
                "updated_at": k.updated_at,
            })
        })
        .collect();
    ok(Value::Array(keys))
}

/// GET /api/models — models per provider: key-declared models, the
/// provider's live listing and, for built-in providers, model catalog entries.
async fn list_models(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let lq = super::catalog::ListQuery::from_params(&q);
    let limit: usize = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(5);
    let offset: usize = q.get("offset").and_then(|l| l.parse().ok()).unwrap_or(0);
    let mut all = super::catalog::management_models(&state, &lq).await?;
    // `decisions=true`: only models that serve decisions natively, by the
    // rule the provider applies at request time (Bifrost `supportsDecisions`).
    if q.get("decisions").is_some_and(|v| v == "true" || v == "1") {
        let reg = state.engine.providers();
        all.retain(|m| {
            reg.get(&m.provider)
                .is_some_and(|e| e.provider.decision_native(&m.name))
        });
    }
    let total = all.len();
    let models: Vec<Value> = all
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|m| {
            let mut v = json!({ "name": m.name, "provider": m.provider });
            if m.deprecated {
                v["is_deprecated"] = json!(true);
            }
            if !m.keys.is_empty() {
                v["accessible_by_keys"] = json!(m.keys);
            }
            v
        })
        .collect();
    ok(json!({ "models": models, "total": total }))
}

#[cfg(test)]
mod standard_provider_tests {
    use super::STANDARD_PROVIDERS;

    /// Every provider the engine can run must be addable through the API.
    #[test]
    fn every_builtin_provider_is_addable() {
        for p in ogr_providers::BUILTIN_PROVIDERS {
            assert!(
                STANDARD_PROVIDERS.contains(p),
                "{p} missing from STANDARD_PROVIDERS"
            );
        }
    }
}
