//! Virtual MCP routes (Bifrost `handlers/virtualmcp.go`) and the deprecated
//! MCP tool-group alias:
//!
//! * `GET|POST /api/mcp/virtual-mcps`, `GET|PUT|DELETE /api/mcp/virtual-mcps/{id}`
//! * `POST|DELETE /api/mcp/virtual-mcps/{id}/virtual-keys/{vkId}`
//! * `GET /api/mcp/virtual-mcps/{id}/access-profiles` (enterprise reverse lookup; always empty)
//! * `GET|POST /api/mcp/tool-groups`, `GET|PUT|DELETE /api/mcp/tool-groups/{id}`
//!   (same records, `mcp_tool_group(s)` envelope, `enabled` defaults to false,
//!   an empty `tool_names` means every tool, and `Link`/`Warning` headers point
//!   at the successor).
//!
//! The Virtual MCP itself is served at `/mcp/{endpoint_slug}` by `handlers::mcp`.

#![allow(clippy::result_large_err)] // handlers return ready `Response`s as errors

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ogr_mcp::{ManageError, VirtualMcp, VirtualMcpRequest};
use serde_json::{Value, json};

use crate::handlers::util::mgmt_error;
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/mcp/virtual-mcps", get(list).post(create))
        .route(
            "/api/mcp/virtual-mcps/{id}",
            get(get_one).put(update).delete(delete),
        )
        .route(
            "/api/mcp/virtual-mcps/{id}/access-profiles",
            get(access_profiles),
        )
        .route(
            "/api/mcp/virtual-mcps/{id}/virtual-keys/{vk_id}",
            post(attach).delete(detach),
        )
        .route("/api/mcp/tool-groups", get(tg_list).post(tg_create))
        .route(
            "/api/mcp/tool-groups/{id}",
            get(tg_get).put(tg_update).delete(tg_delete),
        )
}

fn err(status: u16, message: impl Into<String>) -> Response {
    mgmt_error(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        message,
    )
}

fn manage(e: ManageError) -> Response {
    err(e.status, e.message)
}

fn parse_id(raw: &str) -> Result<i64, Response> {
    raw.parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| err(400, "invalid virtual MCP id"))
}

/// Bifrost `VirtualMCPResponse`.
fn vmcp_json(v: &VirtualMcp, vk_ids: Vec<String>) -> Value {
    let mut o = json!({
        "id": v.id,
        "name": v.name,
        "endpoint_slug": v.endpoint_slug,
        "enabled": v.enabled,
        "tools": v.tools,
        "virtual_key_ids": vk_ids,
        "instructions_mode": v.instructions_mode,
        "created_at": v.created_at,
        "updated_at": v.updated_at,
    });
    if let Some(d) = &v.description {
        o["description"] = json!(d);
    }
    if let Some(i) = &v.instructions {
        o["instructions"] = json!(i);
    }
    o
}

fn pagination(q: &HashMap<String, String>) -> (usize, usize) {
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<i64>().ok())
        .unwrap_or(0);
    let offset = q
        .get("offset")
        .and_then(|l| l.parse::<i64>().ok())
        .unwrap_or(0);
    let limit = if limit <= 0 { 25 } else { limit.min(100) } as usize;
    (limit, offset.max(0) as usize)
}

fn filtered(state: &SharedState, q: &HashMap<String, String>) -> Vec<VirtualMcp> {
    let search = q
        .get("search")
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    let client = q.get("mcp_client_id").cloned().unwrap_or_default();
    state
        .mcp
        .list_virtual_mcps()
        .into_iter()
        .filter(|v| search.is_empty() || v.name.to_lowercase().contains(&search))
        .filter(|v| client.is_empty() || v.tools.iter().any(|t| t.mcp_client_id == client))
        .collect()
}

async fn list(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (limit, offset) = pagination(&q);
    let all = filtered(&state, &q);
    let page: Vec<Value> = all
        .iter()
        .skip(offset)
        .take(limit)
        .map(|v| vmcp_json(v, state.mcp.virtual_mcp_key_ids(v.id)))
        .collect();
    Json(json!({
        "virtual_mcps": page,
        "count": page.len(),
        "total_count": all.len(),
        "limit": limit,
        "offset": offset,
    }))
    .into_response()
}

async fn get_one(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return r,
    };
    match state.mcp.get_virtual_mcp(id) {
        Some(v) => Json(json!({"virtual_mcp": vmcp_json(&v, state.mcp.virtual_mcp_key_ids(id))}))
            .into_response(),
        None => err(404, "virtual MCP not found"),
    }
}

fn parse_req(body: &Bytes) -> Result<VirtualMcpRequest, Response> {
    let raw: Value = serde_json::from_slice(body).map_err(|_| err(400, "invalid request body"))?;
    VirtualMcpRequest::from_json(&raw).map_err(|e| err(400, e))
}

async fn create(State(state): State<SharedState>, body: Bytes) -> Response {
    let mut req = match parse_req(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    // Attachments go through the attach endpoints on this route.
    req.virtual_key_ids = None;
    match state.mcp.create_virtual_mcp(req).await {
        Ok(v) => (
            StatusCode::CREATED,
            Json(json!({"virtual_mcp": vmcp_json(&v, vec![])})),
        )
            .into_response(),
        Err(e) => manage(e),
    }
}

async fn update(State(state): State<SharedState>, Path(id): Path<String>, body: Bytes) -> Response {
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let mut req = match parse_req(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    req.virtual_key_ids = None;
    match state.mcp.update_virtual_mcp(id, req).await {
        Ok(v) => Json(json!({"virtual_mcp": vmcp_json(&v, state.mcp.virtual_mcp_key_ids(id))}))
            .into_response(),
        Err(e) => manage(e),
    }
}

async fn delete(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return r,
    };
    match state.mcp.delete_virtual_mcp(id).await {
        Ok(_) => Json(json!({"success": true})).into_response(),
        Err(e) => manage(e),
    }
}

async fn access_profiles(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return r,
    };
    if state.mcp.get_virtual_mcp(id).is_none() {
        return err(404, "virtual MCP not found");
    }
    Json(json!({"access_profiles": []})).into_response()
}

async fn vk_exists(state: &SharedState, vk_id: &str) -> Result<bool, Response> {
    let d = state
        .store
        .load_governance()
        .await
        .map_err(|e| err(500, e.to_string()))?;
    Ok(d.virtual_keys.iter().any(|v| v.id == vk_id))
}

async fn set_key(state: SharedState, id: String, vk_id: String, attached: bool) -> Response {
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return r,
    };
    if vk_id.trim().is_empty() {
        return err(400, "virtual key id is required");
    }
    if state.mcp.get_virtual_mcp(id).is_none() {
        return err(404, "virtual MCP not found");
    }
    if attached {
        match vk_exists(&state, &vk_id).await {
            Ok(true) => {}
            Ok(false) => return err(404, "virtual key not found"),
            Err(r) => return r,
        }
    }
    match state.mcp.set_virtual_mcp_key(id, &vk_id, attached).await {
        Ok(()) => Json(json!({"success": true})).into_response(),
        Err(e) => manage(e),
    }
}

async fn attach(
    State(state): State<SharedState>,
    Path((id, vk_id)): Path<(String, String)>,
) -> Response {
    set_key(state, id, vk_id, true).await
}

async fn detach(
    State(state): State<SharedState>,
    Path((id, vk_id)): Path<(String, String)>,
) -> Response {
    set_key(state, id, vk_id, false).await
}

// ------------------------------------------------------------ deprecated tool-group alias

fn deprecated(mut r: Response, successor: &str) -> Response {
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&format!("<{successor}>; rel=\"successor-version\"")) {
        h.insert("link", v);
    }
    if let Ok(v) = HeaderValue::from_str(&format!(
        "299 - \"Deprecated: MCP tool groups were renamed to Virtual MCPs; use {successor}\""
    )) {
        h.insert("warning", v);
    }
    r
}

/// Bifrost `MCPToolGroup` (legacy shape).
fn tool_group_json(v: &VirtualMcp, vk_ids: Vec<String>) -> Value {
    json!({
        "id": v.id,
        "name": v.name,
        "description": v.description,
        "enabled": v.enabled,
        "tools": v.tools,
        "virtual_key_ids": vk_ids,
        "team_ids": [],
        "customer_ids": [],
        "user_ids": [],
        "provider_names": [],
        "api_key_ids": [],
        "created_at": v.created_at,
        "updated_at": v.updated_at,
    })
}

/// Legacy body: an empty `tool_names` meant every tool of the client.
fn parse_tg_req(body: &Bytes, create: bool) -> Result<VirtualMcpRequest, Response> {
    let mut raw: Value =
        serde_json::from_slice(body).map_err(|_| err(400, "invalid request body"))?;
    if let Some(specs) = raw.get_mut("tools").and_then(Value::as_array_mut) {
        for s in specs {
            let empty = s
                .get("tool_names")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            if empty {
                s["tool_names"] = json!(["*"]);
            }
        }
    }
    if let Some(o) = raw.as_object_mut() {
        // Not accepted by the tool-group handler.
        o.remove("endpoint_slug");
        o.remove("instructions");
        o.remove("instructions_mode");
        if create && !o.contains_key("enabled") {
            o.insert("enabled".into(), json!(false));
        }
    }
    VirtualMcpRequest::from_json(&raw).map_err(|e| err(400, e))
}

async fn tg_list(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let all = filtered(&state, &q);
    let paged = q.contains_key("limit") || q.contains_key("offset") || q.contains_key("search");
    let (limit, offset) = if paged {
        pagination(&q)
    } else {
        (all.len().max(1), 0)
    };
    let page: Vec<Value> = all
        .iter()
        .skip(offset)
        .take(limit)
        .map(|v| tool_group_json(v, state.mcp.virtual_mcp_key_ids(v.id)))
        .collect();
    deprecated(
        Json(json!({
            "mcp_tool_groups": page,
            "count": page.len(),
            "total_count": all.len(),
            "limit": limit,
            "offset": offset,
        }))
        .into_response(),
        "/api/mcp/virtual-mcps",
    )
}

async fn tg_get(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let r = match parse_id(&id) {
        Err(r) => r,
        Ok(id) => match state.mcp.get_virtual_mcp(id) {
            Some(v) => Json(
                json!({"mcp_tool_group": tool_group_json(&v, state.mcp.virtual_mcp_key_ids(id))}),
            )
            .into_response(),
            None => err(404, "MCP tool group not found"),
        },
    };
    deprecated(r, &format!("/api/mcp/virtual-mcps/{id}"))
}

async fn tg_create(State(state): State<SharedState>, body: Bytes) -> Response {
    let r = match parse_tg_req(&body, true) {
        Err(r) => r,
        Ok(req) => {
            if let Some(keys) = &req.virtual_key_ids {
                for k in keys {
                    match vk_exists(&state, k).await {
                        Ok(true) => {}
                        Ok(false) => {
                            return deprecated(
                                err(400, format!("virtual key not found: {k}")),
                                "/api/mcp/virtual-mcps",
                            );
                        }
                        Err(r) => return r,
                    }
                }
            }
            match state.mcp.create_virtual_mcp(req).await {
                Ok(v) => (
                    StatusCode::CREATED,
                    Json(json!({"mcp_tool_group": tool_group_json(&v, state.mcp.virtual_mcp_key_ids(v.id))})),
                )
                    .into_response(),
                Err(e) => manage(e),
            }
        }
    };
    deprecated(r, "/api/mcp/virtual-mcps")
}

async fn tg_update(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let successor = format!("/api/mcp/virtual-mcps/{id}");
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return deprecated(r, &successor),
    };
    let r = match parse_tg_req(&body, false) {
        Err(r) => r,
        Ok(req) => match state.mcp.update_virtual_mcp(id, req).await {
            Ok(v) => Json(
                json!({"mcp_tool_group": tool_group_json(&v, state.mcp.virtual_mcp_key_ids(id))}),
            )
            .into_response(),
            Err(e) if e.status == 404 => err(404, "MCP tool group not found"),
            Err(e) => manage(e),
        },
    };
    deprecated(r, &successor)
}

async fn tg_delete(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let successor = format!("/api/mcp/virtual-mcps/{id}");
    let r = match parse_id(&id) {
        Err(r) => r,
        Ok(id) => match state.mcp.delete_virtual_mcp(id).await {
            Ok(_) => Json(json!({"success": true})).into_response(),
            Err(e) if e.status == 404 => err(404, "MCP tool group not found"),
            Err(e) => manage(e),
        },
    };
    deprecated(r, &successor)
}
