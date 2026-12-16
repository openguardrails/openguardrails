//! Agent Gateway routes (Bifrost `handlers/agentgateway.go`):
//!
//! * Management (dashboard/API auth): `GET|POST /api/agents`,
//!   `POST /api/agents/inspect`, `GET|PUT|DELETE /api/agents/{name}`,
//!   `GET /api/agents/push-configs`,
//!   `DELETE /api/agents/push-configs/{agent}/{task}/{config}`.
//! * Agent Logs: `GET|DELETE /api/agents/history`, `/history/{stats,histogram,
//!   top-agents,filterdata}`, `GET /api/agents/history/{id}`.
//! * A2A protocol (virtual-key auth): `GET /agents/a2a/{name}/.well-known/agent-card.json`,
//!   `POST /agents/a2a/{name}/json-rpc`, `/agents/a2a/{name}/rest/…`, and the
//!   push ingress `POST /agents/a2a/{name}/push/callback`.

// Early-return helpers hand back ready-made responses; boxing them buys nothing here.
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, RawQuery, State},
    http::{HeaderMap, Method as HttpMethod, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use futures::StreamExt;
use ogr_a2a::protocol::{self, jsonrpc_error_response, jsonrpc_result, query_pairs};
use ogr_a2a::{
    A2aError, AgentGateway, AgentLogStore, Binding, Caller, CreateRequest, HistoryFilter,
    InspectRequest, ManageError, Operation, Outcome, Page, Settings, UpdateRequest,
};
use serde_json::{Value, json};

use crate::handlers::identity::{Caller as Manager, Visibility};
use crate::handlers::util::mgmt_error;
use crate::state::{AppState, SharedState};

/// Lazily-initialized gateway handle on [`AppState`].
#[derive(Default)]
pub struct AgentsState {
    cell: tokio::sync::OnceCell<Arc<AgentGateway>>,
}

impl AgentsState {
    /// Rebuild runtimes from the store, if the gateway is running (after a
    /// cluster peer changed registrations).
    pub async fn reload_if_started(&self) -> anyhow::Result<()> {
        match self.cell.get() {
            Some(g) => g.reload().await,
            None => Ok(()),
        }
    }
}

fn secret_value(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        other => serde_json::from_value::<ogr_mcp::SecretVar>(other.clone())
            .map(|s| s.resolve())
            .unwrap_or_default(),
    }
}

fn settings_from(client: &Value) -> Settings {
    Settings {
        external_url: secret_value(&client["a2a_external_client_url"])
            .trim()
            .trim_end_matches('/')
            .to_string(),
        private_allowlist: client["a2a_private_allowlist"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        store_raw: client["a2a_store_raw_request_response"]
            .as_bool()
            .unwrap_or(false),
        enforce_auth: client["enforce_auth_on_inference"]
            .as_bool()
            .unwrap_or(false),
        disable_content_logging: client["disable_content_logging"].as_bool().unwrap_or(false),
    }
}

/// The gateway, created on first use (bootstrap calls this at startup).
pub async fn gateway(state: &AppState) -> anyhow::Result<Arc<AgentGateway>> {
    state
        .agents
        .cell
        .get_or_try_init(|| async {
            let store = state.store.clone();
            let gw = AgentGateway::new(
                state.db.clone(),
                state.engine.clone(),
                Arc::new(move || settings_from(&store.client_config())),
            )
            .await?;
            if let Some(ls) = state.observability.get().and_then(|o| o.store.clone()) {
                gw.set_logs(AgentLogStore::new(ls.pool().clone()).await?);
            }
            let raw = state.config.as_ref().map(|c| &c.raw);
            let allow_private = raw
                .and_then(|r| r.pointer("/server/a2a_allow_private_push_callbacks"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || std::env::var("OGR_A2A_ALLOW_PRIVATE_PUSH_CALLBACKS").is_ok_and(|v| v == "true");
            gw.set_allow_private_push_callbacks(allow_private);
            gw.spawn_push_worker();
            Ok(gw)
        })
        .await
        .cloned()
}

/// Bootstrap slot: create the gateway and seed `config.json` `agents`.
pub async fn bootstrap(state: &SharedState) -> anyhow::Result<()> {
    let gw = gateway(state).await?;
    let n = gw
        .bootstrap(state.config.as_ref().and_then(|c| c.raw.get("agents")))
        .await?;
    if n > 0 {
        tracing::info!(count = n, "seeded agent registrations from config.json");
    }
    Ok(())
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/agents", get(list_agents).post(create_agent))
        .route("/api/agents/inspect", post(inspect_agent))
        .route("/api/agents/push-configs", get(list_push_configs))
        .route(
            "/api/agents/push-configs/{agent}/{task}/{config}",
            axum::routing::delete(delete_push_config),
        )
        .route(
            "/api/agents/history",
            get(list_history).delete(delete_history),
        )
        .route("/api/agents/history/stats", get(history_stats))
        .route("/api/agents/history/histogram", get(history_histogram))
        .route("/api/agents/history/top-agents", get(history_top_agents))
        .route("/api/agents/history/filterdata", get(history_filterdata))
        .route("/api/agents/history/{id}", get(history_entry))
        .route(
            "/api/agents/{name}",
            get(get_agent).put(update_agent).delete(delete_agent),
        )
        .route(
            "/agents/a2a/{name}/.well-known/agent-card.json",
            get(agent_card),
        )
        .route("/agents/a2a/{name}/json-rpc", post(json_rpc))
        .route("/agents/a2a/{name}/rest/message:send", post(rest))
        .route("/agents/a2a/{name}/rest/message:stream", post(rest))
        .route("/agents/a2a/{name}/rest/tasks", get(rest))
        .route("/agents/a2a/{name}/rest/extendedAgentCard", get(rest))
        .route("/agents/a2a/{name}/rest/{*path}", any(rest))
        .route("/agents/a2a/{name}/push/callback", post(push_callback))
}

// ------------------------------------------------------------ helpers

fn manage(e: ManageError) -> Response {
    mgmt_error(
        StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        e.message,
    )
}

/// Gateway-generated error (`OgrError` shape, `is_ogr_error: true`).
fn gateway_error(status: u16, message: impl Into<String>) -> Response {
    let s = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        s,
        Json(json!({"is_ogr_error": true, "status_code": status, "error": {"message": message.into()}})),
    )
        .into_response()
}

macro_rules! gw {
    ($state:expr) => {
        match gateway(&$state).await {
            Ok(g) => g,
            Err(e) => {
                tracing::error!(error = %e, "agent gateway unavailable");
                return gateway_error(503, "agent gateway is not available");
            }
        }
    };
}

/// Every virtual key ID must exist.
async fn check_vk_ids(state: &AppState, ids: &[String]) -> Result<(), Response> {
    if ids.is_empty() {
        return Ok(());
    }
    let data = state.store.load_governance().await.map_err(|e| {
        tracing::error!(error = %e, "loading governance");
        mgmt_error(StatusCode::INTERNAL_SERVER_ERROR, "agent operation failed")
    })?;
    for id in ids {
        if !data.virtual_keys.iter().any(|v| &v.id == id) {
            return Err(mgmt_error(
                StatusCode::BAD_REQUEST,
                format!("virtual key {id:?} does not exist"),
            ));
        }
    }
    Ok(())
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &Bytes, what: &str) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|_| gateway_error(400, format!("invalid agent {what}")))
}

// ------------------------------------------------------- management

fn visible(vis: &Visibility, agent: &ogr_a2a::AgentRegistration) -> bool {
    vis.all
        || agent.allow_by_default
        || agent
            .created_by
            .as_ref()
            .is_some_and(|id| vis.creators.contains(id))
        || agent
            .virtual_key_ids
            .iter()
            .any(|id| vis.virtual_keys.contains(id))
}

macro_rules! agent_scope {
    ($state:expr, $caller:expr) => {
        match super::org::scoped(&$state, &$caller, "AgentGateway").await {
            Ok((_, _, _, vis)) => vis,
            Err(e) => return e.into_response(),
        }
    };
}

async fn list_agents(State(state): State<SharedState>, caller: Manager) -> Response {
    let vis = agent_scope!(state, caller);
    let gw = gw!(state);
    match gw.list().await {
        Ok(list) => {
            let agents: Vec<Value> = list
                .iter()
                .filter(|r| visible(&vis, r))
                .map(|r| r.view())
                .collect();
            Json(json!({"count": agents.len(), "agents": agents})).into_response()
        }
        Err(e) => manage(e),
    }
}

async fn get_agent(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    caller: Manager,
) -> Response {
    let vis = agent_scope!(state, caller);
    let gw = gw!(state);
    match gw.get(&name).await {
        Ok(r) if visible(&vis, &r) => Json(r.view()).into_response(),
        Ok(_) => manage(ManageError::new(404, "agent not found")),
        Err(e) => manage(e),
    }
}

async fn create_agent(State(state): State<SharedState>, caller: Manager, body: Bytes) -> Response {
    let req: CreateRequest = match parse_body(&body, "registration") {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Err(r) = check_vk_ids(&state, &req.virtual_key_ids).await {
        return r;
    }
    let gw = gw!(state);
    match gw.create_as(req, Some(caller.actor_id())).await {
        Ok(r) => (StatusCode::CREATED, Json(r.view())).into_response(),
        Err(e) => manage(e),
    }
}

async fn update_agent(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    caller: Manager,
    body: Bytes,
) -> Response {
    let req: UpdateRequest = match parse_body(&body, "replacement") {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Err(r) = check_vk_ids(&state, &req.virtual_key_ids).await {
        return r;
    }
    let gw = gw!(state);
    let vis = agent_scope!(state, caller);
    match gw.update_if(&name, req, |r| visible(&vis, r)).await {
        Ok((_, r)) => Json(r.view()).into_response(),
        Err(e) => manage(e),
    }
}

async fn delete_agent(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    caller: Manager,
) -> Response {
    let vis = agent_scope!(state, caller);
    let gw = gw!(state);
    match gw.delete_if(&name, |r| visible(&vis, r)).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => manage(e),
    }
}

async fn inspect_agent(State(state): State<SharedState>, body: Bytes) -> Response {
    let req: InspectRequest = match parse_body(&body, "inspection request") {
        Ok(r) => r,
        Err(r) => return r,
    };
    let gw = gw!(state);
    match gw.inspect(req).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => manage(e),
    }
}

fn first(pairs: &[(String, String)], key: &str) -> String {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default()
}

/// Repeated and/or comma-separated values, de-duplicated.
fn multi(pairs: &[(String, String)], key: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, v) in pairs.iter().filter(|(k, _)| k == key) {
        for part in v.split(',') {
            let p = part.trim();
            if !p.is_empty() && !out.iter().any(|x| x == p) {
                out.push(p.to_string());
            }
        }
    }
    out
}

async fn list_push_configs(State(state): State<SharedState>, RawQuery(q): RawQuery) -> Response {
    let pairs = query_pairs(q.as_deref().unwrap_or(""));
    let limit = first(&pairs, "limit")
        .parse::<i64>()
        .unwrap_or(50)
        .clamp(1, 1000);
    let offset = first(&pairs, "offset").parse::<i64>().unwrap_or(0).max(0);
    let gw = gw!(state);
    let query = ogr_a2a::store::PushConfigQuery {
        agent_names: multi(&pairs, "agent_names"),
        task_id: first(&pairs, "task_id"),
        config_id: first(&pairs, "config_id"),
        url: first(&pairs, "url"),
        limit,
        offset,
    };
    let (configs, total) = match gw.store().list_push_configs(&query).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "listing push configs");
            return gateway_error(500, "failed to list agent push configurations");
        }
    };
    let names = gw
        .store()
        .push_config_agent_names()
        .await
        .unwrap_or_default();
    let views: Vec<Value> = configs
        .iter()
        .map(|c| serde_json::to_value(c.view()).unwrap_or_default())
        .collect();
    Json(json!({
        "push_configs": views,
        "agent_names": names,
        "count": views.len(),
        "total_count": total,
        "limit": limit,
        "offset": offset,
    }))
    .into_response()
}

async fn delete_push_config(
    State(state): State<SharedState>,
    Path((agent, task, config)): Path<(String, String, String)>,
) -> Response {
    let gw = gw!(state);
    match gw.store().delete_push_config(&agent, &task, &config).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => gateway_error(404, "agent push configuration not found"),
        Err(e) => {
            tracing::error!(error = %e, "deleting push config");
            gateway_error(500, "failed to delete agent push configuration")
        }
    }
}

// -------------------------------------------------------- agent logs

async fn log_store(state: &AppState) -> Result<AgentLogStore, Response> {
    match gateway(state).await {
        Ok(g) => g
            .logs()
            .ok_or_else(|| gateway_error(503, "logs store is not available")),
        Err(_) => Err(gateway_error(503, "logs store is not available")),
    }
}

fn parse_history(q: Option<&str>) -> Result<(HistoryFilter, Page), Response> {
    let pairs = query_pairs(q.unwrap_or(""));
    let time = |k: &str| -> Result<Option<chrono::DateTime<chrono::Utc>>, Response> {
        let v = first(&pairs, k);
        if v.is_empty() {
            return Ok(None);
        }
        chrono::DateTime::parse_from_rfc3339(&v)
            .map(|t| Some(t.with_timezone(&chrono::Utc)))
            .map_err(|_| gateway_error(400, format!("invalid {k}: must be RFC3339")))
    };
    let f = HistoryFilter {
        agent_name: multi(&pairs, "agent_name"),
        operation: multi(&pairs, "operation"),
        user_id: multi(&pairs, "user_id"),
        virtual_key_id: multi(&pairs, "virtual_key_id"),
        team_id: multi(&pairs, "team_id"),
        customer_id: multi(&pairs, "customer_id"),
        business_unit_id: multi(&pairs, "business_unit_id"),
        project_id: multi(&pairs, "project_id"),
        status: multi(&pairs, "status"),
        record_kind: multi(&pairs, "record_kind"),
        event_type: multi(&pairs, "event_type"),
        task_state: multi(&pairs, "task_state"),
        request_id: first(&pairs, "request_id"),
        trace_id: first(&pairs, "trace_id"),
        task_id: first(&pairs, "task_id"),
        context_id: first(&pairs, "context_id"),
        push_config_id: first(&pairs, "push_config_id"),
        delivery_id: first(&pairs, "delivery_id"),
        attempt_id: first(&pairs, "attempt_id"),
        search: first(&pairs, "search"),
        start_time: time("start_time")?,
        end_time: time("end_time")?,
        group_sessions: first(&pairs, "group_sessions") == "true",
    };
    let mut page = Page::default();
    let limit = first(&pairs, "limit");
    if !limit.is_empty() {
        match limit.parse::<i64>() {
            Ok(n) if (1..=ogr_a2a::logs::MAX_LIMIT).contains(&n) => page.limit = n,
            _ => {
                return Err(gateway_error(
                    400,
                    format!(
                        "invalid limit parameter: must be between 1 and {}",
                        ogr_a2a::logs::MAX_LIMIT
                    ),
                ));
            }
        }
    }
    let offset = first(&pairs, "offset");
    if !offset.is_empty() {
        match offset.parse::<i64>() {
            Ok(n) if n >= 0 => page.offset = n,
            _ => {
                return Err(gateway_error(
                    400,
                    "invalid offset parameter: must be a non-negative number",
                ));
            }
        }
    }
    if first(&pairs, "sort_by") == "latency" {
        page.sort_by = "latency".into();
    }
    if first(&pairs, "order") == "asc" {
        page.order = "asc".into();
    }
    Ok((f, page))
}

fn db_error(e: impl std::fmt::Display, what: &str) -> Response {
    tracing::error!(error = %e, "{what}");
    gateway_error(500, format!("failed to {what}"))
}

async fn list_history(State(state): State<SharedState>, RawQuery(q): RawQuery) -> Response {
    let store = match log_store(&state).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (f, page) = match parse_history(q.as_deref()) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let hydrate = query_pairs(q.as_deref().unwrap_or(""))
        .iter()
        .any(|(k, v)| k == "hydrate" && v == "true");
    let r = if hydrate {
        store.list_operations(&f, &page).await
    } else {
        store.list(&f, &page).await
    };
    match r {
        Ok((logs, pagination)) => {
            Json(json!({"logs": logs, "pagination": pagination})).into_response()
        }
        Err(e) => db_error(e, "list agent history"),
    }
}

async fn delete_history(State(state): State<SharedState>, body: Bytes) -> Response {
    let store = match log_store(&state).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return gateway_error(400, "Invalid JSON");
    };
    let ids: Vec<String> = v["ids"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return gateway_error(400, "No log IDs provided");
    }
    match store.delete(&ids).await {
        Ok(_) => Json(json!({"message": "Agent logs deleted successfully"})).into_response(),
        Err(e) => db_error(e, "delete agent logs"),
    }
}

async fn history_stats(State(state): State<SharedState>, RawQuery(q): RawQuery) -> Response {
    let store = match log_store(&state).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (f, _) = match parse_history(q.as_deref()) {
        Ok(x) => x,
        Err(r) => return r,
    };
    match store.stats(&f).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error(e, "get agent history stats"),
    }
}

async fn history_histogram(State(state): State<SharedState>, RawQuery(q): RawQuery) -> Response {
    let store = match log_store(&state).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (f, _) = match parse_history(q.as_deref()) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let size = ogr_framework::logstore::default_bucket_size(f.start_time, f.end_time);
    match store.histogram(&f, size).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error(e, "get agent history histogram"),
    }
}

async fn history_top_agents(State(state): State<SharedState>, RawQuery(q): RawQuery) -> Response {
    let store = match log_store(&state).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (f, _) = match parse_history(q.as_deref()) {
        Ok(x) => x,
        Err(r) => return r,
    };
    match store.top_agents(&f, 10).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error(e, "get top agents"),
    }
}

async fn history_filterdata(State(state): State<SharedState>, RawQuery(q): RawQuery) -> Response {
    let store = match log_store(&state).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let pairs = query_pairs(q.as_deref().unwrap_or(""));
    let dims = multi(&pairs, "dimensions");
    match store.filter_data(&dims, &first(&pairs, "q"), 100).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error(e, "get agent history filter data"),
    }
}

async fn history_entry(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    RawQuery(q): RawQuery,
) -> Response {
    let store = match log_store(&state).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let hydrate = query_pairs(q.as_deref().unwrap_or(""))
        .iter()
        .any(|(k, v)| k == "hydrate" && v == "true");
    let r = if hydrate {
        store.operation(&id).await
    } else {
        store.get(&id).await.map(|o| o.map(|l| l.detail_json()))
    };
    match r {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => gateway_error(404, "agent history entry not found"),
        Err(e) => db_error(e, "get agent history entry"),
    }
}

// ----------------------------------------------------------- protocol

#[derive(Clone, Copy, PartialEq)]
enum Downstream {
    Card,
    Rpc,
    Rest,
}

/// Binding-native protocol error response.
fn protocol_error(kind: Downstream, id: &Value, e: &A2aError) -> Response {
    match kind {
        Downstream::Rpc => {
            // JSON-RPC errors travel in a 200, except authentication failures.
            let status = if e.code == -31401 {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::OK
            };
            (status, Json(jsonrpc_error_response(id, e))).into_response()
        }
        Downstream::Rest => (
            StatusCode::from_u16(e.http_status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(e.rest_body()),
        )
            .into_response(),
        Downstream::Card => gateway_error(e.http_status, e.message.clone()),
    }
}

fn denial(kind: Downstream, id: &Value) -> Response {
    let mut r = if kind == Downstream::Card {
        StatusCode::UNAUTHORIZED.into_response()
    } else {
        protocol_error(
            kind,
            id,
            &A2aError::unauthenticated("authentication required"),
        )
    };
    r.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        header::HeaderValue::from_static(r#"ApiKey name="x-ogr-vk", in="header""#),
    );
    r
}

/// Authenticate the caller (virtual key) and build its identity.
fn authenticate(state: &AppState, headers: &HeaderMap, settings: &Settings) -> Result<Caller, ()> {
    let get = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(str::trim);
    let bearer = get("authorization").and_then(|a| {
        a.strip_prefix("Bearer ")
            .or_else(|| a.strip_prefix("bearer "))
            .map(str::trim)
    });
    let (vk, consumed) = if let Some(v) = get("x-ogr-vk").filter(|v| !v.is_empty()) {
        (Some(v.to_string()), Some("x-ogr-vk"))
    } else if let Some(v) = get("x-api-key").filter(|v| v.starts_with("sk-ogr-")) {
        (Some(v.to_string()), Some("x-api-key"))
    } else if let Some(v) = bearer.filter(|v| v.starts_with("sk-ogr-")) {
        (Some(v.to_string()), Some("authorization"))
    } else {
        (None, None)
    };
    let raw: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_string(), v.to_string()))
        })
        .collect();
    let mut caller = Caller {
        headers: ogr_a2a::gateway::forwardable_headers(&raw, consumed),
        request_id: get("x-request-id")
            .filter(|v| !v.is_empty())
            .map(String::from)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        trace_id: get("traceparent")
            .and_then(|t| t.split('-').nth(1))
            .map(String::from),
        ..Default::default()
    };
    match vk {
        Some(value) => {
            let key = state.governance.find_virtual_key(&value).ok_or(())?;
            if !key.is_active {
                return Err(());
            }
            if let Some(exp) = key
                .expires_at
                .as_deref()
                .and_then(ogr_framework::configstore::governance::parse_time)
                && exp <= chrono::Utc::now()
            {
                return Err(());
            }
            caller.virtual_key_id = Some(key.id.clone());
            caller.virtual_key_name = Some(key.name.clone());
            caller.team_id = key.team_id.clone();
            caller.customer_id = key.customer_id.clone();
            caller.accepted_credential = consumed.map(|h| {
                (
                    h.to_string(),
                    headers
                        .get(h)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                )
            });
            Ok(caller)
        }
        None if settings.enforce_auth => Err(()),
        None => Ok(caller),
    }
}

/// Shared admission: gateway enabled, caller authenticated, agent granted.
async fn admit(
    state: &SharedState,
    name: &str,
    headers: &HeaderMap,
    kind: Downstream,
    id: &Value,
) -> Result<(Arc<AgentGateway>, Caller), Response> {
    let gw = gateway(state)
        .await
        .map_err(|_| gateway_error(503, "agent gateway is not available"))?;
    let settings = gw.settings();
    if settings.external_url.is_empty() {
        return Err(gateway_error(
            503,
            "agent gateway disabled: configure a2a_external_client_url",
        ));
    }
    let caller = authenticate(state, headers, &settings).map_err(|_| denial(kind, id))?;
    let Some(reg) = gw.enabled(name) else {
        return Err(match kind {
            Downstream::Card => StatusCode::NOT_FOUND.into_response(),
            _ => gateway_error(404, format!("agent {name:?} not found")),
        });
    };
    if let Some(vk) = &caller.virtual_key_id
        && !reg.grants(vk)
    {
        let e = A2aError::permission_denied(format!(
            "virtual key does not have access to agent {name:?}"
        ));
        let downstream = match kind {
            Downstream::Card => "http",
            Downstream::Rpc => Binding::JsonRpc.as_str(),
            Downstream::Rest => Binding::Rest.as_str(),
        };
        gw.log_refused(name, "access_denied", None, &caller, downstream, &e);
        return Err(protocol_error(kind, id, &e));
    }
    Ok((gw, caller))
}

async fn agent_card(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (gw, caller) = match admit(&state, &name, &headers, Downstream::Card, &Value::Null).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    match gw.card(&name, &caller).await {
        Ok(card) => {
            let body = card.to_string();
            let etag = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                body.hash(&mut h);
                format!("\"{:016x}\"", h.finish())
            };
            let not_modified = headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(',')
                        .map(str::trim)
                        .any(|t| t == "*" || t == etag || t.trim_start_matches("W/") == etag)
                });
            let mut resp = if not_modified {
                StatusCode::NOT_MODIFIED.into_response()
            } else {
                ([(header::CONTENT_TYPE, "application/json")], body).into_response()
            };
            let h = resp.headers_mut();
            h.insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("private, no-cache"),
            );
            h.insert(
                header::VARY,
                header::HeaderValue::from_static("Authorization, x-ogr-vk, x-api-key"),
            );
            if let Ok(v) = header::HeaderValue::from_str(&etag) {
                h.insert(header::ETAG, v);
            }
            resp
        }
        Err(e) => gateway_error(e.http_status, e.message),
    }
}

fn version_ok(headers: &HeaderMap) -> bool {
    protocol::supported_version(headers.get("a2a-version").and_then(|v| v.to_str().ok()))
}

/// Render an outcome in the client's binding.
fn render(kind: Downstream, id: Value, outcome: Outcome) -> Response {
    match outcome {
        Outcome::Unary(Ok(v)) => match kind {
            Downstream::Rpc => Json(jsonrpc_result(&id, &v)).into_response(),
            _ => Json(v).into_response(),
        },
        Outcome::Unary(Err(e)) => protocol_error(kind, &id, &e),
        Outcome::Stream(events) => {
            let body = events.map(move |ev| {
                let payload = match (kind, ev) {
                    (Downstream::Rpc, Ok(v)) => jsonrpc_result(&id, &v),
                    (Downstream::Rpc, Err(e)) => jsonrpc_error_response(&id, &e),
                    (_, Ok(v)) => v,
                    (_, Err(e)) => e.rest_body(),
                };
                Ok::<_, std::convert::Infallible>(Bytes::from(format!("data: {payload}\n\n")))
            });
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .header(header::CACHE_CONTROL, "no-cache")
                .header("x-accel-buffering", "no")
                .body(Body::from_stream(body))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

async fn json_rpc(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = serde_json::from_slice::<Value>(&body)
        .map(|v| protocol::jsonrpc_id(&v))
        .unwrap_or(Value::Null);
    let (gw, caller) = match admit(&state, &name, &headers, Downstream::Rpc, &id).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if !version_ok(&headers) {
        return protocol_error(Downstream::Rpc, &id, &A2aError::version_not_supported());
    }
    let (id, op) = match protocol::parse_jsonrpc(&body) {
        Ok(x) => x,
        Err((id, e)) => return protocol_error(Downstream::Rpc, &id, &e),
    };
    let outcome = gw.execute(&name, op, caller, Binding::JsonRpc).await;
    render(Downstream::Rpc, id, outcome)
}

async fn rest(
    State(state): State<SharedState>,
    method: HttpMethod,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // /agents/a2a/{name}/rest/<path>
    let path = uri.path();
    let Some(after) = path.split("/agents/a2a/").nth(1) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((name, rest_path)) = after.split_once("/rest") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let name = name.to_string();
    let (gw, caller) = match admit(&state, &name, &headers, Downstream::Rest, &Value::Null).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    if !version_ok(&headers) {
        return protocol_error(
            Downstream::Rest,
            &Value::Null,
            &A2aError::version_not_supported(),
        );
    }
    let op: Operation =
        match protocol::parse_rest(method.as_str(), rest_path, uri.query().unwrap_or(""), &body) {
            Ok(op) => op,
            Err(e) => return protocol_error(Downstream::Rest, &Value::Null, &e),
        };
    let outcome = gw.execute(&name, op, caller, Binding::Rest).await;
    render(Downstream::Rest, Value::Null, outcome)
}

async fn push_callback(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let gw = gw!(state);
    if gw.settings().external_url.is_empty() {
        return gateway_error(
            503,
            "agent gateway disabled: configure a2a_external_client_url",
        );
    }
    let token = headers
        .get(ogr_a2a::gateway::NOTIFICATION_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok());
    match gw.accept_push(&name, token, &body).await {
        Ok(s) => StatusCode::from_u16(s)
            .unwrap_or(StatusCode::ACCEPTED)
            .into_response(),
        Err((s, m)) => gateway_error(s, m),
    }
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod agents_tests;
