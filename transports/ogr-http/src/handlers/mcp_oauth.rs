//! Upstream MCP authentication routes (Bifrost `mcpoauth2.go`, the OAuth
//! paths of `mcp.go`, `mcpsessions.go`, `mcpheaders.go`):
//!
//! * `GET /api/oauth/callback` (provider redirect), `GET /api/oauth/client-metadata.json`
//! * `GET /api/oauth/config/{id}/status`, `DELETE /api/oauth/config/{id}`
//! * `POST /api/mcp/client/{id}/complete-oauth|initiate-verification|reauthorize|reregister|verify-headers|verify-exchange`
//! * Per-user OAuth flows: `GET /api/oauth/per-user/flows/{id}[/start]`
//! * Per-user headers: `GET|PUT /api/mcp/per-user-headers/flows/{id}`,
//!   `DELETE /api/mcp/per-user-headers/credential/{id}`
//! * MCP sessions: `GET /api/mcp/sessions`, `DELETE /api/mcp/sessions/{id}`,
//!   `POST /api/mcp/sessions/{id}/reauth|refresh`

#![allow(clippy::result_large_err)] // handlers return ready `Response`s as errors

use std::collections::{BTreeMap, HashMap};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use ogr_mcp::ManageError;
use serde_json::{Value, json};

use crate::handlers::util::mgmt_error;
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/oauth/callback", get(callback))
        .route("/api/oauth/client-metadata.json", get(client_metadata))
        .route("/api/oauth/config/{id}/status", get(config_status))
        .route(
            "/api/oauth/config/{id}",
            axum::routing::delete(revoke_config),
        )
        .route("/api/mcp/client/{id}/complete-oauth", post(complete_oauth))
        .route(
            "/api/mcp/client/{id}/initiate-verification",
            post(initiate_verification),
        )
        .route("/api/mcp/client/{id}/reauthorize", post(reauthorize))
        .route("/api/mcp/client/{id}/reregister", post(reregister))
        .route("/api/mcp/client/{id}/verify-headers", post(verify_headers))
        .route(
            "/api/mcp/client/{id}/verify-exchange",
            post(verify_exchange),
        )
        .route("/api/oauth/per-user/flows/{id}", get(user_flow))
        .route("/api/oauth/per-user/flows/{id}/start", get(user_flow_start))
        .route(
            "/api/mcp/per-user-headers/flows/{id}",
            get(header_flow).put(submit_header_flow),
        )
        .route(
            "/api/mcp/per-user-headers/credential/{id}",
            axum::routing::delete(revoke_session),
        )
        .route("/api/mcp/sessions", get(list_sessions))
        .route(
            "/api/mcp/sessions/{id}",
            axum::routing::delete(revoke_session),
        )
        .route("/api/mcp/sessions/{id}/reauth", post(reauth_session))
        .route("/api/mcp/sessions/{id}/refresh", post(refresh_session))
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

/// The gateway's public base URL: `client_config.mcp_external_client_url`, else
/// the request's scheme and host.
pub fn external_base_url(state: &SharedState, headers: &HeaderMap) -> Option<String> {
    if let Some(u) = state
        .store
        .client_config()
        .get("mcp_external_client_url")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Some(u.trim_end_matches('/').to_string());
    }
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    let host = h("x-forwarded-host").or_else(|| h(header::HOST.as_str()))?;
    let proto = h("x-forwarded-proto").unwrap_or("http");
    Some(format!("{proto}://{host}"))
}

/// Record the base URL seen on this request (redirect URIs, auth links).
pub fn note_base_url(state: &SharedState, headers: &HeaderMap) {
    if let Some(u) = external_base_url(state, headers) {
        state.mcp.set_external_base_url(&u);
    }
}

// ------------------------------------------------------------ provider callback

async fn callback(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let s = |k: &str| q.get(k).cloned().unwrap_or_default();
    let (st, code, error) = (s("state"), s("code"), s("error"));
    if !error.is_empty() {
        state.mcp.oauth_callback_error(&st).await;
        let msg = format!("OAuth authorization was denied: {error}");
        return Redirect::to(&format!(
            "/workspace/mcp-registry/oauth-callback?status=failed&error={}",
            url_encode(&msg)
        ))
        .into_response();
    }
    if st.is_empty() || code.is_empty() {
        return err(400, "Missing required parameters: state and code");
    }
    match state.mcp.oauth_callback(&st, &code).await {
        Ok(flow) if flow.purpose == "user" => {
            Redirect::to("/workspace/mcp-sessions/auth-success").into_response()
        }
        Ok(_) => {
            Redirect::to("/workspace/mcp-registry/oauth-callback?status=success").into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, "MCP OAuth callback failed");
            Redirect::to(&format!(
                "/workspace/mcp-registry/oauth-callback?status=failed&error={}",
                url_encode("OAuth authentication failed.")
            ))
            .into_response()
        }
    }
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn client_metadata(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    note_base_url(&state, &headers);
    (
        [(header::CACHE_CONTROL, "public, max-age=3600")],
        Json(state.mcp.oauth_service().client_metadata_document()),
    )
        .into_response()
}

async fn config_status(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    match state
        .mcp
        .oauth_status(&id, q.get("flow_id").map(String::as_str))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => manage(e),
    }
}

async fn revoke_config(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    match state.mcp.revoke_oauth_config(&id).await {
        Ok(()) => {
            Json(json!({"status": "success", "message": "OAuth config revoked"})).into_response()
        }
        Err(e) => manage(e),
    }
}

// ------------------------------------------------------------ client OAuth lifecycle

async fn complete_oauth(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    match state.mcp.complete_oauth(&id).await {
        Ok(m) => Json(json!({"status": "success", "message": m})).into_response(),
        Err(e) => manage(e),
    }
}

async fn initiate_verification(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    note_base_url(&state, &headers);
    match state.mcp.initiate_verification(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => manage(e),
    }
}

async fn reauthorize(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    note_base_url(&state, &headers);
    match state.mcp.reauthorize(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => manage(e),
    }
}

async fn reregister(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    note_base_url(&state, &headers);
    match state.mcp.reregister(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => manage(e),
    }
}

async fn verify_headers(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return err(400, "Invalid request payload");
    };
    let values: BTreeMap<String, String> = v
        .get("user_headers")
        .cloned()
        .and_then(|h| serde_json::from_value(h).ok())
        .unwrap_or_default();
    match state.mcp.verify_headers(&id, values).await {
        Ok(n) => Json(json!({
            "status": "success",
            "message": format!("MCP client verified. {n} tools discovered."),
            "tools_count": n,
        }))
        .into_response(),
        Err(e) => manage(e),
    }
}

async fn verify_exchange() -> Response {
    err(
        400,
        "token_exchange MCP clients are not supported by OpenGuardrails yet",
    )
}

// ------------------------------------------------------------ per-user flows

async fn vk_names(state: &SharedState) -> HashMap<String, String> {
    state
        .store
        .load_governance()
        .await
        .map(|d| d.virtual_keys.into_iter().map(|v| (v.id, v.name)).collect())
        .unwrap_or_default()
}

fn client_summary(state: &SharedState, id: &str) -> Value {
    state
        .mcp
        .get_client(id)
        .map(|c| json!({"client_id": c.config.id, "name": c.config.name}))
        .unwrap_or_else(|| json!({"client_id": id, "name": ""}))
}

fn binding(v: &mut Value, mode: &str, identity: &str, names: &HashMap<String, String>) {
    v["flow_mode"] = json!(mode);
    if mode == "vk" {
        v["virtual_key"] =
            json!({"id": identity, "name": names.get(identity).cloned().unwrap_or_default()});
    } else {
        v["session_id"] = json!(identity);
    }
}

async fn user_flow(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let Some(f) = state
        .mcp
        .oauth_flow(&id)
        .await
        .filter(|f| f.purpose == "user")
    else {
        return err(
            404,
            "This authentication flow has expired or been completed",
        );
    };
    let names = vk_names(&state).await;
    let mut v = json!({
        "id": f.id,
        "status": f.effective_status(),
        "mcp_client": client_summary(&state, &f.mcp_client_id),
        "oauth_config_id": f.oauth_config_id,
        "expires_at": f.expires_at,
        "created_at": f.created_at,
        "has_active_token": state.mcp.has_active_user_token(&f).await,
    });
    binding(&mut v, &f.mode, &f.identity, &names);
    Json(v).into_response()
}

async fn user_flow_start(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    match state.mcp.oauth_flow(&id).await {
        Some(f) if f.purpose == "user" && f.effective_status() == "pending" => {
            Json(json!({"authorize_url": f.authorize_url})).into_response()
        }
        _ => err(
            404,
            "This authentication flow has expired or been completed",
        ),
    }
}

async fn header_flow(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let Some(f) = state.mcp.header_flow(&id).await else {
        return err(
            404,
            "This authentication flow has expired or been completed",
        );
    };
    let Some(c) = state.mcp.get_client(&f.mcp_client_id) else {
        return err(404, "MCP client not found");
    };
    let existing = state
        .mcp
        .header_credential(&f.mcp_client_id, &f.mode, &f.identity)
        .await;
    let names = vk_names(&state).await;
    let mut v = json!({
        "id": f.id,
        "status": f.effective_status(),
        "mcp_client": {"client_id": c.config.id, "name": c.config.name},
        "expires_at": f.expires_at,
        "created_at": f.created_at,
        "required_header_keys": ogr_mcp::per_user_header_keys(&c.config),
        "admin_header_keys": c.config.headers.as_ref().map(|h| h.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
        "has_active_credential": existing.as_ref().is_some_and(|e| e.status == "active"),
    });
    if let Some(e) = existing {
        v["submitted_keys"] = json!(e.headers.keys().collect::<Vec<_>>());
    }
    binding(&mut v, &f.mode, &f.identity, &names);
    Json(v).into_response()
}

async fn submit_header_flow(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let values: BTreeMap<String, String> = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("headers").cloned())
        .and_then(|h| serde_json::from_value(h).ok())
        .unwrap_or_default();
    match state.mcp.submit_header_flow(&id, values).await {
        Ok(c) => {
            Json(json!({"status": "success", "credential_id": c.id, "updated_at": c.updated_at}))
                .into_response()
        }
        Err(e) => manage(e),
    }
}

// ------------------------------------------------------------ sessions

fn csv(q: &HashMap<String, String>, k: &str) -> Vec<String> {
    q.get(k)
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

async fn list_sessions(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let names = vk_names(&state).await;
    let (kinds, statuses, modes, clients, vks) = (
        csv(&q, "kind"),
        csv(&q, "status"),
        csv(&q, "auth_mode"),
        csv(&q, "mcp_client_id"),
        csv(&q, "virtual_key_id"),
    );
    let search = q.get("q").map(|s| s.to_lowercase()).unwrap_or_default();
    let identity = q.get("identity").cloned().unwrap_or_default();
    let has = |l: &Vec<String>, v: &Value| {
        l.is_empty() || v.as_str().is_some_and(|s| l.iter().any(|x| x == s))
    };
    let rows: Vec<Value> = state
        .mcp
        .session_rows()
        .await
        .into_iter()
        .map(|mut r| {
            if let Some(id) = r["virtual_key"]["id"].as_str().map(String::from) {
                r["virtual_key"]["name"] = json!(names.get(&id).cloned().unwrap_or_default());
            }
            r
        })
        .filter(|r| {
            has(&kinds, &r["kind"]) && has(&statuses, &r["status"]) && has(&modes, &r["auth_mode"])
        })
        .filter(|r| {
            has(&clients, &r["mcp_client"]["client_id"]) && has(&vks, &r["virtual_key"]["id"])
        })
        .filter(|r| {
            identity.is_empty()
                || r["virtual_key"]["id"].as_str() == Some(identity.as_str())
                || r["session_id"].as_str() == Some(identity.as_str())
        })
        .filter(|r| {
            search.is_empty()
                || [
                    &r["mcp_client"]["name"],
                    &r["virtual_key"]["name"],
                    &r["session_id"],
                    &r["id"],
                ]
                .iter()
                .any(|v| {
                    v.as_str()
                        .is_some_and(|s| s.to_lowercase().contains(&search))
                })
        })
        .collect();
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
    let page: Vec<Value> = rows.iter().skip(offset).take(limit).cloned().collect();
    Json(json!({
        "sessions": page,
        "count": page.len(),
        "total_count": rows.len(),
        "limit": limit,
        "offset": offset,
    }))
    .into_response()
}

async fn revoke_session(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    match state.mcp.revoke_session(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => manage(e),
    }
}

async fn reauth_session(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    note_base_url(&state, &headers);
    match state.mcp.reauth_session(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => manage(e),
    }
}

async fn refresh_session() -> Response {
    err(
        400,
        "per-caller discovery is not supported: every caller uses the server's shared tool list",
    )
}
