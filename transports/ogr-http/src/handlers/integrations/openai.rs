//! `/openai` drop-in: OpenAI SDKs pointed at `<gateway>/openai` (or `/openai/v1`).
//! Errors keep the gateway shape, which is OpenAI-compatible (`{"error":{…}}`).

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ogr_schemas::RequestType;

use super::super::{
    context, handle_chat, handle_embeddings, handle_responses, handle_text_completion,
};
use crate::state::SharedState;

const INTEGRATION: &str = "openai";
const DEFAULT_PROVIDER: &str = "openai";

pub fn routes() -> Router<SharedState> {
    let mut r = Router::new();
    for prefix in ["/openai/v1", "/openai"] {
        r = r
            .route(&format!("{prefix}/chat/completions"), post(chat))
            .route(&format!("{prefix}/completions"), post(completions))
            .route(&format!("{prefix}/responses"), post(responses))
            .route(&format!("{prefix}/embeddings"), post(embeddings))
            .route(&format!("{prefix}/models"), get(models));
    }
    // Azure OpenAI SDK shape: the deployment names the model on provider `azure`.
    r.route(
        "/openai/deployments/{deployment}/chat/completions",
        post(azure_chat),
    )
}

fn respond(r: Result<Response, crate::handlers::util::ApiError>) -> Response {
    r.unwrap_or_else(IntoResponse::into_response)
}

async fn chat(State(s): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        handle_chat(
            &s,
            &headers,
            &body,
            Some(INTEGRATION),
            Some(DEFAULT_PROVIDER),
        )
        .await,
    )
}

async fn completions(State(s): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        handle_text_completion(
            &s,
            &headers,
            &body,
            Some(INTEGRATION),
            Some(DEFAULT_PROVIDER),
        )
        .await,
    )
}

async fn responses(State(s): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        handle_responses(
            &s,
            &headers,
            &body,
            Some(INTEGRATION),
            Some(DEFAULT_PROVIDER),
        )
        .await,
    )
}

async fn embeddings(State(s): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    respond(
        handle_embeddings(
            &s,
            &headers,
            &body,
            Some(INTEGRATION),
            Some(DEFAULT_PROVIDER),
        )
        .await,
    )
}

async fn models(State(s): State<SharedState>, headers: HeaderMap) -> Response {
    let ctx = context(RequestType::ListModels, &headers, Some(INTEGRATION));
    let provider = headers
        .get("x-model-provider")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    Json(s.engine.list_models(&ctx, provider.as_deref()).await).into_response()
}

async fn azure_chat(
    State(s): State<SharedState>,
    Path(deployment): Path<String>,
    mut headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Force the deployment as the model on the azure provider.
    let mut v: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return crate::handlers::util::ApiError(ogr_schemas::OgrError::bad_request(format!(
                "invalid request body: {e}"
            )))
            .into_response();
        }
    };
    v["model"] = serde_json::Value::String(deployment);
    headers.insert("x-model-provider", "azure".parse().expect("static header"));
    let body = serde_json::to_vec(&v).unwrap_or_default();
    respond(handle_chat(&s, &headers, &body, Some("azure"), Some("azure")).await)
}
