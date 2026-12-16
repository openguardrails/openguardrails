//! MCP routes (Bifrost `handlers/mcp.go`, `mcpinference.go`, `mcpserver.go`):
//!
//! * Management: `GET /api/mcp/clients`, `GET /api/mcp/client/{id}` (extension),
//!   `POST /api/mcp/client`, `PUT|DELETE /api/mcp/client/{id}`,
//!   `POST /api/mcp/client/{id}/reconnect`, `POST /api/mcp/client/{id}/refresh-tools`,
//!   `GET /api/mcp/library[/filterdata]` (empty catalog for now).
//! * Inference: `POST /v1/mcp/tool/execute?format=chat|responses`.
//! * Gateway MCP server (streamable HTTP): `POST|GET|DELETE /mcp` and `/mcp/{slug}`.

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use ogr_mcp::{ClientSnapshot, ManageError, config_from_create_request, tools};
use ogr_schemas::{ErrorField, OgrError, RequestType, ToolCall};
use serde_json::{Value, json};

use crate::handlers::util::{ApiError, context_from_headers};
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/mcp/clients", get(list_clients))
        .route("/api/mcp/client", post(create_client))
        .route(
            "/api/mcp/client/{id}",
            put(update_client).delete(delete_client).get(get_client),
        )
        .route("/api/mcp/client/{id}/reconnect", post(reconnect_client))
        .route("/api/mcp/client/{id}/refresh-tools", post(refresh_tools))
        .route("/api/mcp/library", get(library))
        .route("/api/mcp/library/filterdata", get(library_filterdata))
        .route("/v1/mcp/tool/execute", post(execute_tool))
        .route(
            "/mcp",
            post(gateway_post).get(gateway_get).delete(gateway_delete),
        )
        .route(
            "/mcp/{slug}",
            post(gateway_post_slug)
                .get(gateway_get)
                .delete(gateway_delete),
        )
}

/// Management error in Bifrost's `SendError` shape (`{"error":{"message":...}}`),
/// which the Console's `getErrorMessage` reads.
fn send_error(status: u16, message: impl Into<String>) -> Response {
    let body = OgrError {
        is_ogr_error: false,
        status_code: Some(status),
        error: ErrorField {
            message: message.into(),
            kind: None,
            code: None,
        },
        extra_fields: None,
    };
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

fn manage_error(e: ManageError) -> Response {
    send_error(e.status, e.message)
}

fn success(message: &str) -> Response {
    Json(json!({"status": "success", "message": message})).into_response()
}

/// A virtual key's `mcp_configs` as the Console reads them (Bifrost
/// `TableVirtualKeyMCPConfig`): each entry carries an `mcp_client` object
/// with at least the client's `name` (entries are stored by name).
pub fn vk_mcp_configs_json(configs: &[Value]) -> Value {
    Value::Array(
        configs
            .iter()
            .map(|e| {
                let mut e = e.clone();
                if !e.is_object() {
                    return e;
                }
                if e.get("tools_to_execute").is_none_or(Value::is_null) {
                    e["tools_to_execute"] = json!([]);
                }
                if e.get("mcp_client").is_none_or(|m| !m.is_object()) {
                    let name = e.get("mcp_client_name").cloned().unwrap_or(Value::Null);
                    let mut c = json!({"name": name});
                    if let Some(id) = e.get("mcp_client_id").filter(|v| v.is_string()) {
                        c["client_id"] = id.clone();
                    }
                    e["mcp_client"] = c;
                }
                e
            })
            .collect(),
    )
}

/// Bifrost `MCPClientResponse`.
fn client_json(s: &ClientSnapshot) -> Value {
    let mut config = serde_json::to_value(s.config.redacted()).unwrap_or_default();
    if config.get("is_ping_available").is_none() {
        config["is_ping_available"] = json!(true);
    }
    let mut v = json!({
        "config": config,
        "tools": s.tools.iter().map(tools::api_tool).collect::<Vec<_>>(),
        "state": s.state.as_str(),
        "vk_configs": [],
        "resources": s.catalog.resources,
        "resource_templates": s.catalog.resource_templates,
        "prompts": s.catalog.prompts,
    });
    if let Some(f) = &s.last_failure {
        v["last_failure"] = serde_json::to_value(f).unwrap_or_default();
    }
    v
}

fn csv(q: &HashMap<String, String>, key: &str) -> Vec<String> {
    q.get(key)
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn bool_param(q: &HashMap<String, String>, key: &str) -> Result<Option<bool>, String> {
    match q.get(key).map(String::as_str) {
        None | Some("") => Ok(None),
        Some("true") | Some("1") | Some("t") | Some("TRUE") | Some("True") => Ok(Some(true)),
        Some("false") | Some("0") | Some("f") | Some("FALSE") | Some("False") => Ok(Some(false)),
        Some(_) => Err(format!("Invalid {key} parameter: must be a boolean")),
    }
}

fn usize_param(q: &HashMap<String, String>, key: &str) -> Result<usize, String> {
    match q.get(key).map(String::as_str) {
        None | Some("") => Ok(0),
        Some(s) => match s.parse::<i64>() {
            Ok(n) if n >= 0 => Ok(n as usize),
            Ok(_) => Err(format!("Invalid {key} parameter: must be non-negative")),
            Err(_) => Err(format!("Invalid {key} parameter: must be a number")),
        },
    }
}

/// `GET /api/mcp/clients` — paginated, filterable list merged with live state.
async fn list_clients(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let states = csv(&q, "state");
    if states.iter().any(|s| s != "healthy" && s != "unstable") {
        return send_error(
            400,
            "Invalid state parameter: must be 'healthy' or 'unstable'",
        );
    }
    let parsed = (|| -> Result<_, String> {
        let limit = usize_param(&q, "limit")?;
        let offset = usize_param(&q, "offset")?;
        let code_mode = bool_param(&q, "code_mode")?;
        let disabled = bool_param(&q, "disabled")?;
        // `allowed_by_default` replaced `all_virtual_keys`; the new name wins.
        let allowed_by_default = match bool_param(&q, "allowed_by_default")? {
            Some(v) => Some(v),
            None => bool_param(&q, "all_virtual_keys")?,
        };
        Ok((limit, offset, code_mode, disabled, allowed_by_default))
    })();
    let (limit, offset, code_mode, disabled, allowed_by_default) = match parsed {
        Ok(p) => p,
        Err(e) => return send_error(400, e),
    };
    let limit = if limit == 0 { 25 } else { limit.min(100) };
    let search = q
        .get("search")
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    let server = q.get("server").cloned().unwrap_or_default();
    let ctypes = csv(&q, "connection_type");
    let atypes = csv(&q, "auth_type");
    let want_healthy = states.iter().any(|s| s == "healthy");
    let want_unstable = states.iter().any(|s| s == "unstable");

    let all: Vec<ClientSnapshot> = state
        .mcp
        .list_clients()
        .into_iter()
        .filter(|c| search.is_empty() || c.config.name.to_lowercase().contains(&search))
        .filter(|c| server.is_empty() || c.config.id == server)
        .filter(|c| {
            ctypes.is_empty()
                || ctypes
                    .iter()
                    .any(|t| t == c.config.connection_type.as_str())
        })
        .filter(|c| atypes.is_empty() || atypes.contains(&c.config.auth_type))
        .filter(|c| code_mode.is_none_or(|v| c.config.is_code_mode_client == v))
        .filter(|c| disabled.is_none_or(|v| c.config.disabled == v))
        .filter(|c| allowed_by_default != Some(true) || c.config.allow_by_default)
        .filter(|c| {
            if want_healthy == want_unstable {
                return true;
            }
            let healthy = c.state == ogr_mcp::ConnectionState::Healthy;
            healthy == want_healthy
        })
        .collect();
    let total = all.len();
    let page: Vec<Value> = all
        .iter()
        .skip(offset)
        .take(limit)
        .map(client_json)
        .collect();
    Json(json!({
        "clients": page,
        "count": page.len(),
        "total_count": total,
        "limit": limit,
        "offset": offset,
    }))
    .into_response()
}

/// `GET /api/mcp/client/{id}` (not in Bifrost; convenient for agents and the CLI).
async fn get_client(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    match state.mcp.get_client(&id) {
        Some(c) => Json(client_json(&c)).into_response(),
        None => send_error(404, "MCP client not found"),
    }
}

/// `POST /api/mcp/client` — validate, connect, persist. OAuth clients answer
/// `pending_oauth` with the authorize URL (persisted on `complete-oauth`);
/// `per_user_headers` clients are verified with the admin's `user_headers`.
async fn create_client(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(raw) = serde_json::from_slice::<Value>(&body) else {
        return send_error(400, "Invalid request payload");
    };
    crate::handlers::mcp_oauth::note_base_url(&state, &headers);
    let mut cfg = match config_from_create_request(&raw) {
        Ok(c) => c,
        Err(e) => return send_error(400, e),
    };
    if cfg.connection_type == ogr_mcp::ConnectionType::Openapi {
        // Fetch a spec_url once, stamp the document metadata, check tool names.
        match ogr_mcp::openapi::load_for_create(&mut cfg).await {
            Ok(api) => {
                let names = ogr_mcp::openapi::tool_names(&api);
                let unknown: Vec<&String> = cfg
                    .tools_to_execute
                    .iter()
                    .flatten()
                    .filter(|t| *t != "*" && !names.contains_key(*t))
                    .collect();
                if !unknown.is_empty() {
                    return send_error(
                        400,
                        format!(
                            "unknown tools in tools_to_execute: {}",
                            unknown
                                .iter()
                                .map(|s| s.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    );
                }
            }
            Err(e) => return send_error(400, e),
        }
    }
    match cfg.auth_type.as_str() {
        "oauth" | "per_user_oauth" => {
            let settings = raw
                .get("oauth_config")
                .filter(|v| v.is_object())
                .map(|v| serde_json::from_value::<ogr_mcp::OAuthSettings>(v.clone()));
            let settings = match settings.transpose() {
                Ok(s) => s,
                Err(e) => return send_error(400, format!("Invalid oauth_config: {e}")),
            };
            match state.mcp.begin_oauth_create(cfg, settings).await {
                Ok(v) => Json(v).into_response(),
                Err(e) => manage_error(e),
            }
        }
        "per_user_headers" => {
            let samples: Option<std::collections::BTreeMap<String, String>> = raw
                .get("user_headers")
                .cloned()
                .and_then(|h| serde_json::from_value(h).ok());
            cfg.normalize();
            if let Err(e) = cfg.validate() {
                return send_error(400, e);
            }
            let mut tools = None;
            if let Some(s) = samples {
                match state.mcp.verify_and_store_admin_headers(&cfg, s).await {
                    Ok(n) => tools = Some(n),
                    Err(e) => return manage_error(e),
                }
            }
            match state.mcp.add_client(cfg).await {
                Ok(()) => success(&match tools {
                    Some(n) => format!(
                        "MCP client registered. {n} tools discovered. Each user will submit their own headers on first tool use."
                    ),
                    None => "MCP client registered. Verify it with sample header values (verify-headers) to discover its tools.".into(),
                }),
                Err(e) => manage_error(e),
            }
        }
        _ => match state.mcp.add_client(cfg).await {
            Ok(()) => success("MCP client connected successfully"),
            Err(e) => manage_error(e),
        },
    }
}

/// `PUT /api/mcp/client/{id}` — partial update (omitted fields keep their values).
async fn update_client(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let Ok(patch) = serde_json::from_slice::<Value>(&body) else {
        return send_error(400, "Invalid request payload");
    };
    match state.mcp.update_client(&id, &patch).await {
        Ok(message) => success(&message),
        Err(e) => manage_error(e),
    }
}

async fn delete_client(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    match state.mcp.remove_client(&id).await {
        Ok(()) => success("MCP client removed successfully"),
        Err(e) => manage_error(e),
    }
}

async fn reconnect_client(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    match state.mcp.reconnect_client(&id).await {
        Ok(()) => success("MCP client reconnected successfully"),
        Err(e) => manage_error(e),
    }
}

async fn refresh_tools(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    match state.mcp.refresh_client_tools(&id).await {
        Ok(n) => Json(json!({
            "status": "success",
            "message": "MCP client tools refreshed successfully",
            "tool_count": n,
        }))
        .into_response(),
        Err(e) => manage_error(e),
    }
}

/// The MCP server catalog (Bifrost syncs it from a remote registry) is not
/// ported yet; answer an empty catalog so the Console page renders.
async fn library(Query(q): Query<HashMap<String, String>>) -> Response {
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .filter(|l| *l > 0)
        .unwrap_or(25)
        .min(100);
    let offset = q
        .get("offset")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(0);
    Json(json!({"servers": [], "count": 0, "total_count": 0, "limit": limit, "offset": offset}))
        .into_response()
}

async fn library_filterdata() -> Response {
    Json(json!({"categories": [], "connection_types": [], "auth_types": [], "tags": []}))
        .into_response()
}

/// `POST /v1/mcp/tool/execute?format=chat|responses`.
async fn execute_tool(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let format = q
        .get("format")
        .map(|f| f.to_ascii_lowercase())
        .unwrap_or_default();
    let mut ctx = context_from_headers(RequestType::ChatCompletion, &headers);
    ctx.integration = Some("mcp".into());
    // Resolve the virtual key and its MCP grant (refuses unknown/inactive/expired keys).
    state.governance.authorize_mcp(&mut ctx)?;
    crate::handlers::mcp_oauth::note_base_url(&state, &headers);
    match format.as_str() {
        "" | "chat" => {
            let tc: ToolCall = serde_json::from_slice(&body)
                .map_err(|_| OgrError::bad_request("Invalid request payload"))?;
            Ok(Json(state.mcp.execute_chat_tool(&mut ctx, &tc).await?))
        }
        "responses" => {
            let item: Value = serde_json::from_slice(&body)
                .ok()
                .filter(Value::is_object)
                .ok_or_else(|| OgrError::bad_request("Invalid request payload"))?;
            Ok(Json(
                state.mcp.execute_responses_tool(&mut ctx, &item).await?,
            ))
        }
        _ => {
            Err(OgrError::bad_request("Invalid format value, must be 'chat' or 'responses'").into())
        }
    }
}

// ------------------------------------------------------------ /mcp gateway

async fn gateway_post(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    gateway(state, None, headers, body).await
}

async fn gateway_post_slug(
    State(state): State<SharedState>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    gateway(state, Some(slug), headers, body).await
}

fn is_localhost_origin(origin: &str) -> bool {
    let host = origin.split("://").nth(1).unwrap_or(origin);
    let host = host.split('/').next().unwrap_or(host);
    let bare = if host.starts_with('[') {
        host.split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        host.rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host)
            .to_string()
    };
    matches!(
        bare.as_str(),
        "localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]" | "[::]"
    )
}

/// `https://*.example.com` style patterns.
fn wildcard_match(origin: &str, pattern: &str) -> bool {
    match pattern.split_once('*') {
        Some((pre, post)) => {
            origin.len() >= pre.len() + post.len()
                && origin.starts_with(pre)
                && origin.ends_with(post)
        }
        None => origin == pattern,
    }
}

/// DNS-rebinding guard for `/mcp` (Bifrost `refuseOrigin`): requests without
/// an `Origin` (non-browser clients) pass; localhost always passes; otherwise
/// the origin must be listed in `client_config.allowed_origins`. Without
/// inference auth, `"*"` does not count (a rebound page would match it).
fn mcp_origin_allowed(client: &Value, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()) else {
        return true;
    };
    if is_localhost_origin(origin) {
        return true;
    }
    let enforce = client
        .get("enforce_auth_on_inference")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let origin = origin.trim_end_matches('/');
    client
        .get("allowed_origins")
        .and_then(Value::as_array)
        .is_some_and(|a| {
            a.iter().filter_map(Value::as_str).any(|e| {
                let e = e.trim_end_matches('/');
                if e == "*" {
                    return enforce;
                }
                e.eq_ignore_ascii_case(origin) || (e.contains('*') && wildcard_match(origin, e))
            })
        })
}

/// Admission for `/mcp` (Bifrost `admit`): origin, credential, governance
/// grant and slug. Returns the prepared context or the refusal to send.
#[allow(clippy::result_large_err)]
fn admit_gateway(
    state: &SharedState,
    slug: Option<&str>,
    headers: &HeaderMap,
) -> Result<ogr_core::Context, Response> {
    let client = state.store.client_config();
    crate::handlers::mcp_oauth::note_base_url(state, headers);
    if !mcp_origin_allowed(&client, headers) {
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|o| o.to_str().ok())
            .unwrap_or_default();
        return Err(send_error(
            403,
            format!(
                "Requests to /mcp from origin {origin:?} are refused; list the origin in client_config.allowed_origins (localhost origins are always allowed)."
            ),
        ));
    }
    let mut ctx = context_from_headers(RequestType::ChatCompletion, headers);
    ctx.integration = Some("mcp".into());
    let enforce = client
        .get("enforce_auth_on_inference")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // With dashboard auth on, the middleware already admitted an admin credential.
    let dashboard_auth = state.store.auth_config().is_some_and(|a| a.is_enabled);
    if enforce && ctx.virtual_key.is_none() && !dashboard_auth {
        return Err(send_error(
            401,
            "virtual key required to access mcp server; set one of x-ogr-vk, Authorization: Bearer <vk>, x-api-key in your MCP client config",
        ));
    }
    if let Err(e) = state.governance.authorize_mcp(&mut ctx) {
        return Err(ApiError(e).into_response());
    }
    if slug.is_some() && state.mcp.resolve_gateway_scope(&ctx, slug).is_none() {
        return Err(send_error(403, "access_denied"));
    }
    Ok(ctx)
}

async fn gateway(
    state: SharedState,
    slug: Option<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut ctx = match admit_gateway(&state, slug.as_deref(), &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"jsonrpc": "2.0", "id": null,
                            "error": {"code": -32700, "message": format!("Parse error: {e}")}})),
            )
                .into_response();
        }
    };
    if let Some(token) = wants_progress(&headers, &msg) {
        return gateway_with_progress(state, slug, ctx, msg, token);
    }
    let is_initialize = msg.get("method").and_then(Value::as_str) == Some("initialize");
    match state
        .mcp
        .handle_gateway_message(&mut ctx, slug.as_deref(), msg)
        .await
    {
        None => StatusCode::ACCEPTED.into_response(),
        Some(reply) => {
            let mut resp = Json(reply).into_response();
            if is_initialize && let Ok(v) = uuid::Uuid::new_v4().to_string().parse() {
                resp.headers_mut().insert("mcp-session-id", v);
            }
            resp
        }
    }
}

/// The caller's progress token on a `tools/call` it accepts a stream for.
fn wants_progress(headers: &HeaderMap, msg: &Value) -> Option<Value> {
    let streams = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("text/event-stream"));
    if !streams || msg["method"] != "tools/call" || msg["id"].is_null() {
        return None;
    }
    let token = &msg["params"]["_meta"]["progressToken"];
    (token.is_string() || token.is_i64() || token.is_u64()).then(|| token.clone())
}

/// Answer as a stream: the upstream's progress under the caller's own token,
/// then the reply.
fn gateway_with_progress(
    state: SharedState,
    slug: Option<String>,
    mut ctx: ogr_core::Context,
    msg: Value,
    token: Value,
) -> Response {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    ogr_mcp::progress::report_to(&mut ctx, tx);
    let event = |v: &Value| {
        Ok::<_, std::convert::Infallible>(Bytes::from(format!("event: message\ndata: {v}\n\n")))
    };
    let stream = async_stream::stream! {
        let notify = |mut params: Value| {
            params["progressToken"] = token.clone();
            event(&json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": params}))
        };
        let call = state.mcp.handle_gateway_message(&mut ctx, slug.as_deref(), msg);
        tokio::pin!(call);
        let reply = loop {
            tokio::select! {
                biased;
                Some(p) = rx.recv() => yield notify(p),
                reply = &mut call => break reply,
            }
        };
        // What arrived ahead of the result goes ahead of it.
        while let Ok(p) = rx.try_recv() {
            yield notify(p);
        }
        if let Some(reply) = reply {
            yield event(&reply);
        }
    };
    let mut resp = Response::new(axum::body::Body::from_stream(stream));
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        "text/event-stream".parse().expect("valid"),
    );
    h.insert(header::CACHE_CONTROL, "no-cache".parse().expect("valid"));
    resp
}

/// No server-initiated stream is offered (tools are static per request).
async fn gateway_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST, DELETE")],
        "Method Not Allowed",
    )
        .into_response()
}

async fn gateway_delete() -> Response {
    StatusCode::OK.into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use ogr_core::Engine;
    use ogr_mcp::McpManager;
    use tower::ServiceExt;

    use super::*;
    use crate::state::AppState;

    async fn app() -> Router {
        let db = ogr_framework::db::open_memory().await.unwrap();
        let engine = Arc::new(Engine::default());
        let mcp = Arc::new(McpManager::new(engine.clone(), Some(db.clone())));
        mcp.bootstrap(None).await.unwrap();
        let store = ogr_framework::configstore::ConfigStore::new(db.clone())
            .await
            .unwrap();
        let governance = ogr_governance::Governance::new(store.clone())
            .await
            .unwrap();
        let state: SharedState = Arc::new(AppState {
            app_dir: std::env::temp_dir(),
            catalog: ogr_modelcatalog::ModelCatalog::embedded(),
            config: None,
            guardrails: ogr_guardrails_gateway::GuardrailService::new(db.clone()),
            relays: ogr_relays::RelayService::new(db.clone()),
            webhooks: ogr_webhooks::WebhookService::new(db.clone()),
            async_jobs: ogr_webhooks::AsyncJobs::new(db.clone()),
            edge: ogr_edge_control::EdgeService::new(db.clone()),
            sandboxes: Default::default(),
            rss: crate::handlers::rss::RssService::new(db.clone()),
            db,
            plugins: crate::plugins::PluginManager::new(engine.clone(), store.clone()),
            engine,
            mcp,
            observability: Default::default(),
            store,
            governance,
            agents: Default::default(),
            adaptive: Default::default(),
            cluster: Default::default(),
            responses: Default::default(),
        });
        routes().with_state(state)
    }

    async fn call(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v)
    }

    /// In-process streamable-HTTP MCP upstream (JSON replies).
    async fn upstream() -> String {
        async fn handle(body: Bytes) -> Response {
            let msg: Value = serde_json::from_slice(&body).unwrap();
            match ogr_mcp::testing::handle(&msg) {
                Some(r) => Json(r).into_response(),
                None => StatusCode::ACCEPTED.into_response(),
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/mcp", post(handle));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/mcp")
    }

    // Bifrost #10461: upstream progress reaches the caller under its own token,
    // ahead of the result.
    #[tokio::test]
    async fn gateway_relays_upstream_progress() {
        async fn handle(body: Bytes) -> Response {
            let msg: Value = serde_json::from_slice(&body).unwrap();
            let Some(reply) = ogr_mcp::testing::handle(&msg) else {
                return StatusCode::ACCEPTED.into_response();
            };
            if msg["method"] != "tools/call" {
                return Json(reply).into_response();
            }
            let token = &msg["params"]["_meta"]["progressToken"];
            assert_ne!(token, "mine", "the caller's token stays here");
            let note = |token: Value, progress: Value| {
                json!({"jsonrpc": "2.0", "method": "notifications/progress",
                    "params": {"progressToken": token, "progress": progress, "total": 2, "message": "m", "x": 1}})
            };
            let mut msgs = vec![];
            if !token.is_null() {
                msgs.push(note(token.clone(), json!(1)));
                msgs.push(note(json!("someone-else"), json!(9)));
                msgs.push(note(token.clone(), json!("NaN")));
                msgs.push(note(token.clone(), json!(2)));
            }
            msgs.push(reply);
            let body: String = msgs.iter().map(|m| format!("data: {m}\n\n")).collect();
            ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", l.local_addr().unwrap());
        let up = Router::new().route("/mcp", post(handle));
        tokio::spawn(async move { axum::serve(l, up).await.unwrap() });
        let app = app().await;
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "up", "connection_type": "http",
            "connection_string": url, "tools_to_execute": ["*"], "allow_by_default": true}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");

        let send = |meta: Value, accept: &'static str| {
            let app = app.clone();
            async move {
                let body = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
                    "name": "up-echo", "arguments": {"text": "hi"}, "_meta": meta}});
                let req = Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("accept", accept)
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                String::from_utf8(b.to_vec()).unwrap()
            }
        };
        const BOTH: &str = "application/json, text/event-stream";
        let text = send(json!({"progressToken": "mine"}), BOTH).await;
        let msgs: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|d| serde_json::from_str(d).unwrap())
            .collect();
        assert_eq!(msgs.len(), 3, "{text}");
        for (m, n) in msgs.iter().zip([1, 2]) {
            assert_eq!(
                m["params"],
                json!({"progressToken": "mine", "progress": n, "total": 2, "message": "m"})
            );
        }
        assert_eq!(msgs[2]["id"], 7);
        assert!(msgs[2]["result"].is_object(), "{text}");

        // Without a token, or where the caller takes no stream: only the result.
        for (meta, accept) in [
            (json!({}), BOTH),
            (json!({"progressToken": 1}), "application/json"),
        ] {
            let v: Value = serde_json::from_str(&send(meta, accept).await).unwrap();
            assert_eq!(v["id"], 7);
        }
    }

    #[tokio::test]
    async fn management_and_gateway_endpoints() {
        let upstream_url = upstream().await;
        let app = app().await;
        let (s, v) = call(&app, "GET", "/api/mcp/clients", Value::Null).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["total_count"], 0);
        assert_eq!(v["limit"], 25);

        // Validation errors use the Bifrost error envelope.
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "bad-name", "connection_type": "stdio", "stdio_config": {"command": "x"}}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"]["message"], "name cannot contain hyphens");

        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "local", "connection_type": "http",
                   "connection_string": upstream_url,
                   "tools_to_execute": ["*"], "tool_sync_interval": 10}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "success");

        let (_, v) = call(&app, "GET", "/api/mcp/clients?search=LOC", Value::Null).await;
        assert_eq!(v["count"], 1);
        let client = &v["clients"][0];
        assert_eq!(client["state"], "healthy");
        assert_eq!(client["config"]["is_ping_available"], true);
        assert_eq!(client["config"]["tool_sync_interval"], 600_000_000_000u64);
        assert_eq!(client["tools"][0]["name"], "add");
        assert!(client["tools"][0]["parameters"]["properties"].is_object());
        let id = client["config"]["client_id"].as_str().unwrap().to_string();

        // Restrict tools, then execute in both formats.
        let (s, _) = call(
            &app,
            "PUT",
            &format!("/api/mcp/client/{id}"),
            json!({"tools_to_execute": ["echo"]}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, v) = call(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            json!({"id": "c1", "type": "function", "function": {"name": "local-echo", "arguments": "{\"text\":\"yo\"}"}}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(
            v,
            json!({"role": "tool", "content": "yo", "tool_call_id": "c1"})
        );
        let (s, v) = call(
            &app,
            "POST",
            "/v1/mcp/tool/execute?format=responses",
            json!({"type": "function_call", "call_id": "c2", "name": "local-echo", "arguments": "{\"text\":\"r\"}"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["output"], "r");
        let (s, _) = call(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            json!({"function": {"name": "local-add", "arguments": "{}"}}),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Gateway MCP server.
        let (s, v) = call(
            &app,
            "POST",
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["result"]["tools"][0]["name"], "local-echo");
        let (s, v) = call(
            &app,
            "POST",
            "/mcp/local",
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                   "params": {"name": "local-echo", "arguments": {"text": "gw"}}}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["result"]["content"][0]["text"], "gw");
        let (s, _) = call(
            &app,
            "POST",
            "/mcp",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
        assert_eq!(s, StatusCode::ACCEPTED);
        let (s, _) = call(&app, "POST", "/mcp/nope", json!({})).await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, v) = call(
            &app,
            "POST",
            &format!("/api/mcp/client/{id}/refresh-tools"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["tool_count"], 4);
        let (s, _) = call(
            &app,
            "POST",
            &format!("/api/mcp/client/{id}/reconnect"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call(
            &app,
            "DELETE",
            &format!("/api/mcp/client/{id}"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call(
            &app,
            "DELETE",
            &format!("/api/mcp/client/{id}"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    /// Request with optional virtual key and extra headers.
    async fn call_as(
        app: &Router,
        method: &str,
        uri: &str,
        body: Value,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Value) {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = b
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let h = resp.headers().clone();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (
            status,
            h,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn list_tools(app: &Router, uri: &str, vk: Option<&str>) -> (StatusCode, Vec<String>) {
        let h: Vec<(&str, &str)> = vk.map(|v| ("x-ogr-vk", v)).into_iter().collect();
        let (s, _, v) = call_as(
            app,
            "POST",
            uri,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            &h,
        )
        .await;
        let names = v["result"]["tools"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| t["name"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default();
        (s, names)
    }

    #[tokio::test]
    async fn virtual_key_access_virtual_mcps_and_gateway_admission() {
        use ogr_framework::configstore::VirtualKey;
        let upstream_url = upstream().await;
        let state = crate::state::test_state(None).await;
        state.mcp.bootstrap(None).await.unwrap();
        let app = crate::handlers::routes().with_state(state.clone());

        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "local", "connection_type": "http",
                   "connection_string": upstream_url, "tools_to_execute": ["*"]}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let client_id = state.mcp.list_clients()[0].config.id.clone();
        let vk = |id: &str, value: &str, mcp: Value| VirtualKey {
            id: id.into(),
            name: id.into(),
            value: value.into(),
            is_active: true,
            allow_all_providers: true,
            mcp_configs: mcp.as_array().cloned().unwrap_or_default(),
            ..Default::default()
        };
        state
            .store
            .put_virtual_key(&vk(
                "vk-echo",
                "sk-ogr-echo",
                json!([{"mcp_client_name": "local", "tools_to_execute": ["echo"]}]),
            ))
            .await
            .unwrap();
        state
            .store
            .put_virtual_key(&vk("vk-none", "sk-ogr-none", json!([])))
            .await
            .unwrap();
        let mut off = vk("vk-off", "sk-ogr-off", json!([]));
        off.is_active = false;
        state.store.put_virtual_key(&off).await.unwrap();
        state.governance.reload().await.unwrap();

        // Per-key allow-list on the gateway and on direct execution.
        let all = ["local-add", "local-echo", "local-fail", "local-getenv"];
        assert_eq!(list_tools(&app, "/mcp", None).await.1, all);
        assert_eq!(
            list_tools(&app, "/mcp", Some("sk-ogr-echo")).await.1,
            ["local-echo"]
        );
        assert!(
            list_tools(&app, "/mcp", Some("sk-ogr-none"))
                .await
                .1
                .is_empty()
        );
        assert_eq!(
            list_tools(&app, "/mcp", Some("sk-ogr-off")).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            list_tools(&app, "/mcp", Some("sk-ogr-unknown")).await.0,
            StatusCode::UNAUTHORIZED
        );
        let exec = |name: &str| json!({"id": "c", "type": "function", "function": {"name": name, "arguments": "{\"text\":\"x\"}"}});
        let (s, _, _) = call_as(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            exec("local-add"),
            &[("x-ogr-vk", "sk-ogr-echo")],
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, v) = call_as(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            exec("local-echo"),
            &[("x-ogr-vk", "sk-ogr-echo")],
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        // Direct client slug: reachable only when the key grants the client.
        assert_eq!(
            list_tools(&app, "/mcp/local", Some("sk-ogr-none")).await.0,
            StatusCode::FORBIDDEN
        );

        // allow_by_default opens the client to keys that do not configure it.
        let (s, _) = call(
            &app,
            "PUT",
            &format!("/api/mcp/client/{client_id}"),
            json!({"allow_by_default": true}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(list_tools(&app, "/mcp", Some("sk-ogr-none")).await.1, all);
        assert_eq!(
            list_tools(&app, "/mcp", Some("sk-ogr-echo")).await.1,
            ["local-echo"]
        );
        let (s, _) = call(
            &app,
            "PUT",
            &format!("/api/mcp/client/{client_id}"),
            json!({"allow_by_default": false}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        // Virtual MCPs.
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/virtual-mcps",
            json!({"name": "Support Tools", "tools": [{"mcp_client_id": "local", "tool_names": ["*"]}]}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"]["message"], "invalid MCP client IDs: local");
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/virtual-mcps",
            json!({"name": "Support Tools", "description": "adds",
                   "instructions": "Use add for sums.",
                   "tools": [{"mcp_client_id": client_id, "tool_names": ["add"]}]}),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        let vm = &v["virtual_mcp"];
        assert_eq!(vm["endpoint_slug"], "support-tools");
        assert_eq!(vm["enabled"], true);
        assert_eq!(vm["virtual_key_ids"], json!([]));
        let vid = vm["id"].as_i64().unwrap();
        // Slugs share the namespace with MCP clients.
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/virtual-mcps",
            json!({"name": "other", "endpoint_slug": "local", "tools": []}),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
        assert_eq!(
            v["error"]["message"],
            "an MCP endpoint with this slug already exists"
        );
        // Derived slug collisions are suffixed.
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/virtual-mcps",
            json!({"name": "support tools", "tools": [], "enabled": false}),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
        assert_eq!(v["virtual_mcp"]["endpoint_slug"], "support-tools-2");
        let vid2 = v["virtual_mcp"]["id"].as_i64().unwrap();

        // Not attached → 403; attached → only the bundle on the slug, union on /mcp.
        assert_eq!(
            list_tools(&app, "/mcp/support-tools", Some("sk-ogr-echo"))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            list_tools(&app, "/mcp/support-tools", None).await.0,
            StatusCode::FORBIDDEN
        );
        let (s, v) = call(
            &app,
            "POST",
            &format!("/api/mcp/virtual-mcps/{vid}/virtual-keys/nope"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
        let (s, _) = call(
            &app,
            "POST",
            &format!("/api/mcp/virtual-mcps/{vid}/virtual-keys/vk-echo"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            list_tools(&app, "/mcp/support-tools", Some("sk-ogr-echo"))
                .await
                .1,
            ["local-add"]
        );
        assert_eq!(
            list_tools(&app, "/mcp", Some("sk-ogr-echo")).await.1,
            ["local-add", "local-echo"]
        );
        let (_, _, v) = call_as(
            &app,
            "POST",
            "/mcp/support-tools",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            &[("x-ogr-vk", "sk-ogr-echo")],
        )
        .await;
        assert!(
            v["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("<virtual_mcp name=\"Support Tools\">\nUse add for sums.")
        );
        // A tool outside the bundle cannot be called through the slug.
        let (_, _, v) = call_as(
            &app,
            "POST",
            "/mcp/support-tools",
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                   "params": {"name": "local-echo", "arguments": {"text": "x"}}}),
            &[("x-ogr-vk", "sk-ogr-echo")],
        )
        .await;
        assert_eq!(v["result"]["isError"], true);
        // Disabled Virtual MCPs are not served.
        let (s, _) = call(
            &app,
            "POST",
            &format!("/api/mcp/virtual-mcps/{vid2}/virtual-keys/vk-echo"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            list_tools(&app, "/mcp/support-tools-2", Some("sk-ogr-echo"))
                .await
                .0,
            StatusCode::FORBIDDEN
        );

        // Reads: list/get, VK detail, tool-group alias.
        let (_, v) = call(
            &app,
            "GET",
            "/api/mcp/virtual-mcps?search=SUPPORT",
            Value::Null,
        )
        .await;
        assert_eq!(v["total_count"], 2);
        assert_eq!(v["virtual_mcps"][0]["virtual_key_ids"], json!(["vk-echo"]));
        let (_, v) = call(
            &app,
            "GET",
            &format!("/api/mcp/virtual-mcps?mcp_client_id={client_id}"),
            Value::Null,
        )
        .await;
        assert_eq!(v["total_count"], 1);
        let (_, v) = call(
            &app,
            "GET",
            "/api/governance/virtual-keys/vk-echo",
            Value::Null,
        )
        .await;
        assert_eq!(v["virtual_mcp_ids"], json!([vid, vid2]));
        assert_eq!(
            v["virtual_key"]["mcp_configs"][0]["mcp_client"]["name"],
            "local"
        );
        let (s, h, v) = call_as(&app, "GET", "/api/mcp/tool-groups", Value::Null, &[]).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["mcp_tool_groups"].as_array().unwrap().len(), 2);
        assert!(h.get("link").is_some() && h.get("warning").is_some());
        let (s, v) = call(
            &app,
            "PUT",
            &format!("/api/mcp/virtual-mcps/{vid}"),
            json!({"endpoint_slug": "ignored", "enabled": false}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["virtual_mcp"]["endpoint_slug"], "support-tools");
        assert_eq!(v["virtual_mcp"]["virtual_key_ids"], json!(["vk-echo"]));
        // Disabled: the bundle no longer adds tools on /mcp either.
        assert_eq!(
            list_tools(&app, "/mcp", Some("sk-ogr-echo")).await.1,
            ["local-echo"]
        );
        let (s, _) = call(
            &app,
            "DELETE",
            &format!("/api/mcp/virtual-mcps/{vid}/virtual-keys/vk-echo"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call(
            &app,
            "DELETE",
            &format!("/api/mcp/virtual-mcps/{vid}"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call(
            &app,
            "GET",
            &format!("/api/mcp/virtual-mcps/{vid}"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn gateway_origin_prompts_and_resources() {
        let upstream_url = upstream().await;
        let state = crate::state::test_state(None).await;
        state.mcp.bootstrap(None).await.unwrap();
        let app = crate::handlers::routes().with_state(state.clone());
        let (s, _) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "docs", "connection_type": "http",
                   "connection_string": upstream_url, "tools_to_execute": ["*"],
                   "resources_to_expose": ["mem://readme", "mem://notes/{id}"]}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        // Origin guard: localhost passes, a foreign origin needs allow-listing.
        let rpc = |m: &str, p: Value| json!({"jsonrpc": "2.0", "id": 1, "method": m, "params": p});
        let (s, _, _) = call_as(
            &app,
            "POST",
            "/mcp",
            rpc("ping", json!({})),
            &[("origin", "http://evil.example")],
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _, _) = call_as(
            &app,
            "POST",
            "/mcp",
            rpc("ping", json!({})),
            &[("origin", "http://localhost:5173")],
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        state
            .store
            .update_client_config(&json!({"allowed_origins": ["*"]}))
            .await
            .unwrap();
        let (s, _, _) = call_as(
            &app,
            "POST",
            "/mcp",
            rpc("ping", json!({})),
            &[("origin", "http://evil.example")],
        )
        .await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "\"*\" does not count without inference auth"
        );
        state
            .store
            .update_client_config(&json!({"allowed_origins": ["https://*.example.com"]}))
            .await
            .unwrap();
        let (s, _, _) = call_as(
            &app,
            "POST",
            "/mcp",
            rpc("ping", json!({})),
            &[("origin", "https://app.example.com")],
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        // Inference auth enforced: a key is required.
        state
            .store
            .update_client_config(&json!({"enforce_auth_on_inference": true}))
            .await
            .unwrap();
        let (s, _, _) = call_as(&app, "POST", "/mcp", rpc("ping", json!({})), &[]).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        state
            .store
            .update_client_config(&json!({"enforce_auth_on_inference": false}))
            .await
            .unwrap();

        // Prompts and resources pass through.
        let (_, _, v) = call_as(&app, "POST", "/mcp", rpc("initialize", json!({})), &[]).await;
        assert!(v["result"]["capabilities"]["prompts"].is_object());
        assert!(v["result"]["capabilities"]["resources"].is_object());
        let (_, _, v) = call_as(&app, "POST", "/mcp", rpc("prompts/list", json!({})), &[]).await;
        assert_eq!(v["result"]["prompts"][0]["name"], "docs-greet");
        let (_, _, v) = call_as(
            &app,
            "POST",
            "/mcp",
            rpc(
                "prompts/get",
                json!({"name": "docs-greet", "arguments": {"who": "ogr"}}),
            ),
            &[],
        )
        .await;
        assert_eq!(v["result"]["messages"][0]["content"]["text"], "Hello, ogr!");
        let (_, _, v) = call_as(&app, "POST", "/mcp", rpc("resources/list", json!({})), &[]).await;
        assert_eq!(v["result"]["resources"][0]["uri"], "mem://readme");
        let (_, _, v) = call_as(
            &app,
            "POST",
            "/mcp",
            rpc("resources/templates/list", json!({})),
            &[],
        )
        .await;
        assert_eq!(
            v["result"]["resourceTemplates"][0]["uriTemplate"],
            "mem://notes/{id}"
        );
        let (_, _, v) = call_as(
            &app,
            "POST",
            "/mcp",
            rpc("resources/read", json!({"uri": "mem://notes/7"})),
            &[],
        )
        .await;
        assert_eq!(
            v["result"]["contents"][0]["text"],
            "content of mem://notes/7"
        );
        let (_, _, v) = call_as(
            &app,
            "POST",
            "/mcp",
            rpc("resources/read", json!({"uri": "mem://secret"})),
            &[],
        )
        .await;
        assert_eq!(v["error"]["code"], -32002);
        // The management API shows the catalog.
        let (_, v) = call(&app, "GET", "/api/mcp/clients", Value::Null).await;
        assert_eq!(v["clients"][0]["prompts"][0]["name"], "greet");
        assert_eq!(v["clients"][0]["resources"][0]["uri"], "mem://readme");
    }

    /// Fake OAuth authorization server + MCP server that requires either the
    /// issued bearer token or a known `X-API-Key`.
    async fn protected_upstream() -> String {
        use axum::extract::Form;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let b = base.clone();
        let b2 = base.clone();
        async fn mcp(headers: HeaderMap, body: Bytes) -> Response {
            let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
            let ok =
                h("authorization") == "Bearer tok-1" || matches!(h("x-api-key"), "k1" | "admin-k");
            if !ok {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            let msg: Value = serde_json::from_slice(&body).unwrap();
            match ogr_mcp::testing::handle(&msg) {
                Some(r) => Json(r).into_response(),
                None => StatusCode::ACCEPTED.into_response(),
            }
        }
        async fn token(Form(f): Form<HashMap<String, String>>) -> Response {
            let ok = match f.get("grant_type").map(String::as_str) {
                Some("authorization_code") => {
                    f.get("code").map(String::as_str) == Some("good")
                        && f.get("client_id").map(String::as_str) == Some("dyn-client")
                        && f.get("code_verifier").is_some_and(|v| v.len() >= 43)
                }
                Some("refresh_token") => f.get("refresh_token").map(String::as_str) == Some("r1"),
                _ => false,
            };
            if !ok {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid_grant"})),
                )
                    .into_response();
            }
            Json(json!({"access_token": "tok-1", "refresh_token": "r1", "expires_in": 3600, "token_type": "Bearer", "scope": "mcp"}))
                .into_response()
        }
        let app = Router::new()
            .route("/mcp", post(mcp))
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(move || {
                    let b = b.clone();
                    async move {
                        Json(json!({"resource": format!("{b}/mcp"), "authorization_servers": [b]}))
                    }
                }),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(move || {
                    let b = b2.clone();
                    async move {
                        Json(
                            json!({"issuer": b, "authorization_endpoint": format!("{b}/authorize"),
                                    "token_endpoint": format!("{b}/token"),
                                    "registration_endpoint": format!("{b}/register")}),
                        )
                    }
                }),
            )
            .route(
                "/register",
                post(|| async {
                    (
                        StatusCode::CREATED,
                        Json(json!({"client_id": "dyn-client"})),
                    )
                }),
            )
            .route("/token", post(token));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    #[tokio::test]
    // Bifrost #11036: configured and submitted header casing may differ.
    async fn oauth_and_per_user_headers_flows() {
        use ogr_framework::configstore::VirtualKey;
        let base = protected_upstream().await;
        let state = crate::state::test_state(None).await;
        state.mcp.bootstrap(None).await.unwrap();
        let app = crate::handlers::routes().with_state(state.clone());

        // Shared OAuth: discovery + dynamic registration + PKCE.
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "secure", "connection_type": "http",
                   "connection_string": format!("{base}/mcp"),
                   "auth_type": "oauth", "oauth_config": {"scopes": ["mcp"]},
                   "tools_to_execute": ["*"]}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["status"], "pending_oauth");
        let auth_url = v["authorize_url"].as_str().unwrap().to_string();
        assert!(auth_url.starts_with(&format!("{base}/authorize?")));
        assert!(
            auth_url.contains("client_id=dyn-client")
                && auth_url.contains("code_challenge_method=S256")
        );
        let cfg_id = v["oauth_config_id"].as_str().unwrap().to_string();
        assert!(
            state.mcp.list_clients().is_empty(),
            "persisted only on completion"
        );
        let (s, v) = call(
            &app,
            "POST",
            &format!("/api/mcp/client/{cfg_id}/complete-oauth"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        let state_param = auth_url
            .split("state=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let (s, h, _) = call_as(
            &app,
            "GET",
            &format!("/api/oauth/callback?state={state_param}&code=good"),
            Value::Null,
            &[],
        )
        .await;
        assert!(s.is_redirection(), "{s}");
        assert!(h["location"].to_str().unwrap().contains("status=success"));
        let (_, v) = call(
            &app,
            "GET",
            &format!("/api/oauth/config/{cfg_id}/status"),
            Value::Null,
        )
        .await;
        assert_eq!(v["status"], "authorized");
        assert_eq!(v["token_scopes"], "mcp");
        let (s, v) = call(
            &app,
            "POST",
            &format!("/api/mcp/client/{cfg_id}/complete-oauth"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let c = state
            .mcp
            .list_clients()
            .into_iter()
            .find(|c| c.config.name == "secure")
            .unwrap();
        assert_eq!(c.state, ogr_mcp::ConnectionState::Healthy);
        assert_eq!(c.tools.len(), 4);
        let (_, v) = call(
            &app,
            "POST",
            &format!("/api/mcp/client/{}/reauthorize", c.config.id),
            Value::Null,
        )
        .await;
        assert_eq!(v["status"], "pending_oauth");
        assert!(v["flow_id"].is_string());

        // Per-user headers: admin sample values verify + discover; callers submit their own.
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "perkey", "connection_type": "http",
                   "connection_string": format!("{base}/mcp"),
                   "auth_type": "per_user_headers", "per_user_header_keys": ["X-API-Key"],
                   "user_headers": {"X-API-Key": "nope"}, "tools_to_execute": ["*"]}),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "perkey", "connection_type": "http",
                   "connection_string": format!("{base}/mcp"),
                   "auth_type": "per_user_headers", "per_user_header_keys": ["X-API-Key"],
                   "user_headers": {"x-api-key": "admin-k"}, "tools_to_execute": ["*"]}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(
            v["message"]
                .as_str()
                .unwrap()
                .contains("4 tools discovered")
        );
        state
            .store
            .put_virtual_key(&VirtualKey {
                id: "vk-u".into(),
                name: "alice".into(),
                value: "sk-ogr-alice".into(),
                is_active: true,
                mcp_configs: vec![json!({"mcp_client_name": "perkey", "tools_to_execute": ["*"]})],
                ..Default::default()
            })
            .await
            .unwrap();
        state.governance.reload().await.unwrap();
        let exec = json!({"id": "c", "type": "function", "function": {"name": "perkey-echo", "arguments": "{\"text\":\"mine\"}"}});
        let (s, _, v) = call_as(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            exec.clone(),
            &[("x-ogr-vk", "sk-ogr-alice"), ("host", "gw.test")],
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let text = v["content"].as_str().unwrap().to_string();
        assert!(
            text.contains("http://gw.test/workspace/mcp-sessions/auth?flow="),
            "{text}"
        );
        let flow = text
            .split("flow=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_string();
        let (_, v) = call(
            &app,
            "GET",
            &format!("/api/mcp/per-user-headers/flows/{flow}"),
            Value::Null,
        )
        .await;
        assert_eq!(v["required_header_keys"], json!(["X-API-Key"]));
        assert_eq!(v["virtual_key"]["name"], "alice");
        let (_, v) = call(&app, "GET", "/api/mcp/sessions", Value::Null).await;
        assert_eq!(v["sessions"][0]["kind"], "flow");
        let (s, _) = call(
            &app,
            "PUT",
            &format!("/api/mcp/per-user-headers/flows/{flow}"),
            json!({"headers": {"X-API-Key": "bad"}}),
        )
        .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
        let (s, v) = call(
            &app,
            "PUT",
            &format!("/api/mcp/per-user-headers/flows/{flow}"),
            json!({"headers": {"x-api-key": "k1"}}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let (_, _, v) = call_as(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            exec,
            &[("x-ogr-vk", "sk-ogr-alice")],
        )
        .await;
        assert_eq!(v["content"], "mine");
        let (_, v) = call(&app, "GET", "/api/mcp/sessions?kind=header", Value::Null).await;
        assert_eq!(v["total_count"], 1);
        let row = &v["sessions"][0];
        assert_eq!(row["status"], "active");
        assert_eq!(row["virtual_key"]["name"], "alice");
        let (s, v) = call(
            &app,
            "POST",
            &format!("/api/mcp/sessions/{}/reauth", row["id"].as_str().unwrap()),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["kind"], "headers");
        let (s, _) = call(
            &app,
            "DELETE",
            &format!("/api/mcp/sessions/{}", row["id"].as_str().unwrap()),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let (_, v) = call(&app, "GET", "/api/mcp/sessions?kind=header", Value::Null).await;
        assert_eq!(v["total_count"], 0);
    }

    #[tokio::test]
    async fn openapi_servers_preview_create_and_call() {
        // A tiny REST API.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let api = Router::new()
            .route(
                "/pets/{id}",
                get(|Path(id): Path<String>, headers: HeaderMap| async move {
                    if headers.get("x-key").and_then(|v| v.to_str().ok()) != Some("secret") {
                        return (StatusCode::UNAUTHORIZED, "no key").into_response();
                    }
                    Json(json!({"id": id, "name": "rex"})).into_response()
                }),
            )
            .route(
                "/pets",
                post(|Json(b): Json<Value>| async move { Json(json!({"created": b["name"]})) }),
            );
        tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
        let spec = json!({
            "openapi": "3.0.3",
            "info": {"title": "Pets", "version": "1"},
            "servers": [{"url": base}],
            "components": {"securitySchemes": {"key": {"type": "apiKey", "in": "header", "name": "X-Key"}}},
            "security": [{"key": []}],
            "paths": {
                "/pets/{id}": {"get": {"operationId": "getPet",
                    "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}]}},
                "/pets": {"post": {"operationId": "addPet", "requestBody": {"required": true, "content": {
                    "application/json": {"schema": {"type": "object", "required": ["name"],
                        "properties": {"name": {"type": "string"}}}}}}}}
            }
        })
        .to_string();
        let state = crate::state::test_state(None).await;
        state.mcp.bootstrap(None).await.unwrap();
        let app = crate::handlers::routes().with_state(state.clone());

        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/openapi/preview",
            json!({"spec": spec, "client_name": "pets"}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["tool_count"], 2);
        assert_eq!(v["base_url"], base.as_str());
        assert_eq!(v["security_schemes"][0]["param_name"], "X-Key");

        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "pets", "connection_type": "openapi", "tools_to_execute": ["nope"],
                   "openapi_config": {"spec": spec}}),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        let (s, v) = call(
            &app,
            "POST",
            "/api/mcp/client",
            json!({"name": "pets", "connection_type": "openapi", "tools_to_execute": ["*"],
                   "openapi_config": {"spec": spec,
                       "security_credentials": {"key": {"value": "secret"}}}}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let (_, v) = call(&app, "GET", "/api/mcp/clients", Value::Null).await;
        let c = &v["clients"][0];
        assert_eq!(c["state"], "healthy");
        assert_eq!(c["tools"].as_array().unwrap().len(), 2);
        let oc = &c["config"]["openapi_config"];
        assert!(oc.get("spec").is_none(), "document omitted on reads");
        assert_eq!(oc["spec_title"], "Pets");
        assert_ne!(oc["security_credentials"]["key"]["value"], "secret");
        let id = c["config"]["client_id"].as_str().unwrap().to_string();
        let req = Request::builder()
            .uri(format!("/api/mcp/client/{id}/openapi-spec"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let exec = |name: &str, args: Value| json!({"id": "c", "type": "function", "function": {"name": name, "arguments": args.to_string()}});
        let (s, v) = call(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            exec("pets-getPet", json!({"id": "7"})),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(v["content"].as_str().unwrap().contains("\"rex\""), "{v}");
        let (_, v) = call(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            exec("pets-addPet", json!({"name": "fido"})),
        )
        .await;
        assert!(v["content"].as_str().unwrap().contains("fido"), "{v}");

        // Replacing a credential with its redacted form keeps the secret.
        let redacted = state.mcp.get_client(&id).unwrap().config.redacted();
        let red = redacted.extra["openapi_config"]["security_credentials"].clone();
        let (s, _) = call(
            &app,
            "PUT",
            &format!("/api/mcp/client/{id}"),
            json!({"openapi_config": {"security_credentials": red}}),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (_, v) = call(
            &app,
            "POST",
            "/v1/mcp/tool/execute",
            exec("pets-getPet", json!({"id": "8"})),
        )
        .await;
        assert!(v["content"].as_str().unwrap().contains("\"8\""), "{v}");
    }
}
