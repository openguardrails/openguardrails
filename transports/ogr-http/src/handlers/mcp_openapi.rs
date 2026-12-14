//! OpenAPI-defined MCP servers (Bifrost `handlers/mcpopenapi.go`):
//! `POST /api/mcp/openapi/preview` (parse a document into the tools that would
//! be synthesized; nothing is stored) and `GET /api/mcp/client/{id}/openapi-spec`
//! (the stored document text). Creation goes through `POST /api/mcp/client`
//! with `connection_type: "openapi"`.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ogr_mcp::openapi::{OpenApi, OpenApiConfig, fetch_document, parse_document};
use serde_json::Value;

use crate::handlers::util::mgmt_error;
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/mcp/openapi/preview", post(preview))
        .route("/api/mcp/client/{id}/openapi-spec", get(spec))
}

fn bad(m: impl Into<String>) -> Response {
    mgmt_error(StatusCode::BAD_REQUEST, m)
}

async fn preview(body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<Value>(&body) else {
        return bad("Invalid request payload");
    };
    let s = |k: &str| {
        req.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
            .map(String::from)
    };
    let (text, spec_url, fetched) = match (s("spec"), s("spec_url")) {
        (Some(t), url) => (t, url, false),
        (None, Some(url)) => match fetch_document(&url).await {
            Ok((t, final_url)) => (t, Some(final_url), true),
            Err(e) => return bad(e),
        },
        (None, None) => return bad("spec or spec_url is required"),
    };
    let doc = match parse_document(&text) {
        Ok(d) => d,
        Err(e) => return bad(e),
    };
    let api = match OpenApi::build(
        &doc,
        spec_url.as_deref(),
        s("base_url").as_deref(),
        req.get("include_deprecated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        s("client_name").as_deref(),
    ) {
        Ok(a) => a,
        Err(e) => return bad(e),
    };
    let mut v = api.preview_json(&text);
    if fetched {
        v["spec"] = Value::String(text);
        v["spec_url"] = serde_json::json!(spec_url);
    }
    Json(v).into_response()
}

async fn spec(State(state): State<SharedState>, Path(id): Path<String>) -> Response {
    let Some(c) = state.mcp.get_client(&id) else {
        return mgmt_error(StatusCode::NOT_FOUND, "MCP client not found");
    };
    match OpenApiConfig::from_client(&c.config).and_then(|o| o.spec) {
        Some(text) => {
            let ct = if text.trim_start().starts_with('{') {
                "application/json"
            } else {
                "application/yaml"
            };
            ([(header::CONTENT_TYPE, ct)], text).into_response()
        }
        None => bad("MCP client has no stored OpenAPI document"),
    }
}
