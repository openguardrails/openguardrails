use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Gateway error envelope (shape-compatible with Bifrost's `BifrostError`,
/// with `is_bifrost_error` renamed to `is_ogr_error`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, thiserror::Error)]
#[error("{status_code:?}: {}", error.message)]
pub struct OgrError {
    #[serde(default)]
    pub is_ogr_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub error: ErrorField,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_fields: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ErrorField {
    pub message: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl OgrError {
    /// An error raised by the gateway itself (validation, routing, guardrails, …).
    pub fn gateway(status: u16, kind: &str, message: impl Into<String>) -> Self {
        Self {
            is_ogr_error: true,
            status_code: Some(status),
            error: ErrorField {
                message: message.into(),
                kind: Some(kind.into()),
                code: None,
            },
            extra_fields: None,
        }
    }

    /// An error returned by an upstream provider.
    pub fn upstream(status: u16, message: impl Into<String>, raw: Option<Value>) -> Self {
        Self {
            is_ogr_error: false,
            status_code: Some(status),
            error: ErrorField {
                message: message.into(),
                kind: Some("upstream_error".into()),
                code: None,
            },
            extra_fields: raw.map(|r| serde_json::json!({ "raw_response": r })),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::gateway(400, "invalid_request_error", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::gateway(404, "not_found", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::gateway(401, "authentication_error", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::gateway(500, "internal_error", message)
    }

    pub fn status(&self) -> u16 {
        self.status_code.unwrap_or(500)
    }

    /// Whether a fallback/retry on another provider or key could help.
    pub fn is_retryable(&self) -> bool {
        match self.status_code {
            None => true,
            Some(s) => s == 408 || s == 409 || s == 429 || s >= 500,
        }
    }

    pub fn with_code(mut self, code: &str) -> Self {
        self.error.code = Some(code.into());
        self
    }
}
