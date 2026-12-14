//! Organization entities (Bifrost Enterprise governance): users, business
//! units, roles, access profiles and their holders' copies, personal API keys
//! and audit events. Stored as `governance_docs` like the rest of governance.
//!
//! See `docs/design/governance.md` for the model and the enforcement rules.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::governance::{GovernanceData, VkProviderConfig};
use super::{ConfigStore, Result};

pub const KIND_USER: &str = "user";
pub const KIND_BUSINESS_UNIT: &str = "business_unit";
pub const KIND_ROLE: &str = "role";
pub const KIND_ACCESS_PROFILE: &str = "access_profile";
pub const KIND_PROFILE_COPY: &str = "profile_copy";
pub const KIND_API_KEY: &str = "api_key";
pub const KIND_AUDIT: &str = "audit";

fn is_false(b: &bool) -> bool {
    !*b
}
fn default_true() -> bool {
    true
}

/// How a membership, profile or user came to be: by an admin, or from the
/// identity provider (sign-in claims, a SCIM attribute, a SCIM group).
pub mod source {
    pub const MANUAL: &str = "manual";
    pub const ROLE: &str = "role";
    pub const MAPPING: &str = "mapping";
    pub const CLAIMS: &str = "claims";
    pub const SCIM: &str = "scim";
    pub const SCIM_GROUP: &str = "scim_group";

    /// Whether a source belongs to the identity provider (shown as "Synced").
    pub fn is_synced(s: &str) -> bool {
        matches!(s, CLAIMS | SCIM | SCIM_GROUP | MAPPING)
    }
}

/// A user's membership of a team or business unit.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Membership {
    pub id: String,
    #[serde(default = "manual")]
    pub source: String,
    #[serde(default)]
    pub created_at: String,
}

fn manual() -> String {
    source::MANUAL.into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct User {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Lowercased; unique among users.
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_id: Option<String>,
    /// bcrypt hash for local (password) sign-in. Never returned by the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<String>,
    /// `manual` (created by an admin), `oidc` (first sign-in) or `scim`.
    #[serde(default = "manual")]
    pub source: String,
    #[serde(default = "default_true")]
    pub active: bool,
    /// Service accounts are never removed by identity sync.
    #[serde(default, skip_serializing_if = "is_false")]
    pub service_account: bool,
    /// Subject at the identity provider (`sub`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Last attribute values the identity provider sent (remembered claims).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub attributes: Map<String, Value>,
    /// SCIM groups (display names) the user was last pushed into.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scim_groups: Vec<String>,
    #[serde(default)]
    pub teams: Vec<Membership>,
    #[serde(default)]
    pub business_units: Vec<Membership>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_login_at: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl User {
    pub fn team_ids(&self) -> impl Iterator<Item = &str> {
        self.teams.iter().map(|m| m.id.as_str())
    }
    pub fn business_unit_ids(&self) -> impl Iterator<Item = &str> {
        self.business_units.iter().map(|m| m.id.as_str())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BusinessUnit {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub customer_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub calendar_aligned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Permission {
    pub resource: String,
    pub operation: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Role {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_system_role: bool,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    /// Data access scope (`own-data` … `all-data`).
    #[serde(default = "all_data")]
    pub dac: String,
    /// Per-resource scope overrides.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub entity_dac: Map<String, Value>,
    /// Profiles every holder of the role gets (source `role`).
    #[serde(default)]
    pub access_profile_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn all_data() -> String {
    "all-data".into()
}

impl Role {
    pub fn allows(&self, resource: &str, operation: &str) -> bool {
        self.permissions
            .iter()
            .any(|p| p.resource == resource && p.operation == operation)
    }
}

/// A budget line of an access profile (template or copy).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProfileBudgetLine {
    #[serde(default)]
    pub id: String,
    pub max_limit: f64,
    pub reset_duration: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_config: Option<Value>,
}

/// A rate limit of an access profile (template or copy).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProfileRateLimit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_max_limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_reset_duration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_max_limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_reset_duration: Option<String>,
}

impl ProfileRateLimit {
    pub fn is_empty(&self) -> bool {
        self.token_max_limit.is_none() && self.request_max_limit.is_none()
    }
}

/// Per-model budget under a provider of an access profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProfileModelBudget {
    pub model: String,
    #[serde(default)]
    pub budgets: Vec<ProfileBudgetLine>,
}

/// One provider an access profile allows.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProfileProviderConfig {
    pub provider_name: String,
    #[serde(default)]
    pub all_models_allowed: bool,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    /// Wins over `allowed_models`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blacklisted_models: Vec<String>,
    #[serde(default)]
    pub budgets: Vec<ProfileBudgetLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<ProfileRateLimit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_budgets: Vec<ProfileModelBudget>,
}

impl ProfileProviderConfig {
    pub fn allows_model(&self, model: &str) -> bool {
        self.as_vk_provider_config().allows_model(model)
    }

    /// The equivalent virtual-key provider policy (for model checks that see
    /// through key aliases).
    pub fn as_vk_provider_config(&self) -> VkProviderConfig {
        VkProviderConfig {
            id: 0,
            virtual_key_id: String::new(),
            provider: self.provider_name.clone(),
            weight: None,
            allowed_models: if self.all_models_allowed {
                vec!["*".into()]
            } else {
                self.allowed_models.clone()
            },
            blacklisted_models: self.blacklisted_models.clone(),
            key_ids: vec!["*".into()],
            rate_limit_id: None,
        }
    }
}

/// The policy an access profile carries (shared by templates and copies).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProfilePolicy {
    /// Every configured provider (including ones added later), all models;
    /// explicit `provider_configs` entries still narrow their provider.
    #[serde(default)]
    pub allow_all_providers: bool,
    #[serde(default)]
    pub provider_configs: Vec<ProfileProviderConfig>,
    #[serde(default)]
    pub budgets: Vec<ProfileBudgetLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<ProfileRateLimit>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub calendar_aligned: bool,
    /// `[{mcp_client_id|mcp_client_name, tools_to_execute}]` (`["*"]` = all tools).
    #[serde(default)]
    pub mcp_configs: Vec<Value>,
    /// `[{virtual_mcp_id|virtual_mcp_name}]`
    #[serde(default)]
    pub virtual_mcps: Vec<Value>,
    #[serde(default)]
    pub relay_grants: Vec<Value>,
}

impl ProfilePolicy {
    /// Whether the policy allows `provider/model` (a provider without an entry
    /// is allowed, with every model, under `allow_all_providers`).
    pub fn allows(&self, provider: &str, model: &str) -> bool {
        match self.provider(provider) {
            Some(pc) => pc.allows_model(model),
            None => self.allow_all_providers,
        }
    }

    pub fn provider(&self, provider: &str) -> Option<&ProfileProviderConfig> {
        self.provider_configs
            .iter()
            .find(|p| p.provider_name == provider)
    }
}

/// An access profile template.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AccessProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub is_active: bool,
    #[serde(flatten)]
    pub policy: ProfilePolicy,
    /// Rotate the keys of users holding the profile every `30d`, `12h` … (1h–365d).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_rotation_interval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_rotation_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rotation_at: Option<String>,
    /// Bumped on every change (version history).
    #[serde(default)]
    pub version: i64,
    /// Snapshot history (newest last, capped).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

pub mod holder {
    pub const USER: &str = "user";
    pub const TEAM: &str = "team";
    pub const BUSINESS_UNIT: &str = "business_unit";
    pub const CUSTOMER: &str = "customer";
}

/// A holder's copy of an access profile: a user's own (with its own counters),
/// or a team's, business unit's or customer's shared pool.
///
/// Counters live in ordinary budget and rate-limit documents owned by the copy
/// (`Budget.profile_copy_id`); `budget_ids` / `rate_limit_ids` index them by
/// scope (`global`, `provider:<p>`, `model:<p>/<m>`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProfileCopy {
    pub id: String,
    pub profile_id: String,
    /// Template name at the time of copy/propagation (for messages).
    pub name: String,
    pub holder_kind: String,
    pub holder_id: String,
    /// Where a user's copy came from (`manual`, `role`, `mapping`); always
    /// `manual` for entity copies.
    #[serde(default = "manual")]
    pub source: String,
    #[serde(default = "default_true")]
    pub is_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(flatten)]
    pub policy: ProfilePolicy,
    /// scope → budget ids
    #[serde(default)]
    pub budget_ids: std::collections::BTreeMap<String, Vec<String>>,
    /// scope (`global` or `provider:<p>`) → rate limit id
    #[serde(default)]
    pub rate_limit_ids: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl ProfileCopy {
    pub fn is_user_copy(&self) -> bool {
        self.holder_kind == holder::USER
    }
}

/// A personal management API key (`ogr-ak-…`), stored hashed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ApiKey {
    pub id: String,
    pub name: String,
    pub user_id: String,
    /// SHA-256 of the key (hex).
    pub key_hash: String,
    /// First characters, for display.
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AuditEvent {
    pub id: String,
    pub action: String,
    /// User id, or `local-admin`.
    pub actor_id: String,
    #[serde(default)]
    pub actor_email: String,
    #[serde(default)]
    pub resource_type: String,
    #[serde(default)]
    pub resource_id: String,
    #[serde(default)]
    pub details: Value,
    pub timestamp: String,
}

/// Everything about the organization, loaded in one pass.
#[derive(Debug, Clone, Default)]
pub struct OrgData {
    pub users: Vec<User>,
    pub business_units: Vec<BusinessUnit>,
    pub roles: Vec<Role>,
    pub access_profiles: Vec<AccessProfile>,
    pub profile_copies: Vec<ProfileCopy>,
}

impl OrgData {
    pub fn user(&self, id: &str) -> Option<&User> {
        self.users.iter().find(|u| u.id == id)
    }
    pub fn user_by_email(&self, email: &str) -> Option<&User> {
        let e = email.trim().to_lowercase();
        self.users.iter().find(|u| u.email == e)
    }
    pub fn business_unit(&self, id: &str) -> Option<&BusinessUnit> {
        self.business_units.iter().find(|b| b.id == id)
    }
    pub fn role(&self, id: &str) -> Option<&Role> {
        self.roles.iter().find(|r| r.id == id)
    }
    pub fn role_by_name(&self, name: &str) -> Option<&Role> {
        self.roles
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(name))
    }
    pub fn access_profile(&self, id: &str) -> Option<&AccessProfile> {
        self.access_profiles.iter().find(|p| p.id == id)
    }
    pub fn access_profile_by_name(&self, name: &str) -> Option<&AccessProfile> {
        self.access_profiles.iter().find(|p| p.name == name)
    }
    /// Copies held by a holder, oldest first.
    pub fn copies_of(&self, kind: &str, id: &str) -> Vec<&ProfileCopy> {
        self.profile_copies
            .iter()
            .filter(|c| c.holder_kind == kind && c.holder_id == id)
            .collect()
    }
    /// The (single) copy an entity holds.
    pub fn entity_copy(&self, kind: &str, id: &str) -> Option<&ProfileCopy> {
        self.profile_copies
            .iter()
            .find(|c| c.holder_kind == kind && c.holder_id == id)
    }
    pub fn members_of_team(&self, team_id: &str) -> Vec<&User> {
        self.users
            .iter()
            .filter(|u| u.teams.iter().any(|m| m.id == team_id))
            .collect()
    }
    pub fn members_of_business_unit(&self, bu_id: &str) -> Vec<&User> {
        self.users
            .iter()
            .filter(|u| u.business_units.iter().any(|m| m.id == bu_id))
            .collect()
    }
}

/// The customers a user reaches through their teams and business units
/// (each once, in first-reached order).
pub fn user_customers(gov: &GovernanceData, org: &OrgData, user: &User) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |c: &String| {
        if !out.contains(c) {
            out.push(c.clone());
        }
    };
    for t in user.team_ids() {
        if let Some(t) = gov.team(Some(t)) {
            t.customer_ids().iter().for_each(&mut push);
        }
    }
    for b in user.business_unit_ids() {
        if let Some(b) = org.business_unit(b) {
            b.customer_ids.iter().for_each(&mut push);
        }
    }
    out
}

impl ConfigStore {
    pub async fn load_org(&self) -> Result<OrgData> {
        Ok(OrgData {
            users: self.doc_list(KIND_USER).await?,
            business_units: self.doc_list(KIND_BUSINESS_UNIT).await?,
            roles: self.doc_list(KIND_ROLE).await?,
            access_profiles: self.doc_list(KIND_ACCESS_PROFILE).await?,
            profile_copies: self.doc_list(KIND_PROFILE_COPY).await?,
        })
    }

    pub async fn put_user(&self, u: &User) -> Result<()> {
        self.doc_put(KIND_USER, &u.id, &u.email, u).await
    }
    pub async fn put_business_unit(&self, b: &BusinessUnit) -> Result<()> {
        self.doc_put(KIND_BUSINESS_UNIT, &b.id, &b.name, b).await
    }
    pub async fn put_role(&self, r: &Role) -> Result<()> {
        self.doc_put(KIND_ROLE, &r.id, &r.name, r).await
    }
    pub async fn put_access_profile(&self, p: &AccessProfile) -> Result<()> {
        self.doc_put(KIND_ACCESS_PROFILE, &p.id, &p.name, p).await
    }
    pub async fn put_profile_copy(&self, c: &ProfileCopy) -> Result<()> {
        self.doc_put(KIND_PROFILE_COPY, &c.id, &c.name, c).await
    }
    pub async fn put_api_key(&self, k: &ApiKey) -> Result<()> {
        self.doc_put(KIND_API_KEY, &k.id, &k.name, k).await
    }

    /// Append an audit event.
    pub async fn audit(&self, ev: &AuditEvent) -> Result<()> {
        self.doc_put(KIND_AUDIT, &ev.id, &ev.action, ev).await
    }
}

// ------------------------------------------------------- profile copies

/// The counters of a profile copy: budget documents and rate-limit documents
/// owned by the copy, indexed on it by scope.
#[derive(Debug, Default)]
pub struct CopyCounters {
    pub put_budgets: Vec<super::Budget>,
    pub delete_budgets: Vec<String>,
    pub put_rate_limits: Vec<super::RateLimit>,
    pub delete_rate_limits: Vec<String>,
}

/// Start of the current window of a counter (calendar-aligned or now).
pub fn window_start(duration: &str, calendar: bool, reset_config: Option<&Value>) -> String {
    use super::governance::{calendar_start, parse_period};
    let now = chrono::Utc::now();
    let qsm = reset_config
        .and_then(|c| c.get("quarter_start_month"))
        .and_then(Value::as_u64)
        .unwrap_or(1) as u32;
    let t = match (calendar, parse_period(duration)) {
        (true, Some(p)) => calendar_start(now, p, qsm),
        _ => now,
    };
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Every `(scope, budget line)` and `(scope, rate limit)` a policy declares.
/// `(scope, line)` pairs of a policy's budgets and rate limits.
type ScopedLines = (
    Vec<(String, ProfileBudgetLine)>,
    Vec<(String, ProfileRateLimit)>,
);

fn policy_lines(policy: &ProfilePolicy) -> ScopedLines {
    let mut budgets = Vec::new();
    let mut rls = Vec::new();
    for b in &policy.budgets {
        budgets.push(("global".to_string(), b.clone()));
    }
    if let Some(r) = policy.rate_limit.as_ref().filter(|r| !r.is_empty()) {
        rls.push(("global".to_string(), r.clone()));
    }
    for pc in &policy.provider_configs {
        let p = &pc.provider_name;
        for b in &pc.budgets {
            budgets.push((format!("provider:{p}"), b.clone()));
        }
        if let Some(r) = pc.rate_limit.as_ref().filter(|r| !r.is_empty()) {
            rls.push((format!("provider:{p}"), r.clone()));
        }
        for mb in &pc.model_budgets {
            for b in &mb.budgets {
                budgets.push((format!("model:{p}/{}", mb.model), b.clone()));
            }
        }
    }
    (budgets, rls)
}

/// (Re)build a copy's counters from `policy`.
///
/// Existing counters (`existing_budgets` / `existing_rls`, owned by the copy)
/// are reused where scope and reset duration match, keeping their usage and
/// override unless `reset_usage`; the rest are deleted.
pub fn build_copy_counters(
    copy: &mut ProfileCopy,
    policy: &ProfilePolicy,
    existing_budgets: &[super::Budget],
    existing_rls: &[super::RateLimit],
    reset_usage: bool,
) -> CopyCounters {
    let now = super::now_rfc3339();
    let cal = policy.calendar_aligned;
    let (lines, rl_lines) = policy_lines(policy);
    let mut out = CopyCounters::default();
    let mut used: Vec<String> = Vec::new();
    copy.budget_ids.clear();
    for (scope, line) in lines {
        let prior = existing_budgets.iter().find(|b| {
            !used.contains(&b.id)
                && b.scope.as_deref() == Some(scope.as_str())
                && b.reset_duration == line.reset_duration
        });
        let mut b = match prior {
            Some(p) => {
                used.push(p.id.clone());
                let mut b = p.clone();
                if reset_usage {
                    b.current_usage = 0.0;
                    b.last_reset =
                        window_start(&line.reset_duration, cal, line.reset_config.as_ref());
                }
                b
            }
            None => super::Budget {
                id: new_id(),
                last_reset: window_start(&line.reset_duration, cal, line.reset_config.as_ref()),
                created_at: now.clone(),
                ..Default::default()
            },
        };
        b.max_limit = line.max_limit;
        b.reset_duration = line.reset_duration.clone();
        b.reset_config = line.reset_config.clone();
        b.calendar_aligned = Some(cal);
        b.profile_copy_id = Some(copy.id.clone());
        b.scope = Some(scope.clone());
        b.updated_at = now.clone();
        copy.budget_ids.entry(scope).or_default().push(b.id.clone());
        out.put_budgets.push(b);
    }
    out.delete_budgets = existing_budgets
        .iter()
        .filter(|b| !used.contains(&b.id))
        .map(|b| b.id.clone())
        .collect();
    let mut used_rl: Vec<String> = Vec::new();
    let prior_rls = copy.rate_limit_ids.clone();
    copy.rate_limit_ids.clear();
    for (scope, line) in rl_lines {
        let prior = prior_rls
            .get(&scope)
            .and_then(|id| existing_rls.iter().find(|r| &r.id == id));
        let mut r = match prior {
            Some(p) => {
                used_rl.push(p.id.clone());
                let mut r = p.clone();
                let same_tokens = r.token_reset_duration == line.token_reset_duration;
                let same_requests = r.request_reset_duration == line.request_reset_duration;
                if reset_usage || !same_tokens {
                    r.token_current_usage = 0;
                    r.token_last_reset = now.clone();
                }
                if reset_usage || !same_requests {
                    r.request_current_usage = 0;
                    r.request_last_reset = now.clone();
                }
                r
            }
            None => super::RateLimit {
                id: new_id(),
                token_last_reset: now.clone(),
                request_last_reset: now.clone(),
                created_at: now.clone(),
                ..Default::default()
            },
        };
        r.token_max_limit = line.token_max_limit;
        r.token_reset_duration = line.token_reset_duration.clone();
        r.request_max_limit = line.request_max_limit;
        r.request_reset_duration = line.request_reset_duration.clone();
        r.calendar_aligned = Some(cal);
        r.updated_at = now.clone();
        copy.rate_limit_ids.insert(scope, r.id.clone());
        out.put_rate_limits.push(r);
    }
    out.delete_rate_limits = existing_rls
        .iter()
        .filter(|r| !used_rl.contains(&r.id))
        .map(|r| r.id.clone())
        .collect();
    out
}

/// A fresh copy of `profile` for a holder.
pub fn new_copy(
    profile: &AccessProfile,
    holder_kind: &str,
    holder_id: &str,
    source: &str,
) -> (ProfileCopy, CopyCounters) {
    let now = super::now_rfc3339();
    let mut copy = ProfileCopy {
        id: new_id(),
        profile_id: profile.id.clone(),
        name: profile.name.clone(),
        holder_kind: holder_kind.to_string(),
        holder_id: holder_id.to_string(),
        source: source.to_string(),
        is_active: profile.is_active,
        expires_at: None,
        policy: profile.policy.clone(),
        budget_ids: Default::default(),
        rate_limit_ids: Default::default(),
        created_at: now.clone(),
        updated_at: now,
    };
    let counters = build_copy_counters(&mut copy, &profile.policy, &[], &[], false);
    (copy, counters)
}

impl ConfigStore {
    /// Persist a copy and its counters.
    pub async fn save_copy(&self, copy: &ProfileCopy, c: &CopyCounters) -> Result<()> {
        use super::governance::{KIND_BUDGET, KIND_RATE_LIMIT};
        for id in &c.delete_budgets {
            self.doc_delete(KIND_BUDGET, id).await?;
        }
        for id in &c.delete_rate_limits {
            self.doc_delete(KIND_RATE_LIMIT, id).await?;
        }
        for b in &c.put_budgets {
            self.put_budget(b).await?;
        }
        for r in &c.put_rate_limits {
            self.put_rate_limit(r).await?;
        }
        self.put_profile_copy(copy).await
    }

    /// Delete a copy and its counters.
    pub async fn delete_copy(&self, gov: &GovernanceData, copy: &ProfileCopy) -> Result<()> {
        use super::governance::{KIND_BUDGET, KIND_RATE_LIMIT};
        for b in gov
            .budgets
            .iter()
            .filter(|b| b.profile_copy_id.as_deref() == Some(&copy.id))
        {
            self.doc_delete(KIND_BUDGET, &b.id).await?;
        }
        for id in copy.rate_limit_ids.values() {
            self.doc_delete(KIND_RATE_LIMIT, id).await?;
        }
        self.doc_delete(KIND_PROFILE_COPY, &copy.id).await?;
        Ok(())
    }
}

// ------------------------------------------------------- API keys

pub const API_KEY_PREFIX: &str = "ogr-ak-";

/// SHA-256 of a secret, hex.
pub fn hash_secret(s: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A new personal API key value.
pub fn generate_api_key() -> String {
    format!(
        "{API_KEY_PREFIX}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

impl ConfigStore {
    pub async fn list_api_keys(&self) -> Result<Vec<ApiKey>> {
        self.doc_list(KIND_API_KEY).await
    }

    /// The live API key with this value.
    pub async fn find_api_key(&self, value: &str) -> Result<Option<ApiKey>> {
        let h = hash_secret(value);
        let now = chrono::Utc::now();
        Ok(self.list_api_keys().await?.into_iter().find(|k| {
            k.key_hash == h
                && k.expires_at
                    .as_deref()
                    .and_then(super::governance::parse_time)
                    .is_none_or(|t| t > now)
        }))
    }

    pub async fn list_audit(&self) -> Result<Vec<AuditEvent>> {
        self.doc_list(KIND_AUDIT).await
    }
}
