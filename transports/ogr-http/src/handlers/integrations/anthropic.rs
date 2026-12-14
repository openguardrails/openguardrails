//! `/anthropic` drop-in: Anthropic SDKs and Claude Code pointed at
//! `<gateway>/anthropic`. Any provider can serve these requests.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::StreamExt;
use ogr_core::CallerCredential;
use ogr_providers::anthropic::{
    AnthropicStreamEncoder, approx_count_tokens, from_anthropic_request, to_anthropic_error,
    to_anthropic_response,
};
use ogr_schemas::{ChatRequest, OgrError, RequestType};
use serde_json::{Value, json};

use super::super::{context, parse_body, resolve_request_models, sse_frame, sse_response};
use crate::state::SharedState;

const INTEGRATION: &str = "anthropic";
const DEFAULT_PROVIDER: &str = "anthropic";

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/anthropic/v1/messages", post(messages))
        .route("/anthropic/v1/messages/count_tokens", post(count_tokens))
        .route("/anthropic/v1/models", get(models))
}

/// Error response in Anthropic's native shape.
pub fn error_response(e: &OgrError) -> Response {
    let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(to_anthropic_error(e))).into_response()
}

async fn messages(
    State(s): State<SharedState>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match handle(&s, &headers, query.as_deref(), &body).await {
        Ok(r) => r,
        Err(e) => error_response(&e),
    }
}

/// The caller's Claude OAuth token with what its request needs to reach
/// Anthropic as the client made it (Bifrost `isAnthropicAPIKeyAuth`): an
/// `x-api-key` alongside means API mode.
fn caller_credential(
    headers: &HeaderMap,
    query: Option<&str>,
    raw: &Value,
    req: &ChatRequest,
) -> Option<Arc<CallerCredential>> {
    let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let oauth = auth.to_ascii_lowercase().starts_with("bearer sk-ant-oat");
    if !oauth || headers.get("x-api-key").is_some_and(|k| !k.is_empty()) {
        return None;
    }
    // An allow-list: gateway headers and cookies must not leave.
    let forward = |k: &str| {
        matches!(k, "authorization" | "user-agent" | "x-app")
            || ["anthropic-", "x-stainless-", "x-claude-code-"]
                .iter()
                .any(|p| k.starts_with(p))
    };
    Some(Arc::new(CallerCredential {
        provider: DEFAULT_PROVIDER,
        headers: headers
            .iter()
            .filter(|(k, _)| forward(k.as_str()))
            .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
            .collect(),
        beta_query: query.is_some_and(|q| q.split('&').any(|kv| kv == "beta=true")),
        upstream_url: None,
        raw_body: raw.clone(),
        request: req.clone(),
    }))
}

async fn handle(
    s: &SharedState,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Response, OgrError> {
    let v: Value = parse_body(body)?;
    let mut req = from_anthropic_request(&v)?;
    let requested_model = req.model.clone();
    let caller = caller_credential(headers, query, &v, &req);
    resolve_request_models(&s.engine, headers, &mut req, DEFAULT_PROVIDER);
    if caller.is_some() && !requested_model.contains('/') {
        // Another provider may list the same name; the token is Anthropic's.
        req.model = format!("{DEFAULT_PROVIDER}/{requested_model}");
    }
    if req.is_stream() {
        let mut ctx = context(
            RequestType::ChatCompletionStream,
            headers,
            Some(INTEGRATION),
        );
        ctx.caller_credential = caller;
        let stream = s.engine.chat_stream(&mut ctx, req).await?;
        let mut r = sse_response(async_stream::stream! {
            let mut stream = stream;
            let mut enc = AnthropicStreamEncoder::new(&requested_model);
            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => {
                        for (ev, data) in enc.push(&chunk) {
                            yield sse_frame(Some(&ev), &data.to_string());
                        }
                    }
                    Err(e) => {
                        yield sse_frame(Some("error"), &to_anthropic_error(&e).to_string());
                        return;
                    }
                }
            }
            for (ev, data) in enc.finish() {
                yield sse_frame(Some(&ev), &data.to_string());
            }
        });
        crate::plugins::apply_cache_headers(&mut r, &ctx);
        return Ok(r);
    }
    let mut ctx = context(RequestType::ChatCompletion, headers, Some(INTEGRATION));
    ctx.caller_credential = caller;
    let resp = s.engine.chat(&mut ctx, req).await?;
    let mut r = Json(to_anthropic_response(&resp, &requested_model)).into_response();
    crate::plugins::apply_cache_headers(&mut r, &ctx);
    Ok(r)
}

async fn count_tokens(body: Bytes) -> Response {
    match parse_body::<Value>(&body) {
        Ok(v) => Json(json!({"input_tokens": approx_count_tokens(&v)})).into_response(),
        Err(e) => error_response(&e),
    }
}

async fn models(State(s): State<SharedState>, headers: HeaderMap) -> Response {
    let ctx = context(RequestType::ListModels, &headers, Some(INTEGRATION));
    let list = s.engine.list_models(&ctx, None).await;
    let data: Vec<Value> = list
        .data
        .iter()
        .map(|m| {
            let display = m
                .extra
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(&m.id);
            let created = chrono_like_rfc3339(m.created);
            json!({"type":"model","id": m.id,"display_name": display,"created_at": created})
        })
        .collect();
    let first = data.first().map(|m| m["id"].clone()).unwrap_or(Value::Null);
    let last = data.last().map(|m| m["id"].clone()).unwrap_or(Value::Null);
    Json(json!({"data": data, "has_more": false, "first_id": first, "last_id": last}))
        .into_response()
}

/// Format a unix timestamp as RFC 3339 (UTC) without pulling in a date crate.
fn chrono_like_rfc3339(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    #[test]
    fn rfc3339() {
        assert_eq!(super::chrono_like_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            super::chrono_like_rfc3339(1_700_000_000),
            "2023-11-14T22:13:20Z"
        );
    }
}
