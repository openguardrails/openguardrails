//! OpenAPI-defined MCP servers (Bifrost `framework/openapimcp`):
//! `connection_type: "openapi"` turns each operation of an OpenAPI 3.x /
//! Swagger 2.0 document (JSON or YAML) into an MCP tool, executed as a plain
//! HTTP request with the configured credentials.
//!
//! * Tool names: sanitized `operationId`, else `<method>_<path>` (`{id}` →
//!   `by_id`); duplicates suffixed; shortened so `<client>-<tool>` fits 64 chars.
//! * Inputs: path/query/header/cookie parameters and flattened object bodies
//!   become top-level properties; other bodies become one `body` property.
//! * Unsupported (listed with a reason): binary/multipart/streaming bodies,
//!   external `$ref`s, deprecated operations unless `include_deprecated`.
//! * Security: `apiKey` (header/query/cookie) and `http` bearer/basic from
//!   `security_credentials`; static and per-user headers as for any client.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::SecretVar;
use crate::config::McpClientConfig;

pub const MAX_SPEC_BYTES: usize = 32 << 20;
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 << 10;
pub const MAX_TOOLS: usize = 1000;
const WARN_TOOLS: usize = 128;
const MAX_PREFIXED: usize = 64;

/// A credential for one security scheme.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OpenApiCredential {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<SecretVar>,
}

/// `openapi_config` of a client (Bifrost `MCPOpenAPIConfig`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OpenApiConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub security_credentials: BTreeMap<String, OpenApiCredential>,
    #[serde(default)]
    pub include_deprecated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_size: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openapi_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_count: Option<usize>,
}

impl OpenApiConfig {
    pub fn from_client(cfg: &McpClientConfig) -> Option<Self> {
        cfg.extra
            .get("openapi_config")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// Read-side copy: no document text, credentials redacted.
    pub fn redacted(&self) -> Self {
        let mut c = self.clone();
        c.spec = None;
        for cred in c.security_credentials.values_mut() {
            for s in [&mut cred.value, &mut cred.username, &mut cred.password]
                .into_iter()
                .flatten()
            {
                *s = s.redacted();
            }
        }
        c
    }

    /// Fill the read-only metadata from a parsed document.
    pub fn stamp_metadata(&mut self, text: &str, api: &OpenApi) {
        self.spec_size = Some(text.len());
        self.spec_hash = Some(spec_hash(text));
        self.spec_title = Some(api.title.clone());
        self.openapi_version = Some(api.openapi_version.clone());
        self.operation_count = Some(api.tools.len());
    }
}

pub fn spec_hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Parse JSON or YAML.
pub fn parse_document(text: &str) -> Result<Value, String> {
    if text.len() > MAX_SPEC_BYTES {
        return Err("the document is larger than 32 MiB".into());
    }
    let t = text.trim_start();
    if t.starts_with('{') {
        return serde_json::from_str(t).map_err(|e| format!("invalid JSON document: {e}"));
    }
    let v: Value = serde_yaml::from_str(text).map_err(|e| format!("invalid YAML document: {e}"))?;
    if !v.is_object() {
        return Err("the document is not an OpenAPI object".into());
    }
    Ok(v)
}

/// Fetch a document from a URL. Returns `(text, final_url)`.
pub async fn fetch_document(url: &str) -> Result<(String, String), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let r = client
        .get(url)
        .header(
            "accept",
            "application/json, application/yaml, text/yaml, */*",
        )
        .send()
        .await
        .map_err(|e| format!("could not fetch {url}: {e}"))?;
    let final_url = r.url().to_string();
    if !r.status().is_success() {
        return Err(format!(
            "could not fetch {url}: HTTP {}",
            r.status().as_u16()
        ));
    }
    let bytes = r.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > MAX_SPEC_BYTES {
        return Err("the document is larger than 32 MiB".into());
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), final_url))
}

// ------------------------------------------------------------ model

#[derive(Debug, Clone, Serialize)]
pub struct SecurityScheme {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(rename = "in", skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
struct Param {
    /// Input property name.
    prop: String,
    /// Wire name.
    name: String,
    /// `path` | `query` | `header` | `cookie`
    location: String,
    style: Option<String>,
    explode: Option<bool>,
}

#[derive(Debug, Clone)]
enum Body {
    None,
    /// Named properties flattened into the input (`(prop, wire)` pairs).
    Flat(String, Vec<(String, String)>),
    /// The whole body is the `body` property.
    Whole(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct Tool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub method: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deprecated: bool,
    pub input_schema: Value,
    pub annotations: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip)]
    params: Vec<Param>,
    #[serde(skip)]
    body: Body,
    #[serde(skip)]
    security: Vec<Vec<String>>,
    #[serde(skip)]
    server: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Unsupported {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub method: String,
    pub path: String,
    pub reason: String,
}

/// A parsed document: what the preview shows and what execution needs.
#[derive(Debug, Clone)]
pub struct OpenApi {
    pub title: String,
    pub version: String,
    pub openapi_version: String,
    pub description: Option<String>,
    pub servers: Vec<String>,
    pub base_url: Option<String>,
    pub operation_servers: bool,
    pub security_schemes: Vec<SecurityScheme>,
    pub tools: Vec<Tool>,
    pub unsupported: Vec<Unsupported>,
    pub warnings: Vec<String>,
}

const METHODS: &[&str] = &[
    "get", "put", "post", "delete", "options", "head", "patch", "trace", "query",
];

fn sanitize(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

fn derived_name(method: &str, path: &str) -> String {
    let mut parts = vec![method.to_string()];
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        match seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            Some(p) => parts.push(format!("by_{p}")),
            None => parts.push(seg.to_string()),
        }
    }
    sanitize(&parts.join("_"))
}

/// Resolve a local `#/a/b` reference.
fn resolve_ref<'a>(doc: &'a Value, r: &str) -> Option<&'a Value> {
    let p = r.strip_prefix('#')?;
    doc.pointer(&p.replace("~1", "/").replace("~0", "~"))
        .or_else(|| doc.pointer(p))
}

/// Follow `$ref` on a non-schema object (parameter, requestBody, response).
fn deref<'a>(doc: &'a Value, v: &'a Value) -> Result<&'a Value, String> {
    let mut cur = v;
    for _ in 0..16 {
        match cur.get("$ref").and_then(Value::as_str) {
            Some(r) if r.starts_with('#') => {
                cur = resolve_ref(doc, r).ok_or_else(|| format!("unresolvable $ref {r}"))?
            }
            Some(r) => return Err(format!("external $ref {r} is not supported")),
            None => return Ok(cur),
        }
    }
    Err("$ref chain too deep".into())
}

/// Inline refs and normalize a schema to what model providers accept.
fn normalize_schema(doc: &Value, v: &Value, depth: usize) -> Result<Value, String> {
    if depth > 24 {
        return Ok(json!({}));
    }
    let Some(o) = v.as_object() else {
        return Ok(v.clone());
    };
    if let Some(r) = o.get("$ref").and_then(Value::as_str) {
        if !r.starts_with('#') {
            return Err(format!("external $ref {r} is not supported"));
        }
        let target = resolve_ref(doc, r).ok_or_else(|| format!("unresolvable $ref {r}"))?;
        return normalize_schema(doc, target, depth + 1);
    }
    let mut out = Map::new();
    for (k, val) in o {
        match k.as_str() {
            "xml" | "externalDocs" | "discriminator" | "example" | "examples" | "$schema"
            | "$id" | "readOnly" | "writeOnly" | "x-nullable" => {}
            "properties" => {
                let mut props = Map::new();
                if let Some(p) = val.as_object() {
                    for (pk, pv) in p {
                        let resolved = normalize_schema(doc, pv, depth + 1)?;
                        let read_only = pv.get("readOnly").and_then(Value::as_bool) == Some(true)
                            || resolved.get("readOnly").and_then(Value::as_bool) == Some(true);
                        if !read_only {
                            props.insert(pk.clone(), resolved);
                        }
                    }
                }
                out.insert(k.clone(), Value::Object(props));
            }
            "items" | "additionalProperties" | "not" => {
                out.insert(k.clone(), normalize_schema(doc, val, depth + 1)?);
            }
            "oneOf" | "anyOf" | "allOf" => {
                let arr = val
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|x| normalize_schema(doc, x, depth + 1))
                            .collect()
                    })
                    .transpose()?
                    .unwrap_or_default();
                out.insert(k.clone(), Value::Array(arr));
            }
            "type" => match val {
                Value::Array(types) => {
                    let non_null: Vec<&Value> = types
                        .iter()
                        .filter(|t| t.as_str() != Some("null"))
                        .collect();
                    if non_null.len() < types.len() {
                        out.insert("nullable".into(), json!(true));
                    }
                    match non_null.as_slice() {
                        [one] => {
                            out.insert("type".into(), (*one).clone());
                        }
                        [] => {}
                        many => {
                            out.insert(
                                "type".into(),
                                Value::Array(many.iter().map(|t| (*t).clone()).collect()),
                            );
                        }
                    }
                }
                other => {
                    out.insert("type".into(), other.clone());
                }
            },
            _ => {
                out.insert(k.clone(), val.clone());
            }
        }
    }
    // allOf of objects → one object.
    if let Some(Value::Array(parts)) = out.get("allOf").cloned()
        && parts.iter().all(|p| {
            p.get("type")
                .and_then(Value::as_str)
                .is_none_or(|t| t == "object")
        })
    {
        out.remove("allOf");
        let mut props = out
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut required: Vec<Value> = out
            .get("required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for p in parts {
            if let Some(pp) = p.get("properties").and_then(Value::as_object) {
                props.extend(pp.clone());
            }
            if let Some(r) = p.get("required").and_then(Value::as_array) {
                required.extend(r.iter().cloned());
            }
        }
        out.insert("type".into(), json!("object"));
        out.insert("properties".into(), Value::Object(props));
        if !required.is_empty() {
            out.insert("required".into(), Value::Array(required));
        }
    }
    Ok(Value::Object(out))
}

fn server_url(s: &Value, spec_url: Option<&str>) -> Option<String> {
    let mut url = s.get("url").and_then(Value::as_str)?.to_string();
    if let Some(vars) = s.get("variables").and_then(Value::as_object) {
        for (k, v) in vars {
            if let Some(d) = v.get("default").and_then(Value::as_str) {
                url = url.replace(&format!("{{{k}}}"), d);
            }
        }
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return Some(url.trim_end_matches('/').to_string());
    }
    let base = url::Url::parse(spec_url?).ok()?;
    base.join(&url)
        .ok()
        .map(|u| u.to_string().trim_end_matches('/').to_string())
}

fn servers_of(v: Option<&Value>, spec_url: Option<&str>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|s| server_url(s, spec_url)).collect())
        .unwrap_or_default()
}

fn annotations(method: &str) -> Value {
    match method {
        "get" | "head" | "query" | "options" => {
            json!({"readOnlyHint": true, "idempotentHint": true, "destructiveHint": false})
        }
        "put" => json!({"readOnlyHint": false, "idempotentHint": true, "destructiveHint": true}),
        "delete" => json!({"readOnlyHint": false, "idempotentHint": true, "destructiveHint": true}),
        _ => json!({"readOnlyHint": false, "idempotentHint": false, "destructiveHint": true}),
    }
}

impl OpenApi {
    /// Build tools from a document. `client_name` shortens tool names so
    /// `<client>-<tool>` stays within 64 characters.
    pub fn build(
        doc: &Value,
        spec_url: Option<&str>,
        base_url: Option<&str>,
        include_deprecated: bool,
        client_name: Option<&str>,
    ) -> Result<Self, String> {
        let swagger = doc.get("swagger").and_then(Value::as_str).map(String::from);
        let openapi_version = swagger
            .clone()
            .or_else(|| doc.get("openapi").and_then(Value::as_str).map(String::from))
            .ok_or("not an OpenAPI document: missing the openapi (or swagger) version field")?;
        let mut warnings = Vec::new();
        if swagger.is_none()
            && !["3.0", "3.1", "3.2"]
                .iter()
                .any(|p| openapi_version.starts_with(p))
        {
            if openapi_version.starts_with("3.") {
                warnings.push(format!("OpenAPI {openapi_version} is parsed as 3.2"));
            } else {
                return Err(format!("unsupported OpenAPI version {openapi_version}"));
            }
        }
        let info = doc.get("info").cloned().unwrap_or_default();
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        let servers = if swagger.is_some() {
            let host = s(doc, "host");
            let base_path = s(doc, "basePath").unwrap_or_default();
            let scheme = doc
                .get("schemes")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or("https")
                .to_string();
            match host {
                Some(h) => vec![
                    format!("{scheme}://{h}{base_path}")
                        .trim_end_matches('/')
                        .to_string(),
                ],
                None => spec_url
                    .and_then(|u| url::Url::parse(u).ok())
                    .and_then(|u| {
                        u.join(if base_path.is_empty() {
                            "/"
                        } else {
                            &base_path
                        })
                        .ok()
                    })
                    .map(|u| vec![u.to_string().trim_end_matches('/').to_string()])
                    .unwrap_or_default(),
            }
        } else {
            servers_of(doc.get("servers"), spec_url)
        };
        let base = base_url
            .filter(|b| !b.trim().is_empty())
            .map(|b| b.trim_end_matches('/').to_string())
            .or_else(|| servers.first().cloned());

        // Security schemes.
        let defs = doc
            .pointer("/components/securitySchemes")
            .or_else(|| doc.get("securityDefinitions"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut security_schemes = Vec::new();
        for (name, d) in &defs {
            let d = deref(doc, d).unwrap_or(d);
            let kind = s(d, "type").unwrap_or_default();
            let (kind, scheme) = if kind == "basic" {
                ("http".to_string(), Some("basic".to_string()))
            } else {
                (kind, s(d, "scheme").map(|x| x.to_ascii_lowercase()))
            };
            let (supported, reason) = match kind.as_str() {
                "apiKey" => (true, None),
                "http" if matches!(scheme.as_deref(), Some("bearer") | Some("basic")) => {
                    (true, None)
                }
                "http" => (
                    false,
                    Some(format!(
                        "http scheme {:?} is not supported",
                        scheme.clone().unwrap_or_default()
                    )),
                ),
                other => (
                    false,
                    Some(format!(
                        "{other} security cannot be satisfied by the gateway; configure static headers instead"
                    )),
                ),
            };
            security_schemes.push(SecurityScheme {
                name: name.clone(),
                location: (kind == "apiKey").then(|| s(d, "in")).flatten(),
                param_name: (kind == "apiKey").then(|| s(d, "name")).flatten(),
                kind,
                scheme,
                description: s(d, "description"),
                supported,
                reason,
            });
        }
        let global_security = doc.get("security").cloned();

        let mut tools: Vec<Tool> = Vec::new();
        let mut unsupported = Vec::new();
        let mut used: HashSet<String> = HashSet::new();
        let mut operation_servers = false;
        let budget = client_name
            .map(|c| MAX_PREFIXED.saturating_sub(c.len() + 1))
            .unwrap_or(MAX_PREFIXED);
        let paths = doc
            .get("paths")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (path, item) in &paths {
            let item = match deref(doc, item) {
                Ok(i) => i,
                Err(e) => {
                    unsupported.push(Unsupported {
                        operation_id: None,
                        method: "*".into(),
                        path: path.clone(),
                        reason: e,
                    });
                    continue;
                }
            };
            let path_params = item
                .get("parameters")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let path_servers = servers_of(item.get("servers"), spec_url);
            for m in METHODS {
                let Some(op) = item.get(*m) else { continue };
                let op_id = s(op, "operationId");
                let unsup = |reason: String| Unsupported {
                    operation_id: op_id.clone(),
                    method: m.to_ascii_uppercase(),
                    path: path.clone(),
                    reason,
                };
                let deprecated = op.get("deprecated").and_then(Value::as_bool) == Some(true);
                if deprecated && !include_deprecated {
                    unsupported.push(unsup(
                        "deprecated operation (set include_deprecated to expose it)".into(),
                    ));
                    continue;
                }
                let op_servers = servers_of(op.get("servers"), spec_url);
                let server = op_servers.first().or(path_servers.first()).cloned();
                if server.is_some() {
                    operation_servers = true;
                }
                let consumes: Vec<String> = op
                    .get("consumes")
                    .or_else(|| doc.get("consumes"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                match build_tool(doc, m, path, op, &path_params, &consumes, swagger.is_some()) {
                    Ok((input_schema, params, body, warns)) => {
                        let base_name = op_id
                            .as_deref()
                            .map(sanitize)
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| derived_name(m, path));
                        let mut name: String = base_name.chars().take(budget.max(1)).collect();
                        let mut n = 2;
                        while used.contains(&name) {
                            let suffix = format!("_{n}");
                            let keep = budget.saturating_sub(suffix.len()).max(1);
                            name = format!(
                                "{}{suffix}",
                                base_name.chars().take(keep).collect::<String>()
                            );
                            n += 1;
                        }
                        used.insert(name.clone());
                        let security = op
                            .get("security")
                            .or(global_security.as_ref())
                            .and_then(Value::as_array)
                            .map(|reqs| {
                                reqs.iter()
                                    .filter_map(Value::as_object)
                                    .map(|r| r.keys().cloned().collect())
                                    .collect()
                            })
                            .unwrap_or_default();
                        tools.push(Tool {
                            name,
                            operation_id: op_id.clone(),
                            method: m.to_ascii_uppercase(),
                            path: path.clone(),
                            summary: s(op, "summary"),
                            description: s(op, "description"),
                            deprecated,
                            input_schema,
                            annotations: annotations(m),
                            warnings: warns,
                            params,
                            body,
                            security,
                            server,
                        });
                    }
                    Err(reason) => unsupported.push(unsup(reason)),
                }
            }
        }
        if tools.len() > MAX_TOOLS {
            return Err(format!(
                "the document yields {} tools; at most {MAX_TOOLS} supported operations are allowed",
                tools.len()
            ));
        }
        if tools.len() > WARN_TOOLS {
            warnings.push(format!(
                "{} tools: restrict tools_to_execute to limit what the model sees",
                tools.len()
            ));
        }
        if base.is_none() && !tools.iter().all(|t| t.server.is_some()) && !tools.is_empty() {
            warnings.push("the document declares no absolute server: set base_url".into());
        }
        Ok(Self {
            title: s(&info, "title").unwrap_or_default(),
            version: s(&info, "version").unwrap_or_default(),
            openapi_version,
            description: s(&info, "description"),
            servers,
            base_url: base,
            operation_servers: operation_servers && tools.iter().all(|t| t.server.is_some()),
            security_schemes,
            tools,
            unsupported,
            warnings,
        })
    }

    /// The Bifrost preview response.
    pub fn preview_json(&self, spec_text: &str) -> Value {
        json!({
            "title": self.title,
            "version": self.version,
            "openapi_version": self.openapi_version,
            "description": self.description,
            "servers": self.servers,
            "base_url": self.base_url,
            "operation_servers": self.operation_servers,
            "security_schemes": self.security_schemes,
            "tools": self.tools,
            "unsupported": self.unsupported,
            "warnings": self.warnings,
            "tool_count": self.tools.len(),
            "spec_size": spec_text.len(),
            "spec_hash": spec_hash(spec_text),
        })
    }

    /// Tools as MCP `tools/list` objects.
    pub fn mcp_tools(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|t| {
                let mut desc = [t.summary.clone(), t.description.clone()]
                    .into_iter()
                    .flatten()
                    .filter(|d| !d.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if !desc.is_empty() {
                    desc.push_str("\n\n");
                }
                desc.push_str(&format!("{} {}", t.method, t.path));
                json!({"name": t.name, "description": desc, "inputSchema": t.input_schema, "annotations": t.annotations})
            })
            .collect()
    }
}

type BuiltTool = (Value, Vec<Param>, Body, Vec<String>);

/// Longest argument name clients accept (the Anthropic API's
/// `^[a-zA-Z0-9_.-]{1,64}$`): a client drops a tool with any other name.
const MAX_ARG_NAME: usize = 64;

/// `name` cut so that it fits the limit with `suffix`.
fn clamp_arg(name: &str, suffix: &str) -> String {
    let keep = name.len().min(MAX_ARG_NAME.saturating_sub(suffix.len()));
    format!("{}{suffix}", &name[..keep])
}

/// The argument a wire name travels under. The wire name is sent unchanged.
fn arg_name(wire: &str) -> String {
    let name: String = wire
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() => c,
            '_' | '.' | '-' => c,
            _ => '_',
        })
        .collect();
    if name.is_empty() {
        return "param".into();
    }
    clamp_arg(&name, "")
}

/// `name`, or `name__{location}`, or a numbered form of it: the first not taken.
fn unique_arg(props: &Map<String, Value>, name: &str, location: &str) -> String {
    if !props.contains_key(name) {
        return name.to_string();
    }
    let base = match location {
        "" => name.to_string(),
        l => clamp_arg(name, &format!("__{l}")),
    };
    (1..)
        .map(|i| match i {
            1 => base.clone(),
            i => clamp_arg(&base, &format!("_{i}")),
        })
        .find(|c| !props.contains_key(c))
        .expect("an unused name exists")
}

fn build_tool(
    doc: &Value,
    method: &str,
    _path: &str,
    op: &Value,
    path_params: &[Value],
    consumes: &[String],
    swagger: bool,
) -> Result<BuiltTool, String> {
    let mut props = Map::new();
    let mut required: Vec<String> = Vec::new();
    let mut params: Vec<Param> = Vec::new();
    let mut warnings = Vec::new();
    // Operation parameters override path-level ones (by name + location).
    let mut all: Vec<Value> = Vec::new();
    for p in path_params.iter().chain(
        op.get("parameters")
            .and_then(Value::as_array)
            .into_iter()
            .flatten(),
    ) {
        let p = deref(doc, p)?.clone();
        let key = (p.get("name").cloned(), p.get("in").cloned());
        all.retain(|x| (x.get("name").cloned(), x.get("in").cloned()) != key);
        all.push(p);
    }
    let mut body = Body::None;
    let mut body_schema: Option<(Value, String, bool)> = None;
    let mut form_props: Vec<Value> = Vec::new();
    for p in &all {
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let loc = p
            .get("in")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match loc.as_str() {
            "body" if swagger => {
                let sch = normalize_schema(doc, p.get("schema").unwrap_or(&json!({})), 0)?;
                let req = p.get("required").and_then(Value::as_bool) == Some(true);
                let media = consumes
                    .iter()
                    .find(|c| c.contains("json"))
                    .cloned()
                    .unwrap_or_else(|| "application/json".into());
                body_schema = Some((sch, media, req));
                continue;
            }
            "formData" if swagger => {
                if p.get("type").and_then(Value::as_str) == Some("file") {
                    return Err("file upload (formData type file) is not supported".into());
                }
                form_props.push(p.clone());
                continue;
            }
            "header"
                if ["accept", "content-type", "authorization"]
                    .contains(&name.to_ascii_lowercase().as_str()) =>
            {
                continue;
            }
            "path" | "query" | "header" | "cookie" => {}
            other => return Err(format!("parameter location {other:?} is not supported")),
        }
        let mut schema = match p.get("schema") {
            Some(sc) => normalize_schema(doc, sc, 0)?,
            None => {
                // Swagger 2 inline parameter types.
                let mut o = Map::new();
                for k in [
                    "type", "format", "items", "enum", "default", "minimum", "maximum",
                ] {
                    if let Some(v) = p.get(k) {
                        o.insert(k.into(), v.clone());
                    }
                }
                Value::Object(o)
            }
        };
        let mut d = p
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !d.is_empty() {
            d.push(' ');
        }
        d.push_str(&format!("(in {loc})"));
        schema["description"] = json!(d);
        // Two wire names may differ only in characters an argument cannot have.
        let prop = unique_arg(&props, &arg_name(&name), &loc);
        if loc == "path" || p.get("required").and_then(Value::as_bool) == Some(true) {
            required.push(prop.clone());
        }
        props.insert(prop.clone(), schema);
        params.push(Param {
            prop,
            name,
            location: loc,
            style: p.get("style").and_then(Value::as_str).map(String::from),
            explode: p.get("explode").and_then(Value::as_bool),
        });
    }
    if !form_props.is_empty() {
        let mut o = Map::new();
        let mut req = Vec::new();
        for p in &form_props {
            let n = p["name"].as_str().unwrap_or_default().to_string();
            let mut sch = Map::new();
            for k in ["type", "format", "items", "enum", "description"] {
                if let Some(v) = p.get(k) {
                    sch.insert(k.into(), v.clone());
                }
            }
            if p.get("required").and_then(Value::as_bool) == Some(true) {
                req.push(json!(n));
            }
            o.insert(n, Value::Object(sch));
        }
        body_schema = Some((
            json!({"type": "object", "properties": o, "required": req}),
            "application/x-www-form-urlencoded".into(),
            !req.is_empty(),
        ));
    }
    if let Some(rb) = op.get("requestBody") {
        let rb = deref(doc, rb)?;
        let content = rb
            .get("content")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let pick = content
            .keys()
            .find(|k| *k == "application/json")
            .or_else(|| content.keys().find(|k| k.ends_with("+json")))
            .or_else(|| {
                content
                    .keys()
                    .find(|k| *k == "application/x-www-form-urlencoded")
            })
            .or_else(|| content.keys().find(|k| *k == "text/plain"))
            .cloned();
        match pick {
            Some(media) => {
                let mt = &content[&media];
                if mt.get("itemSchema").is_some() {
                    return Err(format!("streaming request body ({media}) is not supported"));
                }
                let sch = normalize_schema(doc, mt.get("schema").unwrap_or(&json!({})), 0)?;
                let req = rb.get("required").and_then(Value::as_bool) == Some(true);
                body_schema = Some((sch, media, req));
            }
            None if !content.is_empty() => {
                let kinds: Vec<&String> = content.keys().collect();
                return Err(format!(
                    "request body media type {kinds:?} is not supported (binary or multipart)"
                ));
            }
            None => {}
        }
    }
    if let Some((sch, media, req)) = body_schema {
        let flat = media != "text/plain"
            && sch
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(|t| t == "object")
            && sch
                .get("properties")
                .and_then(Value::as_object)
                // A flattened body sends each property under its own name.
                .is_some_and(|p| !p.is_empty() && p.keys().all(|k| arg_name(k) == *k))
            && sch
                .get("additionalProperties")
                .is_none_or(|a| a == &json!(false))
            && sch.get("oneOf").is_none()
            && sch.get("anyOf").is_none()
            && sch.get("nullable").is_none();
        if flat {
            let mut pairs = Vec::new();
            let body_req: Vec<String> = sch
                .get("required")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            for (k, v) in sch["properties"].as_object().unwrap() {
                let mut prop = k.clone();
                if props.contains_key(&prop) {
                    // Rename the colliding parameter instead.
                    if let Some(p) = params.iter_mut().find(|p| p.prop == *k) {
                        let alt =
                            unique_arg(&props, &clamp_arg(k, &format!("__{}", p.location)), "");
                        let sch = props.remove(k).unwrap();
                        props.insert(alt.clone(), sch);
                        if let Some(r) = required.iter_mut().find(|r| *r == k) {
                            *r = alt.clone();
                        }
                        p.prop = alt;
                    } else {
                        prop = format!("{k}__body");
                    }
                }
                if req && body_req.contains(k) {
                    required.push(prop.clone());
                }
                props.insert(prop.clone(), v.clone());
                pairs.push((prop, k.clone()));
            }
            body = Body::Flat(media, pairs);
        } else {
            let mut name = "body".to_string();
            if props.contains_key("body") {
                name = "body__body".into();
                warnings.push("a parameter is named body; the request body is body__body".into());
            }
            props.insert(name.clone(), sch);
            if req {
                required.push(name.clone());
            }
            body = Body::Whole(media);
        }
    }
    let _ = method;
    let mut schema = json!({"type": "object", "properties": props});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    Ok((schema, params, body, warnings))
}

// ------------------------------------------------------------ execution

/// A ready-to-call OpenAPI server.
pub struct OpenApiServer {
    api: OpenApi,
    http: reqwest::Client,
    headers: Vec<(String, String)>,
    credentials: BTreeMap<String, OpenApiCredential>,
    max_response: usize,
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn path_enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl OpenApiServer {
    /// Load the document of a client config (inline `spec`, else fetch `spec_url`).
    pub async fn from_client(cfg: &McpClientConfig) -> Result<Self, String> {
        let oc = OpenApiConfig::from_client(cfg)
            .ok_or("openapi_config is required for openapi connections")?;
        let text = match oc.spec.clone().filter(|s| !s.trim().is_empty()) {
            Some(t) => t,
            None => {
                let url = oc
                    .spec_url
                    .clone()
                    .ok_or("openapi_config needs spec or spec_url")?;
                fetch_document(&url).await?.0
            }
        };
        let doc = parse_document(&text)?;
        let api = OpenApi::build(
            &doc,
            oc.spec_url.as_deref(),
            oc.base_url.as_deref(),
            oc.include_deprecated,
            Some(&cfg.name),
        )?;
        Ok(Self {
            api,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::limited(5))
                .build()
                .map_err(|e| e.to_string())?,
            headers: cfg.resolved_headers(),
            credentials: oc.security_credentials,
            max_response: oc
                .max_response_bytes
                .filter(|n| *n > 0)
                .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES),
        })
    }

    pub fn api(&self) -> &OpenApi {
        &self.api
    }

    /// Execute one operation. Returns `(text, is_error)`.
    pub async fn call(
        &self,
        tool: &str,
        args: &Map<String, Value>,
    ) -> Result<(String, bool), String> {
        let t = self
            .api
            .tools
            .iter()
            .find(|t| t.name == tool)
            .ok_or_else(|| format!("unknown tool '{tool}'"))?;
        let base = t
            .server
            .clone()
            .or_else(|| self.api.base_url.clone())
            .ok_or("no base URL: set openapi_config.base_url")?;
        let mut path = t.path.clone();
        let mut query: Vec<(String, String)> = Vec::new();
        let mut headers: Vec<(String, String)> = self.headers.clone();
        let mut cookies: Vec<String> = Vec::new();
        for p in &t.params {
            let Some(v) = args.get(&p.prop).filter(|v| !v.is_null()) else {
                if p.location == "path" {
                    return Err(format!("missing required path parameter '{}'", p.prop));
                }
                continue;
            };
            match p.location.as_str() {
                "path" => {
                    let s = match v {
                        Value::Array(a) => a.iter().map(scalar).collect::<Vec<_>>().join(","),
                        other => scalar(other),
                    };
                    let s = match p.style.as_deref() {
                        Some("label") => format!(".{s}"),
                        Some("matrix") => format!(";{}={s}", p.name),
                        _ => s,
                    };
                    path = path.replace(&format!("{{{}}}", p.name), &path_enc(&s));
                }
                "query" => match (v, p.style.as_deref()) {
                    (Value::Object(o), Some("deepObject")) => {
                        for (k, x) in o {
                            query.push((format!("{}[{k}]", p.name), scalar(x)));
                        }
                    }
                    (Value::Object(o), _) if p.explode != Some(false) => {
                        for (k, x) in o {
                            query.push((k.clone(), scalar(x)));
                        }
                    }
                    (Value::Array(a), _) if p.explode != Some(false) => {
                        for x in a {
                            query.push((p.name.clone(), scalar(x)));
                        }
                    }
                    (Value::Array(a), _) => query.push((
                        p.name.clone(),
                        a.iter().map(scalar).collect::<Vec<_>>().join(","),
                    )),
                    (other, _) => query.push((p.name.clone(), scalar(other))),
                },
                "header" => headers.push((p.name.clone(), scalar(v))),
                "cookie" => cookies.push(format!("{}={}", p.name, scalar(v))),
                _ => {}
            }
        }
        // Security: the first requirement whose schemes all have credentials.
        if let Some(req) = t
            .security
            .iter()
            .find(|r| r.iter().all(|n| self.credentials.contains_key(n)))
        {
            for n in req {
                let (Some(scheme), Some(cred)) = (
                    self.api.security_schemes.iter().find(|s| &s.name == n),
                    self.credentials.get(n),
                ) else {
                    continue;
                };
                let val = cred
                    .value
                    .as_ref()
                    .map(SecretVar::resolve)
                    .unwrap_or_default();
                match (
                    scheme.kind.as_str(),
                    scheme.scheme.as_deref(),
                    scheme.location.as_deref(),
                ) {
                    ("apiKey", _, Some("query")) => {
                        query.push((scheme.param_name.clone().unwrap_or_default(), val))
                    }
                    ("apiKey", _, Some("cookie")) => cookies.push(format!(
                        "{}={val}",
                        scheme.param_name.clone().unwrap_or_default()
                    )),
                    ("apiKey", _, _) => {
                        let h = scheme.param_name.clone().unwrap_or_default();
                        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(&h)) {
                            headers.push((h, val));
                        }
                    }
                    ("http", Some("bearer"), _) => {
                        if !headers
                            .iter()
                            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                        {
                            headers.push(("Authorization".into(), format!("Bearer {val}")));
                        }
                    }
                    ("http", Some("basic"), _) => {
                        use base64::Engine as _;
                        let u = cred
                            .username
                            .as_ref()
                            .map(SecretVar::resolve)
                            .unwrap_or_default();
                        let pw = cred
                            .password
                            .as_ref()
                            .map(SecretVar::resolve)
                            .unwrap_or_default();
                        let b =
                            base64::engine::general_purpose::STANDARD.encode(format!("{u}:{pw}"));
                        if !headers
                            .iter()
                            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                        {
                            headers.push(("Authorization".into(), format!("Basic {b}")));
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut url = format!("{base}{path}");
        if !query.is_empty() {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(
                &query
                    .iter()
                    .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
                    .collect::<Vec<_>>()
                    .join("&"),
            );
        }
        let method = reqwest::Method::from_bytes(t.method.as_bytes()).map_err(|e| e.to_string())?;
        let mut rb = self.http.request(method, &url);
        for (k, v) in &headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        if !cookies.is_empty() {
            rb = rb.header("cookie", cookies.join("; "));
        }
        match &t.body {
            Body::None => {}
            Body::Whole(media) => {
                if let Some(b) = args.get("body").or_else(|| args.get("body__body")) {
                    rb = rb.header("content-type", media.as_str());
                    rb = if media == "text/plain" {
                        rb.body(scalar(b))
                    } else if media == "application/x-www-form-urlencoded" {
                        rb.body(form_body(b))
                    } else {
                        rb.body(b.to_string())
                    };
                }
            }
            Body::Flat(media, pairs) => {
                let mut o = Map::new();
                for (prop, wire) in pairs {
                    if let Some(v) = args.get(prop) {
                        o.insert(wire.clone(), v.clone());
                    }
                }
                if !o.is_empty() || matches!(t.method.as_str(), "POST" | "PUT" | "PATCH") {
                    rb = rb.header("content-type", media.as_str());
                    rb = if media == "application/x-www-form-urlencoded" {
                        rb.body(form_body(&Value::Object(o)))
                    } else {
                        rb.body(Value::Object(o).to_string())
                    };
                }
            }
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| format!("request to {url} failed: {e}"))?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        let mut text =
            String::from_utf8_lossy(&bytes[..bytes.len().min(self.max_response)]).into_owned();
        if bytes.len() > self.max_response {
            text.push_str(&format!(
                "\n[truncated: response was {} bytes]",
                bytes.len()
            ));
        }
        if status.is_success() {
            if text.trim().is_empty() {
                text = format!("HTTP {}", status.as_u16());
            }
            Ok((text, false))
        } else {
            Ok((format!("HTTP {}: {text}", status.as_u16()), true))
        }
    }
}

fn form_body(v: &Value) -> String {
    v.as_object()
        .map(|o| {
            o.iter()
                .map(|(k, x)| format!("{}={}", enc(k), enc(&scalar(x))))
                .collect::<Vec<_>>()
                .join("&")
        })
        .unwrap_or_default()
}

/// Resolve a client's document and tool names (create-time validation).
pub async fn load_for_create(cfg: &mut McpClientConfig) -> Result<OpenApi, String> {
    let mut oc = OpenApiConfig::from_client(cfg)
        .ok_or("openapi_config is required when connection_type is 'openapi'")?;
    if oc.spec.as_deref().is_none_or(|s| s.trim().is_empty()) {
        let url = oc
            .spec_url
            .clone()
            .ok_or("openapi_config needs spec or spec_url")?;
        let (text, final_url) = fetch_document(&url).await?;
        oc.spec = Some(text);
        oc.spec_url = Some(final_url);
    }
    let text = oc.spec.clone().unwrap_or_default();
    let doc = parse_document(&text)?;
    let api = OpenApi::build(
        &doc,
        oc.spec_url.as_deref(),
        oc.base_url.as_deref(),
        oc.include_deprecated,
        Some(&cfg.name),
    )?;
    if api.base_url.is_none() && !api.operation_servers {
        return Err("the document declares no absolute server: set openapi_config.base_url".into());
    }
    oc.stamp_metadata(&text, &api);
    cfg.extra.insert(
        "openapi_config".into(),
        serde_json::to_value(&oc).unwrap_or_default(),
    );
    Ok(api)
}

/// Name → tool lookup for allow-list validation.
pub fn tool_names(api: &OpenApi) -> HashMap<String, ()> {
    api.tools.iter().map(|t| (t.name.clone(), ())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PETSTORE: &str = r##"
openapi: 3.0.3
info: {title: Pets, version: "1"}
servers: [{url: "https://api.example.com/v1"}]
components:
  securitySchemes:
    key: {type: apiKey, in: header, name: X-Key}
  schemas:
    Pet:
      type: object
      required: [name]
      properties:
        id: {type: integer, readOnly: true}
        name: {type: string}
        tags: {type: array, items: {type: string}}
paths:
  /pets/{petId}:
    get:
      operationId: get-pet.v2
      parameters:
        - {name: petId, in: path, required: true, schema: {type: integer}}
  /pets:
    post:
      requestBody:
        required: true
        content:
          application/json:
            schema: {$ref: "#/components/schemas/Pet"}
    put:
      requestBody:
        content:
          multipart/form-data:
            schema: {type: object}
security: [{key: []}]
"##;

    #[test]
    fn builds_tools_from_yaml() {
        let doc = parse_document(PETSTORE).unwrap();
        let api = OpenApi::build(&doc, None, None, false, Some("pets")).unwrap();
        assert_eq!(api.base_url.as_deref(), Some("https://api.example.com/v1"));
        let names: Vec<_> = api.tools.iter().map(|t| t.name.as_str()).collect();
        // Paths come in key order.
        assert_eq!(names, ["post_pets", "get_pet_v2"]);
        let post = &api.tools[0];
        assert_eq!(post.input_schema["required"], json!(["name"]));
        assert!(
            post.input_schema["properties"].get("id").is_none(),
            "readOnly dropped"
        );
        assert_eq!(api.unsupported.len(), 1);
        assert!(api.unsupported[0].reason.contains("not supported"));
        assert_eq!(api.security_schemes[0].param_name.as_deref(), Some("X-Key"));
        assert_eq!(derived_name("get", "/pets/{petId}"), "get_pets_by_petId");
    }

    // Bifrost #9460: clients drop a tool with an argument name outside
    // ^[a-zA-Z0-9_.-]{1,64}$; the wire name is still sent.
    #[test]
    fn argument_names_are_ones_clients_accept() {
        let long = "x".repeat(80);
        let doc = json!({"openapi":"3.0.0","info":{"title":"t"},"servers":[{"url":"https://x"}],"paths":{"/a":{"post":{
            "operationId":"a",
            "parameters":[
                {"name":"filter[name]","in":"query","schema":{"type":"string"}},
                {"name":"filter(name)","in":"query","schema":{"type":"string"}},
                {"name":long,"in":"query","schema":{"type":"string"}}],
            "requestBody":{"content":{"application/json":{"schema":{"type":"object","properties":{
                "ok":{"type":"string"},"not ok":{"type":"string"}}}}}}}}}});
        let (schema, params, body, _) = build_tool(
            &doc,
            "post",
            "/a",
            &doc["paths"]["/a"]["post"],
            &[],
            &[],
            false,
        )
        .unwrap();
        let names: Vec<&String> = schema["properties"].as_object().unwrap().keys().collect();
        for n in &names {
            assert!(
                n.len() <= 64
                    && n.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
                "{n}"
            );
        }
        assert_eq!(names.len(), 4, "{names:?}");
        let mut wire: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
        wire.sort();
        assert_eq!(wire, ["filter(name)", "filter[name]", long.as_str()]);
        assert!(matches!(body, Body::Whole(_)));
    }
}
