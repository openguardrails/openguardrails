//! Agent registration model (Bifrost `schemas.AgentRegistration`,
//! `agent.CreateRequest` / `UpdateRequest`, `schemas.UpstreamAuth`).
//!
//! JSON field names match Bifrost so the Console's agent pages and
//! `config.json` `agents` entries work unchanged.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use ogr_mcp::SecretVar;
use serde::{Deserialize, Serialize};
use url::Url;

/// Maximum number of additional credential origins per registration.
pub const MAX_CREDENTIAL_ORIGINS: usize = 32;

/// Upstream authentication type (Bifrost `MCPAuthType` subset).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthType {
    #[default]
    None,
    Headers,
    Oauth,
}

/// Shared OAuth 2.0 client-credentials grant.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OAuthConfig {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub discovery_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token_url: String,
    #[serde(default)]
    pub client_id: Option<SecretVar>,
    #[serde(default)]
    pub client_secret: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resource: String,
}

/// TLS settings for one upstream connection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TlsConfig {
    #[serde(default, skip_serializing_if = "is_false")]
    pub insecure_skip_verify: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert_pem: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert_pem: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key_pem: Option<SecretVar>,
}

/// Authentication and TLS for one upstream endpoint (card fetch or runtime).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpstreamAuth {
    #[serde(rename = "type", default)]
    pub kind: AuthType,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub security_schemes: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub advanced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsConfig>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Masked placeholder returned for every stored secret.
fn fully_redacted(s: &SecretVar) -> SecretVar {
    if s.is_reference() {
        SecretVar {
            value: String::new(),
            reference: s.reference.clone(),
        }
    } else if s.value.is_empty() {
        SecretVar::default()
    } else {
        SecretVar {
            value: "********".into(),
            reference: String::new(),
        }
    }
}

fn redact_opt(s: &Option<SecretVar>) -> Option<SecretVar> {
    s.as_ref().map(fully_redacted)
}

/// Keep the stored secret when the caller echoed back a masked placeholder.
fn restore(incoming: &mut Option<SecretVar>, stored: Option<&SecretVar>) {
    if let (Some(i), Some(s)) = (incoming.as_ref(), stored)
        && i.is_redacted()
    {
        *incoming = Some(s.clone());
    }
}

impl UpstreamAuth {
    /// Management-API projection: every secret fully masked.
    pub fn redacted(&self) -> Self {
        let mut c = self.clone();
        c.headers = self
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), fully_redacted(v)))
            .collect();
        if let Some(o) = c.oauth.as_mut() {
            o.client_id = redact_opt(&o.client_id);
            o.client_secret = redact_opt(&o.client_secret);
        }
        if let Some(t) = c.tls.as_mut() {
            t.ca_cert_pem = redact_opt(&t.ca_cert_pem);
            t.client_cert_pem = redact_opt(&t.client_cert_pem);
            t.client_key_pem = redact_opt(&t.client_key_pem);
        }
        c
    }

    /// Replace masked placeholders with the stored values (update semantics).
    pub fn restore_from(&mut self, stored: Option<&UpstreamAuth>) {
        let Some(stored) = stored else {
            return;
        };
        for (name, value) in self.headers.iter_mut() {
            if value.is_redacted()
                && let Some(s) = stored
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v)
            {
                *value = s.clone();
            }
        }
        if let (Some(o), Some(so)) = (self.oauth.as_mut(), stored.oauth.as_ref()) {
            restore(&mut o.client_id, so.client_id.as_ref());
            restore(&mut o.client_secret, so.client_secret.as_ref());
        }
        if let (Some(t), Some(st)) = (self.tls.as_mut(), stored.tls.as_ref()) {
            restore(&mut t.ca_cert_pem, st.ca_cert_pem.as_ref());
            restore(&mut t.client_cert_pem, st.client_cert_pem.as_ref());
            restore(&mut t.client_key_pem, st.client_key_pem.as_ref());
        }
    }

    /// Whether any credential uses an `env.` / `vault.` reference.
    pub fn uses_references(&self) -> bool {
        let refs = |s: &Option<SecretVar>| s.as_ref().is_some_and(SecretVar::is_reference);
        self.headers.values().any(SecretVar::is_reference)
            || self
                .oauth
                .as_ref()
                .is_some_and(|o| refs(&o.client_id) || refs(&o.client_secret))
            || self.tls.as_ref().is_some_and(|t| {
                refs(&t.ca_cert_pem) || refs(&t.client_cert_pem) || refs(&t.client_key_pem)
            })
    }

    pub fn validate(&self, what: &str) -> Result<(), String> {
        match self.kind {
            AuthType::None => {
                if !self.headers.is_empty() || self.oauth.is_some() {
                    return Err(format!(
                        "{what}: type \"none\" cannot carry headers or oauth settings"
                    ));
                }
            }
            AuthType::Headers => {
                if self.headers.is_empty() {
                    return Err(format!(
                        "{what}: headers authentication needs at least one header"
                    ));
                }
                for (name, value) in &self.headers {
                    if name.trim().is_empty()
                        || reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
                    {
                        return Err(format!("{what}: invalid header name {name:?}"));
                    }
                    if value.is_empty() {
                        return Err(format!("{what}: header {name:?} has no value"));
                    }
                }
            }
            AuthType::Oauth => {
                let Some(o) = &self.oauth else {
                    return Err(format!("{what}: oauth settings are required"));
                };
                if o.client_id.as_ref().is_none_or(SecretVar::is_empty)
                    || o.client_secret.as_ref().is_none_or(SecretVar::is_empty)
                {
                    return Err(format!(
                        "{what}: oauth client_id and client_secret are required"
                    ));
                }
                if o.token_url.is_empty() && o.discovery_url.is_empty() && o.provider_url.is_empty()
                {
                    return Err(format!(
                        "{what}: oauth needs token_url, discovery_url or provider_url"
                    ));
                }
                for u in [&o.token_url, &o.discovery_url, &o.provider_url] {
                    if !u.is_empty() {
                        validated_http_url(u).map_err(|e| format!("{what}: oauth {e}"))?;
                    }
                }
            }
        }
        if let Some(t) = &self.tls {
            let has_cert = t.client_cert_pem.as_ref().is_some_and(|s| !s.is_empty());
            let has_key = t.client_key_pem.as_ref().is_some_and(|s| !s.is_empty());
            if has_cert != has_key {
                return Err(format!(
                    "{what}: mTLS needs both client_cert_pem and client_key_pem"
                ));
            }
        }
        Ok(())
    }
}

/// Durable agent registration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentRegistration {
    pub name: String,
    pub agent_card_url: String,
    pub enabled: bool,
    #[serde(default)]
    pub allow_by_default: bool,
    #[serde(default)]
    pub forward_accepted_credential: bool,
    #[serde(default)]
    pub forward_accepted_credential_overrides_auth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_auth: Option<UpstreamAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_auth: Option<UpstreamAuth>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub virtual_key_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AgentRegistration {
    /// Management-API view (`AgentRegistrationView`): secrets fully masked.
    pub fn view(&self) -> serde_json::Value {
        let mut r = self.clone();
        r.created_by = None;
        r.discovery_auth = self.discovery_auth.as_ref().map(UpstreamAuth::redacted);
        r.runtime_auth = self.runtime_auth.as_ref().map(UpstreamAuth::redacted);
        serde_json::to_value(r).unwrap_or_default()
    }

    /// Whether `vk_id` is granted (explicitly or by `allow_by_default`).
    pub fn grants(&self, vk_id: &str) -> bool {
        self.allow_by_default || self.virtual_key_ids.iter().any(|v| v == vk_id)
    }
}

/// `POST /api/agents` body.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateRequest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub agent_card_url: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub allow_by_default: bool,
    #[serde(default)]
    pub forward_accepted_credential: bool,
    #[serde(default)]
    pub forward_accepted_credential_overrides_auth: bool,
    #[serde(default)]
    pub discovery_auth: Option<UpstreamAuth>,
    #[serde(default)]
    pub runtime_auth: Option<UpstreamAuth>,
    #[serde(default)]
    pub virtual_key_ids: Vec<String>,
    #[serde(default)]
    pub credential_origins: Vec<String>,
}

/// `PUT /api/agents/{name}` body: a full replacement. `agent_card_url` and
/// `enabled` are required so a partial body cannot silently clear settings.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateRequest {
    #[serde(default)]
    pub agent_card_url: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub allow_by_default: bool,
    #[serde(default)]
    pub forward_accepted_credential: bool,
    #[serde(default)]
    pub forward_accepted_credential_overrides_auth: bool,
    #[serde(default)]
    pub discovery_auth: Option<UpstreamAuth>,
    #[serde(default)]
    pub runtime_auth: Option<UpstreamAuth>,
    #[serde(default)]
    pub virtual_key_ids: Vec<String>,
    #[serde(default)]
    pub credential_origins: Vec<String>,
}

/// `POST /api/agents/inspect` body.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct InspectRequest {
    #[serde(default)]
    pub agent_card_url: String,
    #[serde(default)]
    pub discovery_auth: Option<UpstreamAuth>,
}

/// Registration names become URL path segments (and gRPC DNS labels in Bifrost):
/// lowercase letters, digits and single hyphens.
pub fn validate_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 255
        && name.split('-').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid agent name {name:?}: use lowercase letters, digits and single hyphens"
        ))
    }
}

/// Absolute `http`/`https` URL without embedded credentials.
pub fn validated_http_url(raw: &str) -> Result<Url, String> {
    let u = Url::parse(raw).map_err(|e| format!("invalid URL {raw:?}: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none_or(str::is_empty) {
        return Err(format!("URL {raw:?} must be an absolute http or https URL"));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(format!("URL {raw:?} must not embed credentials"));
    }
    Ok(u)
}

/// `scheme://host[:port]` with default ports elided.
pub fn origin_of(u: &Url) -> String {
    let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
    match u.port() {
        Some(p) => format!("{}://{host}:{p}", u.scheme()),
        None => format!("{}://{host}", u.scheme()),
    }
}

/// Validate and normalize credential origins (`https://host[:port]`, no path).
pub fn normalize_origins(origins: &[String]) -> Result<Vec<String>, String> {
    if origins.len() > MAX_CREDENTIAL_ORIGINS {
        return Err(format!(
            "at most {MAX_CREDENTIAL_ORIGINS} credential origins are allowed"
        ));
    }
    let mut out: Vec<String> = Vec::new();
    for raw in origins {
        let raw = raw.trim();
        let u = validated_http_url(raw).map_err(|e| format!("credential origin: {e}"))?;
        if !(u.path().is_empty() || u.path() == "/")
            || u.query().is_some()
            || u.fragment().is_some()
        {
            return Err(format!(
                "credential origin {raw:?} must not include a path, query or fragment"
            ));
        }
        let o = origin_of(&u);
        if !out.contains(&o) {
            out.push(o);
        }
    }
    Ok(out)
}

/// Shared validation for create/update.
pub fn validate_common(
    agent_card_url: &str,
    discovery: Option<&UpstreamAuth>,
    runtime: Option<&UpstreamAuth>,
) -> Result<(), String> {
    validated_http_url(agent_card_url).map_err(|e| format!("agent_card_url: {e}"))?;
    if let Some(a) = discovery {
        a.validate("discovery_auth")?;
    }
    if let Some(a) = runtime {
        a.validate("runtime_auth")?;
    }
    Ok(())
}

impl CreateRequest {
    /// Validate and build the registration (no network access).
    pub fn into_registration(self) -> Result<AgentRegistration, String> {
        validate_name(&self.name)?;
        validate_common(
            &self.agent_card_url,
            self.discovery_auth.as_ref(),
            self.runtime_auth.as_ref(),
        )?;
        let now = Utc::now();
        Ok(AgentRegistration {
            name: self.name,
            agent_card_url: self.agent_card_url.trim().to_string(),
            enabled: self.enabled.unwrap_or(true),
            allow_by_default: self.allow_by_default,
            forward_accepted_credential: self.forward_accepted_credential,
            forward_accepted_credential_overrides_auth: self
                .forward_accepted_credential_overrides_auth,
            discovery_auth: self.discovery_auth,
            runtime_auth: self.runtime_auth,
            credential_origins: normalize_origins(&self.credential_origins)?,
            virtual_key_ids: dedup(self.virtual_key_ids),
            created_by: None,
            created_at: now,
            updated_at: now,
        })
    }
}

impl UpdateRequest {
    /// Apply a full replacement onto `stored` (masked secrets keep their stored value).
    pub fn apply(self, stored: &AgentRegistration) -> Result<AgentRegistration, String> {
        let Some(url) = self.agent_card_url else {
            return Err("agent_card_url is required".into());
        };
        let Some(enabled) = self.enabled else {
            return Err("enabled is required".into());
        };
        let mut discovery = self.discovery_auth;
        if let Some(d) = discovery.as_mut() {
            d.restore_from(stored.discovery_auth.as_ref());
        }
        let mut runtime = self.runtime_auth;
        if let Some(r) = runtime.as_mut() {
            r.restore_from(stored.runtime_auth.as_ref());
        }
        validate_common(&url, discovery.as_ref(), runtime.as_ref())?;
        Ok(AgentRegistration {
            name: stored.name.clone(),
            agent_card_url: url.trim().to_string(),
            enabled,
            allow_by_default: self.allow_by_default,
            forward_accepted_credential: self.forward_accepted_credential,
            forward_accepted_credential_overrides_auth: self
                .forward_accepted_credential_overrides_auth,
            discovery_auth: discovery,
            runtime_auth: runtime,
            credential_origins: normalize_origins(&self.credential_origins)?,
            virtual_key_ids: dedup(self.virtual_key_ids),
            created_by: stored.created_by.clone(),
            created_at: stored.created_at,
            updated_at: Utc::now(),
        })
    }
}

fn dedup(ids: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim().to_string();
        if !id.is_empty() && !out.contains(&id) {
            out.push(id);
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names() {
        assert!(validate_name("library-research").is_ok());
        assert!(validate_name("a1").is_ok());
        for bad in ["", "Lib", "a--b", "-a", "a-", "a_b", "a b"] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn origins() {
        let o = normalize_origins(&[
            "https://research.internal:9000".into(),
            "https://Example.com:443/".into(),
            "https://research.internal:9000".into(),
        ])
        .unwrap();
        assert_eq!(o, ["https://research.internal:9000", "https://example.com"]);
        assert!(normalize_origins(&["https://x.com/path".into()]).is_err());
        assert!(normalize_origins(&["ftp://x.com".into()]).is_err());
    }

    #[test]
    fn create_update_redaction_roundtrip() {
        let req: CreateRequest = serde_json::from_value(json!({
            "name": "research",
            "agent_card_url": "https://r.example/.well-known/agent-card.json",
            "allow_by_default": false,
            "forward_accepted_credential": true,
            "forward_accepted_credential_overrides_auth": false,
            "virtual_key_ids": ["vk2", "vk1", "vk1"],
            "runtime_auth": {"type": "headers", "headers": {"Authorization": {"value": "Bearer secret-token", "type": "plain_text"}}}
        }))
        .unwrap();
        let reg = req.into_registration().unwrap();
        assert!(reg.enabled);
        assert_eq!(reg.virtual_key_ids, ["vk1", "vk2"]);
        let view = reg.view();
        assert_eq!(
            view["runtime_auth"]["headers"]["Authorization"]["value"],
            "********"
        );
        assert_eq!(view["runtime_auth"]["type"], "headers");
        assert!(view["created_at"].as_str().unwrap().contains('T'));

        // Echoing the masked view back keeps the stored secret.
        let mut body = view.clone();
        body["allow_by_default"] = json!(true);
        let upd: UpdateRequest = serde_json::from_value(body).unwrap();
        let next = upd.apply(&reg).unwrap();
        assert!(next.allow_by_default);
        assert_eq!(
            next.runtime_auth.unwrap().headers["Authorization"].resolve(),
            "Bearer secret-token"
        );

        let partial: UpdateRequest = serde_json::from_value(json!({"enabled": true})).unwrap();
        assert!(partial.apply(&reg).is_err());
    }

    #[test]
    fn auth_validation() {
        let a: UpstreamAuth = serde_json::from_value(json!({"type": "headers"})).unwrap();
        assert!(a.validate("x").is_err());
        let a: UpstreamAuth = serde_json::from_value(
            json!({"type": "oauth", "oauth": {"client_id": "a", "client_secret": "b"}}),
        )
        .unwrap();
        assert!(a.validate("x").is_err());
        let a: UpstreamAuth = serde_json::from_value(
            json!({"type": "oauth", "oauth": {"client_id": "a", "client_secret": "b", "token_url": "https://auth/t"}}),
        )
        .unwrap();
        assert!(a.validate("x").is_ok());
        let a: UpstreamAuth =
            serde_json::from_value(json!({"type": "none", "advanced": true})).unwrap();
        assert!(a.validate("x").is_ok());
        assert!(!a.uses_references());
    }
}
