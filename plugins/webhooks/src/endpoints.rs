//! Webhook endpoints (Bifrost `configstore/tables/webhooks.go`): the stored
//! row, request validation and the redacted API view.

use std::collections::BTreeMap;

use ogr_framework::configstore::secret;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const EVENT_COMPLETED: &str = "async_job.completed";
pub const EVENT_FAILED: &str = "async_job.failed";
pub const EVENTS: [&str; 2] = [EVENT_COMPLETED, EVENT_FAILED];

pub fn is_valid_event(e: &str) -> bool {
    EVENTS.contains(&e)
}

/// Delivery headers a caller cannot override.
const PROTECTED_HEADERS: &[&str] = &[
    "webhook-id",
    "webhook-timestamp",
    "webhook-signature",
    "x-ogr-event",
    "content-type",
    "content-length",
    "user-agent",
    "host",
    "connection",
    "transfer-encoding",
];

pub fn is_protected_header(name: &str) -> bool {
    PROTECTED_HEADERS.contains(&name.to_ascii_lowercase().as_str())
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
}

/// A stored endpoint. `secret` and header values are raw (`env.VAR` or literal).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub include_response: bool,
    #[serde(default)]
    pub allow_private_network: bool,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub max_retries: i64,
    #[serde(default)]
    pub retry_backoff_initial_seconds: i64,
    #[serde(default)]
    pub retry_backoff_max_seconds: i64,
    #[serde(default)]
    pub attempt_timeout_seconds: i64,
    #[serde(default)]
    pub max_response_payload_kbs: i64,
    #[serde(default)]
    pub max_concurrent_deliveries: i64,
    #[serde(default)]
    pub consecutive_failures: i64,
    #[serde(default)]
    pub last_success_at: Option<String>,
    #[serde(default)]
    pub last_failure_at: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl Endpoint {
    pub fn subscribes_to(&self, event: &str) -> bool {
        self.events.iter().any(|e| e == event)
    }

    /// Field-level checks (the URL's address check is async: see `ssrf::validate_url`).
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("webhook endpoint name cannot be empty".into());
        }
        if self.url.is_empty() {
            return Err("webhook URL cannot be empty".into());
        }
        if self.events.is_empty() {
            return Err("webhook endpoint must subscribe to at least one event".into());
        }
        let mut seen = std::collections::HashSet::new();
        for e in &self.events {
            if !is_valid_event(e) {
                return Err(format!("unknown webhook event {e:?}"));
            }
            if !seen.insert(e) {
                return Err(format!("duplicate webhook event {e:?}"));
            }
        }
        for (name, v) in [
            ("max_retries", self.max_retries),
            (
                "retry_backoff_initial_seconds",
                self.retry_backoff_initial_seconds,
            ),
            ("retry_backoff_max_seconds", self.retry_backoff_max_seconds),
            ("attempt_timeout_seconds", self.attempt_timeout_seconds),
            ("max_response_payload_kbs", self.max_response_payload_kbs),
            ("max_concurrent_deliveries", self.max_concurrent_deliveries),
        ] {
            if v < 0 {
                return Err(format!("webhook endpoint {name} must be positive when set"));
            }
        }
        for name in self.headers.keys() {
            if !is_valid_header_name(name) {
                return Err(format!("invalid webhook header name {name:?}"));
            }
            if is_protected_header(name) {
                return Err(format!(
                    "webhook header {name:?} is reserved and cannot be overridden"
                ));
            }
        }
        Ok(())
    }

    /// API view: secret never shown, header values fully redacted
    /// (`<REDACTED>`), zero tuning knobs omitted.
    pub fn to_api(&self) -> Value {
        let mut o = Map::new();
        o.insert("id".into(), json!(self.id));
        o.insert("name".into(), json!(self.name));
        o.insert("url".into(), json!(self.url));
        o.insert("include_response".into(), json!(self.include_response));
        o.insert(
            "allow_private_network".into(),
            json!(self.allow_private_network),
        );
        for (k, v) in [
            ("max_retries", self.max_retries),
            (
                "retry_backoff_initial_seconds",
                self.retry_backoff_initial_seconds,
            ),
            ("retry_backoff_max_seconds", self.retry_backoff_max_seconds),
            ("attempt_timeout_seconds", self.attempt_timeout_seconds),
            ("max_response_payload_kbs", self.max_response_payload_kbs),
            ("max_concurrent_deliveries", self.max_concurrent_deliveries),
        ] {
            if v != 0 {
                o.insert(k.into(), json!(v));
            }
        }
        o.insert("disabled".into(), json!(self.disabled));
        o.insert(
            "consecutive_failures".into(),
            json!(self.consecutive_failures),
        );
        if let Some(t) = &self.last_success_at {
            o.insert("last_success_at".into(), json!(t));
        }
        if let Some(t) = &self.last_failure_at {
            o.insert("last_failure_at".into(), json!(t));
        }
        o.insert("created_at".into(), json!(self.created_at));
        o.insert("updated_at".into(), json!(self.updated_at));
        o.insert("events".into(), json!(self.events));
        if !self.headers.is_empty() {
            let h: Map<String, Value> = self
                .headers
                .iter()
                .map(|(k, raw)| (k.clone(), fully_redacted(raw)))
                .collect();
            o.insert("headers".into(), Value::Object(h));
        }
        Value::Object(o)
    }
}

/// Bifrost `SecretVar.FullyRedacted`: the value never leaks, a reference is kept.
fn fully_redacted(raw: &str) -> Value {
    let kind = secret::kind(raw);
    let value = if raw.is_empty() { "" } else { "<REDACTED>" };
    if kind == "plain_text" {
        json!({ "value": value, "type": kind })
    } else {
        json!({ "value": value, "ref": raw, "type": kind })
    }
}

/// Body of `POST /api/webhooks` and `PUT /api/webhooks/{id}` (full replace).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct EndpointRequest {
    pub name: String,
    pub url: String,
    pub events: Vec<String>,
    pub headers: Map<String, Value>,
    pub include_response: bool,
    pub allow_private_network: bool,
    pub disabled: bool,
    pub max_retries: i64,
    pub retry_backoff_initial_seconds: i64,
    pub retry_backoff_max_seconds: i64,
    pub attempt_timeout_seconds: i64,
    pub max_response_payload_kbs: i64,
    pub max_concurrent_deliveries: i64,
    /// Only honoured from config.json (never from the API).
    pub secret: Option<Value>,
}

impl EndpointRequest {
    /// Apply onto an endpoint. Masked header values keep the stored value.
    pub fn apply(&self, ep: &mut Endpoint, stored: Option<&Endpoint>) {
        ep.name = self.name.trim().to_string();
        ep.url = self.url.trim().to_string();
        ep.events = self.events.clone();
        ep.headers = self
            .headers
            .iter()
            .map(|(k, v)| {
                let keep = secret::incoming_is_redacted(v)
                    || v.get("value").and_then(Value::as_str) == Some("<REDACTED>");
                let raw = match stored.and_then(|s| s.headers.get(k)) {
                    Some(old) if keep => old.clone(),
                    _ => secret::to_raw(v),
                };
                (k.clone(), raw)
            })
            .collect();
        ep.include_response = self.include_response;
        ep.allow_private_network = self.allow_private_network;
        ep.disabled = self.disabled;
        ep.max_retries = self.max_retries;
        ep.retry_backoff_initial_seconds = self.retry_backoff_initial_seconds;
        ep.retry_backoff_max_seconds = self.retry_backoff_max_seconds;
        ep.attempt_timeout_seconds = self.attempt_timeout_seconds;
        ep.max_response_payload_kbs = self.max_response_payload_kbs;
        ep.max_concurrent_deliveries = self.max_concurrent_deliveries;
    }
}

/// Delivery tuning with defaults (Bifrost `tuningFor`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    pub max_retries: i64,
    pub retry_backoff_initial: std::time::Duration,
    pub retry_backoff_max: std::time::Duration,
    pub attempt_timeout: std::time::Duration,
    pub max_response_payload_bytes: usize,
    pub max_concurrent_deliveries: usize,
}

impl Tuning {
    pub fn for_endpoint(ep: Option<&Endpoint>) -> Self {
        use std::time::Duration;
        let pick = |v: i64, d: i64| if v > 0 { v } else { d };
        let e = ep.cloned().unwrap_or_default();
        Self {
            max_retries: pick(e.max_retries, 4),
            retry_backoff_initial: Duration::from_secs(
                pick(e.retry_backoff_initial_seconds, 30) as u64
            ),
            retry_backoff_max: Duration::from_secs(pick(e.retry_backoff_max_seconds, 1800) as u64),
            attempt_timeout: Duration::from_secs(pick(e.attempt_timeout_seconds, 10) as u64),
            max_response_payload_bytes: pick(e.max_response_payload_kbs, 256) as usize * 1024,
            max_concurrent_deliveries: pick(e.max_concurrent_deliveries, 10) as usize,
        }
    }

    /// Delay before retry number `retry_no` (1-based): initial doubled per
    /// retry, capped, with ±20% jitter (Bifrost `retryBackoff`).
    pub fn backoff(&self, retry_no: i64, jitter01: f64) -> std::time::Duration {
        let max = self.retry_backoff_max;
        let mut b = self.retry_backoff_initial;
        let mut i = 1;
        while i < retry_no && b < max {
            if b > max / 2 {
                b = max;
                break;
            }
            b *= 2;
            i += 1;
        }
        let b = b.min(max);
        b.mul_f64(0.8 + 0.4 * jitter01.clamp(0.0, 1.0)).min(max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn validation() {
        let mut ep = Endpoint {
            name: "a".into(),
            url: "https://x".into(),
            events: vec![EVENT_COMPLETED.into()],
            ..Default::default()
        };
        assert!(ep.validate().is_ok());
        ep.events.push(EVENT_COMPLETED.into());
        assert!(ep.validate().unwrap_err().contains("duplicate"));
        ep.events = vec!["nope".into()];
        assert!(ep.validate().unwrap_err().contains("unknown"));
        ep.events = vec![EVENT_FAILED.into()];
        ep.headers.insert("Webhook-Signature".into(), "x".into());
        assert!(ep.validate().unwrap_err().contains("reserved"));
        ep.headers.clear();
        ep.max_retries = -1;
        assert!(ep.validate().is_err());
    }

    #[test]
    fn redaction_and_masked_update() {
        let stored = Endpoint {
            headers: [("Authorization".to_string(), "Bearer s3cret".to_string())].into(),
            secret: "whsec_x".into(),
            ..Default::default()
        };
        let api = stored.to_api();
        assert_eq!(api["headers"]["Authorization"]["value"], "<REDACTED>");
        assert!(api.get("secret").is_none());
        let req: EndpointRequest = serde_json::from_value(json!({
            "name": "n", "url": "https://x", "events": ["async_job.completed"],
            "headers": {"Authorization": {"value": "<REDACTED>", "type": "plain_text"}, "X-New": "v"}
        }))
        .unwrap();
        let mut ep = stored.clone();
        req.apply(&mut ep, Some(&stored));
        assert_eq!(ep.headers["Authorization"], "Bearer s3cret");
        assert_eq!(ep.headers["X-New"], "v");
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let t = Tuning::for_endpoint(None);
        assert_eq!(t.max_retries, 4);
        assert_eq!(t.backoff(1, 0.5), Duration::from_secs(30));
        assert_eq!(t.backoff(2, 0.5), Duration::from_secs(60));
        assert_eq!(t.backoff(3, 0.5), Duration::from_secs(120));
        assert_eq!(t.backoff(20, 0.5), Duration::from_secs(1800));
        assert_eq!(t.backoff(20, 1.0), Duration::from_secs(1800));
        assert!(t.backoff(1, 0.0) >= Duration::from_secs(24));
    }
}
