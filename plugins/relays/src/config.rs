//! Relay configuration (Bifrost `core/schemas/relay.go`): types, validation,
//! redaction for API reads and merging of redacted placeholders on update.
//!
//! Secrets are held in their raw stored form (a literal, `env.VAR` or
//! `vault.path`, see [`ogr_framework::configstore::secret`]). The API accepts a
//! plain string or a SecretVar object and answers with the redacted object.

use std::collections::BTreeMap;

use ogr_framework::configstore::secret;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

use crate::bodyoverrides::BodyOverrides;
use crate::glob;

/// A secret in its raw stored form.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Secret(pub String);

impl Secret {
    /// Resolved value (`env.VAR` → `$VAR`).
    pub fn value(&self) -> String {
        secret::resolve(&self.0)
    }
    pub fn is_set(&self) -> bool {
        !self.0.trim().is_empty()
    }
    pub fn is_ref(&self) -> bool {
        secret::is_ref(&self.0)
    }
    /// A masked value sent back by a client, meaning "keep what is stored".
    pub fn is_placeholder(&self) -> bool {
        secret::is_redacted(&self.0)
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Ok(Secret(secret::to_raw(&v)))
    }
}

pub const AUTH_TYPES: &[&str] = &["bearer", "header", "query", "basic", "aws_sigv4", "none"];
pub const ROUTE_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"];

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECONDS: u64 = 60;
pub const DEFAULT_MAX_CONNS_PER_HOST: usize = 5000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayAuthConfig {
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub header_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub query_param: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value_prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws: Option<RelayAwsAuthConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayAwsAuthConfig {
    #[serde(default)]
    pub service: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayUsageConfig {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model_source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input_tokens_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_tokens_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub total_tokens_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cost_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_request: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub units_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub units_source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub units_measure: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_unit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units_block_size: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units_minimum: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayStreamingConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayRouteConfig {
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub path: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RelayUsageConfig>,
    /// JSON fields forced into the request body (dotted path → value), over the relay's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub body_overrides: BTreeMap<String, Value>,
    /// `false` leaves the relay's `body_overrides` out of this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_body_overrides: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayCredential {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws: Option<RelayAwsCredential>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayAwsCredential {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_key: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_arn: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<Secret>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayNetworkConfig {
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub timeout_seconds: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub stream_idle_timeout_in_seconds: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub max_conns_per_host: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub insecure_skip_verify: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ca_cert_pem: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayProxyConfig {
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert_pem: Option<Secret>,
}

/// One relay (Bifrost `RelayConfig`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub auth: RelayAuthConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<RelayCredential>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<RelayNetworkConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_config: Option<RelayProxyConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RelayUsageConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<RelayStreamingConfig>,
    /// JSON fields forced into every request body (dotted path → value).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub body_overrides: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RelayRouteConfig>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_route_check: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ignore_upstream_cost: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// `^[A-Za-z0-9._-]{1,64}$`, and not `.` or `..`.
pub fn valid_relay_name(name: &str) -> bool {
    name != "."
        && name != ".."
        && (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// RFC 7230 token characters.
pub fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Headers that carry credentials: their values are always masked.
pub fn is_credential_header(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    matches!(
        n.as_str(),
        "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "api-key"
            | "x-goog-api-key"
            | "cookie"
            | "set-cookie"
            | "ocp-apim-subscription-key"
            | "subscription-key"
            | "x-functions-key"
            | "x-auth-token"
            | "x-access-token"
    ) || n.contains("secret")
        || n.contains("password")
        || n.ends_with("-token")
        || n.ends_with("-key")
}

impl RelayConfig {
    /// `auth.type`, defaulting to `bearer`.
    pub fn auth_type(&self) -> &str {
        if self.auth.kind.is_empty() {
            "bearer"
        } else {
            &self.auth.kind
        }
    }

    pub fn credential_value(&self) -> String {
        self.credential
            .as_ref()
            .and_then(|c| c.value.as_ref())
            .map(Secret::value)
            .unwrap_or_default()
    }

    /// Full validation of a relay to be stored (Bifrost `ValidateEndpoint`).
    pub fn validate_endpoint(&self) -> Result<(), String> {
        if !valid_relay_name(&self.name) {
            return Err(format!(
                "name {:?} must match [A-Za-z0-9._-]{{1,64}}",
                self.name
            ));
        }
        let base = url::Url::parse(self.base_url.trim()).ok().filter(|u| {
            matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
        });
        let Some(base) = base else {
            return Err(format!(
                "base_url {:?} must be an absolute http(s) URL",
                self.base_url
            ));
        };
        if base.query().is_some()
            || base.fragment().is_some()
            || !base.username().is_empty()
            || base.password().is_some()
        {
            return Err("base_url must not carry a query, fragment or user info".into());
        }
        let mut seen = std::collections::HashSet::new();
        for name in self.extra_headers.keys() {
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(format!("extra_headers names {name:?} under two spellings"));
            }
            if !valid_header_name(name) {
                return Err(format!(
                    "extra_headers: {name:?} is not a valid header name"
                ));
            }
        }
        match self.auth_type() {
            "none" => {}
            "aws_sigv4" => {
                let region = self
                    .credential
                    .as_ref()
                    .and_then(|c| c.aws.as_ref())
                    .and_then(|a| a.region.as_ref());
                if region.is_none_or(|r| r.value().trim().is_empty() && !r.is_ref()) {
                    return Err("credential.aws.region is required for auth.type aws_sigv4".into());
                }
            }
            t => {
                let v = self.credential.as_ref().and_then(|c| c.value.as_ref());
                if v.is_none_or(|v| v.0.trim().is_empty()) {
                    return Err(format!("credential.value is required for auth.type {t}"));
                }
            }
        }
        if let Some(n) = &self.network
            && (n.timeout_seconds < 0
                || n.stream_idle_timeout_in_seconds < 0
                || n.max_conns_per_host < 0)
        {
            return Err("network: timeouts and max_conns_per_host must not be negative".into());
        }
        if let Some(p) = &self.proxy_config {
            match p.kind.as_str() {
                "" | "none" | "environment" => {}
                "http" => {
                    if p.url.as_ref().is_none_or(|u| !u.is_set()) {
                        return Err("proxy_config.url is required for an http proxy".into());
                    }
                }
                "socks5" => {
                    return Err(
                        "proxy_config.type socks5 is not supported yet; use http or environment"
                            .into(),
                    );
                }
                other => return Err(format!("proxy_config.type: unsupported value {other:?}")),
            }
        }
        self.validate()
    }

    /// Validation shared with the usage preview (Bifrost `Validate`).
    pub fn validate(&self) -> Result<(), String> {
        let a = &self.auth;
        if !a.kind.is_empty() {
            if !AUTH_TYPES.contains(&a.kind.as_str()) {
                return Err(format!("auth.type: unsupported value {:?}", a.kind));
            }
            match a.kind.as_str() {
                "header" => {
                    if a.header_name.trim().is_empty() {
                        return Err("auth.header_name is required for auth.type header".into());
                    }
                    if !valid_header_name(&a.header_name) {
                        return Err(format!(
                            "auth.header_name {:?} is not a valid header name",
                            a.header_name
                        ));
                    }
                }
                "query" => {
                    if a.query_param.trim().is_empty() {
                        return Err("auth.query_param is required for auth.type query".into());
                    }
                }
                "aws_sigv4" => {
                    let svc = a.aws.as_ref().map(|x| x.service.trim()).unwrap_or("");
                    if svc.is_empty() {
                        return Err("auth.aws.service is required for auth.type aws_sigv4".into());
                    }
                    if !svc
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    {
                        return Err(format!("auth.aws.service {svc:?} must match [a-z0-9-]+"));
                    }
                }
                _ => {}
            }
        }
        validate_usage(self.usage.as_ref(), "usage", None)?;
        BodyOverrides::compile(&self.body_overrides).map_err(|e| format!("body_overrides: {e}"))?;
        if let Some(s) = &self.streaming {
            for (i, g) in s.paths.iter().enumerate() {
                glob::validate_route_glob(g).map_err(|e| format!("streaming.paths[{i}]: {e}"))?;
            }
        }
        for (i, r) in self.routes.iter().enumerate() {
            if !ROUTE_METHODS.contains(&r.method.to_ascii_uppercase().as_str()) {
                return Err(format!("routes[{i}]: unsupported method {:?}", r.method));
            }
            glob::validate_route_glob(&r.path).map_err(|e| format!("routes[{i}]: {e}"))?;
            let mut seen = std::collections::HashSet::new();
            for (name, g) in &r.headers {
                if !valid_header_name(name) {
                    return Err(format!(
                        "routes[{i}].headers: {name:?} is not a valid header name"
                    ));
                }
                if !seen.insert(name.to_ascii_lowercase()) {
                    return Err(format!(
                        "routes[{i}].headers: {name:?} duplicates a header name that differs only by case"
                    ));
                }
                if g.trim().is_empty() {
                    return Err(format!(
                        "routes[{i}].headers[{name}]: a value glob is required"
                    ));
                }
                glob::validate_pattern(g)
                    .map_err(|e| format!("routes[{i}].headers[{name}]: {e}"))?;
            }
            validate_usage(
                r.usage.as_ref(),
                &format!("routes[{i}].usage"),
                self.usage.as_ref(),
            )?;
            BodyOverrides::for_route(
                &self.body_overrides,
                &r.body_overrides,
                r.inherit_body_overrides != Some(false),
            )
            .map_err(|e| format!("routes[{i}].body_overrides: {e}"))?;
        }
        Ok(())
    }

    /// The config as the API shows it: secrets redacted, plus `url`.
    pub fn to_api(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        let red = |s: &Secret| secret::redacted_json(&s.0);
        let plain = |s: &Secret| secret::redacted_if_secret_json(&s.0);
        if let Some(c) = &self.credential {
            let mut cj = serde_json::Map::new();
            if let Some(val) = &c.value {
                cj.insert("value".into(), red(val));
            }
            if let Some(a) = &c.aws {
                let mut aj = serde_json::Map::new();
                let mut put = |k: &str, s: &Option<Secret>, redact: bool| {
                    if let Some(s) = s {
                        aj.insert(k.into(), if redact { red(s) } else { plain(s) });
                    }
                };
                put("access_key", &a.access_key, true);
                put("secret_key", &a.secret_key, true);
                put("session_token", &a.session_token, true);
                put("region", &a.region, false);
                put("role_arn", &a.role_arn, false);
                put("external_id", &a.external_id, true);
                put("session_name", &a.session_name, false);
                cj.insert("aws".into(), Value::Object(aj));
            }
            v["credential"] = Value::Object(cj);
        }
        if !self.extra_headers.is_empty() {
            let h: serde_json::Map<String, Value> = self
                .extra_headers
                .iter()
                .map(|(k, s)| {
                    let j = if is_credential_header(k) {
                        red(s)
                    } else {
                        plain(s)
                    };
                    (k.clone(), j)
                })
                .collect();
            v["extra_headers"] = Value::Object(h);
        }
        if let Some(p) = &self.proxy_config {
            let mut pj = json!({ "type": p.kind });
            if let Some(u) = &p.url {
                pj["url"] = plain(u);
            }
            if let Some(u) = &p.username {
                pj["username"] = plain(u);
            }
            if let Some(u) = &p.password {
                pj["password"] = red(u);
            }
            if let Some(u) = &p.ca_cert_pem {
                pj["ca_cert_pem"] = plain(u);
            }
            v["proxy_config"] = pj;
        }
        if v.get("auth")
            .and_then(|a| a.get("type"))
            .and_then(Value::as_str)
            == Some("")
        {
            v["auth"]["type"] = json!("bearer");
        }
        v["url"] = json!(format!("/relay/{}", self.name));
        v
    }

    /// Replace masked placeholders the client echoed back with the stored secrets
    /// (Bifrost `MergeRedacted`).
    pub fn merge_redacted(&mut self, stored: &RelayConfig) {
        fn keep(inc: &mut Option<Secret>, old: &Option<Secret>) {
            if inc.as_ref().is_some_and(Secret::is_placeholder)
                && let Some(o) = old
            {
                *inc = Some(o.clone());
            }
        }
        if let (Some(c), Some(o)) = (&mut self.credential, &stored.credential) {
            keep(&mut c.value, &o.value);
            if let (Some(a), Some(oa)) = (&mut c.aws, &o.aws) {
                keep(&mut a.access_key, &oa.access_key);
                keep(&mut a.secret_key, &oa.secret_key);
                keep(&mut a.session_token, &oa.session_token);
                keep(&mut a.external_id, &oa.external_id);
                keep(&mut a.region, &oa.region);
                keep(&mut a.role_arn, &oa.role_arn);
                keep(&mut a.session_name, &oa.session_name);
            }
        }
        for (name, v) in self.extra_headers.iter_mut() {
            if v.is_placeholder()
                && let Some(old) = stored.extra_headers.get(name)
            {
                *v = old.clone();
            }
        }
        if let (Some(p), Some(o)) = (&mut self.proxy_config, &stored.proxy_config) {
            keep(&mut p.url, &o.url);
            keep(&mut p.username, &o.username);
            keep(&mut p.password, &o.password);
            keep(&mut p.ca_cert_pem, &o.ca_cert_pem);
        }
    }

    /// Fields whose change points the relay's credential somewhere new or
    /// references a new secret (Bifrost `relayDialChanges`). Such changes need
    /// an authenticated admin.
    pub fn dial_changes(old: Option<&RelayConfig>, next: &RelayConfig) -> Vec<String> {
        let empty = RelayConfig::default();
        let old = old.unwrap_or(&empty);
        let mut out = Vec::new();
        if !next.base_url.is_empty() && next.base_url != old.base_url {
            out.push("base_url".to_string());
        }
        let on = old.network.clone().unwrap_or_default();
        let nn = next.network.clone().unwrap_or_default();
        if nn.insecure_skip_verify && !on.insecure_skip_verify {
            out.push("network.insecure_skip_verify".into());
        }
        if !nn.ca_cert_pem.is_empty() && nn.ca_cert_pem != on.ca_cert_pem {
            out.push("network.ca_cert_pem".into());
        }
        let op = old.proxy_config.clone().unwrap_or_default();
        let np = next.proxy_config.clone().unwrap_or_default();
        let widened = |o: &Option<Secret>, n: &Option<Secret>| {
            n.as_ref().is_some_and(Secret::is_set) && n != o
        };
        if widened(&op.url, &np.url) {
            out.push("proxy_config.url".into());
        }
        if widened(&op.ca_cert_pem, &np.ca_cert_pem) {
            out.push("proxy_config.ca_cert_pem".into());
        }
        let mut reference = |path: &str, o: Option<&Secret>, n: Option<&Secret>| {
            if n.is_some_and(Secret::is_ref) && n != o {
                out.push(path.to_string());
            }
        };
        reference(
            "proxy_config.username",
            op.username.as_ref(),
            np.username.as_ref(),
        );
        reference(
            "proxy_config.password",
            op.password.as_ref(),
            np.password.as_ref(),
        );
        let oc = old.credential.clone().unwrap_or_default();
        let nc = next.credential.clone().unwrap_or_default();
        reference("credential.value", oc.value.as_ref(), nc.value.as_ref());
        let oa = oc.aws.clone().unwrap_or_default();
        let na = nc.aws.clone().unwrap_or_default();
        reference(
            "credential.aws.access_key",
            oa.access_key.as_ref(),
            na.access_key.as_ref(),
        );
        reference(
            "credential.aws.secret_key",
            oa.secret_key.as_ref(),
            na.secret_key.as_ref(),
        );
        reference(
            "credential.aws.session_token",
            oa.session_token.as_ref(),
            na.session_token.as_ref(),
        );
        reference(
            "credential.aws.region",
            oa.region.as_ref(),
            na.region.as_ref(),
        );
        reference(
            "credential.aws.role_arn",
            oa.role_arn.as_ref(),
            na.role_arn.as_ref(),
        );
        reference(
            "credential.aws.external_id",
            oa.external_id.as_ref(),
            na.external_id.as_ref(),
        );
        reference(
            "credential.aws.session_name",
            oa.session_name.as_ref(),
            na.session_name.as_ref(),
        );
        for (name, v) in &next.extra_headers {
            reference(
                &format!("extra_headers.{name}"),
                old.extra_headers.get(name),
                Some(v),
            );
        }
        out.sort();
        out
    }
}

fn validate_usage(
    u: Option<&RelayUsageConfig>,
    field: &str,
    base: Option<&RelayUsageConfig>,
) -> Result<(), String> {
    let Some(u) = u else { return Ok(()) };
    let neg = |x: Option<f64>| x.is_some_and(|v| v < 0.0 || !v.is_finite());
    if neg(u.cost_per_request) {
        return Err(format!("{field}.cost_per_request must not be negative"));
    }
    if neg(u.cost_per_unit) {
        return Err(format!("{field}.cost_per_unit must not be negative"));
    }
    if u.units_block_size
        .is_some_and(|v| v <= 0.0 || !v.is_finite())
    {
        return Err(format!("{field}.units_block_size must be above zero"));
    }
    if neg(u.units_minimum) {
        return Err(format!("{field}.units_minimum must not be negative"));
    }
    if !matches!(u.model_source.as_str(), "" | "body" | "query") {
        return Err(format!(
            "{field}.model_source: unsupported value {:?}",
            u.model_source
        ));
    }
    if !matches!(u.units_source.as_str(), "" | "response" | "request") {
        return Err(format!(
            "{field}.units_source: unsupported value {:?}",
            u.units_source
        ));
    }
    if !matches!(
        u.units_measure.as_str(),
        "" | "value" | "chars" | "body_bytes" | "body_chars"
    ) {
        return Err(format!(
            "{field}.units_measure: unsupported value {:?}",
            u.units_measure
        ));
    }
    let mut units_path = u.units_path.as_str();
    let mut measure = u.units_measure.as_str();
    let mut rate = u.cost_per_unit;
    if let Some(b) = base {
        if units_path.is_empty() {
            units_path = &b.units_path;
        }
        if measure.is_empty() {
            measure = &b.units_measure;
        }
        if rate.is_none() {
            rate = b.cost_per_unit;
        }
    }
    let whole_body = matches!(measure, "body_bytes" | "body_chars");
    if rate.is_some_and(|r| r > 0.0) && !whole_body && units_path.is_empty() {
        return Err(format!(
            "{field}.units_path is required with cost_per_unit unless units_measure is body_bytes or body_chars"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> RelayConfig {
        serde_json::from_value(json!({
            "name": "web-search",
            "base_url": "https://api.example.com",
            "auth": {"type": "bearer"},
            "credential": {"value": "sk-1234567890abcdef"},
        }))
        .unwrap()
    }

    #[test]
    fn names() {
        assert!(valid_relay_name("web-search.v2_x"));
        assert!(!valid_relay_name(".."));
        assert!(!valid_relay_name("a/b"));
        assert!(!valid_relay_name(&"a".repeat(65)));
    }

    #[test]
    fn validation() {
        assert!(base().validate_endpoint().is_ok());
        let mut c = base();
        c.base_url = "https://api.example.com?x=1".into();
        assert!(c.validate_endpoint().is_err());
        let mut c = base();
        c.credential = None;
        assert!(
            c.validate_endpoint()
                .unwrap_err()
                .contains("credential.value is required")
        );
        let mut c = base();
        c.auth.kind = "header".into();
        assert!(c.validate_endpoint().unwrap_err().contains("header_name"));
        let mut c = base();
        c.usage = Some(RelayUsageConfig {
            cost_per_unit: Some(0.1),
            ..Default::default()
        });
        assert!(c.validate_endpoint().unwrap_err().contains("units_path"));
        let mut c = base();
        c.routes.push(RelayRouteConfig {
            method: "GET".into(),
            path: "/a/**/b/**".into(),
            ..Default::default()
        });
        assert!(c.validate_endpoint().unwrap_err().contains("**"));
        let mut c = base();
        c.extra_headers.insert("X-Team".into(), Secret("a".into()));
        c.extra_headers.insert("x-team".into(), Secret("b".into()));
        assert!(c.validate_endpoint().unwrap_err().contains("two spellings"));
    }

    #[test]
    fn redaction_roundtrip() {
        let c = base();
        let api = c.to_api();
        assert_eq!(api["url"], "/relay/web-search");
        let masked = api["credential"]["value"]["value"].as_str().unwrap();
        assert!(masked.contains("****"));
        let mut incoming: RelayConfig = serde_json::from_value(api).unwrap();
        incoming.merge_redacted(&c);
        assert_eq!(incoming.credential_value(), "sk-1234567890abcdef");
    }

    #[test]
    fn dial_changes_on_create() {
        let c = base();
        assert_eq!(RelayConfig::dial_changes(None, &c), vec!["base_url"]);
        assert!(RelayConfig::dial_changes(Some(&c), &c).is_empty());
        let mut n = c.clone();
        n.credential = Some(RelayCredential {
            value: Some(Secret("env.OTHER".into())),
            aws: None,
        });
        assert_eq!(
            RelayConfig::dial_changes(Some(&c), &n),
            vec!["credential.value"]
        );
    }
}
