//! Plugin config (Bifrost `semanticcache.Config`), same JSON field names and defaults.

use std::time::Duration;

use serde_json::{Value, json};

pub const DEFAULT_NAMESPACE: &str = "OgrSemanticCachePlugin";
pub const DEFAULT_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_THRESHOLD: f64 = 0.8;
pub const DEFAULT_CONVERSATION_HISTORY_THRESHOLD: usize = 3;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Embedding provider (empty = direct-only mode).
    pub provider: String,
    pub embedding_model: String,
    pub ttl: Duration,
    pub threshold: f64,
    pub vector_store_namespace: String,
    pub dimension: usize,
    pub default_cache_key: String,
    pub conversation_history_threshold: usize,
    pub cache_by_model: bool,
    pub cache_by_provider: bool,
    pub exclude_system_prompt: bool,
    pub cache_tool_call_responses: bool,
    pub disable_identity_scoping: bool,
    /// Refuse a semantic hit whose cached request negates or inverts the new
    /// one (vLLM Semantic Router's polarity guard).
    pub polarity_guard: bool,
    /// Ask the System-1 model whether a near hit asks the same thing.
    pub same_request: SameRequest,
}

/// The optional `same_request` judge (vLLM Semantic Router's response-cache
/// match judge): before a semantic hit is served, the System-1 model is asked
/// whether the cached request asks for the same thing as the new one.
#[derive(Debug, Clone, PartialEq)]
pub struct SameRequest {
    pub enabled: bool,
    /// `provider/model`; empty = the gateway's System-1 model.
    pub model: String,
    /// Least P(same) a served candidate has.
    pub min_score: f64,
    /// Nearest candidates read (and judged) per lookup.
    pub top_k: usize,
    pub timeout: Duration,
}

pub const DEFAULT_JUDGE_MIN_SCORE: f64 = 0.8;
pub const DEFAULT_JUDGE_TOP_K: usize = 3;
pub const DEFAULT_JUDGE_TIMEOUT_MS: u64 = 2000;

impl Default for SameRequest {
    fn default() -> Self {
        Self {
            enabled: false,
            model: String::new(),
            min_score: DEFAULT_JUDGE_MIN_SCORE,
            top_k: DEFAULT_JUDGE_TOP_K,
            timeout: Duration::from_millis(DEFAULT_JUDGE_TIMEOUT_MS),
        }
    }
}

impl SameRequest {
    fn from_json(v: &Value) -> Result<Self, String> {
        let d = Self::default();
        match v {
            Value::Null => return Ok(d),
            Value::Object(_) => {}
            _ => return Err("same_request must be an object".into()),
        }
        let min_score = match num_field(v, "min_score") {
            Some(s) if !(0.0..=1.0).contains(&s) => {
                return Err(format!(
                    "same_request.min_score must be between 0 and 1, got {s}"
                ));
            }
            Some(s) => s,
            None => d.min_score,
        };
        let top_k = match num_field(v, "top_k") {
            Some(k) if !(1.0..=16.0).contains(&k) => {
                return Err(format!(
                    "same_request.top_k must be between 1 and 16, got {k}"
                ));
            }
            Some(k) => k as usize,
            None => d.top_k,
        };
        let timeout = match num_field(v, "timeout_ms") {
            Some(t) if !(1.0..=60000.0).contains(&t) => {
                return Err(format!(
                    "same_request.timeout_ms must be between 1 and 60000, got {t}"
                ));
            }
            Some(t) => Duration::from_millis(t as u64),
            None => d.timeout,
        };
        let model = str_field(v, "model");
        if !model.is_empty() && !model.contains('/') {
            return Err(format!(
                "same_request.model must be provider/model, got {model:?}"
            ));
        }
        Ok(Self {
            enabled: bool_field(v, "enabled").unwrap_or(false),
            model,
            min_score,
            top_k,
            timeout,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "model": self.model,
            "min_score": self.min_score,
            "top_k": self.top_k,
            "timeout_ms": self.timeout.as_millis() as u64,
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: String::new(),
            embedding_model: String::new(),
            ttl: DEFAULT_TTL,
            threshold: DEFAULT_THRESHOLD,
            vector_store_namespace: DEFAULT_NAMESPACE.into(),
            dimension: 1,
            default_cache_key: String::new(),
            conversation_history_threshold: DEFAULT_CONVERSATION_HISTORY_THRESHOLD,
            cache_by_model: true,
            cache_by_provider: true,
            exclude_system_prompt: false,
            cache_tool_call_responses: false,
            disable_identity_scoping: false,
            polarity_guard: true,
            same_request: SameRequest::default(),
        }
    }
}

/// Parse a Go-style duration (`"30s"`, `"5m"`, `"1h30m"`, `"500ms"`) or a
/// number of seconds (JSON number or numeric string).
pub fn parse_duration(v: &Value) -> Result<Option<Duration>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Number(n) => {
            let s = n.as_f64().unwrap_or(0.0);
            if s < 0.0 {
                return Err(format!("TTL must be non-negative, got {s}"));
            }
            Ok(Some(Duration::from_secs_f64(s)))
        }
        Value::String(s) => parse_duration_str(s).map(Some),
        other => Err(format!("unsupported TTL value: {other}")),
    }
}

pub fn parse_duration_str(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    if let Ok(secs) = s.parse::<f64>() {
        if secs < 0.0 {
            return Err(format!("TTL must be non-negative, got {s}"));
        }
        return Ok(Duration::from_secs_f64(secs));
    }
    let mut total = 0f64;
    let mut rest = s;
    while !rest.is_empty() {
        let num_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .ok_or_else(|| format!("missing unit in duration {s:?}"))?;
        if num_len == 0 {
            return Err(format!("invalid duration {s:?}"));
        }
        let n: f64 = rest[..num_len]
            .parse()
            .map_err(|_| format!("invalid duration {s:?}"))?;
        rest = &rest[num_len..];
        let unit_len = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let mult = match &rest[..unit_len] {
            "ns" => 1e-9,
            "us" | "µs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            u => return Err(format!("unknown unit {u:?} in duration {s:?}")),
        };
        total += n * mult;
        rest = &rest[unit_len..];
    }
    Ok(Duration::from_secs_f64(total))
}

fn str_field(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn num_field(v: &Value, k: &str) -> Option<f64> {
    match v.get(k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn bool_field(v: &Value, k: &str) -> Option<bool> {
    v.get(k).and_then(Value::as_bool)
}

impl Config {
    /// Parse and validate, filling Bifrost's defaults.
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let d = Self::default();
        if !v.is_object() && !v.is_null() {
            return Err("config must be an object".into());
        }
        let dimension = match num_field(v, "dimension") {
            Some(n) if n < 0.0 => return Err(format!("dimension must be non-negative, got {n}")),
            Some(n) => n as usize,
            None => 0,
        };
        let provider = str_field(v, "provider");
        if !provider.is_empty() && dimension <= 1 {
            return Err(format!(
                "dimension must be > 1 when provider is set (got dimension={dimension}, provider={provider:?})"
            ));
        }
        let ttl = parse_duration(v.get("ttl").unwrap_or(&Value::Null))
            .map_err(|e| format!("invalid ttl: {e}"))?
            .filter(|t| !t.is_zero())
            .unwrap_or(d.ttl);
        let threshold = match num_field(v, "threshold") {
            Some(t) if !(0.0..=1.0).contains(&t) => {
                return Err(format!("threshold must be between 0 and 1, got {t}"));
            }
            Some(t) if t > 0.0 => t,
            _ => d.threshold,
        };
        let cht = match num_field(v, "conversation_history_threshold") {
            Some(n) if n < 0.0 => {
                return Err("conversation_history_threshold must be non-negative".into());
            }
            Some(n) if n >= 1.0 => n as usize,
            _ => d.conversation_history_threshold,
        };
        let ns = str_field(v, "vector_store_namespace");
        Ok(Self {
            embedding_model: str_field(v, "embedding_model"),
            provider,
            ttl,
            threshold,
            vector_store_namespace: if ns.is_empty() {
                d.vector_store_namespace
            } else {
                ns
            },
            dimension: dimension.max(1),
            default_cache_key: str_field(v, "default_cache_key"),
            conversation_history_threshold: cht,
            cache_by_model: bool_field(v, "cache_by_model").unwrap_or(true),
            cache_by_provider: bool_field(v, "cache_by_provider").unwrap_or(true),
            exclude_system_prompt: bool_field(v, "exclude_system_prompt").unwrap_or(false),
            cache_tool_call_responses: bool_field(v, "cache_tool_call_responses").unwrap_or(false),
            disable_identity_scoping: bool_field(v, "disable_identity_scoping").unwrap_or(false),
            polarity_guard: bool_field(v, "polarity_guard").unwrap_or(true),
            same_request: SameRequest::from_json(v.get("same_request").unwrap_or(&Value::Null))?,
        })
    }

    /// Semantic search is configured (provider + model + real dimension).
    pub fn semantic_enabled(&self) -> bool {
        !self.provider.is_empty() && !self.embedding_model.is_empty() && self.dimension > 1
    }

    /// The config as the API returns it (TTL in seconds, like the UI sends it).
    pub fn to_json(&self) -> Value {
        json!({
            "provider": self.provider,
            "embedding_model": self.embedding_model,
            "ttl": self.ttl.as_secs_f64(),
            "threshold": self.threshold,
            "vector_store_namespace": self.vector_store_namespace,
            "dimension": self.dimension,
            "default_cache_key": self.default_cache_key,
            "conversation_history_threshold": self.conversation_history_threshold,
            "cache_by_model": self.cache_by_model,
            "cache_by_provider": self.cache_by_provider,
            "exclude_system_prompt": self.exclude_system_prompt,
            "cache_tool_call_responses": self.cache_tool_call_responses,
            "disable_identity_scoping": self.disable_identity_scoping,
            "polarity_guard": self.polarity_guard,
            "same_request": self.same_request.to_json(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration_str("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(
            parse_duration_str("1h30m").unwrap(),
            Duration::from_secs(5400)
        );
        assert_eq!(
            parse_duration_str("500ms").unwrap(),
            Duration::from_millis(500)
        );
        assert_eq!(parse_duration_str("42").unwrap(), Duration::from_secs(42));
        assert!(parse_duration_str("5x").is_err());
        assert!(parse_duration_str("m").is_err());
        assert_eq!(
            parse_duration(&json!(30)).unwrap(),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn defaults_and_validation() {
        let c = Config::from_json(&json!({"dimension": 1})).unwrap();
        assert_eq!(c.ttl, DEFAULT_TTL);
        assert_eq!(c.threshold, 0.8);
        assert_eq!(c.vector_store_namespace, DEFAULT_NAMESPACE);
        assert!(c.cache_by_model && c.cache_by_provider);
        assert!(!c.semantic_enabled());
        let c = Config::from_json(&json!({"provider": "openai", "embedding_model": "text-embedding-3-small", "dimension": 1536, "ttl": "10m"})).unwrap();
        assert!(c.semantic_enabled());
        assert_eq!(c.ttl, Duration::from_secs(600));
        assert!(Config::from_json(&json!({"provider": "openai", "dimension": 1})).is_err());
        assert!(Config::from_json(&json!({"threshold": 2})).is_err());
        assert!(Config::from_json(&json!({"ttl": "bogus"})).is_err());
    }

    #[test]
    fn guard_and_judge_config() {
        let c = Config::from_json(&json!({})).unwrap();
        assert!(c.polarity_guard);
        assert_eq!(c.same_request, SameRequest::default());
        assert!(!c.same_request.enabled);
        let c = Config::from_json(&json!({
            "polarity_guard": false,
            "same_request": {"enabled": true, "model": "ngila/ngila-judge", "min_score": 0.9, "top_k": 5, "timeout_ms": 1500}
        }))
        .unwrap();
        assert!(!c.polarity_guard);
        assert_eq!(c.same_request.top_k, 5);
        assert_eq!(c.same_request.timeout, Duration::from_millis(1500));
        // Round trip.
        assert_eq!(Config::from_json(&c.to_json()).unwrap(), c);
        for bad in [
            json!({"same_request": {"min_score": 1.5}}),
            json!({"same_request": {"top_k": 0}}),
            json!({"same_request": {"top_k": 17}}),
            json!({"same_request": {"timeout_ms": 0}}),
            json!({"same_request": {"model": "no-provider"}}),
            json!({"same_request": true}),
        ] {
            assert!(Config::from_json(&bad).is_err(), "{bad}");
        }
    }
}
