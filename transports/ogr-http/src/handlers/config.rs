//! `/api/config`, `/api/version`, `/api/proxy-config`, plugins
//! listing, and the small endpoints the Console calls on boot
//! (notifications, background jobs). Also the JSON 404 for unknown
//! `/api/*` routes and the error helpers shared by the management handlers.
//!
//! Shapes follow Bifrost's `handlers/config.go`, `featureflags.go`, `plugins.go`.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use ogr_framework::configstore::{AuthConfig, StoreError, client, secret};
use serde_json::{Map, Value, json};

use crate::state::SharedState;

// ------------------------------------------------------------ helpers

/// Management-API error in Bifrost's `SendError` shape:
/// `{"is_ogr_error": false, "status_code": N, "error": {"message": "..."}}`.
#[derive(Debug)]
pub struct ApiErr(pub StatusCode, pub String);

pub type ApiResult = Result<Json<Value>, ApiErr>;

pub fn err(status: u16, message: impl Into<String>) -> ApiErr {
    ApiErr(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        message.into(),
    )
}

pub fn error_body(status: StatusCode, message: &str) -> Value {
    json!({
        "is_ogr_error": false,
        "status_code": status.as_u16(),
        "error": { "message": message }
    })
}

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.0, Json(error_body(self.0, &self.1))).into_response()
    }
}

impl From<StoreError> for ApiErr {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound(m) => err(404, format!("not found: {m}")),
            StoreError::Conflict(m) => err(409, m),
            StoreError::Invalid(m) => err(400, m),
            other => {
                tracing::error!(error = %other, "config store error");
                err(500, other.to_string())
            }
        }
    }
}

impl From<anyhow::Error> for ApiErr {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!(error = %e, "management API error");
        err(500, e.to_string())
    }
}

/// Parse a JSON object body (400 "Invalid request payload" like Bifrost).
pub fn parse_object(body: &Bytes) -> Result<Map<String, Value>, ApiErr> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(o)) => Ok(o),
        _ => Err(err(400, "Invalid request payload")),
    }
}

pub fn ok(v: Value) -> ApiResult {
    Ok(Json(v))
}

pub fn version_string() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

// ------------------------------------------------------------- routes

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/config", get(get_config).put(update_config))
        .route("/api/config/metadata", post(update_metadata))
        .route("/api/version", get(get_version))
        .route(
            "/api/proxy-config",
            get(get_proxy_config).put(update_proxy_config),
        )
        .route("/api/plugins", get(list_plugins).post(create_plugin))
        .route("/api/plugins/builtins", get(builtin_plugins))
        .route("/api/plugins/loaded", get(loaded_plugins))
        .route(
            "/api/plugins/{name}",
            get(get_plugin).put(update_plugin).delete(delete_plugin),
        )
        .route("/api/notifications", get(notifications))
        .route("/api/sidekiq/jobs", get(sidekiq_jobs))
        .route("/api/{*rest}", any(api_not_found))
}

async fn api_not_found(uri: Uri) -> ApiErr {
    err(404, format!("route not found: {}", uri.path()))
}

async fn get_version() -> Json<Value> {
    Json(json!(version_string()))
}

/// GET /api/config — client, framework and auth config plus connection flags.
async fn get_config(State(state): State<SharedState>) -> ApiResult {
    let store = &state.store;
    let mut out = Map::new();
    out.insert("client_config".into(), store.get_client_config().await?);
    out.insert(
        "framework_config".into(),
        store.get_framework_config().await?,
    );
    // Absent until an admin account exists (the UI's first-time-setup check).
    if let Some(a) = store.auth_config() {
        out.insert("auth_config".into(), a.to_api());
    }
    out.insert("is_db_connected".into(), json!(true));
    out.insert(
        "is_cache_connected".into(),
        json!(state.plugins.vector_store().is_some()),
    );
    out.insert(
        "is_logs_connected".into(),
        json!(state.observability.get().is_some()),
    );
    out.insert("is_object_storage_connected".into(), json!(false));
    out.insert(
        "is_git_available".into(),
        json!(super::skills_serving::git_available()),
    );
    if let Some(u) = super::skills::external_url(&state) {
        out.insert("skills_marketplace_base_url".into(), json!(u));
    }
    let raw = state.config.as_ref().map(|c| &c.raw);
    if let Some(label) = raw.and_then(|r| r.get("env_label")).and_then(Value::as_str) {
        out.insert("env_label".into(), json!(label));
    }
    if let Some(p) = store.kv_get("proxy_config").await? {
        out.insert("proxy_config".into(), redact_proxy(p));
    }
    if let Some(r) = store.kv_get("restart_required").await? {
        out.insert("restart_required".into(), r);
    }
    let meta = store.get_client_metadata().await?;
    if !meta.is_empty() {
        out.insert("metadata".into(), Value::Object(meta));
    }
    ok(Value::Object(out))
}

/// PUT /api/config — `{client_config?, framework_config?, auth_config?}`.
async fn update_config(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let payload = parse_object(&body)?;
    let store = &state.store;
    let _w = store.write_lock.lock().await;
    if let Some(cc) = payload.get("client_config").filter(|v| !v.is_null()) {
        if !cc.is_object() {
            return Err(err(400, "client_config must be an object"));
        }
        if let Some(m) = cc.get("deployment_mode").filter(|v| !v.is_null())
            && !matches!(m.as_str(), Some("builder" | "enterprise"))
        {
            return Err(err(
                400,
                "deployment_mode must be \"builder\" or \"enterprise\"",
            ));
        }
        if let Some(mb) = cc.get("max_request_body_size_mb").and_then(Value::as_i64)
            && mb <= 0
        {
            return Err(err(400, "max_request_body_size_mb must be greater than 0"));
        }
        if let Some(m) = cc
            .pointer("/system_one/default_model")
            .filter(|v| !v.is_null())
        {
            let m = m.as_str().ok_or_else(|| {
                err(
                    400,
                    "system_one.default_model must be a provider/model string",
                )
            })?;
            ogr_governance::signals::check_model(m.trim())
                .map_err(|e| err(400, format!("system_one.default_model: {e}")))?;
        }
        if let Some(ri) = cc.get("routing_input") {
            ogr_signals::routing_input::Selector::from_config(ri).map_err(|e| err(400, e))?;
        }
        if let Some(v) = cc.get("responses_store") {
            super::responses::validate(v).map_err(|e| err(400, e))?;
        }
        if let Some(v) = cc.get("session_routing") {
            ogr_governance::signals_session::SwitchPolicy::validate(v).map_err(|e| err(400, e))?;
        }
        if let Some(v) = cc.get("context_admission") {
            ogr_governance::admission::Settings::validate(v).map_err(|e| err(400, e))?;
        }
        store.update_client_config(cc).await?;
        state.governance.apply_routing_input();
    }
    if let Some(fc) = payload.get("framework_config").filter(|v| v.is_object()) {
        store.update_framework_config(fc).await?;
    }
    if let Some(ac) = payload.get("auth_config").filter(|v| v.is_object()) {
        let existing = store.auth_config();
        let next = AuthConfig::from_input(ac, existing.as_ref());
        if next.is_enabled && (next.username().is_empty() || next.admin_password.is_empty()) {
            return Err(err(
                400,
                "admin_username and admin_password are required to enable authentication",
            ));
        }
        if secret::is_ref(&next.admin_password) && secret::resolve(&next.admin_password).is_empty()
        {
            return Err(err(
                400,
                format!(
                    "external reference {} for admin_password resolved to an empty value",
                    next.admin_password
                ),
            ));
        }
        if store.set_auth_config(&next).await? {
            store.flush_sessions().await?;
        }
    }
    ok(json!({ "status": "success", "message": "configuration updated successfully" }))
}

/// POST /api/config/metadata — merge-patch the UI metadata blob (null deletes).
async fn update_metadata(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let patch = parse_object(&body)?;
    if patch.is_empty() {
        return Err(err(400, "patch body must contain at least one key"));
    }
    state.store.patch_client_metadata(&patch).await?;
    ok(json!({ "success": true }))
}

fn proxy_defaults() -> Value {
    json!({
        "enabled": false, "type": "http", "url": "", "username": "", "password": "",
        "no_proxy": "", "timeout": 30, "skip_tls_verify": false,
        "enable_for_scim": false, "enable_for_inference": false, "enable_for_api": false
    })
}

fn redact_proxy(mut p: Value) -> Value {
    if p.get("password")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        p["password"] = json!("<redacted>");
    }
    p
}

async fn get_proxy_config(State(state): State<SharedState>) -> ApiResult {
    let mut out = proxy_defaults();
    if let Some(p) = state.store.kv_get("proxy_config").await? {
        client::merge(&mut out, &p);
    }
    ok(redact_proxy(out))
}

/// PUT /api/proxy-config — stored for the UI; outbound proxying is applied by the providers layer.
async fn update_proxy_config(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let mut payload = Value::Object(parse_object(&body)?);
    let store = &state.store;
    let existing = store.kv_get("proxy_config").await?;
    if payload
        .get("password")
        .and_then(Value::as_str)
        .is_some_and(secret::is_redacted)
    {
        payload["password"] = existing
            .as_ref()
            .and_then(|e| e.get("password").cloned())
            .unwrap_or(json!(""));
    }
    if payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && payload
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
    {
        return Err(err(400, "proxy URL is required when proxy is enabled"));
    }
    store.kv_set("proxy_config", &payload).await?;
    ok(json!({ "status": "success", "message": "proxy configuration updated successfully" }))
}

// ------------------------------------------------------------ plugins
// Bifrost `handlers/plugins.go`, backed by [`crate::plugins::PluginManager`].

async fn list_plugins(State(state): State<SharedState>) -> ApiResult {
    let pm = &state.plugins;
    let mut plugins = pm.core_views();
    for r in pm.rows().await? {
        plugins.push(pm.view(&r));
    }
    ok(json!({ "count": plugins.len(), "plugins": plugins }))
}

async fn builtin_plugins() -> Json<Value> {
    Json(json!({ "plugins": crate::plugins::BUILTINS }))
}

async fn loaded_plugins(State(state): State<SharedState>) -> Json<Value> {
    Json(json!({ "plugins": state.plugins.loaded_names() }))
}

fn is_core(name: &str) -> bool {
    crate::plugins::CORE.contains(&name) || name == ogr_compat::PLUGIN_NAME
}

async fn get_plugin(State(state): State<SharedState>, Path(name): Path<String>) -> ApiResult {
    let name = crate::plugins::canonical_name(&name).to_string();
    let pm = &state.plugins;
    if is_core(&name) {
        return pm
            .core_views()
            .into_iter()
            .find(|v| v["name"] == json!(name))
            .map(Json)
            .ok_or_else(|| err(404, "Plugin not found"));
    }
    match pm.row(&name).await? {
        Some(r) => ok(pm.view(&r)),
        None => Err(err(404, "Plugin not found")),
    }
}

fn core_refusal(name: &str) -> ApiErr {
    err(
        400,
        format!(
            "plugin '{name}' is part of the gateway core and cannot be changed through the plugins API (configure it under its own settings{})",
            if name == ogr_compat::PLUGIN_NAME {
                ": client_config.compat"
            } else {
                ""
            }
        ),
    )
}

fn placement_of(v: Option<&Value>) -> Result<Option<Value>, ApiErr> {
    match v.and_then(Value::as_str) {
        None | Some("") => Ok(None),
        Some(p @ ("pre_builtin" | "post_builtin")) => Ok(Some(json!(p))),
        Some(_) => Err(err(
            400,
            "Invalid placement value. Must be 'pre_builtin' or 'post_builtin'",
        )),
    }
}

/// A path can only name a compiled-in plugin (there is no dynamic loading).
fn check_path(name: &str, path: Option<&str>) -> Result<(), ApiErr> {
    if path.is_some_and(|p| !p.is_empty()) && !crate::plugins::PluginManager::is_managed(name) {
        return Err(err(
            400,
            format!(
                "loading plugins from a path is not supported; compiled-in plugins: {}",
                crate::plugins::MANAGED_ORDER.join(", ")
            ),
        ));
    }
    Ok(())
}

fn load_err(prefix: &str, e: crate::plugins::LoadError) -> ApiErr {
    err(e.status(), format!("{prefix}: {e}"))
}

/// POST /api/plugins — `{name, enabled, config, path?, placement?, order?}`.
async fn create_plugin(
    State(state): State<SharedState>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), ApiErr> {
    let payload = parse_object(&body).map_err(|_| err(400, "Invalid request body"))?;
    let raw_name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if raw_name.is_empty() {
        return Err(err(400, "Plugin name is required"));
    }
    let name = crate::plugins::canonical_name(raw_name).to_string();
    if is_core(&name) {
        return Err(core_refusal(&name));
    }
    let placement = placement_of(payload.get("placement"))?;
    check_path(&name, payload.get("path").and_then(Value::as_str))?;
    let pm = &state.plugins;
    let _g = pm.lock.lock().await;
    if pm.row(&name).await?.is_some() {
        return Err(err(409, "Plugin already exists"));
    }
    let config = payload
        .get("config")
        .filter(|c| !c.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));
    crate::plugins::PluginManager::validate(&name, &config)
        .map_err(|e| err(400, format!("Invalid plugin configuration: {e}")))?;
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let row = crate::plugins::row(
        &name,
        enabled,
        config.clone(),
        None,
        placement,
        payload.get("order").cloned(),
    );
    pm.put_row(row.clone()).await?;
    if enabled && let Err(e) = pm.load(&name, &config).await {
        pm.delete_row(&name).await?;
        return Err(load_err("Plugin was not created, it failed to load", e));
    }
    Ok((
        StatusCode::CREATED,
        Json(json!({ "message": "Plugin created successfully", "plugin": pm.view(&row) })),
    ))
}

/// PUT /api/plugins/{name} — `{enabled, config?, path?, placement?, order?}`;
/// config merges over the stored one; enabling (re)loads, disabling unloads.
async fn update_plugin(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult {
    let name = crate::plugins::canonical_name(&name).to_string();
    if is_core(&name) {
        return Err(core_refusal(&name));
    }
    let payload = parse_object(&body).map_err(|_| err(400, "Invalid request body"))?;
    let placement = placement_of(payload.get("placement"))?;
    check_path(&name, payload.get("path").and_then(Value::as_str))?;
    let pm = &state.plugins;
    let _g = pm.lock.lock().await;
    let existing = pm.row(&name).await?;
    let mut config = existing
        .as_ref()
        .and_then(|r| r.get("config"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(Value::Object(incoming)) = payload.get("config") {
        for (k, v) in incoming {
            config.insert(k.clone(), v.clone());
        }
    }
    let config = Value::Object(config);
    crate::plugins::PluginManager::validate(&name, &config)
        .map_err(|e| err(400, format!("Invalid plugin configuration: {e}")))?;
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let row = crate::plugins::row(
        &name,
        enabled,
        config.clone(),
        None,
        placement,
        payload.get("order").cloned(),
    );
    if enabled {
        pm.load(&name, &config).await.map_err(|e| {
            load_err(
                "Plugin update was not applied, it failed to load and the previous configuration was kept",
                e,
            )
        })?;
    } else {
        pm.remove(&name);
    }
    pm.put_row(row.clone()).await?;
    ok(json!({ "message": "Plugin updated successfully", "plugin": pm.view(&row) }))
}

/// DELETE /api/plugins/{name}
async fn delete_plugin(State(state): State<SharedState>, Path(name): Path<String>) -> ApiResult {
    let name = crate::plugins::canonical_name(&name).to_string();
    if is_core(&name) {
        return Err(core_refusal(&name));
    }
    let pm = &state.plugins;
    let _g = pm.lock.lock().await;
    if !pm.delete_row(&name).await? {
        return Err(err(404, "Plugin not found"));
    }
    pm.remove(&name);
    ok(json!({ "message": "Plugin deleted successfully" }))
}

async fn notifications() -> Json<Value> {
    Json(json!({ "notifications": [] }))
}

async fn sidekiq_jobs() -> Json<Value> {
    Json(json!({ "jobs": [] }))
}

#[cfg(test)]
#[path = "mgmt_api_tests.rs"]
mod mgmt_api_tests;
