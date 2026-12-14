//! Governance management API (Bifrost `handlers/governance.go`, `routing.go`):
//! virtual keys, teams, customers, budgets, rate limits, usage stats/reset,
//! model configs, provider governance, pricing overrides and routing rules.
//!
//! Every mutation reloads the governance plugin. Reads overlay the plugin's
//! live usage counters so `current_usage` is always current.

use std::collections::{HashMap, HashSet};

use axum::{
    Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::HeaderMap,
    routing::{get, post, put},
};
use chrono::Utc;
use ogr_framework::configstore::governance::{
    KIND_BUDGET, KIND_CUSTOMER, KIND_MODEL_CONFIG, KIND_PRICING_OVERRIDE, KIND_RATE_LIMIT,
    KIND_ROUTING_RULE, KIND_TEAM, KIND_VIRTUAL_KEY, calendar_start, parse_period, parse_time,
};
use ogr_framework::configstore::seed::generate_vk_value;
use ogr_framework::configstore::{
    Budget, ConfigStore, Customer, GovernanceData, ModelConfig, RateLimit, StoredKey, Team,
    VirtualKey, VkProviderConfig,
};
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use super::identity::Caller;
use super::org::scoped;
use crate::state::{AppState, SharedState};
use ogr_framework::configstore::org::holder;
use ogr_framework::configstore::{OrgData, VkOwner};

type Q = Query<HashMap<String, String>>;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/governance/virtual-keys",
            get(list_vks).post(create_vk),
        )
        .route("/api/governance/virtual-keys/rotate", post(rotate_vks))
        .route("/api/governance/virtual-keys/quota", get(vk_quota))
        .route(
            "/api/governance/virtual-keys/{vk_id}",
            get(get_vk).put(update_vk).delete(delete_vk),
        )
        .route(
            "/api/governance/virtual-keys/{vk_id}/rotate",
            post(rotate_vk),
        )
        .route(
            "/api/governance/virtual-keys/{vk_id}/budgets/{budget_id}/override",
            put(set_budget_override).delete(clear_budget_override),
        )
        .route("/api/governance/teams", get(list_teams).post(create_team))
        .route(
            "/api/governance/teams/{team_id}",
            get(get_team).put(update_team).delete(delete_team),
        )
        .route(
            "/api/governance/customers",
            get(list_customers).post(create_customer),
        )
        .route(
            "/api/governance/customers/{customer_id}",
            get(get_customer)
                .put(update_customer)
                .delete(delete_customer),
        )
        .route("/api/governance/budgets", get(list_budgets))
        .route(
            "/api/governance/budgets/{id}",
            get(get_budget).put(update_budget).delete(delete_budget),
        )
        .route("/api/governance/rate-limits", get(list_rate_limits))
        .route(
            "/api/governance/rate-limits/{id}",
            get(get_rate_limit)
                .put(update_rate_limit)
                .delete(delete_rate_limit),
        )
        .route("/api/governance/usage-stats", get(usage_stats))
        .route("/api/governance/usage-reset", post(usage_reset))
        .route(
            "/api/governance/model-configs",
            get(list_model_configs).post(create_model_config),
        )
        .route(
            "/api/governance/model-configs/{id}",
            get(get_model_config)
                .put(update_model_config)
                .delete(delete_model_config),
        )
        .route("/api/governance/providers", get(list_provider_governance))
        .route(
            "/api/governance/providers/{provider}",
            put(update_provider_governance).delete(delete_provider_governance),
        )
        .route(
            "/api/governance/pricing-overrides",
            get(list_pricing_overrides).post(create_pricing_override),
        )
        .route(
            "/api/governance/pricing-overrides/{id}",
            put(update_pricing_override).delete(delete_pricing_override),
        )
        .route(
            "/api/governance/routing-rules",
            get(list_routing_rules).post(create_routing_rule),
        )
        .route(
            "/api/governance/routing-rules/{id}",
            get(get_routing_rule)
                .put(update_routing_rule)
                .delete(delete_routing_rule),
        )
        .route(
            "/api/routing/rules",
            get(list_routing_rules).post(create_routing_rule),
        )
        .route(
            "/api/routing/rules/{id}",
            get(get_routing_rule)
                .put(update_routing_rule)
                .delete(delete_routing_rule),
        )
}

// ============================================================ helpers

pub(crate) fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) async fn load(state: &AppState) -> Result<GovernanceData, ApiErr> {
    let mut d = state.store.load_governance().await?;
    state.governance.overlay(&mut d);
    Ok(d)
}

pub(crate) async fn reload(state: &AppState) {
    if let Err(e) = state.governance.reload().await {
        tracing::warn!(error = %e, "governance reload failed");
    }
}

pub(crate) fn to_v<T: serde::Serialize>(t: &T) -> Value {
    serde_json::to_value(t).unwrap_or(Value::Null)
}

pub(crate) fn opt_str(p: &Map<String, Value>, k: &str) -> Option<String> {
    p.get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

pub(crate) fn bool_field(p: &Map<String, Value>, k: &str) -> Option<bool> {
    p.get(k).and_then(Value::as_bool)
}

pub(crate) fn str_list(v: &Value) -> Result<Vec<String>, ApiErr> {
    match v {
        Value::Null => Ok(vec![]),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(String::from)
                    .ok_or_else(|| err(400, "expected an array of strings"))
            })
            .collect(),
        _ => Err(err(400, "expected an array of strings")),
    }
}

/// Bifrost list envelope: without `limit` everything is returned.
pub(crate) fn paginate(mut items: Vec<Value>, q: &HashMap<String, String>, key: &str) -> Value {
    if let Some(search) = q
        .get("search")
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty())
    {
        items.retain(|v| {
            ["name", "model_name", "pattern", "description"]
                .iter()
                .any(|f| {
                    v.get(*f)
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.to_lowercase().contains(&search))
                })
        });
    }
    let total = items.len();
    match q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .filter(|l| *l > 0)
    {
        Some(limit) => {
            let offset = q.get("offset").and_then(|o| o.parse().ok()).unwrap_or(0);
            let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
            json!({ key: page, "count": page.len(), "total_count": total, "limit": limit, "offset": offset })
        }
        None => {
            json!({ key: items, "count": total, "total_count": total, "limit": total, "offset": 0 })
        }
    }
}

// ---------------------------------------------------------- budgets

struct BudgetReq {
    id: Option<String>,
    max_limit: f64,
    reset_duration: String,
    reset_config: Option<Value>,
}

fn parse_budget_req(v: &Value) -> Result<BudgetReq, ApiErr> {
    let max_limit = v
        .get("max_limit")
        .and_then(Value::as_f64)
        .ok_or_else(|| err(400, "budget max_limit is required"))?;
    if max_limit < 0.0 {
        return Err(err(400, "budget max_limit cannot be negative"));
    }
    let reset_duration = v
        .get("reset_duration")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if parse_period(&reset_duration).is_none() {
        return Err(err(
            400,
            format!(
                "invalid budget reset_duration '{reset_duration}' (use e.g. 30s, 5m, 1h, 1d, 1w, 1M, 1Q, 1Y)"
            ),
        ));
    }
    let reset_config = v.get("reset_config").filter(|c| c.is_object()).cloned();
    if reset_config.is_some() && !reset_duration.ends_with('Q') {
        return Err(err(
            400,
            "reset_config is only valid on a quarterly ('1Q') budget",
        ));
    }
    Ok(BudgetReq {
        id: v
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from),
        max_limit,
        reset_duration,
        reset_config,
    })
}

fn window_start(duration: &str, calendar: bool) -> String {
    let now = Utc::now();
    let t = match (calendar, parse_period(duration)) {
        (true, Some(p)) => calendar_start(now, p, 1),
        _ => now,
    };
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn budget_list_req(p: &Map<String, Value>) -> Option<Vec<Value>> {
    match p.get("budgets") {
        Some(Value::Array(a)) => Some(a.clone()),
        Some(Value::Null) | None => match p.get("budget") {
            Some(b) if b.is_object() => Some(vec![b.clone()]),
            _ => None,
        },
        Some(_) => Some(vec![]),
    }
}

/// Reconcile an owner's budgets against the desired set (match by id, then by
/// reset window). Usage of matched budgets is kept.
pub(crate) fn reconcile_budgets(
    existing: &[Budget],
    desired: &[Value],
    calendar: bool,
    owner: &dyn Fn(&mut Budget),
) -> Result<(Vec<Budget>, Vec<String>), ApiErr> {
    let reqs: Vec<BudgetReq> = desired
        .iter()
        .map(parse_budget_req)
        .collect::<Result<_, _>>()?;
    let mut seen = HashSet::new();
    for r in &reqs {
        if !seen.insert(r.reset_duration.clone()) {
            return Err(err(
                400,
                format!(
                    "duplicate budget reset_duration '{}': each budget needs a distinct window",
                    r.reset_duration
                ),
            ));
        }
    }
    let mut used: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for r in reqs {
        let matched =
            r.id.as_ref()
                .and_then(|id| {
                    existing
                        .iter()
                        .find(|b| &b.id == id && !used.contains(&b.id))
                })
                .or_else(|| {
                    existing
                        .iter()
                        .find(|b| b.reset_duration == r.reset_duration && !used.contains(&b.id))
                });
        let b = match matched {
            Some(b) => {
                used.insert(b.id.clone());
                let mut b = b.clone();
                b.max_limit = r.max_limit;
                if b.reset_duration != r.reset_duration {
                    b.last_reset = window_start(&r.reset_duration, calendar);
                }
                b.reset_duration = r.reset_duration;
                b.reset_config = r.reset_config;
                b.calendar_aligned = calendar.then_some(true);
                b.updated_at = now();
                b
            }
            None => {
                let mut b = Budget {
                    id: new_id(),
                    max_limit: r.max_limit,
                    last_reset: window_start(&r.reset_duration, calendar),
                    reset_duration: r.reset_duration,
                    reset_config: r.reset_config,
                    calendar_aligned: calendar.then_some(true),
                    created_at: now(),
                    updated_at: now(),
                    ..Default::default()
                };
                owner(&mut b);
                b
            }
        };
        out.push(b);
    }
    let delete = existing
        .iter()
        .filter(|b| !used.contains(&b.id))
        .map(|b| b.id.clone())
        .collect();
    Ok((out, delete))
}

pub(crate) async fn save_budgets(
    store: &ConfigStore,
    put: &[Budget],
    delete: &[String],
) -> Result<(), ApiErr> {
    for b in put {
        store.put_budget(b).await?;
    }
    for id in delete {
        store.doc_delete(KIND_BUDGET, id).await?;
    }
    Ok(())
}

// ------------------------------------------------------- rate limits

/// Apply a create/update rate-limit request onto `existing`. `None` = no limits left.
fn rate_limit_from_req(
    v: &Value,
    existing: Option<RateLimit>,
    calendar: bool,
) -> Result<Option<RateLimit>, ApiErr> {
    let Some(o) = v.as_object() else {
        return Err(err(400, "rate_limit must be an object"));
    };
    let ts = now();
    let mut r = existing.unwrap_or_else(|| RateLimit {
        id: new_id(),
        token_last_reset: ts.clone(),
        request_last_reset: ts.clone(),
        created_at: ts.clone(),
        ..Default::default()
    });
    let int = |k: &str| -> Result<Option<Option<i64>>, ApiErr> {
        match o.get(k) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(x) => x
                .as_i64()
                .map(|n| Some(Some(n)))
                .ok_or_else(|| err(400, format!("{k} must be an integer"))),
        }
    };
    let s = |k: &str| -> Option<Option<String>> {
        match o.get(k) {
            None => None,
            Some(Value::String(x)) if !x.is_empty() => Some(Some(x.clone())),
            Some(_) => Some(None),
        }
    };
    if let Some(v) = int("token_max_limit")? {
        r.token_max_limit = v;
    }
    if let Some(v) = s("token_reset_duration") {
        if v != r.token_reset_duration {
            r.token_last_reset = v
                .as_deref()
                .map(|d| window_start(d, calendar))
                .unwrap_or(ts.clone());
        }
        r.token_reset_duration = v;
    }
    if let Some(v) = int("request_max_limit")? {
        r.request_max_limit = v;
    }
    if let Some(v) = s("request_reset_duration") {
        if v != r.request_reset_duration {
            r.request_last_reset = v
                .as_deref()
                .map(|d| window_start(d, calendar))
                .unwrap_or(ts.clone());
        }
        r.request_reset_duration = v;
    }
    for (max, dur, what) in [
        (r.token_max_limit, &r.token_reset_duration, "token"),
        (r.request_max_limit, &r.request_reset_duration, "request"),
    ] {
        if let Some(m) = max {
            if m <= 0 {
                return Err(err(400, format!("{what}_max_limit must be greater than 0")));
            }
            match dur.as_deref() {
                Some(d) if parse_period(d).is_some() => {}
                Some(d) => return Err(err(400, format!("invalid {what}_reset_duration '{d}'"))),
                None => {
                    return Err(err(
                        400,
                        format!("{what}_reset_duration is required when {what}_max_limit is set"),
                    ));
                }
            }
        }
    }
    r.calendar_aligned = calendar.then_some(true);
    r.updated_at = ts;
    Ok((!r.is_empty()).then_some(r))
}

/// Apply an entity's `rate_limit` field. Returns the new rate_limit_id.
pub(crate) async fn apply_rate_limit(
    store: &ConfigStore,
    current: Option<String>,
    req: Option<&Value>,
    calendar: bool,
) -> Result<Option<String>, ApiErr> {
    let Some(req) = req else { return Ok(current) };
    let existing = match &current {
        Some(id) => store.doc_get::<RateLimit>(KIND_RATE_LIMIT, id).await?,
        None => None,
    };
    if req.is_null() {
        if let Some(id) = current {
            store.doc_delete(KIND_RATE_LIMIT, &id).await?;
        }
        return Ok(None);
    }
    match rate_limit_from_req(req, existing, calendar)? {
        Some(r) => {
            store.put_rate_limit(&r).await?;
            Ok(Some(r.id))
        }
        None => {
            if let Some(id) = current {
                store.doc_delete(KIND_RATE_LIMIT, &id).await?;
            }
            Ok(None)
        }
    }
}

/// Validate a rate limit request without persisting (for create paths before ids exist).
pub(crate) fn validate_rate_limit_req(req: Option<&Value>) -> Result<(), ApiErr> {
    if let Some(v) = req.filter(|v| !v.is_null()) {
        rate_limit_from_req(v, None, false)?;
    }
    Ok(())
}

// ------------------------------------------------------- renderers

pub(crate) fn rl_json(d: &GovernanceData, id: Option<&str>) -> Option<Value> {
    d.rate_limit(id).map(to_v)
}

pub(crate) fn budgets_json(d: &GovernanceData, f: impl Fn(&Budget) -> bool) -> Value {
    Value::Array(d.budgets.iter().filter(|b| f(b)).map(to_v).collect())
}

fn customer_json(d: &GovernanceData, org: &OrgData, c: &Customer, with_teams: bool) -> Value {
    let mut v = to_v(c);
    let linked = |t: &&Team| t.customer_ids().contains(&c.id);
    v["business_units"] = Value::Array(
        org.business_units
            .iter()
            .filter(|b| b.customer_ids.contains(&c.id))
            .map(|b| json!({"id": b.id, "name": b.name}))
            .collect(),
    );
    if let Some(cp) = org.entity_copy(holder::CUSTOMER, &c.id) {
        v["access_profile"] = super::access_profiles::copy_json(d, cp);
    }
    v["budgets"] = budgets_json(d, |b| b.customer_id.as_deref() == Some(&c.id));
    if let Some(r) = rl_json(d, c.rate_limit_id.as_deref()) {
        v["rate_limit"] = r;
    }
    v["virtual_key_count"] = json!(
        d.virtual_keys
            .iter()
            .filter(|k| k.customer_id.as_deref() == Some(&c.id))
            .count()
    );
    v["team_count"] = json!(d.teams.iter().filter(linked).count());
    if with_teams {
        v["teams"] = Value::Array(d.teams.iter().filter(linked).map(to_v).collect());
    }
    v
}

fn team_json(d: &GovernanceData, org: &OrgData, t: &Team) -> Value {
    let mut v = to_v(t);
    let ids = t.customer_ids();
    if let Some(c) = d.customer(ids.first().map(String::as_str)) {
        v["customer"] = to_v(c);
    }
    v["customer_ids"] = json!(ids);
    v["customers"] = Value::Array(
        ids.iter()
            .filter_map(|c| d.customer(Some(c)))
            .map(|c| json!({"id": c.id, "name": c.name}))
            .collect(),
    );
    v["member_count"] = json!(org.members_of_team(&t.id).len());
    if let Some(cp) = org.entity_copy(holder::TEAM, &t.id) {
        v["access_profile"] = super::access_profiles::copy_json(d, cp);
    }
    v["budgets"] = budgets_json(d, |b| b.team_id.as_deref() == Some(&t.id));
    if let Some(r) = rl_json(d, t.rate_limit_id.as_deref()) {
        v["rate_limit"] = r;
    }
    v["virtual_key_count"] = json!(
        d.virtual_keys
            .iter()
            .filter(|k| k.team_id.as_deref() == Some(&t.id))
            .count()
    );
    v
}

pub(crate) fn db_key_json(k: &StoredKey) -> Value {
    json!({
        "key_id": k.id,
        "name": k.name,
        "provider_id": k.provider,
        "provider": k.provider,
        "models": k.models(),
        "enabled": k.enabled(),
    })
}

/// A key is managed by an access profile when its owner holds one: such a key
/// takes its access and limits from the profile, and only its name and
/// description can be edited.
pub(crate) fn vk_governed(org: &OrgData, vk: &VirtualKey) -> bool {
    match vk.owner() {
        VkOwner::User(u) => !org.copies_of(holder::USER, u).is_empty(),
        VkOwner::Team(t) => org.entity_copy(holder::TEAM, t).is_some(),
        VkOwner::BusinessUnit(b) => org.entity_copy(holder::BUSINESS_UNIT, b).is_some(),
        VkOwner::Customer(c) => org.entity_copy(holder::CUSTOMER, c).is_some(),
        VkOwner::None => false,
    }
}

pub(crate) fn vk_json(
    d: &GovernanceData,
    org: &OrgData,
    keys: &[StoredKey],
    vk: &VirtualKey,
) -> Value {
    let mut v = to_v(vk);
    let o = v.as_object_mut().expect("object");
    o.remove("previous_value");
    o.insert("agent_grants".into(), json!([]));
    o.insert("relay_grants".into(), json!([]));
    o.insert(
        "is_access_profile_managed".into(),
        json!(vk_governed(org, vk)),
    );
    o.insert(
        "assigned_user".into(),
        vk.user_id
            .as_deref()
            .and_then(|u| org.user(u))
            .map(|u| json!({"id": u.id, "name": u.name, "email": u.email}))
            .unwrap_or(Value::Null),
    );
    o.insert(
        "owner_type".into(),
        json!(match vk.owner() {
            VkOwner::User(_) => "user",
            VkOwner::Team(_) => "team",
            VkOwner::BusinessUnit(_) => "business_unit",
            VkOwner::Customer(_) => "customer",
            VkOwner::None => "none",
        }),
    );
    if let Some(b) = vk
        .business_unit_id
        .as_deref()
        .and_then(|b| org.business_unit(b))
    {
        o.insert("business_unit".into(), json!({"id": b.id, "name": b.name}));
    }
    o.insert(
        "mcp_configs".into(),
        crate::handlers::mcp::vk_mcp_configs_json(&vk.mcp_configs),
    );
    let pcs: Vec<Value> = vk
        .provider_configs
        .iter()
        .map(|pc| {
            let mut p = to_v(pc);
            p["allow_all_keys"] = json!(pc.allows_all_keys());
            p["keys"] = Value::Array(
                keys.iter()
                    .filter(|k| {
                        k.provider == pc.provider
                            && (pc.allows_all_keys() || pc.key_ids.contains(&k.id))
                    })
                    .map(db_key_json)
                    .collect(),
            );
            p["budgets"] = budgets_json(d, |b| b.provider_config_id == Some(pc.id));
            if let Some(r) = rl_json(d, pc.rate_limit_id.as_deref()) {
                p["rate_limit"] = r;
            }
            p
        })
        .collect();
    o.insert("provider_configs".into(), Value::Array(pcs));
    if let Some(t) = d.team(vk.team_id.as_deref()) {
        o.insert("team".into(), to_v(t));
    }
    if let Some(c) = d.customer(vk.customer_id.as_deref()) {
        o.insert("customer".into(), to_v(c));
    }
    o.insert(
        "budgets".into(),
        budgets_json(d, |b| b.virtual_key_id.as_deref() == Some(&vk.id)),
    );
    if let Some(r) = rl_json(d, vk.rate_limit_id.as_deref()) {
        o.insert("rate_limit".into(), r);
    }
    v
}

fn spent(d: &GovernanceData, vk: &VirtualKey) -> f64 {
    d.budgets
        .iter()
        .filter(|b| b.virtual_key_id.as_deref() == Some(&vk.id))
        .map(|b| b.current_usage)
        .sum()
}

// ===================================================== virtual keys

async fn list_vks(State(state): State<SharedState>, caller: Caller, Query(q): Q) -> ApiResult {
    let (d, org, _, vis) = scoped(&state, &caller, "VirtualKeys").await?;
    let keys = state.store.list_keys(None).await?;
    let mut vks: Vec<&VirtualKey> = d
        .virtual_keys
        .iter()
        .filter(|v| vis.sees_vk(v))
        .filter(|v| {
            q.get("user_id")
                .is_none_or(|u| v.user_id.as_ref() == Some(u))
        })
        .filter(|v| {
            q.get("business_unit_id")
                .is_none_or(|b| v.business_unit_id.as_ref() == Some(b))
        })
        .filter(|v| {
            q.get("team_id")
                .is_none_or(|t| v.team_id.as_ref() == Some(t))
        })
        .filter(|v| {
            q.get("customer_id")
                .is_none_or(|c| v.customer_id.as_ref() == Some(c))
        })
        .filter(|v| {
            q.iter()
                .filter_map(|(k, val)| k.strip_prefix("metadata_").map(|m| (m, val)))
                .all(|(m, val)| {
                    v.metadata
                        .as_ref()
                        .and_then(|md| md.get(m))
                        .and_then(Value::as_str)
                        == Some(val)
                })
        })
        .collect();
    let desc = match q.get("order").map(String::as_str) {
        Some(o) => o == "desc",
        None => matches!(
            q.get("sort_by").map(String::as_str),
            None | Some("created_at")
        ),
    };
    match q.get("sort_by").map(String::as_str) {
        Some("name") => vks.sort_by_key(|v| v.name.to_lowercase()),
        Some("status") => vks.sort_by_key(|v| v.is_active),
        Some("budget_spent") => vks.sort_by(|a, b| spent(&d, a).total_cmp(&spent(&d, b))),
        _ => vks.sort_by_key(|v| v.created_at.clone()),
    }
    if desc {
        vks.reverse();
    }
    let items = vks
        .into_iter()
        .map(|v| vk_json(&d, &org, &keys, v))
        .collect();
    ok(paginate(items, &q, "virtual_keys"))
}

async fn get_vk(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (d, org, _, vis) = scoped(&state, &caller, "VirtualKeys").await?;
    let keys = state.store.list_keys(None).await?;
    let vk = d
        .virtual_keys
        .iter()
        .find(|v| v.id == id && vis.sees_vk(v))
        .ok_or_else(|| err(404, "Virtual key not found"))?;
    let vmcps = state.mcp.virtual_mcp_ids_for_key(&id);
    ok(json!({ "virtual_key": vk_json(&d, &org, &keys, vk), "virtual_mcp_ids": vmcps }))
}

pub(crate) async fn render_vk(state: &AppState, id: &str, message: &str) -> ApiResult {
    let d = load(state).await?;
    let org = super::org::load_org(state).await?;
    let keys = state.store.list_keys(None).await?;
    let vk = d
        .virtual_keys
        .iter()
        .find(|v| v.id == id)
        .ok_or_else(|| err(404, "Virtual key not found"))?;
    ok(json!({ "message": message, "virtual_key": vk_json(&d, &org, &keys, vk) }))
}

/// The owner fields of a request: a key has at most one owner.
const OWNER_FIELDS: [&str; 4] = ["user_id", "team_id", "business_unit_id", "customer_id"];

fn validate_owner(d: &GovernanceData, org: &OrgData, vk: &VirtualKey) -> Result<(), ApiErr> {
    let set = [
        &vk.user_id,
        &vk.team_id,
        &vk.business_unit_id,
        &vk.customer_id,
    ]
    .iter()
    .filter(|x| x.is_some())
    .count();
    if set > 1 {
        return Err(err(
            400,
            "a virtual key has one owner: a user, a team, a business unit or a customer",
        ));
    }
    if let Some(u) = &vk.user_id
        && org.user(u).is_none()
    {
        return Err(err(400, format!("user {u} not found")));
    }
    if let Some(b) = &vk.business_unit_id
        && org.business_unit(b).is_none()
    {
        return Err(err(400, format!("business unit {b} not found")));
    }
    let (team, customer) = (&vk.team_id, &vk.customer_id);
    if let Some(t) = team
        && d.team(Some(t)).is_none()
    {
        return Err(err(400, format!("team {t} not found")));
    }
    if let Some(c) = customer
        && d.customer(Some(c)).is_none()
    {
        return Err(err(400, format!("customer {c} not found")));
    }
    Ok(())
}

fn validate_expiry(v: &Value) -> Result<Option<String>, ApiErr> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if s.is_empty() => Ok(None),
        Value::String(s) => {
            let t =
                parse_time(s).ok_or_else(|| err(400, "expires_at must be an RFC3339 timestamp"))?;
            if t <= Utc::now() {
                return Err(err(400, "expires_at must be in the future"));
            }
            Ok(Some(t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)))
        }
        _ => Err(err(400, "expires_at must be an RFC3339 timestamp")),
    }
}

fn pc_from_req(
    v: &Value,
    id: i64,
    vk_id: &str,
    existing: Option<&VkProviderConfig>,
) -> Result<VkProviderConfig, ApiErr> {
    let o = v
        .as_object()
        .ok_or_else(|| err(400, "provider_configs entries must be objects"))?;
    let provider =
        opt_str(o, "provider").ok_or_else(|| err(400, "provider config requires a provider"))?;
    let list = |k: &str, default: Vec<String>| -> Result<Vec<String>, ApiErr> {
        match o.get(k) {
            None => Ok(default),
            Some(x) => str_list(x),
        }
    };
    let ex = existing.cloned().unwrap_or_default();
    let weight = match o.get("weight") {
        None => existing.map(|e| e.weight).unwrap_or(Some(1.0)),
        Some(Value::Null) => None,
        Some(w) => Some(
            w.as_f64()
                .ok_or_else(|| err(400, "weight must be a number"))?,
        ),
    };
    Ok(VkProviderConfig {
        id,
        virtual_key_id: vk_id.to_string(),
        provider,
        weight,
        allowed_models: list(
            "allowed_models",
            if existing.is_some() {
                ex.allowed_models.clone()
            } else {
                vec!["*".into()]
            },
        )?,
        blacklisted_models: list("blacklisted_models", ex.blacklisted_models.clone())?,
        key_ids: list(
            "key_ids",
            if existing.is_some() {
                ex.key_ids.clone()
            } else {
                vec!["*".into()]
            },
        )?,
        rate_limit_id: ex.rate_limit_id,
    })
}

/// Apply a full desired `provider_configs` set to a key (budgets/rate limits included).
async fn apply_provider_configs(
    store: &ConfigStore,
    d: &GovernanceData,
    vk: &mut VirtualKey,
    desired: &[Value],
    calendar: bool,
) -> Result<(), ApiErr> {
    let mut seen = HashSet::new();
    let mut next_id = d.next_provider_config_id();
    let mut out = Vec::new();
    let mut kept = HashSet::new();
    for v in desired {
        let prov = v.get("provider").and_then(Value::as_str).unwrap_or("");
        if !seen.insert(prov.to_string()) {
            return Err(err(
                400,
                format!("duplicate provider config for provider {prov}"),
            ));
        }
        let req_id = v.get("id").and_then(Value::as_i64);
        let existing = vk
            .provider_configs
            .iter()
            .find(|pc| Some(pc.id) == req_id || pc.provider == prov)
            .cloned();
        let id = match &existing {
            Some(e) => e.id,
            None => {
                next_id += 1;
                next_id - 1
            }
        };
        let mut pc = pc_from_req(v, id, &vk.id, existing.as_ref())?;
        kept.insert(id);
        pc.rate_limit_id = apply_rate_limit(
            store,
            pc.rate_limit_id.clone(),
            v.get("rate_limit"),
            calendar,
        )
        .await?;
        if let Some(bs) = v.get("budgets").and_then(Value::as_array) {
            let current = d.budgets_where(|b| b.provider_config_id == Some(id));
            let (put, del) =
                reconcile_budgets(&current, bs, calendar, &|b| b.provider_config_id = Some(id))?;
            save_budgets(store, &put, &del).await?;
        }
        out.push(pc);
    }
    for old in &vk.provider_configs {
        if !kept.contains(&old.id) {
            let ids: Vec<String> = d
                .budgets_where(|b| b.provider_config_id == Some(old.id))
                .into_iter()
                .map(|b| b.id)
                .collect();
            save_budgets(store, &[], &ids).await?;
            if let Some(r) = &old.rate_limit_id {
                store.doc_delete(KIND_RATE_LIMIT, r).await?;
            }
        }
    }
    vk.provider_configs = out;
    Ok(())
}

async fn create_vk(State(state): State<SharedState>, caller: Caller, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let id = {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        let org = super::org::load_org(&state).await?;
        let access = super::identity::Access::from_org(&org, &caller);
        let name = opt_str(&p, "name").ok_or_else(|| err(400, "Virtual key name is required"))?;
        if d.virtual_keys.iter().any(|v| v.name == name) {
            return Err(err(
                409,
                format!("a virtual key named {name} already exists"),
            ));
        }
        // Members without CreateStandalone get a key of their own, governed
        // by their access profile.
        let forced_user = match &access.user {
            Some(u) if !access.can("VirtualKeys", "CreateStandalone") => Some(u.id.clone()),
            _ => None,
        };
        let (user_id, team_id, business_unit_id, customer_id) = match &forced_user {
            Some(u) => (Some(u.clone()), None, None, None),
            None => (
                opt_str(&p, "user_id"),
                opt_str(&p, "team_id"),
                opt_str(&p, "business_unit_id"),
                opt_str(&p, "customer_id"),
            ),
        };
        validate_rate_limit_req(p.get("rate_limit"))?;
        let calendar = bool_field(&p, "calendar_aligned").unwrap_or(false);
        let expires_at = validate_expiry(p.get("expires_at").unwrap_or(&Value::Null))?;
        let id = new_id();
        let budgets = match budget_list_req(&p) {
            Some(bs) => {
                reconcile_budgets(&[], &bs, calendar, &|b| b.virtual_key_id = Some(id.clone()))?.0
            }
            None => vec![],
        };
        let ts = now();
        let mut vk = VirtualKey {
            id: id.clone(),
            name,
            value: generate_vk_value(),
            description: opt_str(&p, "description").unwrap_or_default(),
            user_id,
            team_id,
            business_unit_id,
            customer_id,
            created_by: caller.user_id().map(String::from),
            rate_limit_id: None,
            is_active: bool_field(&p, "is_active").unwrap_or(true),
            allow_all_providers: bool_field(&p, "allow_all_providers").unwrap_or(false),
            calendar_aligned: calendar,
            expires_at,
            delete_after_expire: bool_field(&p, "delete_after_expire"),
            disable_content_logging: bool_field(&p, "disable_content_logging"),
            metadata: p
                .get("metadata")
                .and_then(Value::as_object)
                .cloned()
                .filter(|m| !m.is_empty()),
            mcp_configs: p
                .get("mcp_configs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            relay_grants: p
                .get("relay_grants")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            created_at: ts.clone(),
            updated_at: ts,
            ..Default::default()
        };
        validate_owner(&d, &org, &vk)?;
        if forced_user.is_some()
            && org
                .copies_of(holder::USER, vk.user_id.as_deref().unwrap_or(""))
                .is_empty()
        {
            return Err(err(
                403,
                "you need an access profile to create a virtual key: ask an administrator to assign one",
            ));
        }
        if vk_governed(&org, &vk) {
            // Access and limits come from the profile.
            vk.allow_all_providers = false;
        } else if let Some(pcs) = p.get("provider_configs").and_then(Value::as_array) {
            apply_provider_configs(&state.store, &d, &mut vk, pcs, calendar).await?;
        }
        if !vk_governed(&org, &vk) {
            vk.rate_limit_id =
                apply_rate_limit(&state.store, None, p.get("rate_limit"), calendar).await?;
        }
        if !vk_governed(&org, &vk) {
            save_budgets(&state.store, &budgets, &[]).await?;
        }
        state.store.put_virtual_key(&vk).await?;
        id
    };
    reload(&state).await;
    render_vk(&state, &id, "Virtual key created successfully").await
}

/// Fields of a profile-managed key that only the profile sets.
const LOCKED_FIELDS: &[&str] = &[
    "provider_configs",
    "budgets",
    "budget",
    "rate_limit",
    "allow_all_providers",
    "mcp_configs",
    "relay_grants",
    "calendar_aligned",
];

async fn update_vk(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let (d, org, _, vis) = scoped(&state, &caller, "VirtualKeys").await?;
        let mut vk = d
            .virtual_keys
            .iter()
            .find(|v| v.id == id && vis.sees_vk(v))
            .cloned()
            .ok_or_else(|| err(404, "Virtual key not found"))?;
        if vk_governed(&org, &vk)
            && let Some(f) = LOCKED_FIELDS
                .iter()
                .find(|f| p.get(**f).is_some_and(|v| !v.is_null()))
        {
            return Err(err(
                409,
                format!(
                    "this key is managed by an access profile: {f} comes from the profile; only name and description can be edited"
                ),
            ));
        }
        if let Some(name) = opt_str(&p, "name") {
            if d.virtual_keys.iter().any(|v| v.name == name && v.id != id) {
                return Err(err(
                    409,
                    format!("a virtual key named {name} already exists"),
                ));
            }
            vk.name = name;
        }
        if let Some(desc) = p.get("description").and_then(Value::as_str) {
            vk.description = desc.to_string();
        }
        // Naming a new owner replaces the old one (a key has one owner).
        if OWNER_FIELDS.iter().any(|f| p.contains_key(*f)) {
            let named: Vec<(&str, Option<String>)> = OWNER_FIELDS
                .iter()
                .filter(|f| p.contains_key(**f))
                .map(|f| (*f, opt_str(&p, f)))
                .collect();
            if named.iter().any(|(_, v)| v.is_some()) {
                vk.set_owner(VkOwner::None);
            }
            for (f, v) in named {
                match f {
                    "user_id" => vk.user_id = v,
                    "team_id" => vk.team_id = v,
                    "business_unit_id" => vk.business_unit_id = v,
                    _ => vk.customer_id = v,
                }
            }
        }
        validate_owner(&d, &org, &vk)?;
        if let Some(b) = bool_field(&p, "is_active") {
            vk.is_active = b;
        }
        if let Some(b) = bool_field(&p, "allow_all_providers") {
            vk.allow_all_providers = b;
        }
        if let Some(b) = bool_field(&p, "calendar_aligned") {
            vk.calendar_aligned = b;
        }
        if let Some(e) = p.get("expires_at") {
            vk.expires_at = validate_expiry(e)?;
        }
        if p.contains_key("delete_after_expire") {
            vk.delete_after_expire = bool_field(&p, "delete_after_expire");
        }
        if p.contains_key("disable_content_logging") {
            vk.disable_content_logging = bool_field(&p, "disable_content_logging");
        }
        if let Some(m) = p.get("metadata") {
            vk.metadata = m.as_object().cloned().filter(|m| !m.is_empty());
        }
        if let Some(m) = p.get("mcp_configs").and_then(Value::as_array) {
            vk.mcp_configs = m.clone();
        }
        if let Some(g) = p.get("relay_grants").and_then(Value::as_array) {
            vk.relay_grants = g.clone();
        }
        let calendar = vk.calendar_aligned;
        if let Some(pcs) = p.get("provider_configs").and_then(Value::as_array) {
            apply_provider_configs(&state.store, &d, &mut vk, pcs, calendar).await?;
        }
        vk.rate_limit_id = apply_rate_limit(
            &state.store,
            vk.rate_limit_id.clone(),
            p.get("rate_limit"),
            calendar,
        )
        .await?;
        let current = d.budgets_where(|b| b.virtual_key_id.as_deref() == Some(&id));
        if let Some(bs) = budget_list_req(&p) {
            let vid = id.clone();
            let (put, del) = reconcile_budgets(&current, &bs, calendar, &move |b| {
                b.virtual_key_id = Some(vid.clone())
            })?;
            save_budgets(&state.store, &put, &del).await?;
        }
        vk.updated_at = now();
        state.store.put_virtual_key(&vk).await?;
        if bool_field(&p, "reset_budget_usage").unwrap_or(false) {
            let ids: Vec<String> = state
                .store
                .load_governance()
                .await?
                .budgets
                .into_iter()
                .filter(|b| b.virtual_key_id.as_deref() == Some(&id))
                .map(|b| b.id)
                .collect();
            state.governance.reload().await?;
            state.governance.reset_usage(&ids, &[]);
        }
    }
    reload(&state).await;
    render_vk(&state, &id, "Virtual key updated successfully").await
}

async fn delete_vk(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let (d, _, _, vis) = scoped(&state, &caller, "VirtualKeys").await?;
        let vk = d
            .virtual_keys
            .iter()
            .find(|v| v.id == id && vis.sees_vk(v))
            .ok_or_else(|| err(404, "Virtual key not found"))?;
        let pc_ids: HashSet<i64> = vk.provider_configs.iter().map(|p| p.id).collect();
        let budgets: Vec<String> = d
            .budgets
            .iter()
            .filter(|b| {
                b.virtual_key_id.as_deref() == Some(&id)
                    || b.provider_config_id.is_some_and(|p| pc_ids.contains(&p))
            })
            .map(|b| b.id.clone())
            .collect();
        save_budgets(&state.store, &[], &budgets).await?;
        for r in vk.rate_limit_id.iter().chain(
            vk.provider_configs
                .iter()
                .filter_map(|p| p.rate_limit_id.as_ref()),
        ) {
            state.store.doc_delete(KIND_RATE_LIMIT, r).await?;
        }
        state.store.doc_delete(KIND_VIRTUAL_KEY, &id).await?;
    }
    state.mcp.forget_virtual_key(&id).await;
    reload(&state).await;
    ok(json!({ "message": "Virtual key deleted successfully" }))
}

/// Rotation grace period from `client_config.vk_rotation_cooldown` (ns or Go duration string).
fn rotation_cooldown(client: &Value) -> chrono::Duration {
    match client.get("vk_rotation_cooldown") {
        Some(Value::Number(n)) => chrono::Duration::nanoseconds(n.as_i64().unwrap_or(0)),
        Some(Value::String(s)) => match parse_period(s) {
            Some(ogr_framework::configstore::governance::Period::Fixed(d)) => d,
            _ => chrono::Duration::zero(),
        },
        _ => chrono::Duration::zero(),
    }
}

async fn rotate_one(store: &ConfigStore, id: &str) -> Result<(), ApiErr> {
    let mut vk: VirtualKey = store
        .doc_get(KIND_VIRTUAL_KEY, id)
        .await?
        .ok_or_else(|| err(404, "Virtual key not found"))?;
    let cooldown = rotation_cooldown(&store.client_config());
    if cooldown > chrono::Duration::zero() {
        vk.previous_value = Some(vk.value.clone());
        vk.previous_value_expires_at = Some((Utc::now() + cooldown).to_rfc3339());
    } else {
        vk.previous_value = None;
        vk.previous_value_expires_at = None;
    }
    vk.value = generate_vk_value();
    vk.rotated_at = Some(now());
    vk.updated_at = now();
    store.put_virtual_key(&vk).await?;
    Ok(())
}

async fn rotate_vk(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        rotate_one(&state.store, &id).await?;
    }
    reload(&state).await;
    render_vk(&state, &id, "Virtual key rotated successfully").await
}

async fn rotate_vks(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let ids = str_list(p.get("ids").unwrap_or(&Value::Null))?;
    if ids.is_empty() {
        return Err(err(400, "ids is required"));
    }
    let mut errors = Map::new();
    {
        let _w = state.store.write_lock.lock().await;
        for id in &ids {
            if let Err(e) = rotate_one(&state.store, id).await {
                errors.insert(id.clone(), json!(e.1));
            }
        }
    }
    reload(&state).await;
    let d = load(&state).await?;
    let org = super::org::load_org(&state).await?;
    let keys = state.store.list_keys(None).await?;
    let vks: Vec<Value> = d
        .virtual_keys
        .iter()
        .filter(|v| ids.contains(&v.id) && !errors.contains_key(&v.id))
        .map(|v| vk_json(&d, &org, &keys, v))
        .collect();
    let mut out =
        json!({ "message": format!("Rotated {} virtual key(s)", vks.len()), "virtual_keys": vks });
    if !errors.is_empty() {
        out["errors"] = Value::Object(errors);
    }
    ok(out)
}

fn owned_by_vk(vk: &VirtualKey, b: &Budget) -> bool {
    b.virtual_key_id.as_deref() == Some(&vk.id)
        || b.provider_config_id
            .is_some_and(|p| vk.provider_configs.iter().any(|pc| pc.id == p))
}

async fn set_budget_override(
    State(state): State<SharedState>,
    Path((vk_id, budget_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let amount = p
        .get("amount")
        .and_then(Value::as_f64)
        .filter(|a| *a > 0.0)
        .ok_or_else(|| err(400, "amount must be greater than 0"))?;
    let mode = opt_str(&p, "mode").unwrap_or_else(|| "cycles".into());
    let cycles = match mode.as_str() {
        "forever" => None,
        "cycles" => Some(
            p.get("cycles")
                .and_then(Value::as_i64)
                .filter(|c| *c > 0)
                .unwrap_or(1),
        ),
        _ => return Err(err(400, "mode must be 'cycles' or 'forever'")),
    };
    let b = {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        let vk = d
            .virtual_keys
            .iter()
            .find(|v| v.id == vk_id)
            .ok_or_else(|| err(404, "Virtual key not found"))?;
        let mut b = d
            .budget(&budget_id)
            .filter(|b| owned_by_vk(vk, b))
            .cloned()
            .ok_or_else(|| err(404, "Budget not found"))?;
        b.override_amount = Some(amount);
        b.override_mode = Some(mode);
        b.override_cycles_remaining = cycles;
        b.updated_at = now();
        state.store.put_budget(&b).await?;
        b
    };
    reload(&state).await;
    ok(json!({ "budget": b, "effective_max_limit": b.effective_limit() }))
}

async fn clear_budget_override(
    State(state): State<SharedState>,
    Path((vk_id, budget_id)): Path<(String, String)>,
) -> ApiResult {
    let b = {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        let vk = d
            .virtual_keys
            .iter()
            .find(|v| v.id == vk_id)
            .ok_or_else(|| err(404, "Virtual key not found"))?;
        let mut b = d
            .budget(&budget_id)
            .filter(|b| owned_by_vk(vk, b))
            .cloned()
            .ok_or_else(|| err(404, "Budget not found"))?;
        b.override_amount = None;
        b.override_mode = None;
        b.override_cycles_remaining = None;
        b.updated_at = now();
        state.store.put_budget(&b).await?;
        b
    };
    reload(&state).await;
    ok(json!({ "budget": b, "effective_max_limit": b.effective_limit() }))
}

/// GET /api/governance/virtual-keys/quota — self-service: the caller's own key.
async fn vk_quota(State(state): State<SharedState>, headers: HeaderMap) -> ApiResult {
    let ctx = super::util::context_from_headers(ogr_schemas::RequestType::ChatCompletion, &headers);
    let value = ctx
        .virtual_key
        .ok_or_else(|| err(401, "virtual key required"))?;
    let vk = state
        .governance
        .find_virtual_key(&value)
        .ok_or_else(|| err(401, "virtual key not found"))?;
    let d = load(&state).await?;
    ok(json!({
        "virtual_key_id": vk.id,
        "virtual_key_name": vk.name,
        "is_active": vk.is_active,
        "expires_at": vk.expires_at,
        "budgets": budgets_json(&d, |b| owned_by_vk(&vk, b)),
        "rate_limit": rl_json(&d, vk.rate_limit_id.as_deref()),
    }))
}

// ============================================================ teams

async fn list_teams(State(state): State<SharedState>, caller: Caller, Query(q): Q) -> ApiResult {
    let (d, org, _, vis) = scoped(&state, &caller, "Teams").await?;
    let items = d
        .teams
        .iter()
        .filter(|t| vis.sees_team(&t.id))
        .filter(|t| {
            q.get("customer_id")
                .is_none_or(|c| t.customer_ids().contains(c))
        })
        .filter(|t| {
            q.get("business_unit_id").is_none_or(|b| {
                org.members_of_business_unit(b)
                    .iter()
                    .any(|u| u.teams.iter().any(|m| m.id == t.id))
            })
        })
        .map(|t| team_json(&d, &org, t))
        .collect();
    ok(paginate(items, &q, "teams"))
}

async fn get_team(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (d, org, _, vis) = scoped(&state, &caller, "Teams").await?;
    let t = d
        .team(Some(&id))
        .filter(|_| vis.sees_team(&id))
        .ok_or_else(|| err(404, "Team not found"))?;
    ok(json!({ "team": team_json(&d, &org, t) }))
}

async fn render_team(state: &AppState, id: &str, message: &str) -> ApiResult {
    let d = load(state).await?;
    let org = super::org::load_org(state).await?;
    let t = d.team(Some(id)).ok_or_else(|| err(404, "Team not found"))?;
    ok(json!({ "message": message, "team": team_json(&d, &org, t) }))
}

async fn create_team(State(state): State<SharedState>, caller: Caller, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let id = {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        let name = opt_str(&p, "name").ok_or_else(|| err(400, "Team name is required"))?;
        let mut customer_ids = str_list(p.get("customer_ids").unwrap_or(&Value::Null))?;
        if let Some(c) = opt_str(&p, "customer_id")
            && !customer_ids.contains(&c)
        {
            customer_ids.insert(0, c);
        }
        for c in &customer_ids {
            if d.customer(Some(c)).is_none() {
                return Err(err(400, format!("customer {c} not found")));
            }
        }
        validate_rate_limit_req(p.get("rate_limit"))?;
        let calendar = bool_field(&p, "calendar_aligned").unwrap_or(false);
        let id = new_id();
        let budgets = match budget_list_req(&p) {
            Some(bs) => reconcile_budgets(&[], &bs, calendar, &|b| b.team_id = Some(id.clone()))?.0,
            None => vec![],
        };
        let rl = apply_rate_limit(&state.store, None, p.get("rate_limit"), calendar).await?;
        save_budgets(&state.store, &budgets, &[]).await?;
        state
            .store
            .put_team(&{
                let mut t = Team {
                    id: id.clone(),
                    name,
                    rate_limit_id: rl,
                    calendar_aligned: calendar,
                    created_by: caller.user_id().map(String::from),
                    created_at: now(),
                    updated_at: now(),
                    ..Default::default()
                };
                t.set_customer_ids(customer_ids);
                t
            })
            .await?;
        id
    };
    reload(&state).await;
    render_team(&state, &id, "Team created successfully").await
}

async fn update_team(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let (d, org, _, vis) = scoped(&state, &caller, "Teams").await?;
        let mut t = d
            .team(Some(&id))
            .filter(|_| vis.sees_team(&id))
            .cloned()
            .ok_or_else(|| err(404, "Team not found"))?;
        super::org::refuse_limits_with_profile(&org, holder::TEAM, &id, &p)?;
        if let Some(n) = opt_str(&p, "name") {
            t.name = n;
        }
        if p.contains_key("customer_ids") {
            let ids = str_list(p.get("customer_ids").unwrap_or(&Value::Null))?;
            for c in &ids {
                if d.customer(Some(c)).is_none() {
                    return Err(err(400, format!("customer {c} not found")));
                }
            }
            t.set_customer_ids(ids);
        } else if p.contains_key("customer_id") {
            let ids: Vec<String> = opt_str(&p, "customer_id").into_iter().collect();
            if let Some(c) = ids.first()
                && d.customer(Some(c)).is_none()
            {
                return Err(err(400, format!("customer {c} not found")));
            }
            t.set_customer_ids(ids);
        }
        if let Some(b) = bool_field(&p, "calendar_aligned") {
            t.calendar_aligned = b;
        }
        t.rate_limit_id = apply_rate_limit(
            &state.store,
            t.rate_limit_id.clone(),
            p.get("rate_limit"),
            t.calendar_aligned,
        )
        .await?;
        if let Some(bs) = budget_list_req(&p) {
            let current = d.budgets_where(|b| b.team_id.as_deref() == Some(&id));
            let tid = id.clone();
            let (put, del) = reconcile_budgets(&current, &bs, t.calendar_aligned, &move |b| {
                b.team_id = Some(tid.clone())
            })?;
            save_budgets(&state.store, &put, &del).await?;
        }
        t.updated_at = now();
        state.store.put_team(&t).await?;
        if bool_field(&p, "reset_budget_usage").unwrap_or(false) {
            reset_owner_budgets(&state, |b| b.team_id.as_deref() == Some(&id)).await?;
        }
    }
    reload(&state).await;
    render_team(&state, &id, "Team updated successfully").await
}

pub(crate) async fn reset_owner_budgets(
    state: &AppState,
    f: impl Fn(&Budget) -> bool,
) -> Result<(), ApiErr> {
    let ids: Vec<String> = state
        .store
        .load_governance()
        .await?
        .budgets
        .into_iter()
        .filter(|b| f(b))
        .map(|b| b.id)
        .collect();
    state.governance.reload().await?;
    state.governance.reset_usage(&ids, &[]);
    Ok(())
}

async fn delete_team(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let (d, org, _, vis) = scoped(&state, &caller, "Teams").await?;
        let t = d
            .team(Some(&id))
            .filter(|_| vis.sees_team(&id))
            .cloned()
            .ok_or_else(|| err(404, "Team not found"))?;
        for u in org.members_of_team(&id) {
            let mut u = u.clone();
            u.teams.retain(|m| m.id != id);
            state.store.put_user(&u).await?;
        }
        if let Some(c) = org.entity_copy(holder::TEAM, &id) {
            state.store.delete_copy(&d, c).await?;
        }
        for mut vk in d
            .virtual_keys
            .iter()
            .filter(|v| v.team_id.as_deref() == Some(&id))
            .cloned()
        {
            vk.team_id = None;
            state.store.put_virtual_key(&vk).await?;
        }
        let ids: Vec<String> = d
            .budgets_where(|b| b.team_id.as_deref() == Some(&id))
            .into_iter()
            .map(|b| b.id)
            .collect();
        save_budgets(&state.store, &[], &ids).await?;
        if let Some(r) = &t.rate_limit_id {
            state.store.doc_delete(KIND_RATE_LIMIT, r).await?;
        }
        state.store.doc_delete(KIND_TEAM, &id).await?;
    }
    reload(&state).await;
    ok(json!({ "message": "Team deleted successfully" }))
}

// ======================================================== customers

async fn list_customers(
    State(state): State<SharedState>,
    caller: Caller,
    Query(q): Q,
) -> ApiResult {
    let (d, org, _, vis) = scoped(&state, &caller, "Customers").await?;
    let items = d
        .customers
        .iter()
        .filter(|c| vis.sees_customer(&c.id))
        .map(|c| customer_json(&d, &org, c, false))
        .collect();
    ok(paginate(items, &q, "customers"))
}

async fn get_customer(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (d, org, _, vis) = scoped(&state, &caller, "Customers").await?;
    let c = d
        .customer(Some(&id))
        .filter(|_| vis.sees_customer(&id))
        .ok_or_else(|| err(404, "Customer not found"))?;
    ok(json!({ "customer": customer_json(&d, &org, c, true) }))
}

async fn render_customer(state: &AppState, id: &str, message: &str) -> ApiResult {
    let d = load(state).await?;
    let org = super::org::load_org(state).await?;
    let c = d
        .customer(Some(id))
        .ok_or_else(|| err(404, "Customer not found"))?;
    ok(json!({ "message": message, "customer": customer_json(&d, &org, c, true) }))
}

async fn create_customer(
    State(state): State<SharedState>,
    caller: Caller,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let id = {
        let _w = state.store.write_lock.lock().await;
        let name = opt_str(&p, "name").ok_or_else(|| err(400, "Customer name is required"))?;
        validate_rate_limit_req(p.get("rate_limit"))?;
        let calendar = bool_field(&p, "calendar_aligned").unwrap_or(false);
        let id = new_id();
        let budgets = match budget_list_req(&p) {
            Some(bs) => {
                reconcile_budgets(&[], &bs, calendar, &|b| b.customer_id = Some(id.clone()))?.0
            }
            None => vec![],
        };
        let rl = apply_rate_limit(&state.store, None, p.get("rate_limit"), calendar).await?;
        save_budgets(&state.store, &budgets, &[]).await?;
        state
            .store
            .put_customer(&Customer {
                id: id.clone(),
                name,
                rate_limit_id: rl,
                calendar_aligned: calendar,
                created_by: caller.user_id().map(String::from),
                created_at: now(),
                updated_at: now(),
            })
            .await?;
        id
    };
    reload(&state).await;
    render_customer(&state, &id, "Customer created successfully").await
}

async fn update_customer(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let (d, org, _, vis) = scoped(&state, &caller, "Customers").await?;
        let mut c = d
            .customer(Some(&id))
            .filter(|_| vis.sees_customer(&id))
            .cloned()
            .ok_or_else(|| err(404, "Customer not found"))?;
        super::org::refuse_limits_with_profile(&org, holder::CUSTOMER, &id, &p)?;
        if let Some(n) = opt_str(&p, "name") {
            c.name = n;
        }
        if let Some(b) = bool_field(&p, "calendar_aligned") {
            c.calendar_aligned = b;
        }
        c.rate_limit_id = apply_rate_limit(
            &state.store,
            c.rate_limit_id.clone(),
            p.get("rate_limit"),
            c.calendar_aligned,
        )
        .await?;
        if let Some(bs) = budget_list_req(&p) {
            let current = d.budgets_where(|b| b.customer_id.as_deref() == Some(&id));
            let cid = id.clone();
            let (put, del) = reconcile_budgets(&current, &bs, c.calendar_aligned, &move |b| {
                b.customer_id = Some(cid.clone())
            })?;
            save_budgets(&state.store, &put, &del).await?;
        }
        c.updated_at = now();
        state.store.put_customer(&c).await?;
        if bool_field(&p, "reset_budget_usage").unwrap_or(false) {
            reset_owner_budgets(&state, |b| b.customer_id.as_deref() == Some(&id)).await?;
        }
    }
    reload(&state).await;
    render_customer(&state, &id, "Customer updated successfully").await
}

async fn delete_customer(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let (d, org, _, vis) = scoped(&state, &caller, "Customers").await?;
        let c = d
            .customer(Some(&id))
            .filter(|_| vis.sees_customer(&id))
            .cloned()
            .ok_or_else(|| err(404, "Customer not found"))?;
        for mut t in d
            .teams
            .iter()
            .filter(|t| t.customer_ids().contains(&id))
            .cloned()
        {
            let ids = t.customer_ids().into_iter().filter(|c| c != &id).collect();
            t.set_customer_ids(ids);
            state.store.put_team(&t).await?;
        }
        for mut b in org
            .business_units
            .iter()
            .filter(|b| b.customer_ids.contains(&id))
            .cloned()
        {
            b.customer_ids.retain(|c| c != &id);
            state.store.put_business_unit(&b).await?;
        }
        if let Some(cp) = org.entity_copy(holder::CUSTOMER, &id) {
            state.store.delete_copy(&d, cp).await?;
        }
        for mut vk in d
            .virtual_keys
            .iter()
            .filter(|v| v.customer_id.as_deref() == Some(&id))
            .cloned()
        {
            vk.customer_id = None;
            state.store.put_virtual_key(&vk).await?;
        }
        let ids: Vec<String> = d
            .budgets_where(|b| b.customer_id.as_deref() == Some(&id))
            .into_iter()
            .map(|b| b.id)
            .collect();
        save_budgets(&state.store, &[], &ids).await?;
        if let Some(r) = &c.rate_limit_id {
            state.store.doc_delete(KIND_RATE_LIMIT, r).await?;
        }
        state.store.doc_delete(KIND_CUSTOMER, &id).await?;
    }
    reload(&state).await;
    ok(json!({ "message": "Customer deleted successfully" }))
}

// ============================================ budgets / rate limits

async fn list_budgets(State(state): State<SharedState>) -> ApiResult {
    let d = load(&state).await?;
    ok(json!({ "budgets": d.budgets, "count": d.budgets.len() }))
}

async fn get_budget(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let d = load(&state).await?;
    let b = d.budget(&id).ok_or_else(|| err(404, "Budget not found"))?;
    ok(json!({ "budget": b }))
}

async fn update_budget(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let mut b: Budget = state
            .store
            .doc_get(KIND_BUDGET, &id)
            .await?
            .ok_or_else(|| err(404, "Budget not found"))?;
        let merged = json!({
            "max_limit": p.get("max_limit").cloned().unwrap_or(json!(b.max_limit)),
            "reset_duration": p.get("reset_duration").cloned().unwrap_or(json!(b.reset_duration)),
            "reset_config": p.get("reset_config").cloned().or(b.reset_config.clone()),
        });
        let r = parse_budget_req(&merged)?;
        if r.reset_duration != b.reset_duration {
            b.last_reset = window_start(&r.reset_duration, b.calendar_aligned.unwrap_or(false));
        }
        b.max_limit = r.max_limit;
        b.reset_duration = r.reset_duration;
        b.reset_config = r.reset_config;
        b.updated_at = now();
        state.store.put_budget(&b).await?;
    }
    reload(&state).await;
    let d = load(&state).await?;
    ok(json!({ "message": "Budget updated successfully", "budget": d.budget(&id) }))
}

async fn delete_budget(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        if !state.store.doc_delete(KIND_BUDGET, &id).await? {
            return Err(err(404, "Budget not found"));
        }
    }
    reload(&state).await;
    ok(json!({ "message": "Budget deleted successfully" }))
}

async fn list_rate_limits(State(state): State<SharedState>) -> ApiResult {
    let d = load(&state).await?;
    ok(json!({ "rate_limits": d.rate_limits, "count": d.rate_limits.len() }))
}

async fn get_rate_limit(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let d = load(&state).await?;
    let r = d
        .rate_limit(Some(&id))
        .ok_or_else(|| err(404, "Rate limit not found"))?;
    ok(json!({ "rate_limit": r }))
}

async fn update_rate_limit(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = Value::Object(parse_object(&body)?);
    {
        let _w = state.store.write_lock.lock().await;
        let r: RateLimit = state
            .store
            .doc_get(KIND_RATE_LIMIT, &id)
            .await?
            .ok_or_else(|| err(404, "Rate limit not found"))?;
        let cal = r.calendar_aligned.unwrap_or(false);
        let next = rate_limit_from_req(&p, Some(r), cal)?
            .ok_or_else(|| err(400, "a rate limit needs a token or request limit"))?;
        state.store.put_rate_limit(&next).await?;
    }
    reload(&state).await;
    let d = load(&state).await?;
    ok(
        json!({ "message": "Rate limit updated successfully", "rate_limit": d.rate_limit(Some(&id)) }),
    )
}

async fn delete_rate_limit(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        if !state.store.doc_delete(KIND_RATE_LIMIT, &id).await? {
            return Err(err(404, "Rate limit not found"));
        }
    }
    reload(&state).await;
    ok(json!({ "message": "Rate limit deleted successfully" }))
}

fn usage_stat(vk: &VirtualKey, provider: Option<&str>, r: &RateLimit) -> Value {
    let mut v = json!({
        "virtual_key_id": vk.id,
        "tokens_current_usage": r.token_current_usage,
        "requests_current_usage": r.request_current_usage,
        "tokens_last_reset": r.token_last_reset,
        "requests_last_reset": r.request_last_reset,
    });
    if let Some(p) = provider {
        v["provider"] = json!(p);
    }
    v
}

async fn usage_stats(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let d = load(&state).await?;
    let stats_for = |vk: &VirtualKey| -> Vec<Value> {
        let mut out: Vec<Value> = d
            .rate_limit(vk.rate_limit_id.as_deref())
            .map(|r| usage_stat(vk, None, r))
            .into_iter()
            .collect();
        for pc in &vk.provider_configs {
            if let Some(r) = d.rate_limit(pc.rate_limit_id.as_deref()) {
                out.push(usage_stat(vk, Some(&pc.provider), r));
            }
        }
        out
    };
    match q.get("virtual_key_id") {
        Some(id) => {
            let vk = d
                .virtual_keys
                .iter()
                .find(|v| &v.id == id)
                .ok_or_else(|| err(404, "Virtual key not found"))?;
            ok(json!({ "virtual_key_id": id, "usage_stats": stats_for(vk) }))
        }
        None => ok(
            json!({ "usage_stats": d.virtual_keys.iter().flat_map(stats_for).collect::<Vec<_>>() }),
        ),
    }
}

async fn usage_reset(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let vk_id =
        opt_str(&p, "virtual_key_id").ok_or_else(|| err(400, "virtual_key_id is required"))?;
    let provider = opt_str(&p, "provider");
    let d = state.store.load_governance().await?;
    let vk = d
        .virtual_keys
        .iter()
        .find(|v| v.id == vk_id)
        .ok_or_else(|| err(404, "Virtual key not found"))?;
    let pcs: Vec<&VkProviderConfig> = vk
        .provider_configs
        .iter()
        .filter(|pc| provider.as_ref().is_none_or(|p| &pc.provider == p))
        .collect();
    let mut budgets = Vec::new();
    let mut rls = Vec::new();
    if provider.is_none() {
        budgets.extend(
            d.budgets
                .iter()
                .filter(|b| b.virtual_key_id.as_deref() == Some(&vk.id))
                .map(|b| b.id.clone()),
        );
        rls.extend(vk.rate_limit_id.clone());
    }
    for pc in pcs {
        budgets.extend(
            d.budgets
                .iter()
                .filter(|b| b.provider_config_id == Some(pc.id))
                .map(|b| b.id.clone()),
        );
        rls.extend(pc.rate_limit_id.clone());
    }
    state.governance.reset_usage(&budgets, &rls);
    state.governance.flush().await?;
    ok(json!({ "message": "Usage reset successfully" }))
}

// =================================================== model configs

/// Provider-level governance is stored as a global model config with model `*`.
fn is_provider_governance(mc: &ModelConfig) -> bool {
    mc.model_name == "*" && mc.scope == "global" && mc.provider.is_some()
}

fn mc_json(d: &GovernanceData, mc: &ModelConfig) -> Value {
    let mut v = to_v(mc);
    let budgets: Vec<&Budget> = d
        .budgets
        .iter()
        .filter(|b| b.model_config_id.as_deref() == Some(&mc.id))
        .collect();
    if let Some(first) = budgets.first() {
        v["budget"] = to_v(first);
    }
    v["budgets"] = json!(budgets);
    if let Some(r) = rl_json(d, mc.rate_limit_id.as_deref()) {
        v["rate_limit"] = r;
    }
    if mc.scope == "virtual_key"
        && let Some(vk) = d
            .virtual_keys
            .iter()
            .find(|k| Some(&k.id) == mc.scope_id.as_ref())
    {
        v["scope_name"] = json!(vk.name);
    }
    v
}

async fn list_model_configs(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let d = load(&state).await?;
    let items = d
        .model_configs
        .iter()
        .filter(|m| !is_provider_governance(m))
        .filter(|m| q.get("scope").is_none_or(|s| &m.scope == s))
        .filter(|m| {
            q.get("scope_id")
                .is_none_or(|s| m.scope_id.as_ref() == Some(s))
        })
        .filter(|m| {
            q.get("provider")
                .is_none_or(|s| m.provider.as_ref() == Some(s))
        })
        .map(|m| mc_json(&d, m))
        .collect();
    ok(paginate(items, &q, "model_configs"))
}

async fn get_model_config(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let d = load(&state).await?;
    let mc = d
        .model_configs
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(|| err(404, "Model config not found"))?;
    ok(json!({ "model_config": mc_json(&d, mc) }))
}

/// Apply budgets/rate limit fields onto a model config and persist it.
async fn save_mc_limits(
    state: &AppState,
    d: &GovernanceData,
    mut mc: ModelConfig,
    p: &Map<String, Value>,
) -> Result<String, ApiErr> {
    if let Some(b) = bool_field(p, "calendar_aligned") {
        mc.calendar_aligned = b;
    }
    let cal = mc.calendar_aligned;
    mc.rate_limit_id = apply_rate_limit(
        &state.store,
        mc.rate_limit_id.clone(),
        p.get("rate_limit"),
        cal,
    )
    .await?;
    if let Some(bs) = budget_list_req(p) {
        let current = d.budgets_where(|b| b.model_config_id.as_deref() == Some(&mc.id));
        let mid = mc.id.clone();
        let (put, del) = reconcile_budgets(&current, &bs, cal, &move |b| {
            b.model_config_id = Some(mid.clone())
        })?;
        save_budgets(&state.store, &put, &del).await?;
    }
    mc.updated_at = now();
    state.store.put_model_config(&mc).await?;
    if bool_field(p, "reset_budget_usage").unwrap_or(false) {
        let id = mc.id.clone();
        reset_owner_budgets(state, |b| b.model_config_id.as_deref() == Some(&id)).await?;
    }
    Ok(mc.id)
}

async fn create_model_config(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let id = {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        let model_name =
            opt_str(&p, "model_name").ok_or_else(|| err(400, "model_name is required"))?;
        let scope = opt_str(&p, "scope").unwrap_or_else(|| "global".into());
        let scope_id = opt_str(&p, "scope_id");
        if scope != "global" && scope_id.is_none() {
            return Err(err(400, format!("scope_id is required for scope {scope}")));
        }
        if scope == "virtual_key"
            && !d
                .virtual_keys
                .iter()
                .any(|v| Some(&v.id) == scope_id.as_ref())
        {
            return Err(err(400, "scope_id must reference an existing virtual key"));
        }
        let provider = opt_str(&p, "provider");
        if d.model_configs.iter().any(|m| {
            m.model_name == model_name
                && m.provider == provider
                && m.scope == scope
                && m.scope_id == scope_id
        }) {
            return Err(err(
                409,
                "a model config for this model, provider and scope already exists",
            ));
        }
        validate_rate_limit_req(p.get("rate_limit"))?;
        let mc = ModelConfig {
            id: new_id(),
            model_name,
            provider,
            scope,
            scope_id,
            created_at: now(),
            ..Default::default()
        };
        save_mc_limits(&state, &d, mc, &p).await?
    };
    reload(&state).await;
    let d = load(&state).await?;
    let mc = d
        .model_configs
        .iter()
        .find(|m| m.id == id)
        .expect("created");
    ok(json!({ "message": "Model config created successfully", "model_config": mc_json(&d, mc) }))
}

async fn update_model_config(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        let mut mc = d
            .model_configs
            .iter()
            .find(|m| m.id == id)
            .cloned()
            .ok_or_else(|| err(404, "Model config not found"))?;
        if let Some(m) = opt_str(&p, "model_name") {
            mc.model_name = m;
        }
        if p.contains_key("provider") {
            mc.provider = opt_str(&p, "provider");
        }
        save_mc_limits(&state, &d, mc, &p).await?;
    }
    reload(&state).await;
    let d = load(&state).await?;
    let mc = d.model_configs.iter().find(|m| m.id == id).expect("exists");
    ok(json!({ "message": "Model config updated successfully", "model_config": mc_json(&d, mc) }))
}

async fn delete_mc(
    store: &ConfigStore,
    d: &GovernanceData,
    mc: &ModelConfig,
) -> Result<(), ApiErr> {
    let ids: Vec<String> = d
        .budgets_where(|b| b.model_config_id.as_deref() == Some(&mc.id))
        .into_iter()
        .map(|b| b.id)
        .collect();
    save_budgets(store, &[], &ids).await?;
    if let Some(r) = &mc.rate_limit_id {
        store.doc_delete(KIND_RATE_LIMIT, r).await?;
    }
    store.doc_delete(KIND_MODEL_CONFIG, &mc.id).await?;
    Ok(())
}

async fn delete_model_config(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        let mc = d
            .model_configs
            .iter()
            .find(|m| m.id == id)
            .ok_or_else(|| err(404, "Model config not found"))?;
        delete_mc(&state.store, &d, mc).await?;
    }
    reload(&state).await;
    ok(json!({ "message": "Model config deleted successfully" }))
}

// ============================================== provider governance

fn provider_gov_json(d: &GovernanceData, provider: &str) -> Value {
    let mc = d
        .model_configs
        .iter()
        .find(|m| is_provider_governance(m) && m.provider.as_deref() == Some(provider));
    let mut v = json!({ "provider": provider, "budgets": [], "calendar_aligned": mc.is_some_and(|m| m.calendar_aligned) });
    if let Some(mc) = mc {
        let budgets: Vec<&Budget> = d
            .budgets
            .iter()
            .filter(|b| b.model_config_id.as_deref() == Some(&mc.id))
            .collect();
        if let Some(first) = budgets.first() {
            v["budget"] = to_v(first);
        }
        v["budgets"] = json!(budgets);
        if let Some(r) = rl_json(d, mc.rate_limit_id.as_deref()) {
            v["rate_limit"] = r;
        }
    }
    v
}

async fn list_provider_governance(State(state): State<SharedState>) -> ApiResult {
    let d = load(&state).await?;
    let providers: Vec<Value> = state
        .store
        .list_providers()
        .await?
        .iter()
        .map(|p| provider_gov_json(&d, &p.name))
        .collect();
    ok(json!({ "providers": providers, "count": providers.len() }))
}

async fn update_provider_governance(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        validate_rate_limit_req(p.get("rate_limit"))?;
        let mc = d
            .model_configs
            .iter()
            .find(|m| is_provider_governance(m) && m.provider.as_deref() == Some(&provider))
            .cloned()
            .unwrap_or_else(|| ModelConfig {
                id: new_id(),
                model_name: "*".into(),
                provider: Some(provider.clone()),
                scope: "global".into(),
                created_at: now(),
                ..Default::default()
            });
        save_mc_limits(&state, &d, mc, &p).await?;
    }
    reload(&state).await;
    let d = load(&state).await?;
    ok(
        json!({ "message": "Provider governance updated successfully", "provider": provider_gov_json(&d, &provider) }),
    )
}

async fn delete_provider_governance(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let d = state.store.load_governance().await?;
        if let Some(mc) = d
            .model_configs
            .iter()
            .find(|m| is_provider_governance(m) && m.provider.as_deref() == Some(&provider))
        {
            delete_mc(&state.store, &d, mc).await?;
        }
    }
    reload(&state).await;
    ok(json!({ "message": "Provider governance deleted successfully" }))
}

// ================================================ pricing overrides

const SCOPE_KINDS: &[&str] = &[
    "global",
    "provider",
    "provider_key",
    "virtual_key",
    "virtual_key_provider",
    "virtual_key_provider_key",
    "user",
    "user_provider",
    "user_provider_key",
];

fn apply_pricing_fields(
    doc: &mut Map<String, Value>,
    p: &Map<String, Value>,
) -> Result<(), ApiErr> {
    for f in [
        "name",
        "scope_kind",
        "user_id",
        "virtual_key_id",
        "provider_id",
        "provider_key_id",
        "match_type",
        "pattern",
        "request_types",
    ] {
        if let Some(v) = p.get(f) {
            doc.insert(f.into(), v.clone());
        }
    }
    if let Some(patch) = p.get("patch") {
        if !patch.is_object() {
            return Err(err(400, "patch must be an object"));
        }
        doc.insert("pricing_patch".into(), json!(patch.to_string()));
    }
    let s = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    if s("name").is_empty() {
        return Err(err(400, "name is required"));
    }
    if !SCOPE_KINDS.contains(&s("scope_kind").as_str()) {
        return Err(err(400, "invalid scope_kind"));
    }
    if !matches!(s("match_type").as_str(), "exact" | "wildcard") {
        return Err(err(400, "match_type must be 'exact' or 'wildcard'"));
    }
    if s("pattern").is_empty() {
        return Err(err(400, "pattern is required"));
    }
    doc.entry("pricing_patch").or_insert(json!("{}"));
    Ok(())
}

async fn list_pricing_overrides(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let d = load(&state).await?;
    let items = d
        .pricing_overrides
        .into_iter()
        .filter(|o| {
            [
                ("scope_kind", "scope_kind"),
                ("virtual_key_id", "virtual_key_id"),
                ("provider_id", "provider_id"),
                ("provider_key_id", "provider_key_id"),
                ("user_id", "user_id"),
            ]
            .iter()
            .all(|(qk, f)| {
                q.get(*qk)
                    .filter(|v| !v.is_empty())
                    .is_none_or(|v| o.get(*f).and_then(Value::as_str) == Some(v))
            })
        })
        .collect();
    ok(paginate(items, &q, "pricing_overrides"))
}

async fn create_pricing_override(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let mut doc = Map::new();
    apply_pricing_fields(&mut doc, &p)?;
    let id = new_id();
    doc.insert("id".into(), json!(id));
    doc.insert("created_at".into(), json!(now()));
    doc.insert("updated_at".into(), json!(now()));
    let name = doc["name"].as_str().unwrap_or("").to_string();
    state
        .store
        .doc_put(KIND_PRICING_OVERRIDE, &id, &name, &doc)
        .await?;
    reload(&state).await;
    ok(json!({ "message": "Pricing override created successfully", "pricing_override": doc }))
}

async fn update_pricing_override(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let mut doc: Map<String, Value> = state
        .store
        .doc_get(KIND_PRICING_OVERRIDE, &id)
        .await?
        .ok_or_else(|| err(404, "Pricing override not found"))?;
    apply_pricing_fields(&mut doc, &p)?;
    doc.insert("updated_at".into(), json!(now()));
    let name = doc["name"].as_str().unwrap_or("").to_string();
    state
        .store
        .doc_put(KIND_PRICING_OVERRIDE, &id, &name, &doc)
        .await?;
    reload(&state).await;
    ok(json!({ "message": "Pricing override updated successfully", "pricing_override": doc }))
}

async fn delete_pricing_override(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult {
    if !state.store.doc_delete(KIND_PRICING_OVERRIDE, &id).await? {
        return Err(err(404, "Pricing override not found"));
    }
    reload(&state).await;
    ok(json!({ "message": "Pricing override deleted successfully" }))
}

// ==================================================== routing rules

const RULE_FIELDS: &[&str] = &[
    "name",
    "description",
    "cel_expression",
    "targets",
    "fallbacks",
    "scope",
    "scope_id",
    "priority",
    "enabled",
    "chain_rule",
    "query",
    "ttft_timeout_ms",
    "on_unknown",
    "actions",
    "origin",
    "learning",
];

pub(crate) fn validate_rule(doc: &Map<String, Value>) -> Result<(), ApiErr> {
    if doc
        .get("name")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(err(400, "name is required"));
    }
    let targets = doc
        .get("targets")
        .and_then(Value::as_array)
        .ok_or_else(|| err(400, "targets must be an array"))?;
    for t in targets {
        if t.get("weight")
            .is_some_and(|w| w.as_f64().is_none_or(|w| w < 0.0))
        {
            return Err(err(400, "target weight must be a non-negative number"));
        }
    }
    let scope = doc.get("scope").and_then(Value::as_str).unwrap_or("global");
    if !matches!(
        scope,
        "global" | "team" | "customer" | "virtual_key" | "user"
    ) {
        return Err(err(400, "invalid scope"));
    }
    if scope != "global"
        && doc
            .get("scope_id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err(err(400, format!("scope_id is required for scope {scope}")));
    }
    if let Some(expr) = doc.get("cel_expression").and_then(Value::as_str) {
        ogr_governance::routing::validate_expression(expr).map_err(|m| err(400, m))?;
    }
    if let Some(fbs) = doc.get("fallbacks").filter(|v| !v.is_null()) {
        let ok = fbs.as_array().is_some_and(|a| {
            a.iter()
                .all(|f| ogr_governance::routing::Fallback::parse(f).is_some())
        });
        if !ok {
            return Err(err(
                400,
                "fallbacks must be an array of \"provider/model\" strings or {provider, model, key_id} objects",
            ));
        }
    }
    if let Some(t) = doc.get("ttft_timeout_ms").filter(|v| !v.is_null())
        && t.as_u64().is_none_or(|t| t > 300_000)
    {
        return Err(err(400, "ttft_timeout_ms must be between 0 and 300000"));
    }
    if let Some(u) = doc.get("on_unknown").filter(|v| !v.is_null())
        && u.as_str()
            .is_none_or(|s| !s.is_empty() && ogr_governance::routing::OnUnknown::parse(s).is_none())
    {
        return Err(err(
            400,
            "on_unknown must be \"no_match\", \"match\" or \"reject\"",
        ));
    }
    ogr_governance::actions::validate(doc.get("actions").filter(|v| !v.is_null()))
        .map_err(|m| err(400, m))?;
    ogr_signals::learning::Config::parse(doc.get("learning")).map_err(|m| err(400, m))?;
    Ok(())
}

/// Each priority can be used once per scope (`scope` + `scope_id`): 409 otherwise.
async fn check_rule_priority(state: &AppState, doc: &Map<String, Value>) -> Result<(), ApiErr> {
    let s = |d: &Map<String, Value>, k: &str| {
        d.get(k).and_then(Value::as_str).unwrap_or("").to_string()
    };
    let scope = |d: &Map<String, Value>| match s(d, "scope").as_str() {
        "" => "global".to_string(),
        x => x.to_string(),
    };
    let prio = |d: &Map<String, Value>| d.get("priority").and_then(Value::as_i64).unwrap_or(0);
    let d = load(state).await?;
    for r in &d.routing_rules {
        let Some(r) = r.as_object() else { continue };
        if s(r, "id") != s(doc, "id")
            && scope(r) == scope(doc)
            && (scope(doc) == "global" || s(r, "scope_id") == s(doc, "scope_id"))
            && prio(r) == prio(doc)
        {
            return Err(err(
                409,
                format!(
                    "priority {} is already used by routing rule '{}' in this scope",
                    prio(doc),
                    s(r, "name")
                ),
            ));
        }
    }
    Ok(())
}

async fn list_routing_rules(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let d = load(&state).await?;
    let mut rules: Vec<Value> = d
        .routing_rules
        .into_iter()
        .filter(|r| {
            q.get("scope")
                .is_none_or(|s| r.get("scope").and_then(Value::as_str) == Some(s))
        })
        .filter(|r| {
            q.get("scope_id")
                .is_none_or(|s| r.get("scope_id").and_then(Value::as_str) == Some(s))
        })
        .collect();
    rules.sort_by_key(|r| r.get("priority").and_then(Value::as_i64).unwrap_or(0));
    ok(paginate(rules, &q, "rules"))
}

async fn get_routing_rule(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let r: Value = state
        .store
        .doc_get(KIND_ROUTING_RULE, &id)
        .await?
        .ok_or_else(|| err(404, "Routing rule not found"))?;
    ok(json!({ "rule": r }))
}

async fn create_routing_rule(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let mut doc = Map::new();
    let id = new_id();
    doc.insert("id".into(), json!(id));
    doc.insert("description".into(), json!(""));
    doc.insert("cel_expression".into(), json!(""));
    doc.insert("targets".into(), json!([]));
    doc.insert("scope".into(), json!("global"));
    doc.insert("priority".into(), json!(0));
    doc.insert("enabled".into(), json!(true));
    doc.insert("chain_rule".into(), json!(false));
    for f in RULE_FIELDS {
        if let Some(v) = p.get(*f).filter(|v| !v.is_null()) {
            doc.insert((*f).into(), v.clone());
        }
    }
    validate_rule(&doc)?;
    check_rule_priority(&state, &doc).await?;
    doc.insert("created_at".into(), json!(now()));
    doc.insert("updated_at".into(), json!(now()));
    let name = doc["name"].as_str().unwrap_or("").to_string();
    state
        .store
        .doc_put(KIND_ROUTING_RULE, &id, &name, &doc)
        .await?;
    reload(&state).await;
    ok(json!({ "message": "Routing rule created successfully", "rule": doc }))
}

async fn update_routing_rule(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let mut doc: Map<String, Value> = state
        .store
        .doc_get(KIND_ROUTING_RULE, &id)
        .await?
        .ok_or_else(|| err(404, "Routing rule not found"))?;
    for f in RULE_FIELDS {
        if let Some(v) = p.get(*f) {
            doc.insert((*f).into(), v.clone());
        }
    }
    validate_rule(&doc)?;
    check_rule_priority(&state, &doc).await?;
    doc.insert("updated_at".into(), json!(now()));
    let name = doc["name"].as_str().unwrap_or("").to_string();
    state
        .store
        .doc_put(KIND_ROUTING_RULE, &id, &name, &doc)
        .await?;
    reload(&state).await;
    ok(json!({ "message": "Routing rule updated successfully", "rule": doc }))
}

async fn delete_routing_rule(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> ApiResult {
    if !state.store.doc_delete(KIND_ROUTING_RULE, &id).await? {
        return Err(err(404, "Routing rule not found"));
    }
    reload(&state).await;
    ok(json!({ "message": "Routing rule deleted successfully" }))
}
