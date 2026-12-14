//! MCP client configuration (wire-compatible with Bifrost's `schemas.MCPClientConfig`).

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::SecretVar;

pub const DEFAULT_TOOL_EXECUTION_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_TOOL_SYNC_INTERVAL: Duration = Duration::from_secs(600);
pub const DEFAULT_MAX_AGENT_DEPTH: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionType {
    #[default]
    Http,
    Stdio,
    Sse,
    /// Tools synthesized from an OpenAPI document (`openapi_config`).
    Openapi,
    Inprocess,
}

impl ConnectionType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Stdio => "stdio",
            Self::Sse => "sse",
            Self::Openapi => "openapi",
            Self::Inprocess => "inprocess",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StdioConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables for the subprocess. Bifrost lists the *names* the
    /// server requires (inherited from the gateway's environment); `KEY=VALUE`
    /// entries are also accepted and set explicitly.
    #[serde(default)]
    pub envs: Vec<String>,
}

/// One MCP client (upstream MCP server connection).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpClientConfig {
    #[serde(rename = "client_id", default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub endpoint_slug: String,
    #[serde(default)]
    pub is_code_mode_client: bool,
    #[serde(default)]
    pub connection_type: ConnectionType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_string: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdio_config: Option<StdioConfig>,
    /// `none` | `headers` | `oauth` | `per_user_oauth` | `per_user_headers` | `client_credentials`.
    #[serde(default)]
    pub auth_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, SecretVar>>,
    /// Set when `auth_type` is `client_credentials`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_credentials: Option<crate::client_credentials::ClientCredentials>,
    /// `["*"]` = all, `[]`/absent = none, otherwise an include list (unprefixed tool names).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_to_execute: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_to_auto_execute: Option<Vec<String>>,
    #[serde(default)]
    pub prompts_to_expose: Option<Vec<String>>,
    #[serde(default)]
    pub resources_to_expose: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_ping_available: Option<bool>,
    /// Per-client tool sync interval (None = global default). JSON: Go duration
    /// (integer nanoseconds or a duration string like `"10m"`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_nanos",
        deserialize_with = "de_duration_nanos"
    )]
    pub tool_sync_interval: Option<Duration>,
    /// Per-client tool execution timeout (None = global). JSON: `"30s"` or integer seconds.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_duration_str",
        deserialize_with = "de_duration_secs"
    )]
    pub tool_execution_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_extra_headers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_pricing: Option<BTreeMap<String, f64>>,
    #[serde(default, alias = "allow_on_all_virtual_keys")]
    pub allow_by_default: bool,
    #[serde(default)]
    pub disabled: bool,
    /// Fields not interpreted yet (max_protocol_version, tls_config, …), kept for round-trip.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl McpClientConfig {
    /// Fill defaults (id, slug, auth type) the way Bifrost's create path does.
    pub fn normalize(&mut self) {
        if self.id.trim().is_empty() {
            self.id = uuid::Uuid::new_v4().to_string();
        }
        if self.endpoint_slug.trim().is_empty() {
            self.endpoint_slug = slugify(&self.name);
        }
        if self.auth_type.is_empty() {
            self.auth_type = if self.headers.as_ref().is_some_and(|h| !h.is_empty()) {
                "headers".into()
            } else {
                "none".into()
            };
        }
        // No executable tools means nothing can auto-execute either.
        if self.tools_to_execute.as_ref().is_none_or(Vec::is_empty)
            && self.tools_to_auto_execute.is_some()
        {
            self.tools_to_auto_execute = Some(Vec::new());
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_client_name(&self.name)?;
        match self.connection_type {
            ConnectionType::Http | ConnectionType::Sse => {
                if self
                    .connection_string
                    .as_ref()
                    .is_none_or(|c| c.resolve().trim().is_empty())
                {
                    return Err(format!(
                        "connection_string is required for {} connection type",
                        self.connection_type.as_str()
                    ));
                }
            }
            ConnectionType::Stdio => match &self.stdio_config {
                None => return Err("stdio_config is required for stdio connection type".into()),
                Some(s) if s.command.trim().is_empty() => {
                    return Err("stdio_config.command is required for stdio connection type".into());
                }
                _ => {}
            },
            ConnectionType::Openapi => {
                let ok = crate::openapi::OpenApiConfig::from_client(self).is_some_and(|o| {
                    o.spec.as_deref().is_some_and(|s| !s.trim().is_empty())
                        || o.spec_url.as_deref().is_some_and(|s| !s.trim().is_empty())
                });
                if !ok {
                    return Err(
                        "openapi_config with spec or spec_url is required for openapi connection type"
                            .into(),
                    );
                }
                if self.name.len() > 47 {
                    return Err("name is too long for an openapi server (max 47 characters)".into());
                }
                if matches!(
                    self.auth_type.as_str(),
                    "oauth" | "per_user_oauth" | "client_credentials"
                ) {
                    return Err(
                        "auth_type must be none, headers or per_user_headers for openapi servers"
                            .into(),
                    );
                }
            }
            ConnectionType::Inprocess => {
                return Err(
                    "connection_type 'inprocess' is not supported: must be one of http, sse, stdio, openapi"
                        .into(),
                );
            }
        }
        match self.auth_type.as_str() {
            "" | "none" | "headers" => {}
            "oauth" | "per_user_oauth" | "client_credentials" => {
                if !matches!(
                    self.connection_type,
                    ConnectionType::Http | ConnectionType::Sse
                ) {
                    return Err(format!(
                        "auth_type '{}' is only supported for http and sse connections",
                        self.auth_type
                    ));
                }
                if self.auth_type == "client_credentials" {
                    self.client_credentials
                        .as_ref()
                        .ok_or("client_credentials is required for client_credentials auth type")?
                        .validate()?;
                }
            }
            "per_user_headers" => {
                if !matches!(
                    self.connection_type,
                    ConnectionType::Http | ConnectionType::Openapi
                ) {
                    return Err(
                        "auth_type 'per_user_headers' is only supported for http and openapi connections"
                            .into(),
                    );
                }
                let keys = self
                    .extra
                    .get("per_user_header_keys")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                if !keys {
                    return Err(
                        "per_user_header_keys is required when auth_type is 'per_user_headers'"
                            .into(),
                    );
                }
            }
            other => {
                return Err(format!(
                    "auth_type '{other}' is not supported: must be one of none, headers, oauth, per_user_oauth, per_user_headers, client_credentials"
                ));
            }
        }
        validate_whitelist("tools_to_execute", self.tools_to_execute.as_deref())?;
        validate_whitelist(
            "tools_to_auto_execute",
            self.tools_to_auto_execute.as_deref(),
        )?;
        if let Some(auto) = &self.tools_to_auto_execute {
            let exec = self.tools_to_execute.as_deref().unwrap_or_default();
            let exec_all = exec == ["*"];
            for t in auto {
                if t != "*" && !exec_all && !exec.contains(t) {
                    return Err(format!(
                        "Invalid tools_to_auto_execute: tool '{t}' is not in tools_to_execute"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Whether a tool (unprefixed) is allowed by `tools_to_execute`.
    pub fn tool_allowed(&self, tool: &str) -> bool {
        whitelist_allows(self.tools_to_execute.as_deref(), tool)
    }

    /// Whether a tool may be executed automatically in agent mode.
    pub fn tool_auto_executable(&self, tool: &str) -> bool {
        self.tool_allowed(tool) && whitelist_allows(self.tools_to_auto_execute.as_deref(), tool)
    }

    /// Resolved HTTP headers (secrets read now).
    pub fn resolved_headers(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.resolve()))
            .collect()
    }

    /// Copy with secrets redacted for API responses.
    pub fn redacted(&self) -> Self {
        let mut c = self.clone();
        if let Some(h) = &mut c.headers {
            for v in h.values_mut() {
                *v = v.redacted();
            }
        }
        c.client_credentials = c.client_credentials.map(|cc| cc.redacted());
        // Connection strings carry credentials in URLs only via env refs; keep
        // literal URLs visible (the UI shows them) but redact references.
        if let Some(cs) = &mut c.connection_string
            && cs.is_reference()
        {
            *cs = cs.redacted();
        }
        if let Some(o) = crate::openapi::OpenApiConfig::from_client(&c) {
            c.extra.insert(
                "openapi_config".into(),
                serde_json::to_value(o.redacted()).unwrap_or_default(),
            );
        }
        c
    }
}

/// `nil`/`[]` = none, `["*"]` = all, otherwise exact names.
pub fn whitelist_allows(list: Option<&[String]>, value: &str) -> bool {
    match list {
        None => false,
        Some(l) => l.iter().any(|e| e == "*" || e == value),
    }
}

fn validate_whitelist(field: &str, list: Option<&[String]>) -> Result<(), String> {
    let Some(l) = list else { return Ok(()) };
    if l.iter().any(|e| e == "*") && l.len() > 1 {
        return Err(format!(
            "Invalid {field}: wildcard '*' cannot be combined with other values"
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for e in l {
        if !seen.insert(e) {
            return Err(format!("Invalid {field}: duplicate entry '{e}'"));
        }
    }
    Ok(())
}

/// Bifrost's `ValidateMCPClientName`: tool names are `<client>-<tool>`, so client
/// names must not contain hyphens.
pub fn validate_client_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("name is required for MCP client".into());
    }
    if !name.is_ascii() {
        return Err("name must contain only ASCII characters".into());
    }
    if name.contains('-') {
        return Err("name cannot contain hyphens".into());
    }
    if name.contains(' ') {
        return Err("name cannot contain spaces".into());
    }
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        return Err("name cannot start with a number".into());
    }
    Ok(())
}

/// URL-safe slug derived from a client name (`My_Server` → `my-server`).
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// Global MCP settings (`config.json` → `mcp.tool_manager_config`, `mcp.tool_sync_interval`).
#[derive(Debug, Clone)]
pub struct McpSettings {
    pub tool_execution_timeout: Duration,
    pub tool_sync_interval: Duration,
    pub max_agent_depth: usize,
    pub disable_auto_tool_inject: bool,
    /// Health check (ping) interval for connected clients.
    pub health_check_interval: Duration,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            tool_execution_timeout: DEFAULT_TOOL_EXECUTION_TIMEOUT,
            tool_sync_interval: DEFAULT_TOOL_SYNC_INTERVAL,
            max_agent_depth: DEFAULT_MAX_AGENT_DEPTH,
            disable_auto_tool_inject: false,
            health_check_interval: Duration::from_secs(10),
        }
    }
}

/// The `mcp` section of `config.json`.
#[derive(Debug, Clone, Default)]
pub struct McpConfigSection {
    pub client_configs: Vec<McpClientConfig>,
    pub settings: McpSettings,
}

impl McpConfigSection {
    /// Parse `config.json`'s `mcp` object. Invalid client entries are skipped with a warning.
    pub fn from_json(mcp: &Value) -> Self {
        let mut out = Self::default();
        if let Some(arr) = mcp.get("client_configs").and_then(Value::as_array) {
            for c in arr {
                match serde_json::from_value::<McpClientConfig>(c.clone()) {
                    Ok(cfg) => out.client_configs.push(cfg),
                    Err(e) => tracing::warn!(error = %e, "skipping invalid mcp client config"),
                }
            }
        }
        if let Some(d) = mcp
            .get("tool_sync_interval")
            .and_then(|v| duration_from_json(v, Duration::from_nanos(1)))
            .filter(|d| !d.is_zero())
        {
            out.settings.tool_sync_interval = d;
        }
        if let Some(tm) = mcp.get("tool_manager_config") {
            if let Some(d) = tm
                .get("tool_execution_timeout")
                .and_then(|v| duration_from_json(v, Duration::from_secs(1)))
                .filter(|d| !d.is_zero())
            {
                out.settings.tool_execution_timeout = d;
            }
            if let Some(n) = tm.get("max_agent_depth").and_then(Value::as_u64) {
                out.settings.max_agent_depth = n as usize;
            }
            if let Some(b) = tm.get("disable_auto_tool_inject").and_then(Value::as_bool) {
                out.settings.disable_auto_tool_inject = b;
            }
        }
        out
    }
}

// ------------------------------------------------------------ durations

/// Parse a Go duration string (`"1h30m"`, `"90s"`, `"1.5h"`, `"250ms"`, `"0"`).
pub fn parse_go_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s == "0" {
        return Some(Duration::ZERO);
    }
    if s.is_empty() {
        return None;
    }
    let mut total = 0f64;
    let mut rest = s;
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if num_end == 0 {
            return None;
        }
        let n: f64 = rest[..num_end].parse().ok()?;
        rest = &rest[num_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let mult = match &rest[..unit_end] {
            "ns" => 1e-9,
            "us" | "µs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        rest = &rest[unit_end..];
        total += n * mult;
    }
    Some(Duration::from_secs_f64(total))
}

/// Go-style duration string (`"30s"`, `"10m0s"`, `"1h0m0s"`).
pub fn format_go_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if d.subsec_nanos() != 0 && secs == 0 {
        return format!("{}ms", d.as_millis());
    }
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m}m{s}s")
    } else if m > 0 {
        format!("{m}m{s}s")
    } else {
        format!("{s}s")
    }
}

/// Integer JSON values are multiplied by `unit`; strings are Go durations.
pub fn duration_from_json(v: &Value, unit: Duration) -> Option<Duration> {
    match v {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f < 0.0 {
                return None;
            }
            Some(unit.mul_f64(f))
        }
        Value::String(s) => parse_go_duration(s),
        _ => None,
    }
}

fn ser_nanos<S: Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
    match d {
        Some(d) => s.serialize_u64(d.as_nanos() as u64),
        None => s.serialize_none(),
    }
}

fn ser_duration_str<S: Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
    match d {
        Some(d) => s.serialize_str(&format_go_duration(*d)),
        None => s.serialize_none(),
    }
}

fn de_duration_with<'de, D: Deserializer<'de>>(
    d: D,
    unit: Duration,
) -> Result<Option<Duration>, D::Error> {
    let v = Option::<Value>::deserialize(d)?;
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match duration_from_json(&v, unit) {
            Some(d) if d.is_zero() => Ok(None),
            Some(d) => Ok(Some(d)),
            None => Err(serde::de::Error::custom(format!("invalid duration: {v}"))),
        },
    }
}

fn de_duration_nanos<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    de_duration_with(d, Duration::from_nanos(1))
}

fn de_duration_secs<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    de_duration_with(d, Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_go_duration("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_go_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_go_duration("10x"), None);
        assert_eq!(format_go_duration(Duration::from_secs(30)), "30s");
        assert_eq!(format_go_duration(Duration::from_secs(600)), "10m0s");
    }

    #[test]
    fn config_roundtrip() {
        let c: McpClientConfig = serde_json::from_value(serde_json::json!({
            "name": "github",
            "connection_type": "http",
            "connection_string": "https://example.com/mcp",
            "headers": {"Authorization": "env.GH_TOKEN"},
            "tools_to_execute": ["*"],
            "tool_sync_interval": "5m",
            "tool_execution_timeout": 45,
            "max_protocol_version": "auto"
        }))
        .unwrap();
        assert_eq!(c.tool_sync_interval, Some(Duration::from_secs(300)));
        assert_eq!(c.tool_execution_timeout, Some(Duration::from_secs(45)));
        let j = serde_json::to_value(&c).unwrap();
        assert_eq!(j["tool_sync_interval"], 300_000_000_000u64);
        assert_eq!(j["tool_execution_timeout"], "45s");
        assert_eq!(j["max_protocol_version"], "auto");
        assert_eq!(j["prompts_to_expose"], Value::Null);
        let back: McpClientConfig = serde_json::from_value(j).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn names_and_whitelists() {
        assert!(validate_client_name("my_tools").is_ok());
        assert!(validate_client_name("my-tools").is_err());
        assert!(validate_client_name("1abc").is_err());
        assert!(whitelist_allows(Some(&["*".into()]), "x"));
        assert!(!whitelist_allows(Some(&[]), "x"));
        assert!(!whitelist_allows(None, "x"));
        assert_eq!(slugify("My_Server"), "my-server");
    }
}
