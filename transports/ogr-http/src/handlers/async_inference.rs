//! Async inference (`/v1/async/*`): submit returns a job id, a background
//! task runs the request on the engine through the same handlers as the sync
//! routes (so governance, guardrails and logging apply), and polls return the
//! stored result. Shapes follow Bifrost's `handlers/asyncinference.go`.
//!
//! - `POST /v1/async/{chat/completions,completions,responses,embeddings}` →
//!   `202 {id, status: "pending", created_at}`
//! - `GET  /v1/async/<same>/{job_id}` → `202` while pending/processing,
//!   `200` once completed/failed (with `result` or `error`), `404` when
//!   unknown, expired, of another request type, or owned by another virtual key.
//! - Headers: `x-ogr-async-job-result-ttl` (seconds, default
//!   `client_config.async_job_result_ttl` = 3600), `x-ogr-async-webhook`
//!   (name of an enabled webhook endpoint to notify).
//!
//! Management: `GET /api/async-jobs`, `GET|DELETE /api/async-jobs/{id}`.

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ogr_schemas::RequestType;
use ogr_webhooks::{AsyncJob, JobFilter, jobs};
use serde_json::{Value, json};

use super::config::{ApiErr, err};
use super::inference;
use super::util::context_from_headers;
use crate::state::SharedState;

pub const HEADER_TTL: &str = "x-ogr-async-job-result-ttl";
pub const HEADER_WEBHOOK: &str = "x-ogr-async-webhook";
/// Set on the background request so plugins and logs can tell it apart.
pub const HEADER_ASYNC: &str = "x-ogr-async-request";

/// The operations served asynchronously (only those ogr-http serves synchronously).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Chat,
    Text,
    Responses,
    Embedding,
}

impl Op {
    fn request_type(self) -> &'static str {
        match self {
            Op::Chat => "chat_completion",
            Op::Text => "text_completion",
            Op::Responses => "responses",
            Op::Embedding => "embedding",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Op::Chat => "chat completions",
            Op::Text => "text completions",
            Op::Responses => "responses",
            Op::Embedding => "embeddings",
        }
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/v1/async/chat/completions", post(submit_chat))
        .route("/v1/async/completions", post(submit_text))
        .route("/v1/async/responses", post(submit_responses))
        .route("/v1/async/embeddings", post(submit_embeddings))
        .route("/v1/async/chat/completions/{job_id}", get(poll_chat))
        .route("/v1/async/completions/{job_id}", get(poll_text))
        .route("/v1/async/responses/{job_id}", get(poll_responses))
        .route("/v1/async/embeddings/{job_id}", get(poll_embeddings))
        .route("/api/async-jobs", get(admin_list))
        .route("/api/async-jobs/{id}", get(admin_get).delete(admin_delete))
        .layer(DefaultBodyLimit::max(inference::MAX_BODY_BYTES))
}

/// Bootstrap slot 6: async job table and TTL cleanup.
pub async fn bootstrap(state: &SharedState) -> anyhow::Result<()> {
    state.async_jobs.bootstrap().await
}

// ------------------------------------------------------------- submit

async fn submit_chat(State(s): State<SharedState>, h: HeaderMap, b: Bytes) -> Response {
    submit(&s, h, b, Op::Chat)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
async fn submit_text(State(s): State<SharedState>, h: HeaderMap, b: Bytes) -> Response {
    submit(&s, h, b, Op::Text)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
async fn submit_responses(State(s): State<SharedState>, h: HeaderMap, b: Bytes) -> Response {
    submit(&s, h, b, Op::Responses)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
async fn submit_embeddings(State(s): State<SharedState>, h: HeaderMap, b: Bytes) -> Response {
    submit(&s, h, b, Op::Embedding)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

/// Synchronous checks before a job is accepted: valid JSON object, a model,
/// the operation's required input, and no streaming.
fn validate(op: Op, body: &[u8]) -> Result<(), ApiErr> {
    if body.is_empty() {
        return Err(err(400, "request body is required"));
    }
    let v: Value =
        serde_json::from_slice(body).map_err(|e| err(400, format!("invalid request body: {e}")))?;
    let o = v
        .as_object()
        .ok_or_else(|| err(400, "request body must be a JSON object"))?;
    if o.get("model")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(err(400, "model is required"));
    }
    let present = |k: &str| o.get(k).is_some_and(|x| !x.is_null());
    match op {
        Op::Chat => {
            let ok = o
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|m| !m.is_empty());
            if !ok {
                return Err(err(400, "messages is required"));
            }
        }
        Op::Text if !present("prompt") => return Err(err(400, "prompt is required")),
        Op::Responses if !present("input") => return Err(err(400, "input is required")),
        Op::Embedding if !present("input") => return Err(err(400, "input is required")),
        _ => {}
    }
    if o.get("stream").and_then(Value::as_bool) == Some(true) {
        return Err(err(
            400,
            format!("stream is not supported for async {}", op.label()),
        ));
    }
    Ok(())
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn default_ttl(state: &SharedState) -> i64 {
    state
        .store
        .client_config()
        .get("async_job_result_ttl")
        .and_then(Value::as_i64)
        .filter(|t| *t > 0)
        .unwrap_or(jobs::DEFAULT_RESULT_TTL)
}

/// Bifrost `getResultTTLFromHeaderWithDefault` + `SubmitJob`: an invalid,
/// negative or zero header falls back to the default.
fn result_ttl(state: &SharedState, h: &HeaderMap) -> i64 {
    header(h, HEADER_TTL)
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|t| *t > 0)
        .unwrap_or_else(|| default_ttl(state))
}

/// The virtual key presented on a request, resolved to its id. `Err` when a
/// key was presented but is unknown.
fn resolve_vk(state: &SharedState, h: &HeaderMap) -> Result<Option<String>, ()> {
    let ctx = context_from_headers(RequestType::ChatCompletion, h);
    match ctx.virtual_key {
        None => Ok(None),
        Some(v) => state
            .governance
            .find_virtual_key(&v)
            .map(|vk| Some(vk.id))
            .ok_or(()),
    }
}

async fn submit(
    state: &SharedState,
    headers: HeaderMap,
    body: Bytes,
    op: Op,
) -> Result<Response, ApiErr> {
    validate(op, &body)?;
    let vk_id = resolve_vk(state, &headers).map_err(|_| err(400, "virtual key not found"))?;
    let webhook_endpoint_id = match header(&headers, HEADER_WEBHOOK) {
        None => None,
        Some(name) => {
            let ep = state
                .webhooks
                .get_by_name(name)
                .await
                .map_err(|e| err(500, format!("Failed to create async job: {e}")))?;
            match ep {
                None => {
                    return Err(err(
                        400,
                        format!(
                            "failed to resolve webhook endpoint: invalid webhook endpoint reference: unknown webhook endpoint with name {name:?}"
                        ),
                    ));
                }
                Some(ep) if ep.disabled => {
                    return Err(err(
                        400,
                        format!(
                            "failed to resolve webhook endpoint: invalid webhook endpoint reference: webhook endpoint {:?} is disabled",
                            ep.name
                        ),
                    ));
                }
                Some(ep) => Some(ep.id),
            }
        }
    };
    let request_id = header(&headers, "x-request-id")
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let job = AsyncJob {
        id: uuid::Uuid::new_v4().to_string(),
        status: jobs::STATUS_PENDING.into(),
        request_id: request_id.clone(),
        request_type: op.request_type().into(),
        virtual_key_id: vk_id,
        webhook_endpoint_id,
        result_ttl: result_ttl(state, &headers),
        created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ..Default::default()
    };
    state
        .async_jobs
        .create(&job)
        .await
        .map_err(|e| err(500, format!("Failed to create async job: {e}")))?;

    let mut headers = headers;
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        headers.insert("x-request-id", v);
    }
    headers.insert(HEADER_ASYNC, HeaderValue::from_static("true"));
    let st = state.clone();
    let job_id = job.id.clone();
    tokio::spawn(async move { execute(st, job_id, op, headers, body).await });

    Ok((StatusCode::ACCEPTED, Json(job.to_response())).into_response())
}

/// Run the job through the sync handler, store the outcome, notify the webhook.
async fn execute(state: SharedState, job_id: String, op: Op, headers: HeaderMap, body: Bytes) {
    if let Err(e) = state.async_jobs.mark_processing(&job_id).await {
        tracing::warn!(job = %job_id, error = %e, "marking async job processing failed");
    }
    let resp = match op {
        Op::Chat => inference::handle_chat(&state, &headers, &body, None, None).await,
        Op::Text => inference::handle_text_completion(&state, &headers, &body, None, None).await,
        Op::Responses => inference::handle_responses(&state, &headers, &body, None, None).await,
        Op::Embedding => inference::handle_embeddings(&state, &headers, &body, None, None).await,
    }
    .unwrap_or_else(IntoResponse::into_response);
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    // Keep the stored body valid JSON (the poll inlines it).
    let text = match serde_json::from_slice::<Value>(&bytes) {
        Ok(_) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => json!({"is_ogr_error": true, "status_code": status.as_u16(),
                         "error": {"message": String::from_utf8_lossy(&bytes)}})
        .to_string(),
    };
    let finished = state
        .async_jobs
        .finish(&job_id, status.is_success(), status.as_u16() as i64, &text)
        .await;
    match finished {
        Ok(Some(job)) => state.webhooks.enqueue_job_event(&job).await,
        Ok(None) => tracing::debug!(job = %job_id, "async job deleted before it finished"),
        Err(e) => tracing::warn!(job = %job_id, error = %e, "storing async job result failed"),
    }
}

// --------------------------------------------------------------- poll

async fn poll_chat(State(s): State<SharedState>, h: HeaderMap, Path(id): Path<String>) -> Response {
    poll(&s, &h, &id, Op::Chat)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
async fn poll_text(State(s): State<SharedState>, h: HeaderMap, Path(id): Path<String>) -> Response {
    poll(&s, &h, &id, Op::Text)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
async fn poll_responses(
    State(s): State<SharedState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    poll(&s, &h, &id, Op::Responses)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
async fn poll_embeddings(
    State(s): State<SharedState>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    poll(&s, &h, &id, Op::Embedding)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

/// Bifrost `RetrieveJob`: every refusal is a 404 so job ids do not leak.
async fn poll(state: &SharedState, h: &HeaderMap, id: &str, op: Op) -> Result<Response, ApiErr> {
    let job = state
        .async_jobs
        .get(id)
        .await
        .map_err(|e| err(500, e.to_string()))?
        .ok_or_else(|| err(404, "job not found or expired"))?;
    if let Some(owner) = &job.virtual_key_id {
        match resolve_vk(state, h) {
            Ok(Some(vk)) if &vk == owner => {}
            Ok(Some(_)) => return Err(err(404, "virtual key mismatch")),
            Ok(None) => return Err(err(404, "virtual key is required")),
            Err(()) => return Err(err(404, "virtual key not found")),
        }
    }
    if job.request_type != op.request_type() {
        return Err(err(404, "operation type mismatch"));
    }
    let status = if job.is_terminal() {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(job.to_response())).into_response())
}

// --------------------------------------------------------- management

async fn admin_list(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiErr> {
    let num = |k: &str| q.get(k).and_then(|v| v.parse::<i64>().ok());
    let limit = num("limit").filter(|l| *l > 0).unwrap_or(25).min(100);
    let offset = num("offset").unwrap_or(0).max(0);
    let opt = |k: &str| q.get(k).filter(|v| !v.is_empty()).cloned();
    let f = JobFilter {
        status: opt("status"),
        request_type: opt("request_type"),
        virtual_key_id: opt("virtual_key_id"),
        limit,
        offset,
    };
    let (rows, total) = state
        .async_jobs
        .list(&f)
        .await
        .map_err(|e| err(500, e.to_string()))?;
    let jobs: Vec<Value> = rows
        .iter()
        .map(|j| {
            // The listing stays light: results are fetched one job at a time.
            let mut v = j.to_admin();
            if let Some(o) = v.as_object_mut() {
                o.remove("result");
                o.remove("error");
            }
            v
        })
        .collect();
    Ok(Json(json!({
        "jobs": jobs, "count": jobs.len(), "total_count": total, "limit": limit, "offset": offset,
    })))
}

async fn admin_get(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    let job = state
        .async_jobs
        .get(&id)
        .await
        .map_err(|e| err(500, e.to_string()))?
        .ok_or_else(|| err(404, "job not found or expired"))?;
    Ok(Json(job.to_admin()))
}

async fn admin_delete(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    let deleted = state
        .async_jobs
        .delete(&id)
        .await
        .map_err(|e| err(500, e.to_string()))?;
    if !deleted {
        return Err(err(404, "job not found or expired"));
    }
    Ok(Json(json!({ "status": "success" })))
}

#[cfg(test)]
#[path = "async_inference_tests.rs"]
pub(crate) mod tests;
