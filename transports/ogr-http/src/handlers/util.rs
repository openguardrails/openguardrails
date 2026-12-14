//! Shared helpers for handlers.

use axum::{
    Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use ogr_core::Context;
use ogr_schemas::{OgrError, RequestType};

/// Wrapper so `OgrError` can be returned from handlers.
pub struct ApiError(pub OgrError);

impl From<OgrError> for ApiError {
    fn from(e: OgrError) -> Self {
        Self(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.0)).into_response()
    }
}

/// Management-API error in Bifrost's `SendError` shape, which the UI reads
/// (`error.message`): `{"is_ogr_error":false,"status_code":N,"error":{"message":…}}`.
pub fn mgmt_error(status: StatusCode, message: impl Into<String>) -> Response {
    let m = message.into();
    (
        status,
        Json(serde_json::json!({
            "is_ogr_error": false,
            "status_code": status.as_u16(),
            "error": { "message": m },
        })),
    )
        .into_response()
}

/// Build a request context from HTTP headers. Virtual keys are read from
/// `x-ogr-vk`, `x-api-key`, or `Authorization: Bearer sk-ogr-…`.
pub fn context_from_headers(request_type: RequestType, headers: &HeaderMap) -> Context {
    let mut ctx = Context::new(request_type);
    for (k, v) in headers {
        if let Ok(v) = v.to_str() {
            ctx.headers
                .insert(k.as_str().to_ascii_lowercase(), v.to_string());
        }
    }
    // Pin a specific provider key (Console playground "API key" picker).
    if let Some(key_id) = ctx.header("x-ogr-api-key-id").filter(|k| !k.is_empty()) {
        ctx.allowed_key_ids = Some(vec![key_id.to_string()]);
    }
    // Native extensions reach the wire (Bifrost `x-bf-passthrough-extra-params`).
    if ctx
        .header("x-ogr-passthrough-extra-params")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        ctx.values.insert(
            ogr_core::PASSTHROUGH_EXTRA_PARAMS_KEY.into(),
            serde_json::Value::Bool(true),
        );
    }
    if let Some(id) = ctx.header("x-request-id") {
        ctx.request_id = id.to_string();
    }
    let bearer = ctx
        .header("authorization")
        .and_then(|a| {
            a.strip_prefix("Bearer ")
                .or_else(|| a.strip_prefix("bearer "))
        })
        .map(str::trim)
        .map(String::from);
    ctx.virtual_key = ctx
        .header("x-ogr-vk")
        .map(String::from)
        .or_else(|| {
            ctx.header("x-api-key")
                .filter(|k| k.starts_with("sk-ogr-"))
                .map(String::from)
        })
        .or_else(|| bearer.filter(|b| b.starts_with("sk-ogr-")));
    ctx
}
