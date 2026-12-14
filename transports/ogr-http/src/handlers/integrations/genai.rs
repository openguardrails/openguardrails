//! `/genai` drop-in: Google GenAI SDKs pointed at `<gateway>/genai`
//! (`/genai/v1beta/models/{model}:generateContent`, `:streamGenerateContent`,
//! `:countTokens`, `:embedContent`, `:batchEmbedContents`, model listing).

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use futures::StreamExt;
use ogr_providers::gemini::{
    GeminiStreamEncoder, from_gemini_request, to_gemini_error, to_gemini_response,
};
use ogr_schemas::{EmbeddingRequest, OgrError, RequestType};
use serde_json::{Map, Value, json};

use super::super::{context, parse_body, resolve_model, resolve_request_models, sse_response};
use crate::state::SharedState;

const INTEGRATION: &str = "genai";
const DEFAULT_PROVIDER: &str = "gemini";

pub fn routes() -> Router<SharedState> {
    let mut r = Router::new();
    for v in ["v1beta", "v1"] {
        r = r
            .route(&format!("/genai/{v}/models"), get(list_models))
            .route(
                &format!("/genai/{v}/models/{{*rest}}"),
                get(get_model).post(model_action),
            );
    }
    r
}

/// Error response in Gemini's native shape.
pub fn error_response(e: &OgrError) -> Response {
    let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(to_gemini_error(e))).into_response()
}

async fn model_action(
    State(s): State<SharedState>,
    Path(rest): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some((model, action)) = rest.rsplit_once(':') else {
        return error_response(&OgrError::not_found(format!(
            "unknown method for models/{rest}"
        )));
    };
    let sse = q.get("alt").is_some_and(|a| a == "sse");
    let r = match action {
        "generateContent" => generate(&s, &headers, model, &body, None).await,
        "streamGenerateContent" => generate(&s, &headers, model, &body, Some(sse)).await,
        "countTokens" => count_tokens(&body),
        "embedContent" => embed(&s, &headers, model, &body, false).await,
        "batchEmbedContents" => embed(&s, &headers, model, &body, true).await,
        other => Err(OgrError::not_found(format!("unsupported method :{other}"))),
    };
    r.unwrap_or_else(|e| error_response(&e))
}

/// `stream`: `None` = unary, `Some(true)` = SSE, `Some(false)` = streamed JSON array.
async fn generate(
    s: &SharedState,
    headers: &HeaderMap,
    model: &str,
    body: &[u8],
    stream: Option<bool>,
) -> Result<Response, OgrError> {
    let v: Value = parse_body(body)?;
    let mut req = from_gemini_request(model, &v)?;
    let requested = req.model.clone();
    resolve_request_models(&s.engine, headers, &mut req, DEFAULT_PROVIDER);
    let Some(sse) = stream else {
        let mut ctx = context(RequestType::ChatCompletion, headers, Some(INTEGRATION));
        let resp = s.engine.chat(&mut ctx, req).await?;
        let mut r = Json(to_gemini_response(&resp, &requested)).into_response();
        crate::plugins::apply_cache_headers(&mut r, &ctx);
        return Ok(r);
    };
    let mut ctx = context(
        RequestType::ChatCompletionStream,
        headers,
        Some(INTEGRATION),
    );
    let upstream = s.engine.chat_stream(&mut ctx, req).await?;
    let frame = move |v: &Value, first: bool| -> Bytes {
        if sse {
            Bytes::from(format!("data: {v}\r\n\r\n"))
        } else if first {
            Bytes::from(format!("[{v}"))
        } else {
            Bytes::from(format!(",\r\n{v}"))
        }
    };
    let mut resp = sse_response(async_stream::stream! {
        let mut upstream = upstream;
        let mut enc = GeminiStreamEncoder::new(&requested);
        let mut first = true;
        while let Some(item) = upstream.next().await {
            match item {
                Ok(chunk) => {
                    for ev in enc.push(&chunk) {
                        yield frame(&ev, first);
                        first = false;
                    }
                }
                Err(e) => {
                    yield frame(&to_gemini_error(&e), first);
                    if !sse { yield Bytes::from_static(b"]"); }
                    return;
                }
            }
        }
        for ev in enc.finish() {
            yield frame(&ev, first);
            first = false;
        }
        if !sse { yield Bytes::from_static(b"]"); }
    });
    if !sse {
        resp.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
    }
    crate::plugins::apply_cache_headers(&mut resp, &ctx);
    Ok(resp)
}

fn count_tokens(body: &[u8]) -> Result<Response, OgrError> {
    let v: Value = parse_body(body)?;
    let mut chars = 0usize;
    fn walk(v: &Value, chars: &mut usize) {
        match v {
            Value::String(s) => *chars += s.chars().count(),
            Value::Array(a) => a.iter().for_each(|x| walk(x, chars)),
            Value::Object(o) => o.values().for_each(|x| walk(x, chars)),
            _ => {}
        }
    }
    for k in [
        "contents",
        "systemInstruction",
        "system_instruction",
        "generateContentRequest",
    ] {
        if let Some(x) = v.get(k) {
            walk(x, &mut chars);
        }
    }
    Ok(Json(json!({"totalTokens": (chars as u64).div_ceil(4)})).into_response())
}

fn content_text(c: &Value) -> String {
    c.get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

async fn embed(
    s: &SharedState,
    headers: &HeaderMap,
    model: &str,
    body: &[u8],
    batch: bool,
) -> Result<Response, OgrError> {
    let v: Value = parse_body(body)?;
    let inputs: Vec<String> = if batch {
        v.get("requests")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("content").map(content_text))
            .collect()
    } else {
        v.get("content").map(content_text).into_iter().collect()
    };
    let model = model.strip_prefix("models/").unwrap_or(model);
    let mut extra = Map::new();
    let dims = v
        .get("outputDimensionality")
        .or_else(|| v.pointer("/requests/0/outputDimensionality"));
    if let Some(d) = dims {
        extra.insert("dimensions".into(), d.clone());
    }
    let req = EmbeddingRequest {
        model: resolve_model(&s.engine, headers, model, DEFAULT_PROVIDER),
        input: json!(inputs),
        fallbacks: None,
        extra,
    };
    let mut ctx = context(RequestType::Embedding, headers, Some(INTEGRATION));
    let resp = s.engine.embedding(&mut ctx, req).await?;
    let embs: Vec<Value> = resp
        .data
        .iter()
        .map(|d| json!({"values": d.get("embedding").cloned().unwrap_or(json!([]))}))
        .collect();
    Ok(if batch {
        Json(json!({"embeddings": embs})).into_response()
    } else {
        Json(json!({"embedding": embs.into_iter().next().unwrap_or(json!({"values": []}))}))
            .into_response()
    })
}

fn gemini_model(id: &str, extra: &Map<String, Value>) -> Value {
    json!({
        "name": format!("models/{id}"),
        "displayName": extra.get("displayName").cloned().unwrap_or(json!(id)),
        "inputTokenLimit": extra.get("inputTokenLimit").cloned().unwrap_or(Value::Null),
        "outputTokenLimit": extra.get("outputTokenLimit").cloned().unwrap_or(Value::Null),
        "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"],
    })
}

async fn list_models(State(s): State<SharedState>, headers: HeaderMap) -> Response {
    let ctx = context(RequestType::ListModels, &headers, Some(INTEGRATION));
    let list = s.engine.list_models(&ctx, None).await;
    let models: Vec<Value> = list
        .data
        .iter()
        .map(|m| gemini_model(&m.id, &m.extra))
        .collect();
    Json(json!({"models": models})).into_response()
}

async fn get_model(
    State(s): State<SharedState>,
    Path(rest): Path<String>,
    headers: HeaderMap,
) -> Response {
    let ctx = context(RequestType::ListModels, &headers, Some(INTEGRATION));
    let list = s.engine.list_models(&ctx, None).await;
    let want = resolve_model(&s.engine, &headers, &rest, DEFAULT_PROVIDER);
    match list.data.iter().find(|m| m.id == want || m.id == rest) {
        Some(m) => Json(gemini_model(&m.id, &m.extra)).into_response(),
        None => error_response(&OgrError::not_found(format!("model {rest} not found"))),
    }
}
