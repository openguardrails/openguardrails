//! Projects (Bifrost Enterprise `projects`).
//!
//! A project is a per-request access gate and accounting scope that a caller
//! opts into with a header (`x-ogr-project-id` / `x-ogr-project-name`). It
//! composes with the caller's own access (`access_rule`: `intersect` narrows,
//! `union` extends), decides whose ledgers a request draws from
//! (`accounting_mode`), and is stamped on every log row.
//!
//! Storage follows the rest of governance: a `project` document holds the
//! policy, `project_member` documents hold the roster, and the money lives in
//! ordinary budget and rate-limit documents. The project's own counters are
//! indexed on it by scope (`global`, `provider:<p>`, `model:<p>/<m>`); each
//! member's slice of a counter is a counter of its own, indexed on the member
//! by the counter it slices. Budgets owned by a project carry `project_id`.
//!
//! Enforcement lives in `plugins/governance/src/projects.rs`, the API in
//! `transports/ogr-http/src/handlers/projects.rs`. See `docs/design/governance.md`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::configstore::governance::{
    Budget, GovernanceData, KIND_BUDGET, KIND_RATE_LIMIT, RateLimit,
};
use crate::configstore::org::{ProfileBudgetLine, ProfileRateLimit, window_start};
use crate::configstore::{ConfigStore, Result, now_rfc3339};

pub const KIND_PROJECT: &str = "project";
pub const KIND_PROJECT_MEMBER: &str = "project_member";

/// Who may use a project.
pub mod membership {
    /// Only the users on the roster (default).
    pub const EXPLICIT: &str = "explicit";
    /// Every caller; there is no roster.
    pub const OPEN: &str = "open";
    pub const ALL: &[&str] = &[EXPLICIT, OPEN];
}

/// How a project's access composes with the caller's.
pub mod rule {
    /// Only what the caller and the project both allow (Restrict).
    pub const INTERSECT: &str = "intersect";
    /// What the caller has plus what the project adds (Extend).
    pub const UNION: &str = "union";
    pub const ALL: &[&str] = &[INTERSECT, UNION];
}

/// Whose ledgers a scoped request draws from.
pub mod accounting {
    /// The project's and the caller's (default).
    pub const BOTH: &str = "both";
    /// The project's only; the caller's own key, profiles and groups are not consulted.
    pub const PROJECT_ONLY: &str = "project_only";
    /// The caller's only; the project only attributes ("User only").
    pub const PRINCIPAL_ONLY: &str = "principal_only";
    pub const ALL: &[&str] = &[BOTH, PROJECT_ONLY, PRINCIPAL_ONLY];
}

/// How a project's caps divide between members.
pub mod split {
    /// One shared pot; members may be capped by hand (default).
    pub const NONE: &str = "none";
    /// Every member gets an equal slice of every cap, at every tier.
    pub const EQUAL: &str = "equal";
    pub const ALL: &[&str] = &[NONE, EQUAL];
}

/// How a member's share of a counter is stated.
pub mod share {
    pub const PERCENT: &str = "percent";
    pub const AMOUNT: &str = "amount";
    /// Set by an equal split (not accepted from callers).
    pub const EQUAL: &str = "equal";
}

/// Per-model budgets a provider configuration may carry.
pub const MAX_MODEL_BUDGETS: usize = 100;

fn default_true() -> bool {
    true
}
fn is_false(b: &bool) -> bool {
    !*b
}
fn all_keys() -> Vec<String> {
    vec!["*".into()]
}
fn explicit() -> String {
    membership::EXPLICIT.into()
}
fn both() -> String {
    accounting::BOTH.into()
}
fn no_split() -> String {
    split::NONE.into()
}

pub fn scope_global() -> String {
    "global".into()
}
pub fn scope_provider(p: &str) -> String {
    format!("provider:{p}")
}
pub fn scope_model(p: &str, m: &str) -> String {
    format!("model:{p}/{m}")
}

/// Money (and a rate limit) for one model under a provider.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProjectModelBudget {
    pub model: String,
    #[serde(default)]
    pub budgets: Vec<ProfileBudgetLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<ProfileRateLimit>,
}

/// One provider a project allows (at most one per provider).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProjectProviderConfig {
    pub provider_name: String,
    #[serde(default)]
    pub all_models_allowed: bool,
    /// `["*"]` = all models; `regex:<RE2>` matches the whole name, case-insensitively.
    #[serde(default)]
    pub allowed_models: Vec<String>,
    /// Wins over `allowed_models`; `regex:` works the same way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blacklisted_models: Vec<String>,
    /// Provider keys that may serve it: `["*"]` all (default), `[]` none.
    #[serde(default = "all_keys")]
    pub key_ids: Vec<String>,
    /// Load-balancing preference; wins over the caller's where stated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
    #[serde(default)]
    pub budgets: Vec<ProfileBudgetLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<ProfileRateLimit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_budgets: Vec<ProjectModelBudget>,
}

impl ProjectProviderConfig {
    pub fn allows_model(&self, model: &str) -> bool {
        if self
            .blacklisted_models
            .iter()
            .any(|e| model_matches(e, model))
        {
            return false;
        }
        self.all_models_allowed || self.allowed_models.iter().any(|e| model_matches(e, model))
    }

    /// `None`: every key of the provider.
    pub fn keys(&self) -> Option<&[String]> {
        (!self.key_ids.iter().any(|k| k == "*")).then_some(self.key_ids.as_slice())
    }
}

/// Whether a model-list entry (`*`, a name, or `regex:<pattern>`) matches.
pub fn model_matches(entry: &str, model: &str) -> bool {
    if entry == "*" {
        return true;
    }
    match entry.strip_prefix("regex:") {
        Some(p) => compiled(p).is_some_and(|r| r.is_match(model)),
        None => entry == model,
    }
}

/// A `regex:` pattern, anchored and case-insensitive (cached).
fn compiled(pattern: &str) -> Option<regex::Regex> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<regex::Regex>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mut c = cache.lock().unwrap();
    if c.len() > 1024 {
        c.clear();
    }
    c.entry(pattern.to_string())
        .or_insert_with(|| {
            regex::RegexBuilder::new(&format!("^(?:{pattern})$"))
                .case_insensitive(true)
                .size_limit(1 << 20)
                .build()
                .ok()
        })
        .clone()
}

/// A project.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Project {
    pub id: String,
    /// Globally unique; what `x-ogr-project-name` names.
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub is_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default = "explicit")]
    pub membership_mode: String,
    /// `intersect` or `union` (required on create).
    pub access_rule: String,
    #[serde(default = "both")]
    pub accounting_mode: String,
    #[serde(default = "no_split")]
    pub split_policy: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub calendar_aligned: bool,
    /// `None` inherits; `true` keeps content out of logs; `false` stores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_content_logging: Option<bool>,
    #[serde(default)]
    pub provider_configs: Vec<ProjectProviderConfig>,
    #[serde(default)]
    pub budgets: Vec<ProfileBudgetLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<ProfileRateLimit>,
    /// `[{mcp_client_id|mcp_client_name, tools_to_execute}]` (`["*"]` = all tools).
    #[serde(default)]
    pub mcp_configs: Vec<Value>,
    /// `[{virtual_mcp_id|virtual_mcp_name}]`
    #[serde(default)]
    pub virtual_mcps: Vec<Value>,
    /// `[{relay_name}]`
    #[serde(default)]
    pub relay_grants: Vec<Value>,
    /// scope → budget ids
    #[serde(default)]
    pub budget_ids: BTreeMap<String, Vec<String>>,
    /// scope → rate limit id
    #[serde(default)]
    pub rate_limit_ids: BTreeMap<String, String>,
    /// Hash of the `config.json` declaration this project was last reconciled from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl Project {
    pub fn provider(&self, p: &str) -> Option<&ProjectProviderConfig> {
        self.provider_configs.iter().find(|c| c.provider_name == p)
    }

    pub fn allows(&self, provider: &str, model: &str) -> bool {
        self.provider(provider)
            .is_some_and(|c| c.allows_model(model))
    }

    pub fn is_open(&self) -> bool {
        self.membership_mode == membership::OPEN
    }

    pub fn expired(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.expires_at
            .as_deref()
            .and_then(crate::configstore::governance::parse_time)
            .is_some_and(|t| t <= now)
    }

    /// `active`, `disabled` or `expired`.
    pub fn status(&self) -> &'static str {
        if !self.is_active {
            "disabled"
        } else if self.expired(chrono::Utc::now()) {
            "expired"
        } else {
            "active"
        }
    }

    /// Restrict with no provider: the intersection is empty, every request is refused.
    pub fn permits_nothing(&self) -> bool {
        self.access_rule == rule::INTERSECT && self.provider_configs.is_empty()
    }

    /// Every counter id the project owns (its own, not members' slices).
    pub fn counter_ids(&self) -> (Vec<String>, Vec<String>) {
        (
            self.budget_ids.values().flatten().cloned().collect(),
            self.rate_limit_ids.values().cloned().collect(),
        )
    }

    /// Check the policy (not key ids, which need the provider list).
    /// `members` is the roster size (an equal split needs every member to get
    /// at least one whole unit of every rate limit).
    pub fn validate(&self, members: usize) -> std::result::Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("name is required".into());
        }
        if name.len() > 255 {
            return Err("name must be at most 255 characters".into());
        }
        for (field, v, all) in [
            ("membership_mode", &self.membership_mode, membership::ALL),
            ("access_rule", &self.access_rule, rule::ALL),
            ("accounting_mode", &self.accounting_mode, accounting::ALL),
            ("split_policy", &self.split_policy, split::ALL),
        ] {
            if !all.contains(&v.as_str()) {
                return Err(format!("{field} must be one of {}", all.join(", ")));
            }
        }
        if self.split_policy == split::EQUAL && self.is_open() {
            return Err(
                "an open project has no roster to split between: use split_policy none".into(),
            );
        }
        if let Some(e) = &self.expires_at
            && crate::configstore::governance::parse_time(e).is_none()
        {
            return Err("expires_at must be an RFC3339 timestamp".into());
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for pc in &self.provider_configs {
            let p = pc.provider_name.as_str();
            if p.is_empty() {
                return Err("provider_configs: provider_name is required".into());
            }
            if !seen.insert(p) {
                return Err(format!("provider_configs: {p} is listed twice"));
            }
            for (field, list) in [
                ("allowed_models", &pc.allowed_models),
                ("blacklisted_models", &pc.blacklisted_models),
                ("key_ids", &pc.key_ids),
            ] {
                if list.len() > 1 && list.iter().any(|x| x == "*") {
                    return Err(format!(
                        "provider_configs[{p}].{field}: a wildcard cannot be mixed with named entries"
                    ));
                }
                for x in list.iter().filter_map(|x| x.strip_prefix("regex:")) {
                    if field == "key_ids" {
                        break;
                    }
                    if compiled(x).is_none() {
                        return Err(format!(
                            "provider_configs[{p}].{field}: invalid regex {x:?}"
                        ));
                    }
                }
            }
            if pc.weight.is_some_and(|w| !(0.0..=1e6).contains(&w)) {
                return Err(format!(
                    "provider_configs[{p}].weight must be between 0 and 1000000"
                ));
            }
            if pc.model_budgets.len() > MAX_MODEL_BUDGETS {
                return Err(format!(
                    "provider_configs[{p}]: at most {MAX_MODEL_BUDGETS} per-model budgets"
                ));
            }
            let mut models: HashSet<&str> = HashSet::new();
            for mb in &pc.model_budgets {
                let m = mb.model.as_str();
                if m.is_empty() || m == "*" || m.starts_with("regex:") {
                    return Err(format!(
                        "provider_configs[{p}].model_budgets: name a concrete model (the * tier belongs on the provider configuration)"
                    ));
                }
                if !models.insert(m) {
                    return Err(format!(
                        "provider_configs[{p}].model_budgets: {m} is listed twice"
                    ));
                }
            }
        }
        if self.split_policy == split::EQUAL && members > 0 {
            for (scope, rl) in rate_limit_lines(self) {
                for (what, max) in [
                    ("token", rl.token_max_limit),
                    ("request", rl.request_max_limit),
                ] {
                    if let Some(max) = max
                        && max < members as i64
                    {
                        return Err(format!(
                            "the {what} limit at {scope} ({max}) is too small to give each of {members} members a whole unit: raise the limit or shrink the roster"
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// A member's slice of one of the project's budgets.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BudgetShare {
    pub source_budget_id: String,
    /// Percent (0–100) or an amount in dollars; informational for `equal`.
    pub share_value: f64,
    /// `percent`, `amount` or `equal`.
    pub share_type: String,
    /// The member's own counter.
    #[serde(default)]
    pub budget_id: String,
}

/// A member's slice of one of the project's rate limits.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RateLimitShare {
    pub source_rate_limit_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_share: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_share_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_share: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_share_type: Option<String>,
    #[serde(default)]
    pub rate_limit_id: String,
}

/// A user on a project's roster.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProjectMember {
    pub id: String,
    pub project_id: String,
    pub user_id: String,
    #[serde(default)]
    pub budget_shares: Vec<BudgetShare>,
    #[serde(default)]
    pub rate_limit_shares: Vec<RateLimitShare>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl ProjectMember {
    pub fn counter_ids(&self) -> (Vec<String>, Vec<String>) {
        (
            self.budget_shares
                .iter()
                .map(|s| s.budget_id.clone())
                .filter(|s| !s.is_empty())
                .collect(),
            self.rate_limit_shares
                .iter()
                .map(|s| s.rate_limit_id.clone())
                .filter(|s| !s.is_empty())
                .collect(),
        )
    }
}

/// Every project and member, loaded in one pass.
#[derive(Debug, Clone, Default)]
pub struct ProjectData {
    pub projects: Vec<Project>,
    pub members: Vec<ProjectMember>,
}

impl ProjectData {
    pub fn project(&self, id: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.id == id)
    }
    pub fn by_name(&self, name: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.name == name)
    }
    /// By id, else by name.
    pub fn find(&self, id_or_name: &str) -> Option<&Project> {
        self.project(id_or_name)
            .or_else(|| self.by_name(id_or_name))
    }
    pub fn members_of(&self, project_id: &str) -> Vec<&ProjectMember> {
        self.members
            .iter()
            .filter(|m| m.project_id == project_id)
            .collect()
    }
}

// ------------------------------------------------------------- counters

/// Counter documents to write and delete.
#[derive(Debug, Default)]
pub struct Counters {
    pub put_budgets: Vec<Budget>,
    pub delete_budgets: Vec<String>,
    pub put_rate_limits: Vec<RateLimit>,
    pub delete_rate_limits: Vec<String>,
}

impl Counters {
    pub fn extend(&mut self, o: Counters) {
        self.put_budgets.extend(o.put_budgets);
        self.delete_budgets.extend(o.delete_budgets);
        self.put_rate_limits.extend(o.put_rate_limits);
        self.delete_rate_limits.extend(o.delete_rate_limits);
    }
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Every budget line of a project, by scope, mutably (in a fixed order).
fn for_each_line_mut(p: &mut Project, mut f: impl FnMut(String, &mut ProfileBudgetLine)) {
    for b in &mut p.budgets {
        f(scope_global(), b);
    }
    for pc in &mut p.provider_configs {
        let prov = pc.provider_name.clone();
        for b in &mut pc.budgets {
            f(scope_provider(&prov), b);
        }
        for mb in &mut pc.model_budgets {
            for b in &mut mb.budgets {
                f(scope_model(&prov, &mb.model), b);
            }
        }
    }
}

/// Every rate limit a project declares, by scope.
pub fn rate_limit_lines(p: &Project) -> Vec<(String, ProfileRateLimit)> {
    let mut out = Vec::new();
    if let Some(r) = p.rate_limit.as_ref().filter(|r| !r.is_empty()) {
        out.push((scope_global(), r.clone()));
    }
    for pc in &p.provider_configs {
        if let Some(r) = pc.rate_limit.as_ref().filter(|r| !r.is_empty()) {
            out.push((scope_provider(&pc.provider_name), r.clone()));
        }
        for mb in &pc.model_budgets {
            if let Some(r) = mb.rate_limit.as_ref().filter(|r| !r.is_empty()) {
                out.push((scope_model(&pc.provider_name, &mb.model), r.clone()));
            }
        }
    }
    out
}

/// Start of the window of a counter whose alignment just changed.
fn realign(b: &Budget, calendar: bool) -> String {
    if calendar {
        window_start(&b.reset_duration, true, b.reset_config.as_ref())
    } else if b.created_at.is_empty() {
        now_rfc3339()
    } else {
        b.created_at.clone()
    }
}

/// (Re)build a project's own counters from its policy.
///
/// Budget lines are matched to existing counters by `id` (when the line states
/// one at the same scope), then by scope and reset duration; matched counters
/// keep their spend unless their id is in `reset` or their window changed.
/// Line ids are written back. Counters no line matches are deleted.
pub fn build_counters(p: &mut Project, gov: &GovernanceData, reset: &HashSet<String>) -> Counters {
    let now = now_rfc3339();
    let cal = p.calendar_aligned;
    let pid = p.id.clone();
    let existing: Vec<&Budget> = p
        .budget_ids
        .values()
        .flatten()
        .filter_map(|id| gov.budget(id))
        .collect();
    let mut used: HashSet<String> = HashSet::new();
    let mut out = Counters::default();
    let mut index: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for_each_line_mut(p, |scope, line| {
        let same_scope = |b: &&&Budget| b.scope.as_deref() == Some(scope.as_str());
        let prior = existing
            .iter()
            .filter(same_scope)
            .find(|b| !line.id.is_empty() && b.id == line.id && !used.contains(&b.id))
            .or_else(|| {
                existing
                    .iter()
                    .filter(same_scope)
                    .find(|b| !used.contains(&b.id) && b.reset_duration == line.reset_duration)
            })
            .copied();
        let mut b = match prior {
            Some(prev) => {
                used.insert(prev.id.clone());
                let mut b = prev.clone();
                if b.reset_duration != line.reset_duration || reset.contains(&b.id) {
                    b.current_usage = 0.0;
                    b.last_reset =
                        window_start(&line.reset_duration, cal, line.reset_config.as_ref());
                } else if b.calendar_aligned.unwrap_or(false) != cal {
                    b.last_reset = realign(&b, cal);
                }
                b
            }
            None => Budget {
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
        b.project_id = Some(pid.clone());
        b.scope = Some(scope.clone());
        b.updated_at = now.clone();
        line.id = b.id.clone();
        index.entry(scope).or_default().push(b.id.clone());
        out.put_budgets.push(b);
    });
    out.delete_budgets = existing
        .iter()
        .filter(|b| !used.contains(&b.id))
        .map(|b| b.id.clone())
        .collect();
    p.budget_ids = index;

    let prior_rls = std::mem::take(&mut p.rate_limit_ids);
    let mut used_rl: HashSet<String> = HashSet::new();
    for (scope, line) in rate_limit_lines(p) {
        let prior = prior_rls
            .get(&scope)
            .and_then(|id| gov.rate_limit(Some(id)));
        let mut r = match prior {
            Some(prev) => {
                used_rl.insert(prev.id.clone());
                let mut r = prev.clone();
                if r.token_reset_duration != line.token_reset_duration {
                    r.token_current_usage = 0;
                    r.token_last_reset = now.clone();
                }
                if r.request_reset_duration != line.request_reset_duration {
                    r.request_current_usage = 0;
                    r.request_last_reset = now.clone();
                }
                r
            }
            None => RateLimit {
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
        p.rate_limit_ids.insert(scope, r.id.clone());
        out.put_rate_limits.push(r);
    }
    out.delete_rate_limits = prior_rls
        .values()
        .filter(|id| !used_rl.contains(*id))
        .cloned()
        .collect();
    out
}

fn sliced(max: i64, share: Option<f64>, kind: Option<&str>, members: usize) -> Option<i64> {
    match kind {
        Some(share::EQUAL) => Some(max / members.max(1) as i64),
        Some(share::PERCENT) => Some((max as f64 * share.unwrap_or(0.0) / 100.0).floor() as i64),
        Some(share::AMOUNT) => Some(share.unwrap_or(0.0).floor() as i64),
        _ => None,
    }
}

/// (Re)build a member's slices of the project's counters.
///
/// Under an equal split every counter the project holds is sliced by head
/// count (`members`); otherwise the member's hand-stated shares are applied
/// and shares of counters that no longer exist are dropped. `budgets` and
/// `rate_limits` are the project's counters as just built; `gov` holds the
/// member's existing slices (whose spend is kept). `reset` lists project
/// budget ids whose slices restart at zero.
pub fn build_member_counters(
    p: &Project,
    m: &mut ProjectMember,
    members: usize,
    budgets: &HashMap<String, Budget>,
    rate_limits: &HashMap<String, RateLimit>,
    gov: &GovernanceData,
    reset: &HashSet<String>,
) -> Counters {
    let now = now_rfc3339();
    let equal = p.split_policy == split::EQUAL;
    let (prior_b, prior_r) = m.counter_ids();
    let mut out = Counters::default();
    let (project_budgets, project_rls) = p.counter_ids();
    if equal {
        let pct = 100.0 / members.max(1) as f64;
        m.budget_shares = project_budgets
            .iter()
            .map(|src| BudgetShare {
                source_budget_id: src.clone(),
                share_value: pct,
                share_type: share::EQUAL.into(),
                budget_id: m
                    .budget_shares
                    .iter()
                    .find(|s| &s.source_budget_id == src)
                    .map(|s| s.budget_id.clone())
                    .unwrap_or_default(),
            })
            .collect();
        m.rate_limit_shares = project_rls
            .iter()
            .map(|src| RateLimitShare {
                source_rate_limit_id: src.clone(),
                token_share: Some(pct),
                token_share_type: Some(share::EQUAL.into()),
                request_share: Some(pct),
                request_share_type: Some(share::EQUAL.into()),
                rate_limit_id: m
                    .rate_limit_shares
                    .iter()
                    .find(|s| &s.source_rate_limit_id == src)
                    .map(|s| s.rate_limit_id.clone())
                    .unwrap_or_default(),
            })
            .collect();
    } else {
        m.budget_shares
            .retain(|s| s.share_type != share::EQUAL && budgets.contains_key(&s.source_budget_id));
        m.rate_limit_shares.retain(|s| {
            rate_limits.contains_key(&s.source_rate_limit_id)
                && s.token_share_type.as_deref() != Some(share::EQUAL)
                && s.request_share_type.as_deref() != Some(share::EQUAL)
        });
    }
    for s in &mut m.budget_shares {
        let Some(src) = budgets.get(&s.source_budget_id) else {
            continue;
        };
        let max = match s.share_type.as_str() {
            share::EQUAL => src.max_limit / members.max(1) as f64,
            share::PERCENT => src.max_limit * s.share_value / 100.0,
            _ => s.share_value,
        };
        let prev = (!s.budget_id.is_empty())
            .then(|| gov.budget(&s.budget_id))
            .flatten();
        let mut b = match prev {
            Some(prev) => {
                let mut b = prev.clone();
                if b.reset_duration != src.reset_duration
                    || b.calendar_aligned != src.calendar_aligned
                    || reset.contains(&src.id)
                {
                    b.last_reset = src.last_reset.clone();
                    if b.reset_duration != src.reset_duration || reset.contains(&src.id) {
                        b.current_usage = 0.0;
                    }
                }
                b
            }
            // A new slice resets with everyone else.
            None => Budget {
                id: new_id(),
                last_reset: src.last_reset.clone(),
                created_at: now.clone(),
                ..Default::default()
            },
        };
        b.max_limit = max.max(0.0);
        b.reset_duration = src.reset_duration.clone();
        b.reset_config = src.reset_config.clone();
        b.calendar_aligned = src.calendar_aligned;
        b.project_id = Some(p.id.clone());
        b.scope = src.scope.clone();
        b.updated_at = now.clone();
        s.budget_id = b.id.clone();
        out.put_budgets.push(b);
    }
    for s in &mut m.rate_limit_shares {
        let Some(src) = rate_limits.get(&s.source_rate_limit_id) else {
            continue;
        };
        let prev = (!s.rate_limit_id.is_empty())
            .then(|| gov.rate_limit(Some(&s.rate_limit_id)))
            .flatten();
        let mut r = match prev {
            Some(prev) => prev.clone(),
            None => RateLimit {
                id: new_id(),
                token_last_reset: src.token_last_reset.clone(),
                request_last_reset: src.request_last_reset.clone(),
                created_at: now.clone(),
                ..Default::default()
            },
        };
        if r.token_reset_duration != src.token_reset_duration {
            r.token_current_usage = 0;
            r.token_last_reset = src.token_last_reset.clone();
        }
        if r.request_reset_duration != src.request_reset_duration {
            r.request_current_usage = 0;
            r.request_last_reset = src.request_last_reset.clone();
        }
        r.token_max_limit = src
            .token_max_limit
            .and_then(|max| sliced(max, s.token_share, s.token_share_type.as_deref(), members));
        r.token_reset_duration = r.token_max_limit.and(src.token_reset_duration.clone());
        r.request_max_limit = src.request_max_limit.and_then(|max| {
            sliced(
                max,
                s.request_share,
                s.request_share_type.as_deref(),
                members,
            )
        });
        r.request_reset_duration = r.request_max_limit.and(src.request_reset_duration.clone());
        r.calendar_aligned = src.calendar_aligned;
        r.updated_at = now.clone();
        s.rate_limit_id = r.id.clone();
        out.put_rate_limits.push(r);
    }
    let (now_b, now_r) = m.counter_ids();
    out.delete_budgets = prior_b
        .into_iter()
        .filter(|id| !now_b.contains(id))
        .collect();
    out.delete_rate_limits = prior_r
        .into_iter()
        .filter(|id| !now_r.contains(id))
        .collect();
    m.updated_at = now;
    out
}

/// Rebuild a project's counters and every member's slices of them. `gov` is
/// the governance data before the change. Returns what to write.
pub fn rebuild(
    p: &mut Project,
    members: &mut [ProjectMember],
    gov: &GovernanceData,
    reset: &HashSet<String>,
) -> Counters {
    let mut out = build_counters(p, gov, reset);
    let budgets: HashMap<String, Budget> = out
        .put_budgets
        .iter()
        .map(|b| (b.id.clone(), b.clone()))
        .collect();
    let rls: HashMap<String, RateLimit> = out
        .put_rate_limits
        .iter()
        .map(|r| (r.id.clone(), r.clone()))
        .collect();
    let n = members.len();
    if p.is_open() {
        // No roster, no slices.
        for m in members.iter_mut() {
            let (b, r) = m.counter_ids();
            out.delete_budgets.extend(b);
            out.delete_rate_limits.extend(r);
            m.budget_shares.clear();
            m.rate_limit_shares.clear();
        }
        return out;
    }
    for m in members.iter_mut() {
        let c = build_member_counters(p, m, n, &budgets, &rls, gov, reset);
        out.extend(c);
    }
    out
}

// ------------------------------------------------------------- store

impl ConfigStore {
    pub async fn load_projects(&self) -> Result<ProjectData> {
        Ok(ProjectData {
            projects: self.doc_list(KIND_PROJECT).await?,
            members: self.doc_list(KIND_PROJECT_MEMBER).await?,
        })
    }

    pub async fn put_project(&self, p: &Project) -> Result<()> {
        self.doc_put(KIND_PROJECT, &p.id, &p.name, p).await
    }

    pub async fn put_project_member(&self, m: &ProjectMember) -> Result<()> {
        self.doc_put(KIND_PROJECT_MEMBER, &m.id, &m.user_id, m)
            .await
    }

    /// Write and delete counter documents.
    pub async fn save_counters(&self, c: &Counters) -> Result<()> {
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
        Ok(())
    }

    /// Delete a member and its slices.
    pub async fn delete_project_member(&self, m: &ProjectMember) -> Result<()> {
        let (b, r) = m.counter_ids();
        self.save_counters(&Counters {
            delete_budgets: b,
            delete_rate_limits: r,
            ..Default::default()
        })
        .await?;
        self.doc_delete(KIND_PROJECT_MEMBER, &m.id).await?;
        Ok(())
    }

    /// Delete a project, its members, and every counter it owns (spend included).
    pub async fn delete_project(
        &self,
        gov: &GovernanceData,
        data: &ProjectData,
        p: &Project,
    ) -> Result<()> {
        for m in data.members_of(&p.id) {
            self.delete_project_member(m).await?;
        }
        for b in gov
            .budgets
            .iter()
            .filter(|b| b.project_id.as_deref() == Some(&p.id))
        {
            self.doc_delete(KIND_BUDGET, &b.id).await?;
        }
        for id in p.rate_limit_ids.values() {
            self.doc_delete(KIND_RATE_LIMIT, id).await?;
        }
        self.doc_delete(KIND_PROJECT, &p.id).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(max: f64, d: &str) -> ProfileBudgetLine {
        ProfileBudgetLine {
            max_limit: max,
            reset_duration: d.into(),
            ..Default::default()
        }
    }

    fn project() -> Project {
        Project {
            id: "p1".into(),
            name: "claude-eval".into(),
            access_rule: rule::UNION.into(),
            membership_mode: membership::EXPLICIT.into(),
            accounting_mode: accounting::PROJECT_ONLY.into(),
            split_policy: split::EQUAL.into(),
            budgets: vec![line(5000.0, "1Q")],
            rate_limit: Some(ProfileRateLimit {
                token_max_limit: Some(10),
                token_reset_duration: Some("1d".into()),
                ..Default::default()
            }),
            provider_configs: vec![ProjectProviderConfig {
                provider_name: "anthropic".into(),
                all_models_allowed: true,
                key_ids: all_keys(),
                budgets: vec![line(600.0, "1M")],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn member(id: &str) -> ProjectMember {
        ProjectMember {
            id: id.into(),
            project_id: "p1".into(),
            user_id: format!("u-{id}"),
            ..Default::default()
        }
    }

    #[test]
    fn model_entries() {
        assert!(model_matches("*", "x"));
        assert!(model_matches("gpt-4o", "gpt-4o"));
        assert!(!model_matches("gpt-4o", "gpt-4o-mini"));
        assert!(model_matches("regex:claude-.*", "Claude-Sonnet-4"));
        assert!(!model_matches("regex:claude", "claude-3"), "anchored");
        let pc = ProjectProviderConfig {
            provider_name: "openai".into(),
            allowed_models: vec!["regex:gpt-4o.*".into()],
            blacklisted_models: vec!["gpt-4o-audio".into()],
            ..Default::default()
        };
        assert!(pc.allows_model("gpt-4o-mini"));
        assert!(!pc.allows_model("gpt-4o-audio"));
        assert!(!pc.allows_model("o3"));
    }

    #[test]
    fn validation() {
        let mut p = project();
        assert!(p.validate(6).is_ok());
        assert!(p.validate(11).unwrap_err().contains("too small"));
        p.provider_configs[0].allowed_models = vec!["*".into(), "x".into()];
        assert!(p.validate(1).unwrap_err().contains("wildcard"));
        let mut p = project();
        p.access_rule = "sideways".into();
        assert!(p.validate(1).unwrap_err().contains("access_rule"));
        let mut p = project();
        p.provider_configs[0].model_budgets = vec![ProjectModelBudget {
            model: "*".into(),
            ..Default::default()
        }];
        assert!(p.validate(1).is_err());
        let mut p = project();
        p.membership_mode = membership::OPEN.into();
        assert!(p.validate(0).unwrap_err().contains("open project"));
    }

    #[test]
    fn equal_split_slices_every_tier() {
        let mut p = project();
        let mut ms = vec![member("a"), member("b"), member("c")];
        let c = rebuild(&mut p, &mut ms, &GovernanceData::default(), &HashSet::new());
        // Project: one global and one provider budget, one rate limit; three slices each.
        assert_eq!(c.put_budgets.len(), 2 + 3 * 2);
        assert_eq!(c.put_rate_limits.len(), 1 + 3);
        assert_eq!(p.budget_ids["global"].len(), 1);
        assert_eq!(
            p.budgets[0].id, p.budget_ids["global"][0],
            "line ids are written back"
        );
        let slice = |id: &str| c.put_budgets.iter().find(|b| b.id == id).unwrap();
        let a = &ms[0];
        let maxes: Vec<f64> = a
            .budget_shares
            .iter()
            .map(|s| slice(&s.budget_id).max_limit)
            .collect();
        assert!(
            maxes.contains(&(5000.0 / 3.0)) && maxes.contains(&200.0),
            "{maxes:?}"
        );
        let rl = c
            .put_rate_limits
            .iter()
            .find(|r| r.id == a.rate_limit_shares[0].rate_limit_id)
            .unwrap();
        assert_eq!(
            rl.token_max_limit,
            Some(3),
            "10 tokens / 3 members, remainder unallocated"
        );

        // Rebuilding keeps ids and spend; a fourth member redivides.
        let mut gov = GovernanceData {
            budgets: c.put_budgets.clone(),
            rate_limits: c.put_rate_limits.clone(),
            ..Default::default()
        };
        let a_slice = ms[0].budget_shares[0].budget_id.clone();
        gov.budgets
            .iter_mut()
            .find(|b| b.id == a_slice)
            .unwrap()
            .current_usage = 900.0;
        ms.push(member("d"));
        let c2 = rebuild(&mut p, &mut ms, &gov, &HashSet::new());
        let s = c2.put_budgets.iter().find(|b| b.id == a_slice).unwrap();
        assert_eq!(s.current_usage, 900.0, "redivision moves caps, never spend");
        assert_eq!(s.max_limit, 1250.0);
        assert!(c2.delete_budgets.is_empty());
    }

    #[test]
    fn hand_caps_and_switching_policies() {
        let mut p = project();
        p.split_policy = split::NONE.into();
        let mut ms = vec![member("a")];
        let c = rebuild(&mut p, &mut ms, &GovernanceData::default(), &HashSet::new());
        assert!(
            ms[0].budget_shares.is_empty(),
            "no split: no caps unless stated"
        );
        let mut gov = GovernanceData {
            budgets: c.put_budgets.clone(),
            rate_limits: c.put_rate_limits.clone(),
            ..Default::default()
        };
        let top = p.budget_ids["global"][0].clone();
        ms[0].budget_shares = vec![BudgetShare {
            source_budget_id: top.clone(),
            share_value: 30.0,
            share_type: share::PERCENT.into(),
            budget_id: String::new(),
        }];
        let c = rebuild(&mut p, &mut ms, &gov, &HashSet::new());
        let b = c
            .put_budgets
            .iter()
            .find(|b| b.id == ms[0].budget_shares[0].budget_id)
            .unwrap();
        assert_eq!(b.max_limit, 1500.0);
        // Switching to equal replaces hand caps.
        gov.budgets = c.put_budgets.clone();
        p.split_policy = split::EQUAL.into();
        rebuild(&mut p, &mut ms, &gov, &HashSet::new());
        assert!(
            ms[0]
                .budget_shares
                .iter()
                .all(|s| s.share_type == share::EQUAL)
        );
        assert_eq!(ms[0].budget_shares.len(), 2);
    }

    #[test]
    fn budget_lines_match_by_id_and_reset_on_request() {
        let mut p = project();
        let c = build_counters(&mut p, &GovernanceData::default(), &HashSet::new());
        let mut gov = GovernanceData {
            budgets: c.put_budgets,
            ..Default::default()
        };
        let id = p.budgets[0].id.clone();
        gov.budgets
            .iter_mut()
            .find(|b| b.id == id)
            .unwrap()
            .current_usage = 42.0;
        p.budgets[0].max_limit = 6000.0;
        let c = build_counters(&mut p, &gov, &HashSet::new());
        let b = c.put_budgets.iter().find(|b| b.id == id).unwrap();
        assert_eq!((b.max_limit, b.current_usage), (6000.0, 42.0));
        let c = build_counters(&mut p, &gov, &HashSet::from([id.clone()]));
        assert_eq!(
            c.put_budgets
                .iter()
                .find(|b| b.id == id)
                .unwrap()
                .current_usage,
            0.0
        );
    }
}
