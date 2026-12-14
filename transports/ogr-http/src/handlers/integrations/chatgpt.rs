//! `/chatgpt_passthrough`: Codex signed in with ChatGPT (Bifrost
//! `NewChatGPTPassthroughRouter`). Two routes only, and only with a token
//! ChatGPT issued, which is the upstream credential.

use std::io::Read as _;
use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{RawQuery, State},
    http::{HeaderMap, HeaderName, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use futures::StreamExt;
use ogr_core::CallerCredential;
use ogr_providers::chatgpt::BASE_URL;
use ogr_providers::responses::{ResponsesStreamEncoder, meta_for, responses_to_chat};
use ogr_schemas::{OgrError, RequestType};
use serde_json::{Value, json};

use super::super::{MAX_BODY_BYTES, context, sse_frame, sse_response};
use crate::state::SharedState;

const PROVIDER: &str = "openai";

pub fn routes() -> Router<SharedState> {
    routes_to(BASE_URL)
}

/// `base` is the ChatGPT backend; only tests pass another.
pub fn routes_to(base: &'static str) -> Router<SharedState> {
    Router::new()
        .route(
            "/chatgpt_passthrough/backend-api/codex/responses",
            post(move |s, h, b| responses(base, s, h, b)),
        )
        .route(
            "/chatgpt_passthrough/backend-api/codex/models",
            get(move |s, q, h| models(base, s, q, h)),
        )
}

fn error(e: OgrError) -> Response {
    let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({ "error": e.error }))).into_response()
}

/// A JWT whose issuer is auth.openai.com. Read without verification: ChatGPT
/// verifies it; this only keeps other tokens from being sent there.
fn is_chatgpt_bearer(headers: &HeaderMap) -> bool {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(s, _)| s.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim())
        .unwrap_or("");
    let parts: Vec<&str> = token.split('.').collect();
    parts.len() == 3
        && parts[0].starts_with("eyJ")
        && base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[1].trim_end_matches('='))
            .ok()
            .and_then(|d| serde_json::from_slice::<Value>(&d).ok())
            .is_some_and(|v| v["iss"] == "https://auth.openai.com")
}

/// Headers Codex sends to the backend; an allow-list, so gateway headers,
/// cookies and proxies' additions stay here.
fn upstream_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let forward = |k: &HeaderName| {
        let k = k.as_str();
        matches!(
            k,
            "authorization"
                | "chatgpt-account-id"
                | "user-agent"
                | "originator"
                | "version"
                | "session_id"
                | "session-id"
                | "thread-id"
                | "thread_id"
                | "conversation_id"
                | "x-client-request-id"
        ) || ["x-codex-", "x-openai-", "openai-"]
            .iter()
            .any(|p| k.starts_with(p))
    };
    headers
        .iter()
        .filter(|(k, _)| forward(k))
        .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
        .collect()
}

fn unauthorized() -> Response {
    error(OgrError::unauthorized(
        "this route needs a ChatGPT sign-in token",
    ))
}

/// The JSON body, decompressed (Codex sends zstd).
fn body_json(headers: &HeaderMap, body: &[u8]) -> Result<Value, OgrError> {
    let enc = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("identity");
    let plain = match enc {
        "identity" | "" => body.to_vec(),
        "zstd" => {
            let mut out = Vec::new();
            zstd::stream::read::Decoder::new(body)
                .and_then(|d| d.take(MAX_BODY_BYTES as u64 + 1).read_to_end(&mut out))
                .map_err(|e| OgrError::bad_request(format!("invalid zstd body: {e}")))?;
            if out.len() > MAX_BODY_BYTES {
                return Err(OgrError::gateway(
                    413,
                    "invalid_request_error",
                    "request body is too large",
                ));
            }
            out
        }
        other => {
            return Err(OgrError::gateway(
                415,
                "invalid_request_error",
                format!("unsupported content-encoding '{other}'"),
            ));
        }
    };
    super::super::parse_body(&plain)
}

async fn responses(
    base: &str,
    State(s): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !is_chatgpt_bearer(&headers) {
        return unauthorized();
    }
    run(base, &s, &headers, &body).await.unwrap_or_else(error)
}

async fn run(
    base: &str,
    s: &SharedState,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Response, OgrError> {
    let v = body_json(headers, body)?;
    let mut req = responses_to_chat(&v)?;
    let meta = meta_for(&v, &req.model);
    let mut ctx = context(RequestType::ResponsesStream, headers, Some("chatgpt"));
    ctx.raw_stream_client = true;
    ctx.caller_credential = Some(Arc::new(CallerCredential {
        provider: PROVIDER,
        headers: upstream_headers(headers),
        beta_query: false,
        upstream_url: Some(format!("{base}/backend-api/codex/responses")),
        raw_body: v,
        request: req.clone(),
    }));
    req.model = format!("{PROVIDER}/{}", req.model);
    req.fallbacks = None;
    let mut stream = s.engine.chat_stream(&mut ctx, req).await?;
    Ok(sse_response(async_stream::stream! {
        // Used only if a plugin replaced the answer: its chunks have no raw event.
        let mut enc: Option<ResponsesStreamEncoder> = None;
        let mut raw_seen = false;
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => match &chunk.raw {
                    Some(raw) => {
                        raw_seen = true;
                        let ty = serde_json::from_str::<EventType>(raw).map(|e| e.ty).ok();
                        yield sse_frame(ty.as_deref(), &raw.replace('\n', "\ndata: "));
                    }
                    None => {
                        let enc = enc.get_or_insert_with(|| ResponsesStreamEncoder::new(meta.clone()));
                        for ev in enc.push(&chunk) {
                            yield sse_frame(ev["type"].as_str(), &ev.to_string());
                        }
                    }
                },
                Err(e) => {
                    let mut enc = enc.take().unwrap_or_else(|| ResponsesStreamEncoder::new(meta.clone()));
                    for ev in enc.fail(&e) {
                        yield sse_frame(ev["type"].as_str(), &ev.to_string());
                    }
                    return;
                }
            }
        }
        if let (Some(mut enc), false) = (enc, raw_seen) {
            for ev in enc.finish() {
                yield sse_frame(ev["type"].as_str(), &ev.to_string());
            }
        }
    }))
}

#[derive(serde::Deserialize)]
struct EventType {
    #[serde(rename = "type")]
    ty: String,
}

/// Codex's model list. It runs no model, so it is relayed as it is.
async fn models(
    base: &str,
    State(_): State<SharedState>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    if !is_chatgpt_bearer(&headers) {
        return unauthorized();
    }
    let mut url = format!("{base}/backend-api/codex/models");
    if let Some(q) = query {
        url.push('?');
        url.push_str(&q);
    }
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("http client")
    });
    let mut rb = client.get(url);
    for (k, v) in upstream_headers(&headers) {
        rb = rb.header(k, v);
    }
    if let Some(v) = headers.get(header::IF_NONE_MATCH) {
        rb = rb.header(header::IF_NONE_MATCH, v.clone());
    }
    match rb.send().await {
        Ok(r) => {
            let status = r.status();
            let mut out = HeaderMap::new();
            for k in [header::CONTENT_TYPE, header::ETAG] {
                if let Some(v) = r.headers().get(&k) {
                    out.insert(k, v.clone());
                }
            }
            match r.bytes().await {
                Ok(b) => (status, out, b).into_response(),
                Err(e) => error(ogr_providers::common::network_error(e)),
            }
        }
        Err(e) => error(ogr_providers::common::network_error(e)),
    }
}

#[cfg(test)]
#[path = "chatgpt_tests.rs"]
mod tests;
