//! Inference APIs (Bifrost `handlers/inference.go`): unified OpenAI-shaped
//! endpoints plus the drop-in integrations under [`integrations`].
//!
//! - `POST /v1/chat/completions` (SSE: `data: {chunk}` … `data: [DONE]`)
//! - `POST /v1/completions` (legacy text completions, served through chat)
//! - `POST /v1/responses` (OpenAI Responses API, converted to/from chat;
//!   local `previous_response_id`: [`super::responses`])
//! - `POST /v1/embeddings`
//! - `GET  /v1/models[?provider=]`
//! - `POST /v1/decisions`: see [`super::decisions`]

use std::convert::Infallible;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::{Stream, StreamExt};
use ogr_core::{ChatStream, Context, Engine};
use ogr_providers::responses::{
    ResponsesStreamEncoder, chat_to_responses_response, meta_for, responses_to_chat,
};
use ogr_schemas::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, EmbeddingRequest, MessageContent, OgrError,
    RequestType, Role, split_model,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::util::{ApiError, context_from_headers};
use crate::state::SharedState;

#[path = "integrations/mod.rs"]
pub mod integrations;

/// Request bodies can be large (long agent transcripts, images).
pub const MAX_BODY_BYTES: usize = 100 * 1024 * 1024;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/completions", post(text_completions))
        .route("/v1/responses", post(responses))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/models", get(list_models))
        .merge(integrations::routes())
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

// ======================================================= dev-only bootstrap

/// Dev-only bootstrap, replaced by configstore: when `OGR_DEV_PROVIDERS` holds
/// JSON `{name: ProviderConfig}`, those providers are loaded into the engine.
pub fn dev_bootstrap_providers(state: &SharedState) -> anyhow::Result<()> {
    let Ok(raw) = std::env::var("OGR_DEV_PROVIDERS") else {
        return Ok(());
    };
    let configs: std::collections::BTreeMap<String, ogr_core::ProviderConfig> =
        serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("OGR_DEV_PROVIDERS: {e}"))?;
    let mut reg = (*state.engine.providers()).clone();
    for (name, cfg) in configs {
        let p = ogr_providers::create(&name, &cfg).map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
        tracing::info!(provider = %name, "dev bootstrap: provider loaded from OGR_DEV_PROVIDERS");
        reg.insert(name, p, cfg);
    }
    state.engine.set_providers(reg);
    Ok(())
}

// ================================================================ helpers

/// Parse a JSON body into `T`, reporting errors as `400 invalid_request_error`.
pub fn parse_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, OgrError> {
    if body.is_empty() {
        return Err(OgrError::bad_request("request body is required"));
    }
    serde_json::from_slice(body)
        .map_err(|e| OgrError::bad_request(format!("invalid request body: {e}")))
}

/// Build a context for an inference request on a drop-in route.
pub fn context(rt: RequestType, headers: &HeaderMap, integration: Option<&str>) -> Context {
    let mut ctx = context_from_headers(rt, headers);
    ctx.integration = integration.map(String::from);
    ctx
}

/// Resolve the model for a drop-in route, like Bifrost:
/// `x-model-provider` header wins; a known `provider/` prefix is kept; a bare
/// name listed on some provider's key is left for the engine to route; any
/// other bare name goes to the integration's default provider.
pub fn resolve_model(
    engine: &Engine,
    headers: &HeaderMap,
    raw: &str,
    default_provider: &str,
) -> String {
    if let Some(p) = headers
        .get("x-model-provider")
        .and_then(|v| v.to_str().ok())
        .filter(|p| !p.is_empty())
    {
        let bare = raw.strip_prefix(&format!("{p}/")).unwrap_or(raw);
        return format!("{p}/{bare}");
    }
    let reg = engine.providers();
    if let (Some(p), _) = split_model(raw)
        && (reg.get(p).is_some() || ogr_providers::is_builtin(p))
    {
        return raw.to_string();
    }
    if reg.provider_for_bare_model(raw).is_some() {
        return raw.to_string();
    }
    format!("{default_provider}/{raw}")
}

/// Resolve the primary model and the fallbacks of a canonical request.
pub fn resolve_request_models(
    engine: &Engine,
    headers: &HeaderMap,
    req: &mut ChatRequest,
    default_provider: &str,
) {
    req.model = resolve_model(engine, headers, &req.model, default_provider);
    if let Some(fb) = &mut req.fallbacks {
        for f in fb.iter_mut() {
            *f = resolve_model(engine, headers, f, default_provider);
        }
    }
}

/// Wrap a byte stream as a `text/event-stream` response.
pub fn sse_response<S>(stream: S) -> Response
where
    S: Stream<Item = Bytes> + Send + 'static,
{
    sse_headers(Response::new(Body::from_stream(
        stream.map(Ok::<_, Infallible>),
    )))
}

/// The `text/event-stream` response headers.
fn sse_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

/// Format one SSE frame (`event:` line only when named).
pub fn sse_frame(event: Option<&str>, data: &str) -> Bytes {
    match event {
        Some(e) => Bytes::from(format!("event: {e}\ndata: {data}\n\n")),
        None => Bytes::from(format!("data: {data}\n\n")),
    }
}

fn to_json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".into())
}

/// OpenAI chat SSE: `data: {chunk}` per chunk, `data: {error}` on failure
/// (no `[DONE]` after an error, as in Bifrost), `data: [DONE]` on success.
/// The body polls the chat stream directly (no generator or stream adapters).
pub fn openai_chat_sse(stream: ChatStream) -> Response {
    sse_headers(Response::new(Body::new(OpenAiChatSse {
        stream,
        done: false,
    })))
}

struct OpenAiChatSse {
    stream: ChatStream,
    done: bool,
}

impl http_body::Body for OpenAiChatSse {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        use std::task::Poll;
        if self.done {
            return Poll::Ready(None);
        }
        let frame = match futures::ready!(self.stream.poll_next_unpin(cx)) {
            Some(Ok(chunk)) => chat_chunk_frame(&chunk),
            Some(Err(e)) => {
                self.done = true;
                sse_frame(None, &to_json(&e))
            }
            None => {
                self.done = true;
                Bytes::from_static(b"data: [DONE]\n\n")
            }
        };
        Poll::Ready(Some(Ok(http_body::Frame::data(frame))))
    }
}

/// One `data:` frame for a chat chunk: the upstream's own bytes when the chunk
/// still carries them (unchanged OpenAI-shaped chunk), else a serialization.
fn chat_chunk_frame(chunk: &ogr_schemas::ChatChunk) -> Bytes {
    match chunk.raw.as_deref() {
        // A multi-line payload would need one `data:` line per line; rare
        // enough to just re-serialize.
        Some(raw) if !raw.contains('\n') => {
            let mut b = Vec::with_capacity(raw.len() + 8);
            b.extend_from_slice(b"data: ");
            b.extend_from_slice(raw.as_bytes());
            b.extend_from_slice(b"\n\n");
            Bytes::from(b)
        }
        _ => sse_frame(None, &to_json(chunk)),
    }
}

/// Shared chat-completions handler (unified and `/openai` drop-in).
pub async fn handle_chat(
    state: &SharedState,
    headers: &HeaderMap,
    body: &[u8],
    integration: Option<&str>,
    default_provider: Option<&str>,
) -> Result<Response, ApiError> {
    let mut req: ChatRequest = parse_body(body)?;
    if req.messages.is_empty() {
        return Err(OgrError::bad_request("messages is required").into());
    }
    if let Some(dp) = default_provider {
        resolve_request_models(&state.engine, headers, &mut req, dp);
    }
    if req.is_stream() {
        let mut ctx = context(RequestType::ChatCompletionStream, headers, integration);
        // `openai_chat_sse` sends unchanged chunks as the upstream's own bytes.
        ctx.raw_stream_client = true;
        let stream = state.engine.chat_stream(&mut ctx, req).await?;
        let mut r = openai_chat_sse(stream);
        crate::plugins::apply_cache_headers(&mut r, &ctx);
        Ok(r)
    } else {
        let mut ctx = context(RequestType::ChatCompletion, headers, integration);
        let resp = state.engine.chat(&mut ctx, req).await?;
        let mut r = Json(resp).into_response();
        crate::plugins::apply_cache_headers(&mut r, &ctx);
        Ok(r)
    }
}

/// Shared Responses API handler (unified and `/openai` drop-in).
pub async fn handle_responses(
    state: &SharedState,
    headers: &HeaderMap,
    body: &[u8],
    integration: Option<&str>,
    default_provider: Option<&str>,
) -> Result<Response, ApiError> {
    let v: Value = parse_body(body)?;
    // Local previous_response_id: the stored chain becomes the history.
    let prepared = super::responses::prepare(state, headers, &v).await?;
    let mut req = responses_to_chat(prepared.body.as_ref().unwrap_or(&v))?;
    let mut meta = meta_for(&v, &req.model);
    let mut routed_wire = |ctx: &Context| {
        let provider = ctx.provider.as_deref().unwrap_or_default();
        let registry = state.engine.providers();
        let base = registry
            .get(provider)
            .and_then(|entry| entry.config.custom_provider_config.as_ref())
            .map(|custom| custom.base_provider_type.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(provider);
        meta.set_wire(base, ctx.model.as_deref().unwrap_or_default());
    };
    if let Some(dp) = default_provider {
        resolve_request_models(&state.engine, headers, &mut req, dp);
    }
    let model = req.model.clone();
    if !req.is_stream() {
        let mut ctx = context(RequestType::Responses, headers, integration);
        prepared.mark(&mut ctx);
        let resp = state.engine.chat(&mut ctx, req).await?;
        routed_wire(&ctx);
        let out = chat_to_responses_response(&resp, &meta);
        if let Some(s) = prepared.saver(&ctx, &model) {
            s.save(&out);
        }
        let mut r = Json(out).into_response();
        crate::plugins::apply_cache_headers(&mut r, &ctx);
        return Ok(r);
    }
    let mut ctx = context(RequestType::ResponsesStream, headers, integration);
    prepared.mark(&mut ctx);
    let stream = state.engine.chat_stream(&mut ctx, req).await?;
    routed_wire(&ctx);
    let saver = prepared.saver(&ctx, &model);
    let mut r = sse_response(async_stream::stream! {
        let mut stream = stream;
        let mut enc = ResponsesStreamEncoder::new(meta);
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => {
                    for ev in enc.push(&chunk) {
                        yield responses_frame(&ev);
                    }
                }
                Err(e) => {
                    for ev in enc.fail(&e) {
                        yield responses_frame(&ev);
                    }
                    return;
                }
            }
        }
        let mut saver = saver;
        for ev in enc.finish() {
            if matches!(ev["type"].as_str(), Some("response.completed" | "response.incomplete"))
                && let Some(s) = saver.take()
            {
                s.save(&ev["response"]);
            }
            yield responses_frame(&ev);
        }
    });
    crate::plugins::apply_cache_headers(&mut r, &ctx);
    Ok(r)
}

fn responses_frame(ev: &Value) -> Bytes {
    sse_frame(ev["type"].as_str(), &to_json(ev))
}

/// Legacy text completion → chat.
fn text_to_chat(v: &Value) -> Result<ChatRequest, OgrError> {
    let obj = v
        .as_object()
        .ok_or_else(|| OgrError::bad_request("request body must be a JSON object"))?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| OgrError::bad_request("model is required"))?;
    let prompt = match obj.get("prompt") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return Err(OgrError::bad_request("prompt is required")),
    };
    let mut extra = serde_json::Map::new();
    for k in [
        "max_tokens",
        "temperature",
        "top_p",
        "stop",
        "n",
        "presence_penalty",
        "frequency_penalty",
        "seed",
        "user",
        "logit_bias",
    ] {
        if let Some(x) = obj.get(k).filter(|x| !x.is_null()) {
            extra.insert(k.into(), x.clone());
        }
    }
    Ok(ChatRequest {
        model: model.to_string(),
        messages: vec![ChatMessage::text(Role::User, prompt)],
        stream: obj.get("stream").and_then(Value::as_bool),
        fallbacks: obj
            .get("fallbacks")
            .and_then(|f| serde_json::from_value(f.clone()).ok()),
        extra,
        ..Default::default()
    })
}

fn chat_to_text_response(r: &ChatResponse) -> Value {
    json!({
        "id": r.id,
        "object": "text_completion",
        "created": r.created,
        "model": r.model,
        "choices": r.choices.iter().map(|c| json!({
            "text": c.message.content.as_ref().map(MessageContent::to_text).unwrap_or_default(),
            "index": c.index,
            "logprobs": null,
            "finish_reason": c.finish_reason,
        })).collect::<Vec<_>>(),
        "usage": r.usage,
    })
}

fn chunk_to_text(c: &ChatChunk) -> Value {
    json!({
        "id": c.id,
        "object": "text_completion",
        "created": c.created,
        "model": c.model,
        "choices": c.choices.iter().map(|ch| json!({
            "text": ch.delta.content.clone().unwrap_or_default(),
            "index": ch.index,
            "logprobs": null,
            "finish_reason": ch.finish_reason,
        })).collect::<Vec<_>>(),
        "usage": c.usage,
    })
}

pub async fn handle_text_completion(
    state: &SharedState,
    headers: &HeaderMap,
    body: &[u8],
    integration: Option<&str>,
    default_provider: Option<&str>,
) -> Result<Response, ApiError> {
    let v: Value = parse_body(body)?;
    let mut req = text_to_chat(&v)?;
    if let Some(dp) = default_provider {
        resolve_request_models(&state.engine, headers, &mut req, dp);
    }
    if req.is_stream() {
        let mut ctx = context(RequestType::TextCompletion, headers, integration);
        let stream = state.engine.chat_stream(&mut ctx, req).await?;
        let mut r = sse_response(async_stream::stream! {
            let mut stream = stream;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(c) => yield sse_frame(None, &to_json(&chunk_to_text(&c))),
                    Err(e) => { yield sse_frame(None, &to_json(&e)); return; }
                }
            }
            yield sse_frame(None, "[DONE]");
        });
        crate::plugins::apply_cache_headers(&mut r, &ctx);
        return Ok(r);
    }
    let mut ctx = context(RequestType::TextCompletion, headers, integration);
    let resp = state.engine.chat(&mut ctx, req).await?;
    let mut r = Json(chat_to_text_response(&resp)).into_response();
    crate::plugins::apply_cache_headers(&mut r, &ctx);
    Ok(r)
}

pub async fn handle_embeddings(
    state: &SharedState,
    headers: &HeaderMap,
    body: &[u8],
    integration: Option<&str>,
    default_provider: Option<&str>,
) -> Result<Response, ApiError> {
    let mut req: EmbeddingRequest = parse_body(body)?;
    if let Some(dp) = default_provider {
        req.model = resolve_model(&state.engine, headers, &req.model, dp);
    }
    let mut ctx = context(RequestType::Embedding, headers, integration);
    let resp = state.engine.embedding(&mut ctx, req).await?;
    Ok(Json(resp).into_response())
}

// ============================================================ unified routes

async fn chat_completions(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_chat(&state, &headers, &body, None, None)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

async fn text_completions(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_text_completion(&state, &headers, &body, None, None)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

async fn responses(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    handle_responses(&state, &headers, &body, None, None)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

async fn embeddings(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    handle_embeddings(&state, &headers, &body, None, None)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

#[derive(Debug, Deserialize)]
pub struct ModelsQuery {
    pub provider: Option<String>,
}

async fn list_models(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<ModelsQuery>,
) -> Response {
    let ctx = context(RequestType::ListModels, &headers, None);
    let list = state.engine.list_models(&ctx, q.provider.as_deref()).await;
    (StatusCode::OK, Json(list)).into_response()
}

#[cfg(test)]
#[path = "inference_tests.rs"]
mod tests;
