//! Observability settings read from `config.json` (Bifrost `client.*`,
//! `logs_store`, and the `otel` plugin entry) plus the standard
//! `OTEL_EXPORTER_OTLP_*` environment variables.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;

/// Logging / telemetry settings.
#[derive(Debug, Clone, PartialEq)]
pub struct LoggingConfig {
    /// `client.enable_logging` (default true): write request logs.
    pub enable_logging: bool,
    /// `client.disable_content_logging`: keep inputs/outputs out of the log store.
    pub disable_content_logging: bool,
    /// `client.log_retention_days` (default 365).
    pub log_retention_days: u32,
    /// `client.logging_headers`: request headers copied into log metadata.
    pub logging_headers: Vec<String>,
    /// `logs_store.enabled` (default true). When false no `logs.db` is opened.
    pub logs_store_enabled: bool,
    /// `logs_store.config.path` for a sqlite store (default `<app_dir>/logs.db`).
    pub logs_db_path: Option<PathBuf>,
    /// OTLP trace export; `None` = off (the default).
    pub otel: Option<OtelConfig>,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enable_logging: true,
            disable_content_logging: false,
            log_retention_days: 365,
            logging_headers: vec![],
            logs_store_enabled: true,
            logs_db_path: None,
            otel: None,
        }
    }
}

/// OTLP/HTTP trace exporter settings (Bifrost `otel` plugin config).
#[derive(Debug, Clone, PartialEq)]
pub struct OtelConfig {
    /// Full traces URL (`…/v1/traces`).
    pub endpoint: String,
    pub headers: BTreeMap<String, String>,
    pub service_name: String,
    /// Keep prompts/completions out of span attributes.
    pub disable_content_logging: bool,
    pub export_timeout_secs: u64,
}

/// Resolve `env.VAR` references (Bifrost convention for secrets in config.json).
fn resolve_env(s: &str) -> Option<String> {
    match s.strip_prefix("env.") {
        Some(var) => std::env::var(var).ok().filter(|v| !v.is_empty()),
        None => Some(s.to_string()).filter(|v| !v.is_empty()),
    }
}

/// Normalize a collector URL to the OTLP/HTTP traces endpoint.
fn traces_url(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let base = if base.contains("://") {
        base.to_string()
    } else {
        format!("http://{base}")
    };
    if base.ends_with("/v1/traces") {
        base
    } else {
        format!("{base}/v1/traces")
    }
}

/// `k1=v1,k2=v2` (OTEL_EXPORTER_OTLP_HEADERS).
fn parse_header_list(s: &str) -> BTreeMap<String, String> {
    s.split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

impl LoggingConfig {
    /// Build from the raw `config.json` document (if any) and the environment.
    /// Kept as one small function so a config-store backed source can replace
    /// it without touching the plugin.
    pub fn from_json(raw: Option<&Value>) -> Self {
        Self::from_json_with_env(raw, |k| std::env::var(k).ok())
    }

    pub fn from_json_with_env(raw: Option<&Value>, env: impl Fn(&str) -> Option<String>) -> Self {
        let mut c = Self::default();
        let null = Value::Null;
        let raw = raw.unwrap_or(&null);
        let client = &raw["client"];
        if let Some(b) = client["enable_logging"].as_bool() {
            c.enable_logging = b;
        }
        if let Some(b) = client["disable_content_logging"].as_bool() {
            c.disable_content_logging = b;
        }
        if let Some(d) = client["log_retention_days"].as_u64().filter(|d| *d > 0) {
            c.log_retention_days = d.min(u32::MAX as u64) as u32;
        }
        if let Some(h) = client["logging_headers"].as_array() {
            c.logging_headers = h
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_ascii_lowercase)
                .collect();
        }
        let store = &raw["logs_store"];
        if let Some(b) = store["enabled"].as_bool() {
            c.logs_store_enabled = b;
        }
        if store["type"].as_str().is_none_or(|t| t == "sqlite") {
            c.logs_db_path = store
                .pointer("/config/path")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from);
        } else if c.logs_store_enabled {
            tracing::warn!(
                kind = store["type"].as_str(),
                "only the sqlite logs store is supported; using sqlite"
            );
        }

        // `plugins: [{ "name": "otel", "enabled": true, "config": {...} }]`
        let plugin = raw["plugins"].as_array().and_then(|ps| {
            ps.iter()
                .find(|p| p["name"] == "otel" && p["enabled"].as_bool().unwrap_or(false))
        });
        if let Some(p) = plugin {
            let pc = &p["config"];
            let enabled = pc["enabled"].as_bool().unwrap_or(true)
                && pc["traces_enabled"].as_bool().unwrap_or(true);
            let protocol = pc["protocol"].as_str().unwrap_or("http");
            if protocol != "http" {
                tracing::warn!(protocol, "otel: only the OTLP/HTTP protocol is supported");
            }
            if let Some(url) = pc["collector_url"].as_str().and_then(resolve_env)
                && enabled
                && protocol == "http"
            {
                let mut headers = BTreeMap::new();
                for key in ["headers", "trace_headers"] {
                    if let Some(h) = pc[key].as_object() {
                        for (k, v) in h {
                            if let Some(v) = v.as_str().and_then(resolve_env) {
                                headers.insert(k.clone(), v);
                            }
                        }
                    }
                }
                c.otel = Some(OtelConfig {
                    endpoint: traces_url(&url),
                    headers,
                    service_name: pc["service_name"].as_str().unwrap_or("ogr").to_string(),
                    disable_content_logging: pc["disable_content_logging"]
                        .as_bool()
                        .unwrap_or(false),
                    export_timeout_secs: pc["export_timeout"].as_u64().unwrap_or(5).clamp(1, 60),
                });
            }
        }
        if c.otel.is_none() {
            let endpoint = env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    env("OTEL_EXPORTER_OTLP_ENDPOINT")
                        .filter(|v| !v.is_empty())
                        .map(|b| traces_url(&b))
                });
            if let Some(endpoint) = endpoint {
                c.otel = Some(OtelConfig {
                    endpoint,
                    headers: env("OTEL_EXPORTER_OTLP_HEADERS")
                        .map(|h| parse_header_list(&h))
                        .unwrap_or_default(),
                    service_name: env("OTEL_SERVICE_NAME").unwrap_or_else(|| "ogr".into()),
                    disable_content_logging: false,
                    export_timeout_secs: 5,
                });
            }
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn defaults() {
        let c = LoggingConfig::from_json_with_env(None, no_env);
        assert_eq!(c, LoggingConfig::default());
        assert!(c.enable_logging && c.otel.is_none());
    }

    #[test]
    fn reads_client_and_store() {
        let raw = json!({
            "client": {"enable_logging": false, "disable_content_logging": true,
                       "log_retention_days": 7, "logging_headers": ["X-Tenant"]},
            "logs_store": {"enabled": true, "type": "sqlite", "config": {"path": "/tmp/l.db"}}
        });
        let c = LoggingConfig::from_json_with_env(Some(&raw), no_env);
        assert!(!c.enable_logging && c.disable_content_logging);
        assert_eq!(c.log_retention_days, 7);
        assert_eq!(c.logging_headers, ["x-tenant"]);
        assert_eq!(c.logs_db_path, Some(PathBuf::from("/tmp/l.db")));
    }

    #[test]
    fn otel_from_plugin_and_env() {
        let raw = json!({"plugins": [{"name": "otel", "enabled": true, "config": {
            "collector_url": "localhost:4318", "protocol": "http", "service_name": "gw",
            "headers": {"authorization": "Bearer x"}}}]});
        let c = LoggingConfig::from_json_with_env(Some(&raw), no_env);
        let o = c.otel.unwrap();
        assert_eq!(o.endpoint, "http://localhost:4318/v1/traces");
        assert_eq!(o.service_name, "gw");
        assert_eq!(o.headers["authorization"], "Bearer x");

        let env = |k: &str| match k {
            "OTEL_EXPORTER_OTLP_ENDPOINT" => Some("https://otel.example.com/".to_string()),
            "OTEL_EXPORTER_OTLP_HEADERS" => Some("api-key=abc".to_string()),
            _ => None,
        };
        let o = LoggingConfig::from_json_with_env(None, env).otel.unwrap();
        assert_eq!(o.endpoint, "https://otel.example.com/v1/traces");
        assert_eq!(o.headers["api-key"], "abc");

        let disabled = json!({"plugins": [{"name": "otel", "enabled": false, "config": {"collector_url": "x:1"}}]});
        assert!(
            LoggingConfig::from_json_with_env(Some(&disabled), no_env)
                .otel
                .is_none()
        );
    }
}
