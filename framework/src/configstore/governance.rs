//! Governance entities (Bifrost `configstore/tables` governance_*): virtual
//! keys, teams, customers, budgets, rate limits, model configs, routing rules
//! and pricing overrides.
//!
//! Each entity is a JSON document in `governance_docs` keyed by (kind, id).
//! Relationships are ids inside the documents (budgets carry their owner id,
//! entities carry `rate_limit_id`), mirroring Bifrost's foreign keys.

use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use super::{ConfigStore, Result, now_rfc3339};

pub const KIND_BUDGET: &str = "budget";
pub const KIND_RATE_LIMIT: &str = "rate_limit";
pub const KIND_CUSTOMER: &str = "customer";
pub const KIND_TEAM: &str = "team";
pub const KIND_VIRTUAL_KEY: &str = "virtual_key";
pub const KIND_MODEL_CONFIG: &str = "model_config";
pub const KIND_ROUTING_RULE: &str = "routing_rule";
pub const KIND_MODEL_ROUTER: &str = "model_router";
/// A signal: a named System-1 question routing rules read (`signals.<name>`).
pub const KIND_ROUTING_SIGNAL: &str = "routing_signal";
pub const KIND_ROUTING_PROJECTION: &str = "routing_projection";
pub const KIND_PRICING_OVERRIDE: &str = "pricing_override";

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Budget {
    #[serde(default)]
    pub id: String,
    pub max_limit: f64,
    pub reset_duration: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_config: Option<Value>,
    #[serde(default)]
    pub current_usage: f64,
    #[serde(default)]
    pub last_reset: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_aligned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_cycles_remaining: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_config_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_config_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub business_unit_id: Option<String>,
    /// Owned by an access profile copy (see `org::ProfileCopy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_copy_id: Option<String>,
    /// A profile copy budget's scope: `global`, `provider:<p>`, `model:<p>/<m>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Owned by a project, or by a member's slice of one (`crate::projects`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RateLimit {
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_max_limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_reset_duration: Option<String>,
    #[serde(default)]
    pub token_current_usage: i64,
    #[serde(default)]
    pub token_last_reset: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_max_limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_reset_duration: Option<String>,
    #[serde(default)]
    pub request_current_usage: i64,
    #[serde(default)]
    pub request_last_reset: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_aligned: Option<bool>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Customer {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub calendar_aligned: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Team {
    pub id: String,
    pub name: String,
    /// First linked customer (kept for clients that know one customer per team).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_id: Option<String>,
    /// Every customer the team belongs to (Bifrost Enterprise: many).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub customer_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub calendar_aligned: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

/// A virtual key's per-provider policy (Bifrost `TableVirtualKeyProviderConfig`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct VkProviderConfig {
    pub id: i64,
    #[serde(default)]
    pub virtual_key_id: String,
    pub provider: String,
    #[serde(default)]
    pub weight: Option<f64>,
    /// `["*"]` = all models; empty = none (Bifrost v2 deny-by-default).
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub blacklisted_models: Vec<String>,
    /// `["*"]` = all keys of the provider.
    #[serde(default)]
    pub key_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_id: Option<String>,
}

impl VkProviderConfig {
    pub fn allows_model(&self, model: &str) -> bool {
        let blocked = self
            .blacklisted_models
            .iter()
            .any(|m| m == "*" || m == model);
        let allowed = self.allowed_models.iter().any(|m| m == "*" || m == model);
        allowed && !blocked
    }

    pub fn allows_all_keys(&self) -> bool {
        self.key_ids.iter().any(|k| k == "*")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct VirtualKey {
    pub id: String,
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub business_unit_id: Option<String>,
    /// Owning user (a key has at most one owner: user, team, business unit or customer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// Who created the key (data access: "keys they created").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_id: Option<String>,
    #[serde(default = "default_true")]
    pub is_active: bool,
    #[serde(default)]
    pub allow_all_providers: bool,
    #[serde(default)]
    pub calendar_aligned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after_expire: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_content_logging: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    #[serde(default)]
    pub provider_configs: Vec<VkProviderConfig>,
    #[serde(default)]
    pub mcp_configs: Vec<Value>,
    /// Relays this key may call (`[{"relay_name": "…"}]`); none = no relay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relay_grants: Vec<Value>,
    /// Pre-rotation value, still accepted until `previous_value_expires_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_value_expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotated_at: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_true() -> bool {
    true
}

/// Who owns a virtual key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VkOwner<'a> {
    User(&'a str),
    Team(&'a str),
    BusinessUnit(&'a str),
    Customer(&'a str),
    None,
}

impl VirtualKey {
    /// The key's single owner. Legacy keys carrying both a team and a customer
    /// are owned by the team.
    pub fn owner(&self) -> VkOwner<'_> {
        if let Some(u) = self.user_id.as_deref().filter(|s| !s.is_empty()) {
            VkOwner::User(u)
        } else if let Some(t) = self.team_id.as_deref().filter(|s| !s.is_empty()) {
            VkOwner::Team(t)
        } else if let Some(b) = self.business_unit_id.as_deref().filter(|s| !s.is_empty()) {
            VkOwner::BusinessUnit(b)
        } else if let Some(c) = self.customer_id.as_deref().filter(|s| !s.is_empty()) {
            VkOwner::Customer(c)
        } else {
            VkOwner::None
        }
    }

    /// Make `owner` the key's only owner.
    pub fn set_owner(&mut self, owner: VkOwner<'_>) {
        self.user_id = None;
        self.team_id = None;
        self.business_unit_id = None;
        self.customer_id = None;
        match owner {
            VkOwner::User(u) => self.user_id = Some(u.into()),
            VkOwner::Team(t) => self.team_id = Some(t.into()),
            VkOwner::BusinessUnit(b) => self.business_unit_id = Some(b.into()),
            VkOwner::Customer(c) => self.customer_id = Some(c.into()),
            VkOwner::None => {}
        }
    }

    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at
            .as_deref()
            .and_then(parse_time)
            .is_some_and(|t| t <= now)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelConfig {
    pub id: String,
    pub model_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub calendar_aligned: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_scope() -> String {
    "global".into()
}

impl Team {
    /// Every linked customer (`customer_ids`, or the legacy single `customer_id`).
    pub fn customer_ids(&self) -> Vec<String> {
        let mut out = self.customer_ids.clone();
        if let Some(c) = self.customer_id.as_ref().filter(|c| !c.is_empty())
            && !out.contains(c)
        {
            out.insert(0, c.clone());
        }
        out
    }

    /// Replace the customer links (keeps `customer_id` = the first).
    pub fn set_customer_ids(&mut self, ids: Vec<String>) {
        let mut seen = Vec::new();
        for id in ids {
            if !id.is_empty() && !seen.contains(&id) {
                seen.push(id);
            }
        }
        self.customer_id = seen.first().cloned();
        self.customer_ids = seen;
    }
}

impl ModelConfig {
    /// Whether this config governs `provider/model` (model `*` = every model of the provider).
    pub fn matches(&self, provider: &str, model: &str) -> bool {
        let provider_ok = self
            .provider
            .as_deref()
            .is_none_or(|p| p.is_empty() || p == provider);
        provider_ok && (self.model_name == "*" || self.model_name == model)
    }
}

/// Everything governance needs, loaded in one pass.
#[derive(Debug, Clone, Default)]
pub struct GovernanceData {
    pub budgets: Vec<Budget>,
    pub rate_limits: Vec<RateLimit>,
    pub customers: Vec<Customer>,
    pub teams: Vec<Team>,
    pub virtual_keys: Vec<VirtualKey>,
    pub model_configs: Vec<ModelConfig>,
    pub routing_rules: Vec<Value>,
    pub model_routers: Vec<Value>,
    pub routing_signals: Vec<Value>,
    pub routing_projections: Vec<Value>,
    pub pricing_overrides: Vec<Value>,
}

impl GovernanceData {
    pub fn budget(&self, id: &str) -> Option<&Budget> {
        self.budgets.iter().find(|b| b.id == id)
    }
    pub fn rate_limit(&self, id: Option<&str>) -> Option<&RateLimit> {
        let id = id?;
        self.rate_limits.iter().find(|r| r.id == id)
    }
    pub fn team(&self, id: Option<&str>) -> Option<&Team> {
        let id = id?;
        self.teams.iter().find(|t| t.id == id)
    }
    pub fn customer(&self, id: Option<&str>) -> Option<&Customer> {
        let id = id?;
        self.customers.iter().find(|c| c.id == id)
    }
    pub fn budgets_where(&self, f: impl Fn(&Budget) -> bool) -> Vec<Budget> {
        self.budgets.iter().filter(|b| f(b)).cloned().collect()
    }
    pub fn next_provider_config_id(&self) -> i64 {
        self.virtual_keys
            .iter()
            .flat_map(|v| v.provider_configs.iter().map(|p| p.id))
            .max()
            .unwrap_or(0)
            + 1
    }
}

// ------------------------------------------------------------------ store

impl ConfigStore {
    pub async fn doc_put<T: Serialize>(
        &self,
        kind: &str,
        id: &str,
        name: &str,
        doc: &T,
    ) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO governance_docs (kind, id, name, data, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(kind, id) DO UPDATE SET name = excluded.name, data = excluded.data, updated_at = excluded.updated_at",
        )
        .bind(kind)
        .bind(id)
        .bind(name)
        .bind(serde_json::to_string(doc)?)
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn doc_get<T: DeserializeOwned>(&self, kind: &str, id: &str) -> Result<Option<T>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT data FROM governance_docs WHERE kind = ? AND id = ?")
                .bind(kind)
                .bind(id)
                .fetch_optional(self.pool())
                .await?;
        Ok(match row {
            Some((d,)) => Some(serde_json::from_str(&d)?),
            None => None,
        })
    }

    pub async fn doc_list<T: DeserializeOwned>(&self, kind: &str) -> Result<Vec<T>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT data FROM governance_docs WHERE kind = ? ORDER BY created_at, id",
        )
        .bind(kind)
        .fetch_all(self.pool())
        .await?;
        rows.into_iter()
            .map(|(d,)| serde_json::from_str(&d).map_err(Into::into))
            .collect()
    }

    pub async fn doc_delete(&self, kind: &str, id: &str) -> Result<bool> {
        let r = sqlx::query("DELETE FROM governance_docs WHERE kind = ? AND id = ?")
            .bind(kind)
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn load_governance(&self) -> Result<GovernanceData> {
        Ok(GovernanceData {
            budgets: self.doc_list(KIND_BUDGET).await?,
            rate_limits: self.doc_list(KIND_RATE_LIMIT).await?,
            customers: self.doc_list(KIND_CUSTOMER).await?,
            teams: self.doc_list(KIND_TEAM).await?,
            virtual_keys: self.doc_list(KIND_VIRTUAL_KEY).await?,
            model_configs: self.doc_list(KIND_MODEL_CONFIG).await?,
            routing_rules: self.doc_list(KIND_ROUTING_RULE).await?,
            model_routers: self.doc_list(KIND_MODEL_ROUTER).await?,
            routing_signals: self.doc_list(KIND_ROUTING_SIGNAL).await?,
            routing_projections: self.doc_list(KIND_ROUTING_PROJECTION).await?,
            pricing_overrides: self.doc_list(KIND_PRICING_OVERRIDE).await?,
        })
    }

    pub async fn put_budget(&self, b: &Budget) -> Result<()> {
        self.doc_put(KIND_BUDGET, &b.id, "", b).await
    }
    pub async fn put_rate_limit(&self, r: &RateLimit) -> Result<()> {
        self.doc_put(KIND_RATE_LIMIT, &r.id, "", r).await
    }
    pub async fn put_customer(&self, c: &Customer) -> Result<()> {
        self.doc_put(KIND_CUSTOMER, &c.id, &c.name, c).await
    }
    pub async fn put_team(&self, t: &Team) -> Result<()> {
        self.doc_put(KIND_TEAM, &t.id, &t.name, t).await
    }
    pub async fn put_virtual_key(&self, v: &VirtualKey) -> Result<()> {
        self.doc_put(KIND_VIRTUAL_KEY, &v.id, &v.name, v).await
    }
    pub async fn put_model_config(&self, m: &ModelConfig) -> Result<()> {
        self.doc_put(KIND_MODEL_CONFIG, &m.id, &m.model_name, m)
            .await
    }

    /// Persist usage counters only (leaves limits untouched if the doc changed meanwhile).
    pub async fn save_budget_usage(
        &self,
        id: &str,
        current_usage: f64,
        last_reset: &str,
    ) -> Result<()> {
        if let Some(mut b) = self.doc_get::<Budget>(KIND_BUDGET, id).await? {
            b.current_usage = current_usage;
            b.last_reset = last_reset.to_string();
            self.put_budget(&b).await?;
        }
        Ok(())
    }

    pub async fn save_rate_limit_usage(&self, usage: &RateLimit) -> Result<()> {
        if let Some(mut r) = self
            .doc_get::<RateLimit>(KIND_RATE_LIMIT, &usage.id)
            .await?
        {
            r.token_current_usage = usage.token_current_usage;
            r.token_last_reset = usage.token_last_reset.clone();
            r.request_current_usage = usage.request_current_usage;
            r.request_last_reset = usage.request_last_reset.clone();
            self.put_rate_limit(&r).await?;
        }
        Ok(())
    }
}

// ------------------------------------------------------- reset windows

/// A reset period: fixed length or calendar months.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Period {
    Fixed(Duration),
    Months(u32),
}

/// Parse a Bifrost reset duration: `30s`, `5m`, `1h`, `1d`, `1w`, `1M`, `1Q`, `1Y`
/// (also Go-style compound durations such as `1h30m`).
pub fn parse_period(s: &str) -> Option<Period> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    if let Ok(n) = num.parse::<i64>() {
        if n <= 0 {
            return None;
        }
        let p = match unit {
            "s" => Period::Fixed(Duration::seconds(n)),
            "m" => Period::Fixed(Duration::minutes(n)),
            "h" => Period::Fixed(Duration::hours(n)),
            "d" => Period::Fixed(Duration::days(n)),
            "w" => Period::Fixed(Duration::weeks(n)),
            "M" => Period::Months(n as u32),
            "Q" => Period::Months(3 * n as u32),
            "Y" | "y" => Period::Months(12 * n as u32),
            _ => return parse_compound(s).map(Period::Fixed),
        };
        return Some(p);
    }
    parse_compound(s).map(Period::Fixed)
}

fn parse_compound(s: &str) -> Option<Duration> {
    let mut total = Duration::zero();
    let mut rest = s;
    while !rest.is_empty() {
        let i = rest.find(|c: char| !c.is_ascii_digit())?;
        let n: i64 = rest[..i].parse().ok()?;
        let tail = &rest[i..];
        let j = tail
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(tail.len());
        total += match &tail[..j] {
            "ms" => Duration::milliseconds(n),
            "s" => Duration::seconds(n),
            "m" => Duration::minutes(n),
            "h" => Duration::hours(n),
            _ => return None,
        };
        rest = &tail[j..];
    }
    (total > Duration::zero()).then_some(total)
}

pub fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn add_months(t: DateTime<Utc>, months: u32) -> DateTime<Utc> {
    t.checked_add_months(chrono::Months::new(months))
        .unwrap_or(t)
}

/// Start of the calendar period containing `now` (day, ISO week, month, quarter, year).
pub fn calendar_start(
    now: DateTime<Utc>,
    period: Period,
    quarter_start_month: u32,
) -> DateTime<Utc> {
    let day = Utc
        .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
        .unwrap();
    match period {
        Period::Fixed(d) if d >= Duration::weeks(1) => {
            day - Duration::days(now.weekday().num_days_from_monday() as i64)
        }
        Period::Fixed(d) if d >= Duration::days(1) => day,
        Period::Fixed(_) => now,
        Period::Months(m) => {
            let month0 = now.month0();
            let start = if m % 12 == 0 {
                0
            } else if m % 3 == 0 {
                let off = quarter_start_month.saturating_sub(1) % 3;
                ((month0 + 12 - off) / 3 * 3 + off) % 12
            } else {
                month0
            };
            let year = if start > month0 {
                now.year() - 1
            } else {
                now.year()
            };
            Utc.with_ymd_and_hms(year, start + 1, 1, 0, 0, 0).unwrap()
        }
    }
}

/// When a window that started at `last_reset` ends.
pub fn window_end(last_reset: DateTime<Utc>, period: Period) -> DateTime<Utc> {
    match period {
        Period::Fixed(d) => last_reset + d,
        Period::Months(m) => add_months(last_reset, m),
    }
}

/// Reset `(usage, last_reset)` when the window has elapsed. Returns the new
/// window start when a reset happened.
pub fn check_window(
    last_reset: &str,
    duration: &str,
    calendar_aligned: bool,
    quarter_start_month: u32,
    now: DateTime<Utc>,
) -> Option<String> {
    let period = parse_period(duration)?;
    let elapsed = match parse_time(last_reset) {
        Some(t) => window_end(t, period) <= now,
        None => true,
    };
    if !elapsed {
        return None;
    }
    let start = if calendar_aligned {
        calendar_start(now, period, quarter_start_month)
    } else {
        now
    };
    Some(start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

impl Budget {
    fn quarter_start(&self) -> u32 {
        self.reset_config
            .as_ref()
            .and_then(|c| c.get("quarter_start_month"))
            .and_then(Value::as_u64)
            .unwrap_or(1) as u32
    }

    /// Limit including an active override.
    pub fn effective_limit(&self) -> f64 {
        match (self.override_amount, self.override_mode.as_deref()) {
            (Some(a), Some("forever")) => self.max_limit + a,
            (Some(a), Some("cycles")) if self.override_cycles_remaining.unwrap_or(0) > 0 => {
                self.max_limit + a
            }
            _ => self.max_limit,
        }
    }

    pub fn exhausted(&self) -> bool {
        self.current_usage >= self.effective_limit()
    }

    /// Apply a window reset if due. Returns true when state changed.
    pub fn maybe_reset(&mut self, now: DateTime<Utc>) -> bool {
        let Some(start) = check_window(
            &self.last_reset,
            &self.reset_duration,
            self.calendar_aligned.unwrap_or(false),
            self.quarter_start(),
            now,
        ) else {
            return false;
        };
        let first = self.last_reset.is_empty();
        self.current_usage = 0.0;
        self.last_reset = start;
        if !first && self.override_mode.as_deref() == Some("cycles") {
            let left = self.override_cycles_remaining.unwrap_or(0) - 1;
            if left <= 0 {
                self.override_amount = None;
                self.override_mode = None;
                self.override_cycles_remaining = None;
            } else {
                self.override_cycles_remaining = Some(left);
            }
        }
        true
    }
}

impl RateLimit {
    pub fn maybe_reset(&mut self, now: DateTime<Utc>) -> bool {
        let cal = self.calendar_aligned.unwrap_or(false);
        let mut changed = false;
        if let Some(d) = self.token_reset_duration.as_deref()
            && let Some(start) = check_window(&self.token_last_reset, d, cal, 1, now)
        {
            self.token_current_usage = 0;
            self.token_last_reset = start;
            changed = true;
        }
        if let Some(d) = self.request_reset_duration.as_deref()
            && let Some(start) = check_window(&self.request_last_reset, d, cal, 1, now)
        {
            self.request_current_usage = 0;
            self.request_last_reset = start;
            changed = true;
        }
        changed
    }

    pub fn tokens_exhausted(&self) -> bool {
        self.token_max_limit
            .is_some_and(|m| self.token_current_usage >= m)
    }

    pub fn requests_exhausted(&self) -> bool {
        self.request_max_limit
            .is_some_and(|m| self.request_current_usage >= m)
    }

    pub fn is_empty(&self) -> bool {
        self.token_max_limit.is_none() && self.request_max_limit.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods() {
        assert_eq!(
            parse_period("30s"),
            Some(Period::Fixed(Duration::seconds(30)))
        );
        assert_eq!(parse_period("1M"), Some(Period::Months(1)));
        assert_eq!(parse_period("1Q"), Some(Period::Months(3)));
        assert_eq!(
            parse_period("1h30m"),
            Some(Period::Fixed(Duration::minutes(90)))
        );
        assert_eq!(parse_period("abc"), None);
        assert_eq!(parse_period("0s"), None);
    }

    #[test]
    fn calendar() {
        let now = Utc.with_ymd_and_hms(2026, 11, 12, 15, 4, 5).unwrap();
        assert_eq!(
            calendar_start(now, Period::Months(1), 1),
            Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()
        );
        assert_eq!(
            calendar_start(now, Period::Months(3), 1),
            Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap()
        );
        assert_eq!(
            calendar_start(now, Period::Months(3), 4),
            Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap()
        );
        assert_eq!(
            calendar_start(now, Period::Months(3), 2),
            Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()
        );
        assert_eq!(
            calendar_start(now, Period::Fixed(Duration::weeks(1)), 1),
            Utc.with_ymd_and_hms(2026, 11, 9, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn budget_reset_and_override() {
        let now = Utc::now();
        let mut b = Budget {
            id: "b".into(),
            max_limit: 1.0,
            reset_duration: "1h".into(),
            current_usage: 2.0,
            last_reset: (now - Duration::hours(2)).to_rfc3339(),
            override_amount: Some(5.0),
            override_mode: Some("cycles".into()),
            override_cycles_remaining: Some(1),
            ..Default::default()
        };
        assert_eq!(b.effective_limit(), 6.0);
        assert!(b.maybe_reset(now));
        assert_eq!(b.current_usage, 0.0);
        assert_eq!(b.override_amount, None);
        assert!(!b.maybe_reset(now));
    }

    #[tokio::test]
    async fn doc_roundtrip() {
        let s = super::super::test_store().await;
        let t = Team {
            id: "t1".into(),
            name: "Team".into(),
            ..Default::default()
        };
        s.put_team(&t).await.unwrap();
        assert_eq!(s.doc_get::<Team>(KIND_TEAM, "t1").await.unwrap(), Some(t));
        assert_eq!(s.load_governance().await.unwrap().teams.len(), 1);
        assert!(s.doc_delete(KIND_TEAM, "t1").await.unwrap());
    }
}
