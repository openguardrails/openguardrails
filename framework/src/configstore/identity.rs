//! Single sign-on configuration: one OpenID Connect provider per gateway.
//!
//! Sign-in applies the mapping rules (claims and groups to roles, teams,
//! business units and access profiles, see
//! `crate::configstore::identity_mapping`); a new user no rule assigns a role
//! gets `default_role_id` (or is refused). SCIM provisions users too.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{ConfigStore, Result};

pub const KIND_IDENTITY: &str = "identity_provider";
pub const KIND_SCIM_GROUP: &str = "scim_group";
const IDENTITY_ID: &str = "default";

pub const PROVIDERS: &[&str] = &[
    "okta", "entra", "keycloak", "zitadel", "google", "auth0", "generic",
];

/// One mapping rule: when `attribute` has `value`, grant the target.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub attribute: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub business_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_profile: Option<String>,
    /// `group`: match the user's SCIM groups instead of an attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute_type: Option<String>,
}

/// Provider settings (`scim_config.config` in Bifrost's config.json).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettings {
    #[serde(default)]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// Okta, Auth0 and generic OIDC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer_url: Option<String>,
    /// Entra.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    /// Entra: `commercial` (default), `gcc-high`, `dod`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<String>,
    /// Keycloak.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realm: Option<String>,
    /// Zitadel, Google, Auth0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<String>,
    /// Claim holding the user's groups (default `groups`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_ids_field: Option<String>,
    /// Claim holding role names (default `roles`), used when no role rules exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles_field: Option<String>,
    /// Claim holding the stable user id (default `sub`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id_field: Option<String>,
    #[serde(default)]
    pub attribute_role_mappings: Vec<Rule>,
    /// `highestPermissionCount` (default) or `order`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_resolution_strategy: Option<String>,
    #[serde(default)]
    pub attribute_team_mappings: Vec<Rule>,
    #[serde(default)]
    pub attribute_business_unit_mappings: Vec<Rule>,
    #[serde(default)]
    pub attribute_access_profile_mappings: Vec<Rule>,
    /// With SCIM on: `both` (default; sign-in claims and SCIM) or `scim`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims_sync_mode: Option<String>,
    /// `30m` by default, `5m`–`7d`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_session_duration: Option<String>,
    /// Claim name → `{attributeType: user|group, attributeValue}` for SCIM lookup.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub claim_scim_attributes: Map<String, Value>,
    /// Anything else a provider takes (kept and returned as sent).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The identity provider configuration (one per gateway).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct IdentityConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub config: ProviderSettings,
    /// Role for users who sign in for the first time when no mapping rule
    /// assigns one. `None` refuses unknown users.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_role_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_networks: Vec<Value>,
    /// Inbound SCIM 2.0 (`/scim/v2`).
    #[serde(default)]
    pub scim_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scim_token_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scim_token_prefix: Option<String>,
    #[serde(default)]
    pub updated_at: String,
}

impl IdentityConfig {
    /// Whether sign-in claims are ignored (SCIM is the only source).
    pub fn scim_only(&self) -> bool {
        self.scim_enabled && self.config.claims_sync_mode.as_deref() == Some("scim")
    }

    /// The OIDC issuer derived from the provider's settings.
    pub fn issuer(&self) -> Option<String> {
        let c = &self.config;
        let trim = |s: &str| s.trim_end_matches('/').to_string();
        match self.provider.as_str() {
            "entra" => {
                let host = match c.cloud.as_deref() {
                    Some("gcc-high") | Some("dod") => "login.microsoftonline.us",
                    _ => "login.microsoftonline.com",
                };
                c.tenant_id
                    .as_deref()
                    .map(|t| format!("https://{host}/{t}/v2.0"))
            }
            "keycloak" => match (c.server_url.as_deref(), c.realm.as_deref()) {
                (Some(s), Some(r)) => Some(format!("{}/realms/{r}", trim(s))),
                _ => None,
            },
            "zitadel" => c.domain.as_deref().map(|d| format!("https://{}", trim(d))),
            "google" => Some("https://accounts.google.com".into()),
            "auth0" => c
                .issuer_url
                .as_deref()
                .map(trim)
                .or_else(|| c.domain.as_deref().map(|d| format!("https://{}", trim(d))))
                .map(|i| format!("{i}/")),
            _ => c.issuer_url.as_deref().map(trim),
        }
    }

    pub fn audience(&self) -> String {
        self.config
            .audience
            .clone()
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| self.config.client_id.clone())
    }

    pub fn scopes(&self) -> String {
        self.config
            .scopes
            .clone()
            .unwrap_or_else(|| "openid profile email offline_access".into())
    }

    /// Keycloak puts roles and groups in the access token.
    pub fn reads_access_token(&self) -> bool {
        self.provider == "keycloak"
    }

    pub fn groups_claim(&self) -> &str {
        self.config.team_ids_field.as_deref().unwrap_or("groups")
    }

    /// Check the settings; `Err` names the first problem.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if !self.enabled && !self.scim_enabled {
            return Ok(());
        }
        if !PROVIDERS.contains(&self.provider.as_str()) {
            return Err(format!("provider must be one of {}", PROVIDERS.join(", ")));
        }
        let c = &self.config;
        if self.enabled && c.client_id.trim().is_empty() {
            return Err("clientId is required".into());
        }
        if let Some(s) = &c.server_url
            && s.contains("/realms/")
        {
            return Err("serverUrl must not include /realms/{realm}".into());
        }
        if self.enabled {
            let issuer = self
                .issuer()
                .ok_or_else(|| "the provider's issuer settings are incomplete".to_string())?;
            let local =
                issuer.starts_with("http://localhost") || issuer.starts_with("http://127.0.0.1");
            if !issuer.starts_with("https://") && !local {
                return Err("URL scheme must be https".into());
            }
        }
        if let Some(m) = &c.claims_sync_mode
            && !matches!(m.as_str(), "both" | "scim")
        {
            return Err("claimsSyncMode must be both or scim".into());
        }
        if let Some(s) = &c.role_resolution_strategy
            && !matches!(s.as_str(), "highestPermissionCount" | "order")
        {
            return Err("roleResolutionStrategy must be highestPermissionCount or order".into());
        }
        if let Some(d) = &c.min_session_duration {
            let mins =
                duration_minutes(d).ok_or("minSessionDuration must be like 30m, 8h or 1d")?;
            if !(5..=7 * 24 * 60).contains(&mins) {
                return Err("minSessionDuration must be between 5m and 7d".into());
            }
        }
        for (list, target) in [
            (&c.attribute_role_mappings, "role"),
            (&c.attribute_team_mappings, "team"),
            (&c.attribute_business_unit_mappings, "businessUnit"),
            (&c.attribute_access_profile_mappings, "accessProfile"),
        ] {
            for r in list {
                let has = match target {
                    "role" => r.role.is_some(),
                    "team" => r.team.is_some(),
                    "businessUnit" => r.business_unit.is_some(),
                    _ => r.access_profile.is_some(),
                };
                if r.attribute.trim().is_empty() || r.value.is_empty() || !has {
                    return Err(format!(
                        "every {target} rule needs attribute, value and {target}"
                    ));
                }
                if self.scim_enabled
                    && r.attribute_type.as_deref() != Some("group")
                    && !c.claim_scim_attributes.is_empty()
                    && !c.claim_scim_attributes.contains_key(&r.attribute)
                {
                    return Err(format!(
                        "attribute {} is not declared in claimScimAttributes",
                        r.attribute
                    ));
                }
            }
        }
        Ok(())
    }
}

/// `30m`, `8h`, `1d` in minutes.
pub fn duration_minutes(s: &str) -> Option<i64> {
    let (n, unit) = s.split_at(s.len().checked_sub(1)?);
    let n: i64 = n.parse().ok()?;
    Some(match unit {
        "m" => n,
        "h" => n * 60,
        "d" => n * 24 * 60,
        _ => return None,
    })
}

/// Merge newly sent attributes into the remembered ones: a sent attribute
/// replaces the old value (even when empty); an omitted one is kept.
pub fn remember(stored: &Map<String, Value>, sent: &Map<String, Value>) -> Map<String, Value> {
    let mut out = stored.clone();
    for (k, v) in sent {
        out.insert(k.clone(), v.clone());
    }
    out
}

impl ConfigStore {
    pub async fn identity_config(&self) -> Result<IdentityConfig> {
        Ok(self
            .doc_get(KIND_IDENTITY, IDENTITY_ID)
            .await?
            .unwrap_or_default())
    }

    pub async fn put_identity_config(&self, c: &IdentityConfig) -> Result<()> {
        self.doc_put(KIND_IDENTITY, IDENTITY_ID, &c.provider, c)
            .await
    }
}

/// Seed form: config.json `scim_config` (Bifrost's key) → [`IdentityConfig`].
pub fn from_config_json(v: &Value) -> Option<IdentityConfig> {
    let o = v.as_object()?;
    Some(IdentityConfig {
        enabled: o.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        provider: o
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into(),
        config: o
            .get("config")
            .cloned()
            .and_then(|c| serde_json::from_value(c).ok())
            .unwrap_or_default(),
        trusted_networks: o
            .get("trusted_networks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        scim_enabled: o
            .get("scim_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ..Default::default()
    })
}
