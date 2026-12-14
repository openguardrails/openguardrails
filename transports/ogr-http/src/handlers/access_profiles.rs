//! Access profiles (Bifrost Enterprise `access-profiles`): reusable provider,
//! model, budget, rate-limit, MCP and relay policies, applied to users (each
//! gets their own copy, with its own counters) and to teams, business units
//! and customers (one shared copy per entity).
//!
//! Enforcement lives in the governance plugin (`plugins/governance/src/access.rs`);
//! this module manages templates and copies.

use std::collections::HashMap;

use axum::{
    Router,
    body::Bytes,
    extract::{Path, Query, State},
    routing::{delete, get, post, put},
};
use ogr_framework::configstore::governance::{KIND_BUDGET, KIND_RATE_LIMIT, parse_period};
use ogr_framework::configstore::org::{
    AccessProfile, KIND_ACCESS_PROFILE, OrgData, ProfileCopy, ProfilePolicy, User,
    build_copy_counters, holder, new_copy, source,
};
use ogr_framework::configstore::seed::generate_vk_value;
use ogr_framework::configstore::{Budget, GovernanceData, VirtualKey, VkOwner};
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use super::governance::{bool_field, load, new_id, now, opt_str, reload, str_list, to_v};
use super::identity::{Access, Caller};
use super::org::{audit, delete_vk_docs, load_org};
use crate::state::{AppState, SharedState};

type Q = Query<HashMap<String, String>>;

pub fn routes() -> Router<SharedState> {
    let entity = |kind: &'static str| {
        move |s: State<SharedState>, c: Caller, p: Path<String>| async move {
            get_entity_profile(s, c, p, kind).await
        }
    };
    let attach = |kind: &'static str| {
        move |s: State<SharedState>, c: Caller, p: Path<String>, b: Bytes| async move {
            attach_entity_profile(s, c, p, b, kind).await
        }
    };
    let detach = |kind: &'static str| {
        move |s: State<SharedState>, c: Caller, p: Path<String>, q: Q| async move {
            detach_entity_profile(s, c, p, q, kind).await
        }
    };
    let migrate = |kind: &'static str| {
        move |s: State<SharedState>, c: Caller, p: Path<String>, b: Bytes| async move {
            migrate_entity(s, c, p, b, kind).await
        }
    };
    let set_ov = |kind: &'static str| {
        move |s: State<SharedState>, c: Caller, p: Path<(String, String)>, b: Bytes| async move {
            entity_override(s, c, p, Some(b), kind).await
        }
    };
    let clear_ov = |kind: &'static str| {
        move |s: State<SharedState>, c: Caller, p: Path<(String, String)>| async move {
            entity_override(s, c, p, None, kind).await
        }
    };
    let mut r = Router::new()
        .route(
            "/api/governance/access-profiles",
            get(list_profiles).post(create_profile),
        )
        .route(
            "/api/governance/access-profiles/{id}",
            get(get_profile).put(update_profile).delete(delete_profile),
        )
        .route(
            "/api/governance/access-profiles/{id}/activate",
            put(activate_profile),
        )
        .route(
            "/api/governance/access-profiles/{id}/deactivate",
            put(deactivate_profile),
        )
        .route("/api/governance/access-profiles/{id}/clone", post(clone_profile))
        .route(
            "/api/governance/access-profiles/{id}/propagate",
            post(propagate_profile),
        )
        .route(
            "/api/governance/access-profiles/{id}/roles",
            post(attach_roles),
        )
        .route(
            "/api/governance/access-profiles/{id}/roles/{role_id}",
            delete(detach_role),
        )
        .route(
            "/api/governance/access-profiles/{id}/versions",
            get(profile_versions),
        )
        .route(
            "/api/governance/users/{user_id}/access-profiles",
            get(user_profiles).post(add_user_profile),
        )
        .route(
            "/api/governance/users/{user_id}/access-profiles/{copy_id}",
            delete(remove_user_profile),
        )
        .route(
            "/api/governance/users/{user_id}/access-profiles/{copy_id}/budgets/{budget_id}/override",
            put(set_user_override).delete(clear_user_override),
        )
        .route("/api/governance/users/me/limits", get(my_limits))
        .route("/api/governance/users/{user_id}/limits", get(user_limits))
        .route(
            "/api/governance/users/me/vk-creation-policy",
            get(vk_creation_policy),
        );
    for (seg, kind) in [
        ("teams", holder::TEAM),
        ("business-units", holder::BUSINESS_UNIT),
        ("customers", holder::CUSTOMER),
    ] {
        let base = format!("/api/governance/{seg}/{{id}}/access-profile");
        r = r
            .route(
                &base,
                get(entity(kind)).post(attach(kind)).delete(detach(kind)),
            )
            .route(&format!("{base}/migrate"), post(migrate(kind)))
            .route(
                &format!("{base}/budgets/{{budget_id}}/override"),
                put(set_ov(kind)).delete(clear_ov(kind)),
            );
    }
    r
}

// ============================================================ parsing

fn bad(msg: impl Into<String>) -> ApiErr {
    err(400, msg)
}

const BUDGET_DURATIONS: &[&str] = &["1h", "1d", "1w", "1M", "1Q", "1Y"];

pub(crate) fn check_budget_line(v: &Value, field: &str) -> Result<(), ApiErr> {
    let max = v
        .get("max_limit")
        .and_then(Value::as_f64)
        .ok_or_else(|| bad(format!("{field}: max_limit is required")))?;
    if max < 0.0 {
        return Err(bad(format!("{field}: max_limit cannot be negative")));
    }
    let d = v
        .get("reset_duration")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !BUDGET_DURATIONS.contains(&d) {
        return Err(bad(format!(
            "{field}: reset_duration must be one of {}",
            BUDGET_DURATIONS.join(", ")
        )));
    }
    if v.get("reset_config")
        .and_then(|c| c.get("quarter_start_month"))
        .is_some()
        && d != "1Q"
    {
        return Err(bad(format!(
            "{field}: quarter_start_month applies only to 1Q budgets"
        )));
    }
    Ok(())
}

pub(crate) fn check_rate_limit(v: &Value, field: &str) -> Result<(), ApiErr> {
    if v.is_null() {
        return Ok(());
    }
    for (max, dur) in [
        ("token_max_limit", "token_reset_duration"),
        ("request_max_limit", "request_reset_duration"),
    ] {
        if v.get(max).is_some_and(|m| !m.is_null()) {
            let d = v.get(dur).and_then(Value::as_str).unwrap_or("");
            if d == "1Q" || parse_period(d).is_none() {
                return Err(bad(format!(
                    "{field}: {dur} must be a valid duration (not 1Q)"
                )));
            }
        }
    }
    Ok(())
}

/// Rotation interval: `30d`, `12h` (1h–365d), or Go nanoseconds; `""`/0 = off.
fn rotation_interval(v: &Value) -> Result<Option<String>, ApiErr> {
    let s = match v {
        Value::Null => return Ok(None),
        Value::Number(n) => {
            let ns = n.as_i64().unwrap_or(0);
            if ns <= 0 {
                return Ok(None);
            }
            format!("{}h", (ns / 3_600_000_000_000).max(1))
        }
        Value::String(s) if s.is_empty() || s == "0" => return Ok(None),
        Value::String(s) => s.clone(),
        _ => return Err(bad("auto_rotation_interval must be a duration like 30d")),
    };
    let ok_unit = s.ends_with('d') || s.ends_with('h');
    let n: i64 = s[..s.len() - 1].parse().unwrap_or(0);
    let hours = if s.ends_with('d') { n * 24 } else { n };
    if !ok_unit || !(1..=365 * 24).contains(&hours) {
        return Err(bad(
            "auto_rotation_interval must be a whole number of hours or days, 1h to 365d",
        ));
    }
    Ok(Some(s))
}

/// Read a profile body onto `p` (fields absent from the body are kept).
fn apply_body(p: &mut AccessProfile, b: &Map<String, Value>) -> Result<(), ApiErr> {
    if let Some(n) = opt_str(b, "name") {
        if n.len() > 255 {
            return Err(bad("name must be at most 255 characters"));
        }
        p.name = n;
    }
    if let Some(d) = b.get("description").and_then(Value::as_str) {
        p.description = d.to_string();
    }
    if let Some(a) = bool_field(b, "is_active") {
        p.is_active = a;
    }
    if let Some(v) = b.get("budgets").filter(|v| !v.is_null()) {
        for x in v
            .as_array()
            .ok_or_else(|| bad("budgets must be an array"))?
        {
            check_budget_line(x, "budgets")?;
        }
        p.policy.budgets = serde_json::from_value(v.clone()).map_err(|e| bad(e.to_string()))?;
    }
    if let Some(v) = b.get("rate_limit") {
        check_rate_limit(v, "rate_limit")?;
        p.policy.rate_limit = serde_json::from_value(v.clone()).map_err(|e| bad(e.to_string()))?;
    }
    if let Some(v) = b.get("provider_configs").filter(|v| !v.is_null()) {
        let list = v
            .as_array()
            .ok_or_else(|| bad("provider_configs must be an array"))?;
        let mut seen = Vec::new();
        for pc in list {
            let name = pc
                .get("provider_name")
                .or_else(|| pc.get("provider"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| bad("provider_configs: provider_name is required"))?;
            if seen.contains(&name) {
                return Err(bad(format!("provider_configs: {name} is listed twice")));
            }
            seen.push(name);
            for x in pc
                .get("budgets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                check_budget_line(x, &format!("provider_configs[{name}].budgets"))?;
            }
            if let Some(r) = pc.get("rate_limit") {
                check_rate_limit(r, &format!("provider_configs[{name}].rate_limit"))?;
            }
        }
        let mut pcs = Vec::new();
        for pc in list {
            let mut pc = pc.clone();
            if pc.get("provider_name").is_none()
                && let Some(n) = pc.get("provider").cloned()
            {
                pc["provider_name"] = n;
            }
            pcs.push(serde_json::from_value(pc).map_err(|e| bad(e.to_string()))?);
        }
        p.policy.provider_configs = pcs;
    }
    if let Some(c) = bool_field(b, "calendar_aligned") {
        p.policy.calendar_aligned = c;
    }
    if let Some(c) = bool_field(b, "allow_all_providers") {
        p.policy.allow_all_providers = c;
    }
    for (k, slot) in [
        ("mcp_configs", &mut p.policy.mcp_configs),
        ("virtual_mcps", &mut p.policy.virtual_mcps),
        ("relay_grants", &mut p.policy.relay_grants),
    ] {
        if let Some(v) = b.get(k).filter(|v| !v.is_null()) {
            *slot = v
                .as_array()
                .cloned()
                .ok_or_else(|| bad(format!("{k} must be an array")))?;
        }
    }
    if let Some(v) = b.get("auto_rotation_interval") {
        p.auto_rotation_interval = rotation_interval(v)?;
        if p.auto_rotation_interval.is_none() {
            p.next_rotation_at = None;
        }
    }
    if let Some(v) = opt_str(b, "next_rotation_at") {
        ogr_framework::configstore::governance::parse_time(&v)
            .ok_or_else(|| bad("next_rotation_at must be an RFC3339 timestamp"))?;
        p.next_rotation_at = Some(v);
    }
    if p.auto_rotation_interval.is_some() && p.next_rotation_at.is_none() {
        let hours = interval_hours(p.auto_rotation_interval.as_deref().unwrap_or("0"));
        p.next_rotation_at =
            Some((chrono::Utc::now() + chrono::Duration::hours(hours)).to_rfc3339());
    }
    Ok(())
}

/// Apply a config.json access profile entry.
pub(crate) fn apply_config_body(p: &mut AccessProfile, v: &Value) -> Result<(), ApiErr> {
    let b = v
        .as_object()
        .ok_or_else(|| bad("an access profile must be an object"))?;
    apply_body(p, b)
}

pub(crate) fn interval_hours(s: &str) -> i64 {
    let n: i64 = s[..s.len().saturating_sub(1)].parse().unwrap_or(0);
    if s.ends_with('d') { n * 24 } else { n }
}

// ============================================================ rendering

fn holders(org: &OrgData, profile_id: &str) -> (usize, Vec<Value>) {
    let copies: Vec<&ProfileCopy> = org
        .profile_copies
        .iter()
        .filter(|c| c.profile_id == profile_id)
        .collect();
    let users = copies.iter().filter(|c| c.is_user_copy()).count();
    let entities = copies
        .iter()
        .filter(|c| !c.is_user_copy())
        .map(|c| json!({"entity_type": c.holder_kind, "entity_id": c.holder_id, "copy_id": c.id}))
        .collect();
    (users, entities)
}

fn profile_json(org: &OrgData, p: &AccessProfile) -> Value {
    let mut v = to_v(p);
    let o = v.as_object_mut().expect("object");
    o.remove("versions");
    let (users, entities) = holders(org, &p.id);
    o.insert("user_count".into(), json!(users));
    o.insert("entities".into(), Value::Array(entities));
    let roles: Vec<Value> = org
        .roles
        .iter()
        .filter(|r| r.access_profile_ids.contains(&p.id))
        .map(|r| json!({"role_id": r.id, "role_name": r.name, "access_profile_id": p.id, "is_default": true}))
        .collect();
    o.insert("roles".into(), Value::Array(roles));
    v
}

/// A copy with its live counters.
pub(crate) fn copy_json(gov: &GovernanceData, c: &ProfileCopy) -> Value {
    let budgets: Vec<Value> = gov
        .budgets
        .iter()
        .filter(|b| b.profile_copy_id.as_deref() == Some(&c.id))
        .map(|b| {
            let mut v = to_v(b);
            v["effective_max_limit"] = json!(b.effective_limit());
            v
        })
        .collect();
    let rate_limits: Vec<Value> = c
        .rate_limit_ids
        .iter()
        .filter_map(|(scope, id)| {
            let r = gov.rate_limit(Some(id))?;
            let mut v = to_v(r);
            v["scope"] = json!(scope);
            Some(v)
        })
        .collect();
    let mut v = to_v(c);
    let o = v.as_object_mut().expect("object");
    o.insert("parent_profile_id".into(), json!(c.profile_id));
    o.insert("access_profile_id".into(), json!(c.profile_id));
    o.insert("budget_lines".into(), Value::Array(budgets));
    o.insert(
        "rate_limit".into(),
        rate_limits
            .iter()
            .find(|r| r["scope"] == "global")
            .cloned()
            .unwrap_or(Value::Null),
    );
    o.insert("rate_limits".into(), Value::Array(rate_limits));
    if c.is_user_copy() {
        let keys: Vec<&VirtualKey> = gov
            .virtual_keys
            .iter()
            .filter(|k| k.user_id.as_deref() == Some(&c.holder_id))
            .collect();
        o.insert("user_id".into(), json!(c.holder_id));
        o.insert(
            "virtual_key_ids".into(),
            json!(keys.iter().map(|k| &k.id).collect::<Vec<_>>()),
        );
    }
    v
}

// ============================================================ templates

async fn list_profiles(State(state): State<SharedState>, caller: Caller, Query(q): Q) -> ApiResult {
    let gov = load(&state).await?;
    let org = load_org(&state).await?;
    let vis = Access::from_org(&org, &caller).visibility(&gov, &org, "AccessProfiles");
    let search = q
        .get("search")
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    let active = q.get("is_active").map(|s| s == "true");
    let mut list: Vec<&AccessProfile> = org
        .access_profiles
        .iter()
        .filter(|p| vis.sees_created(p.created_by.as_deref()))
        .filter(|p| {
            search.is_empty()
                || p.name.to_lowercase().contains(&search)
                || p.description.to_lowercase().contains(&search)
        })
        .filter(|p| active.is_none_or(|a| p.is_active == a))
        .collect();
    list.sort_by_key(|p| p.name.to_lowercase());
    let total = list.len();
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .filter(|l| *l > 0)
        .unwrap_or(total.max(1));
    let offset = q.get("offset").and_then(|o| o.parse().ok()).unwrap_or(0);
    let items: Vec<Value> = list
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|p| profile_json(&org, p))
        .collect();
    ok(
        json!({ "access_profiles": items, "count": items.len(), "total_count": total, "limit": limit, "offset": offset }),
    )
}

fn find_profile<'a>(org: &'a OrgData, id: &str) -> Result<&'a AccessProfile, ApiErr> {
    org.access_profile(id)
        .or_else(|| org.access_profile_by_name(id))
        .ok_or_else(|| err(404, "Access profile not found"))
}

async fn get_profile(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let org = load_org(&state).await?;
    let p = find_profile(&org, &id)?;
    ok(json!({ "access_profile": profile_json(&org, p) }))
}

fn snapshot(p: &AccessProfile, actor: &str) -> Value {
    let mut s = to_v(p);
    if let Some(o) = s.as_object_mut() {
        o.remove("versions");
    }
    json!({
        "version": p.version,
        "name": p.name,
        "description": p.description,
        "snapshot": s,
        "changed_by": actor,
        "created_at": now(),
    })
}

async fn create_profile(
    State(state): State<SharedState>,
    caller: Caller,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    let p = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let name = opt_str(&b, "name").ok_or_else(|| bad("name is required"))?;
        if org.access_profile_by_name(&name).is_some() {
            return Err(err(
                409,
                format!("an access profile named {name} already exists"),
            ));
        }
        let ts = now();
        let mut p = AccessProfile {
            id: new_id(),
            is_active: true,
            version: 1,
            created_by: caller.user_id().map(String::from),
            created_at: ts.clone(),
            updated_at: ts,
            ..Default::default()
        };
        apply_body(&mut p, &b)?;
        p.versions.push(snapshot(&p, &caller.actor_id()));
        state.store.put_access_profile(&p).await?;
        p
    };
    reload(&state).await;
    let org = load_org(&state).await?;
    ok(json!({ "message": "Access profile created", "access_profile": profile_json(&org, &p) }))
}

async fn update_profile(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    let p = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let mut p = find_profile(&org, &id)?.clone();
        if let Some(n) = opt_str(&b, "name")
            && org
                .access_profiles
                .iter()
                .any(|x| x.name == n && x.id != p.id)
        {
            return Err(err(
                409,
                format!("an access profile named {n} already exists"),
            ));
        }
        apply_body(&mut p, &b)?;
        p.version += 1;
        p.updated_at = now();
        p.versions.push(snapshot(&p, &caller.actor_id()));
        let cap = p.versions.len().saturating_sub(50);
        p.versions.drain(..cap);
        state.store.put_access_profile(&p).await?;
        p
    };
    reload(&state).await;
    let org = load_org(&state).await?;
    ok(json!({ "message": "Access profile updated", "access_profile": profile_json(&org, &p) }))
}

async fn delete_profile(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let mut org = load_org(&state).await?;
        let p = find_profile(&org, &id)?.clone();
        if org.profile_copies.iter().any(|c| c.profile_id == p.id) {
            return Err(err(
                409,
                "the access profile is still held by users or attached to teams, business units or customers: detach it first",
            ));
        }
        for r in org
            .roles
            .iter_mut()
            .filter(|r| r.access_profile_ids.contains(&p.id))
        {
            r.access_profile_ids.retain(|x| x != &p.id);
            state.store.put_role(r).await?;
        }
        state.store.doc_delete(KIND_ACCESS_PROFILE, &p.id).await?;
    }
    reload(&state).await;
    ok(json!({ "message": "Access profile deleted" }))
}

async fn set_active(state: &AppState, id: &str, active: bool) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(state).await?;
        let mut p = find_profile(&org, id)?.clone();
        p.is_active = active;
        if active
            && let (Some(i), Some(next)) = (&p.auto_rotation_interval, &p.next_rotation_at)
            && ogr_framework::configstore::governance::parse_time(next)
                .is_some_and(|t| t <= chrono::Utc::now())
        {
            // An overdue schedule re-anchors instead of firing at once.
            p.next_rotation_at = Some(
                (chrono::Utc::now() + chrono::Duration::hours(interval_hours(i))).to_rfc3339(),
            );
        }
        p.updated_at = now();
        state.store.put_access_profile(&p).await?;
        for c in org.profile_copies.iter().filter(|c| c.profile_id == p.id) {
            let mut c = c.clone();
            c.is_active = active;
            state.store.put_profile_copy(&c).await?;
        }
    }
    reload(state).await;
    let org = load_org(state).await?;
    ok(json!({ "access_profile": profile_json(&org, find_profile(&org, id)?) }))
}

async fn activate_profile(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    set_active(&state, &id, true).await
}

async fn deactivate_profile(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    set_active(&state, &id, false).await
}

async fn clone_profile(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    let p = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let src = find_profile(&org, &id)?;
        let name = opt_str(&b, "name").unwrap_or_else(|| format!("{} (copy)", src.name));
        if org.access_profile_by_name(&name).is_some() {
            return Err(err(
                409,
                format!("an access profile named {name} already exists"),
            ));
        }
        let ts = now();
        let mut p = AccessProfile {
            id: new_id(),
            name,
            description: b
                .get("description")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| src.description.clone()),
            is_active: src.is_active,
            policy: src.policy.clone(),
            auto_rotation_interval: src.auto_rotation_interval.clone(),
            version: 1,
            created_by: caller.user_id().map(String::from),
            created_at: ts.clone(),
            updated_at: ts,
            ..Default::default()
        };
        p.versions.push(snapshot(&p, &caller.actor_id()));
        state.store.put_access_profile(&p).await?;
        p
    };
    reload(&state).await;
    let org = load_org(&state).await?;
    ok(json!({ "message": "Access profile cloned", "access_profile": profile_json(&org, &p) }))
}

async fn profile_versions(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let org = load_org(&state).await?;
    let p = find_profile(&org, &id)?;
    let mut list = p.versions.clone();
    list.reverse();
    ok(json!({ "versions": list }))
}

// ============================================================ propagate

const FIELDS: &[&str] = &[
    "provider_configs",
    "budgets",
    "rate_limit",
    "virtual_mcps",
    "mcp_configs",
    "mcp_servers",
    "mcp_tool_overrides",
    "relay_grants",
];

/// Push the chosen template fields onto a copy's policy.
fn merge_fields(copy: &mut ProfilePolicy, tpl: &ProfilePolicy, fields: &[String]) {
    let has = |f: &str| fields.iter().any(|x| x == f);
    if has("provider_configs") {
        // Keep the copy's provider budgets/limits unless those fields are pushed too.
        let mut pcs = tpl.provider_configs.clone();
        for pc in &mut pcs {
            if let Some(old) = copy.provider(&pc.provider_name) {
                if !has("budgets") {
                    pc.budgets = old.budgets.clone();
                    pc.model_budgets = old.model_budgets.clone();
                }
                if !has("rate_limit") {
                    pc.rate_limit = old.rate_limit.clone();
                }
            }
        }
        copy.provider_configs = pcs;
        copy.allow_all_providers = tpl.allow_all_providers;
    }
    if has("budgets") {
        copy.budgets = tpl.budgets.clone();
        copy.calendar_aligned = tpl.calendar_aligned;
        for pc in &mut copy.provider_configs {
            if let Some(t) = tpl.provider(&pc.provider_name) {
                pc.budgets = t.budgets.clone();
                pc.model_budgets = t.model_budgets.clone();
            }
        }
    }
    if has("rate_limit") {
        copy.rate_limit = tpl.rate_limit.clone();
        for pc in &mut copy.provider_configs {
            if let Some(t) = tpl.provider(&pc.provider_name) {
                pc.rate_limit = t.rate_limit.clone();
            }
        }
    }
    if has("virtual_mcps") {
        copy.virtual_mcps = tpl.virtual_mcps.clone();
    }
    if has("mcp_configs") || has("mcp_servers") || has("mcp_tool_overrides") {
        copy.mcp_configs = tpl.mcp_configs.clone();
    }
    if has("relay_grants") {
        copy.relay_grants = tpl.relay_grants.clone();
    }
}

/// Rebuild a copy from its (new) policy, keeping usage unless `reset_usage`.
async fn rebuild_copy(
    state: &AppState,
    gov: &GovernanceData,
    copy: &mut ProfileCopy,
    policy: ProfilePolicy,
    reset_usage: bool,
) -> Result<(), ApiErr> {
    let budgets: Vec<Budget> = gov
        .budgets
        .iter()
        .filter(|b| b.profile_copy_id.as_deref() == Some(&copy.id))
        .cloned()
        .collect();
    let rls: Vec<_> = copy
        .rate_limit_ids
        .values()
        .filter_map(|id| gov.rate_limit(Some(id)).cloned())
        .collect();
    copy.policy = policy;
    let counters = build_copy_counters(copy, &copy.policy.clone(), &budgets, &rls, reset_usage);
    copy.updated_at = now();
    state.store.save_copy(copy, &counters).await?;
    Ok(())
}

async fn propagate_profile(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    let fields = str_list(b.get("fields").unwrap_or(&Value::Null))?;
    if fields.is_empty() {
        return Err(bad("fields must name at least one field to propagate"));
    }
    if let Some(f) = fields.iter().find(|f| !FIELDS.contains(&f.as_str())) {
        return Err(bad(format!(
            "unknown field {f}; one of {}",
            FIELDS.join(", ")
        )));
    }
    let only_users = str_list(b.get("user_ids").unwrap_or(&Value::Null))?;
    let dry_run = bool_field(&b, "dry_run").unwrap_or(false);
    let reset_usage = bool_field(&b, "reset_usage").unwrap_or(false);
    let (affected, entities) = {
        let _w = state.store.write_lock.lock().await;
        // Live counters, so usage carried over is current.
        let gov = load(&state).await?;
        let org = load_org(&state).await?;
        let p = find_profile(&org, &id)?.clone();
        let mut affected: Vec<String> = Vec::new();
        let mut entities = 0usize;
        for c in org.profile_copies.iter().filter(|c| c.profile_id == p.id) {
            let user_copy = c.is_user_copy();
            if user_copy && !only_users.is_empty() && !only_users.contains(&c.holder_id) {
                continue;
            }
            if user_copy {
                affected.push(c.holder_id.clone());
            } else {
                entities += 1;
            }
            if dry_run {
                continue;
            }
            let mut copy = c.clone();
            copy.name = p.name.clone();
            let mut policy = copy.policy.clone();
            merge_fields(&mut policy, &p.policy, &fields);
            rebuild_copy(&state, &gov, &mut copy, policy, reset_usage).await?;
        }
        (affected, entities)
    };
    if !dry_run {
        reload(&state).await;
        audit(
            &state,
            &caller,
            "access_profile.propagated",
            "access_profile",
            &id,
            json!({"fields": fields}),
        )
        .await;
    }
    ok(json!({
        "affected_users": affected.len(),
        "failed_users": 0,
        "skipped_users": 0,
        "affected_entities": entities,
        "user_ids": affected,
        "fields": fields,
        "applied": !dry_run,
    }))
}

// ============================================================ users

/// Client-config switches for the key lifecycle of profile holders.
fn skip(state: &AppState, k: &str) -> bool {
    state
        .store
        .client_config()
        .get(k)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Issue a key to a user who now holds a profile and has none; remove a
/// user's keys when they no longer hold any. Returns names of removed keys.
pub(crate) async fn user_key_lifecycle(
    state: &AppState,
    user_id: &str,
    held_before: usize,
) -> Result<Vec<String>, ApiErr> {
    let gov = state.store.load_governance().await?;
    let org = state.store.load_org().await?;
    let Some(user) = org.user(user_id) else {
        return Ok(vec![]);
    };
    let held = org.copies_of(holder::USER, user_id).len();
    let keys: Vec<&VirtualKey> = gov
        .virtual_keys
        .iter()
        .filter(|k| k.user_id.as_deref() == Some(user_id))
        .collect();
    if held > 0 && keys.is_empty() && !skip(state, "skip_access_profile_user_virtual_key_creation")
    {
        issue_user_key(state, user).await?;
    }
    let mut removed = Vec::new();
    if held == 0 && held_before > 0 && !skip(state, "skip_access_profile_user_virtual_key_deletion")
    {
        for k in keys {
            removed.push(k.name.clone());
            delete_vk_docs(state, &gov, &k.id).await?;
        }
    }
    Ok(removed)
}

pub(crate) async fn issue_user_key(state: &AppState, user: &User) -> Result<VirtualKey, ApiErr> {
    let base = if user.name.is_empty() {
        user.email.split('@').next().unwrap_or("user").to_string()
    } else {
        user.name.clone()
    };
    let ts = now();
    let mut vk = VirtualKey {
        id: new_id(),
        name: format!("{base}-{}", &new_id()[..6]),
        value: generate_vk_value(),
        is_active: true,
        created_by: Some(user.id.clone()),
        created_at: ts.clone(),
        updated_at: ts,
        ..Default::default()
    };
    vk.set_owner(VkOwner::User(&user.id));
    state.store.put_virtual_key(&vk).await?;
    Ok(vk)
}

/// Give a user a copy of `profile` from `src`, or take over an existing copy
/// of the same profile (mapping > role > manual).
pub(crate) async fn grant(
    state: &AppState,
    org: &OrgData,
    user_id: &str,
    profile: &AccessProfile,
    src: &str,
) -> Result<(), ApiErr> {
    let rank = |s: &str| match s {
        source::MAPPING => 2,
        source::ROLE => 1,
        _ => 0,
    };
    if let Some(existing) = org
        .copies_of(holder::USER, user_id)
        .into_iter()
        .find(|c| c.profile_id == profile.id)
    {
        if rank(src) > rank(&existing.source) {
            let mut c = existing.clone();
            c.source = src.to_string();
            state.store.put_profile_copy(&c).await?;
        }
        return Ok(());
    }
    let (copy, counters) = new_copy(profile, holder::USER, user_id, src);
    state.store.save_copy(&copy, &counters).await?;
    Ok(())
}

/// Bring a user's role-granted copies in line with their role: add the
/// profiles their role grants, remove role-sourced ones it no longer grants.
/// Issues or reclaims keys as the profile count changes. Call under the write lock.
pub(crate) async fn sync_role_profiles(state: &AppState, user_id: &str) -> Result<(), ApiErr> {
    let gov = state.store.load_governance().await?;
    let org = state.store.load_org().await?;
    let Some(user) = org.user(user_id) else {
        return Ok(());
    };
    let before = org.copies_of(holder::USER, user_id).len();
    let wanted: Vec<String> = user
        .role_id
        .as_deref()
        .and_then(|r| org.role(r))
        .map(|r| r.access_profile_ids.clone())
        .unwrap_or_default();
    for c in org.copies_of(holder::USER, user_id) {
        if c.source == source::ROLE && !wanted.contains(&c.profile_id) {
            state.store.delete_copy(&gov, c).await?;
        }
    }
    for pid in &wanted {
        if let Some(p) = org.access_profile(pid) {
            grant(state, &org, user_id, p, source::ROLE).await?;
        }
    }
    user_key_lifecycle(state, user_id, before).await?;
    Ok(())
}

fn visible_user(
    org: &OrgData,
    gov: &GovernanceData,
    caller: &Caller,
    id: &str,
) -> Result<(), ApiErr> {
    let vis = Access::from_org(org, caller).visibility(gov, org, "Users");
    if org.user(id).is_none() || !vis.sees_user(id) {
        return Err(err(404, "User not found"));
    }
    Ok(())
}

async fn user_profiles(
    State(state): State<SharedState>,
    caller: Caller,
    Path(uid): Path<String>,
) -> ApiResult {
    let gov = load(&state).await?;
    let org = load_org(&state).await?;
    let uid = if uid == "me" {
        caller.user_id().unwrap_or_default().to_string()
    } else {
        uid
    };
    visible_user(&org, &gov, &caller, &uid)?;
    let list: Vec<Value> = org
        .copies_of(holder::USER, &uid)
        .into_iter()
        .map(|c| copy_json(&gov, c))
        .collect();
    ok(json!({ "access_profiles": list }))
}

async fn add_user_profile(
    State(state): State<SharedState>,
    caller: Caller,
    Path(uid): Path<String>,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    let pid = opt_str(&b, "access_profile_id")
        .or_else(|| opt_str(&b, "access_profile_name"))
        .ok_or_else(|| bad("access_profile_id is required"))?;
    {
        let _w = state.store.write_lock.lock().await;
        let gov = state.store.load_governance().await?;
        let org = load_org(&state).await?;
        visible_user(&org, &gov, &caller, &uid)?;
        let p = find_profile(&org, &pid)?.clone();
        if org
            .copies_of(holder::USER, &uid)
            .iter()
            .any(|c| c.profile_id == p.id)
        {
            return Err(err(409, "the user already holds this access profile"));
        }
        let before = org.copies_of(holder::USER, &uid).len();
        grant(&state, &org, &uid, &p, source::MANUAL).await?;
        user_key_lifecycle(&state, &uid, before).await?;
    }
    reload(&state).await;
    let gov = load(&state).await?;
    let org = load_org(&state).await?;
    let list: Vec<Value> = org
        .copies_of(holder::USER, &uid)
        .into_iter()
        .map(|c| copy_json(&gov, c))
        .collect();
    ok(json!({ "message": "Access profile assigned", "access_profiles": list }))
}

async fn remove_user_profile(
    State(state): State<SharedState>,
    caller: Caller,
    Path((uid, cid)): Path<(String, String)>,
) -> ApiResult {
    let removed = {
        let _w = state.store.write_lock.lock().await;
        let gov = state.store.load_governance().await?;
        let org = load_org(&state).await?;
        visible_user(&org, &gov, &caller, &uid)?;
        let copies = org.copies_of(holder::USER, &uid);
        let c = copies
            .iter()
            .find(|c| c.id == cid || c.profile_id == cid)
            .ok_or_else(|| err(404, "The user does not hold this access profile"))?;
        match c.source.as_str() {
            source::MAPPING => {
                return Err(err(
                    409,
                    "this profile comes from an identity-provider mapping: change the mapping or the user's attribute instead",
                ));
            }
            source::ROLE => {
                return Err(err(
                    409,
                    "this profile comes from the user's role: detach it from the role or change the role instead",
                ));
            }
            _ => {}
        }
        let before = copies.len();
        state.store.delete_copy(&gov, c).await?;
        user_key_lifecycle(&state, &uid, before).await?
    };
    reload(&state).await;
    ok(json!({
        "message": "Access profile removed",
        "deleted_vk_names": removed,
        "deleted_vk_count": removed.len(),
    }))
}

fn parse_override(b: &Map<String, Value>) -> Result<(f64, String, Option<i64>), ApiErr> {
    let amount = b
        .get("amount")
        .and_then(Value::as_f64)
        .filter(|a| *a > 0.0)
        .ok_or_else(|| bad("amount must be greater than 0"))?;
    let mode = opt_str(b, "mode").unwrap_or_else(|| "cycles".into());
    let cycles = match mode.as_str() {
        "forever" => None,
        "cycles" => Some(
            b.get("cycles")
                .and_then(Value::as_i64)
                .filter(|c| *c > 0)
                .unwrap_or(1),
        ),
        _ => return Err(bad("mode must be 'cycles' or 'forever'")),
    };
    Ok((amount, mode, cycles))
}

/// Set (`body`) or clear an override on a budget of a copy.
async fn copy_override(
    state: &AppState,
    copy: &ProfileCopy,
    budget_id: &str,
    body: Option<&Bytes>,
) -> ApiResult {
    let parsed = match body {
        Some(b) => Some(parse_override(&parse_object(b)?)?),
        None => None,
    };
    let b = {
        let _w = state.store.write_lock.lock().await;
        let gov = state.store.load_governance().await?;
        let mut b = gov
            .budget(budget_id)
            .filter(|b| b.profile_copy_id.as_deref() == Some(&copy.id))
            .cloned()
            .ok_or_else(|| err(404, "Budget not found"))?;
        match parsed {
            Some((amount, mode, cycles)) => {
                b.override_amount = Some(amount);
                b.override_mode = Some(mode);
                b.override_cycles_remaining = cycles;
            }
            None => {
                b.override_amount = None;
                b.override_mode = None;
                b.override_cycles_remaining = None;
            }
        }
        b.updated_at = now();
        state.store.put_budget(&b).await?;
        b
    };
    reload(state).await;
    ok(json!({ "budget": b, "effective_max_limit": b.effective_limit() }))
}

async fn user_copy(
    state: &AppState,
    caller: &Caller,
    uid: &str,
    cid: &str,
) -> Result<ProfileCopy, ApiErr> {
    let gov = state.store.load_governance().await?;
    let org = load_org(state).await?;
    visible_user(&org, &gov, caller, uid)?;
    org.copies_of(holder::USER, uid)
        .into_iter()
        .find(|c| c.id == cid || c.profile_id == cid)
        .cloned()
        .ok_or_else(|| err(404, "The user does not hold this access profile"))
}

async fn set_user_override(
    State(state): State<SharedState>,
    caller: Caller,
    Path((uid, cid, bid)): Path<(String, String, String)>,
    body: Bytes,
) -> ApiResult {
    if !Access::of(&state, &caller).can("AccessProfiles", "Update") {
        return Err(err(403, "Missing permission: AccessProfiles Update"));
    }
    let c = user_copy(&state, &caller, &uid, &cid).await?;
    copy_override(&state, &c, &bid, Some(&body)).await
}

async fn clear_user_override(
    State(state): State<SharedState>,
    caller: Caller,
    Path((uid, cid, bid)): Path<(String, String, String)>,
) -> ApiResult {
    if !Access::of(&state, &caller).can("AccessProfiles", "Update") {
        return Err(err(403, "Missing permission: AccessProfiles Update"));
    }
    let c = user_copy(&state, &caller, &uid, &cid).await?;
    copy_override(&state, &c, &bid, None).await
}

// ============================================================ roles

async fn attach_roles(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    let role_ids = str_list(b.get("role_ids").unwrap_or(&Value::Null))?;
    if role_ids.is_empty() {
        return Err(bad("role_ids is required"));
    }
    let apply = bool_field(&b, "apply_to_existing").unwrap_or(false);
    let applied = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let p = find_profile(&org, &id)?.clone();
        for rid in &role_ids {
            let mut r = org
                .role(rid)
                .cloned()
                .ok_or_else(|| bad(format!("role {rid} not found")))?;
            if !r.access_profile_ids.contains(&p.id) {
                r.access_profile_ids.push(p.id.clone());
                r.updated_at = now();
                state.store.put_role(&r).await?;
            }
        }
        let mut applied = 0;
        if apply {
            let holders: Vec<String> = org
                .users
                .iter()
                .filter(|u| u.role_id.as_ref().is_some_and(|r| role_ids.contains(r)))
                .map(|u| u.id.clone())
                .collect();
            for u in holders {
                sync_role_profiles(&state, &u).await?;
                applied += 1;
            }
        }
        applied
    };
    reload(&state).await;
    ok(json!({ "message": "Access profile attached to roles", "users_applied": applied }))
}

async fn detach_role(
    State(state): State<SharedState>,
    Path((id, rid)): Path<(String, String)>,
) -> ApiResult {
    let revoked = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let p = find_profile(&org, &id)?.clone();
        let mut r = org
            .role(&rid)
            .cloned()
            .ok_or_else(|| err(404, "Role not found"))?;
        if !r.access_profile_ids.contains(&p.id) {
            return Err(err(404, "The role does not grant this access profile"));
        }
        r.access_profile_ids.retain(|x| x != &p.id);
        r.updated_at = now();
        state.store.put_role(&r).await?;
        // Only the detached role's users lose it (others keep it if their role grants it).
        let holders: Vec<String> = org
            .users
            .iter()
            .filter(|u| u.role_id.as_deref() == Some(&rid))
            .map(|u| u.id.clone())
            .collect();
        for u in &holders {
            sync_role_profiles(&state, u).await?;
        }
        holders.len()
    };
    reload(&state).await;
    ok(json!({ "message": "Access profile detached from the role", "users_revoked": revoked }))
}

// ============================================================ entities

fn entity_label(kind: &str) -> &'static str {
    match kind {
        holder::TEAM => "Team",
        holder::BUSINESS_UNIT => "Business unit",
        _ => "Customer",
    }
}

fn dac_resource(kind: &str) -> &'static str {
    match kind {
        holder::TEAM => "Teams",
        holder::BUSINESS_UNIT => "BusinessUnits",
        _ => "Customers",
    }
}

/// The entity (checked visible) and its legacy limits: `(budget ids, rate limit id)`.
fn entity_limits(
    gov: &GovernanceData,
    org: &OrgData,
    caller: &Caller,
    kind: &str,
    id: &str,
) -> Result<(Vec<Budget>, Option<String>), ApiErr> {
    let vis = Access::from_org(org, caller).visibility(gov, org, dac_resource(kind));
    let nf = || err(404, format!("{} not found", entity_label(kind)));
    let (budgets, rl): (Vec<Budget>, Option<String>) = match kind {
        holder::TEAM => {
            let t = gov
                .team(Some(id))
                .filter(|_| vis.sees_team(id))
                .ok_or_else(nf)?;
            (
                gov.budgets_where(|b| b.team_id.as_deref() == Some(id)),
                t.rate_limit_id.clone(),
            )
        }
        holder::BUSINESS_UNIT => {
            let b = org
                .business_unit(id)
                .filter(|_| vis.sees_business_unit(id))
                .ok_or_else(nf)?;
            (
                gov.budgets_where(|x| x.business_unit_id.as_deref() == Some(id)),
                b.rate_limit_id.clone(),
            )
        }
        _ => {
            let c = gov
                .customer(Some(id))
                .filter(|_| vis.sees_customer(id))
                .ok_or_else(nf)?;
            (
                gov.budgets_where(|b| b.customer_id.as_deref() == Some(id)),
                c.rate_limit_id.clone(),
            )
        }
    };
    Ok((budgets, rl))
}

fn entity_keys<'a>(gov: &'a GovernanceData, kind: &str, id: &str) -> Vec<&'a VirtualKey> {
    gov.virtual_keys
        .iter()
        .filter(|k| match k.owner() {
            VkOwner::Team(t) => kind == holder::TEAM && t == id,
            VkOwner::BusinessUnit(b) => kind == holder::BUSINESS_UNIT && b == id,
            VkOwner::Customer(c) => kind == holder::CUSTOMER && c == id,
            _ => false,
        })
        .collect()
}

async fn get_entity_profile(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    kind: &'static str,
) -> ApiResult {
    let gov = load(&state).await?;
    let org = load_org(&state).await?;
    entity_limits(&gov, &org, &caller, kind, &id)?;
    let c = org
        .entity_copy(kind, &id)
        .ok_or_else(|| err(404, "No access profile is attached"))?;
    let mut v = copy_json(&gov, c);
    v["entity_type"] = json!(kind);
    v["entity_id"] = json!(id);
    let keys: Vec<Value> = entity_keys(&gov, kind, &id)
        .iter()
        .map(|k| json!({"id": k.id, "name": k.name, "is_active": k.is_active}))
        .collect();
    ok(json!({ "access_profile": v, "virtual_keys": keys }))
}

fn legacy_conflict(budgets: &[Budget], rl: &Option<String>) -> Option<ApiErr> {
    (!budgets.is_empty() || rl.is_some()).then(|| {
        err(
            409,
            "entity_has_legacy_limits: this entity has its own budgets or rate limit; migrate them to an access profile first (POST …/access-profile/migrate)",
        )
    })
}

async fn attach_entity_profile(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
    kind: &'static str,
) -> ApiResult {
    let b = parse_object(&body)?;
    let pid = opt_str(&b, "access_profile_id")
        .or_else(|| opt_str(&b, "access_profile_name"))
        .ok_or_else(|| bad("access_profile_id is required"))?;
    {
        let _w = state.store.write_lock.lock().await;
        let gov = state.store.load_governance().await?;
        let org = load_org(&state).await?;
        let (budgets, rl) = entity_limits(&gov, &org, &caller, kind, &id)?;
        if let Some(e) = legacy_conflict(&budgets, &rl) {
            return Err(e);
        }
        if org.entity_copy(kind, &id).is_some() {
            return Err(err(
                409,
                "an access profile is already attached: detach it first",
            ));
        }
        let p = find_profile(&org, &pid)?;
        let (copy, counters) = new_copy(p, kind, &id, source::MANUAL);
        state.store.save_copy(&copy, &counters).await?;
    }
    reload(&state).await;
    audit(
        &state,
        &caller,
        "access_profile.attached",
        kind,
        &id,
        json!({"access_profile_id": pid}),
    )
    .await;
    get_entity_profile(State(state), caller, Path(id), kind).await
}

async fn detach_entity_profile(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    Query(q): Q,
    kind: &'static str,
) -> ApiResult {
    let delete_keys = match q.get("virtual_keys").map(String::as_str) {
        None | Some("preserve") => false,
        Some("delete") => true,
        Some(_) => return Err(bad("virtual_keys must be 'delete' or 'preserve'")),
    };
    let removed = {
        let _w = state.store.write_lock.lock().await;
        let gov = state.store.load_governance().await?;
        let org = load_org(&state).await?;
        entity_limits(&gov, &org, &caller, kind, &id)?;
        let c = org
            .entity_copy(kind, &id)
            .ok_or_else(|| err(404, "No access profile is attached"))?;
        state.store.delete_copy(&gov, c).await?;
        let mut removed = Vec::new();
        if delete_keys {
            for k in entity_keys(&gov, kind, &id) {
                removed.push(k.name.clone());
                delete_vk_docs(&state, &gov, &k.id).await?;
            }
        }
        removed
    };
    reload(&state).await;
    audit(
        &state,
        &caller,
        "access_profile.detached",
        kind,
        &id,
        Value::Null,
    )
    .await;
    ok(
        json!({ "message": "Access profile detached", "deleted_vk_names": removed, "deleted_vk_count": removed.len() }),
    )
}

/// Move an entity's legacy budgets and rate limit onto a new access profile,
/// carrying current spend across where reset windows match.
async fn migrate_entity(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
    kind: &'static str,
) -> ApiResult {
    let b = parse_object(&body)?;
    let dry_run = bool_field(&b, "dry_run").unwrap_or(false);
    let result = {
        let _w = state.store.write_lock.lock().await;
        let gov = load(&state).await?;
        let org = load_org(&state).await?;
        let (budgets, rl) = entity_limits(&gov, &org, &caller, kind, &id)?;
        if org.entity_copy(kind, &id).is_some() {
            return Err(err(409, "an access profile is already attached"));
        }
        let entity_name = match kind {
            holder::TEAM => gov.team(Some(&id)).map(|t| t.name.clone()),
            holder::BUSINESS_UNIT => org.business_unit(&id).map(|b| b.name.clone()),
            _ => gov.customer(Some(&id)).map(|c| c.name.clone()),
        }
        .unwrap_or_default();
        let name =
            opt_str(&b, "access_profile_name").unwrap_or_else(|| format!("{entity_name} limits"));
        if org.access_profile_by_name(&name).is_some() {
            return Err(err(
                409,
                format!("an access profile named {name} already exists"),
            ));
        }
        let mut policy = ProfilePolicy::default();
        let mut not_carried: Vec<String> = Vec::new();
        match b.get("providers") {
            Some(Value::String(s)) if s == "all" => policy.allow_all_providers = true,
            Some(Value::String(s)) if s == "none" => {}
            None => policy.allow_all_providers = true,
            Some(Value::Array(list)) => {
                for p in list.iter().filter_map(Value::as_str) {
                    policy.provider_configs.push(
                        ogr_framework::configstore::org::ProfileProviderConfig {
                            provider_name: p.to_string(),
                            all_models_allowed: true,
                            ..Default::default()
                        },
                    );
                }
            }
            _ => {
                return Err(bad(
                    "providers must be 'all', 'none' or a list of provider names",
                ));
            }
        }
        let mut seen = Vec::new();
        for x in &budgets {
            if seen.contains(&x.reset_duration)
                || !BUDGET_DURATIONS.contains(&x.reset_duration.as_str())
            {
                not_carried.push(format!(
                    "budget {} ({} every {})",
                    x.id, x.max_limit, x.reset_duration
                ));
                continue;
            }
            seen.push(x.reset_duration.clone());
            policy
                .budgets
                .push(ogr_framework::configstore::org::ProfileBudgetLine {
                    id: String::new(),
                    max_limit: x.max_limit,
                    reset_duration: x.reset_duration.clone(),
                    reset_config: x.reset_config.clone(),
                });
        }
        policy.calendar_aligned = budgets.iter().any(|x| x.calendar_aligned == Some(true));
        let rate = rl.as_deref().and_then(|r| gov.rate_limit(Some(r))).cloned();
        if let Some(r) = &rate {
            policy.rate_limit = Some(ogr_framework::configstore::org::ProfileRateLimit {
                token_max_limit: r.token_max_limit,
                token_reset_duration: r.token_reset_duration.clone(),
                request_max_limit: r.request_max_limit,
                request_reset_duration: r.request_reset_duration.clone(),
            });
        }
        let plan = json!({
            "access_profile_name": name,
            "allow_all_providers": policy.allow_all_providers,
            "providers": policy.provider_configs.iter().map(|p| &p.provider_name).collect::<Vec<_>>(),
            "budgets": policy.budgets,
            "rate_limit": policy.rate_limit,
            "not_carried": not_carried,
        });
        if !dry_run {
            let ts = now();
            let mut p = AccessProfile {
                id: new_id(),
                name,
                description: format!("Migrated from the legacy limits of {entity_name}"),
                is_active: true,
                policy,
                version: 1,
                created_by: caller.user_id().map(String::from),
                created_at: ts.clone(),
                updated_at: ts,
                ..Default::default()
            };
            p.versions.push(snapshot(&p, &caller.actor_id()));
            state.store.put_access_profile(&p).await?;
            let (copy, mut counters) = new_copy(&p, kind, &id, source::MANUAL);
            // Carry spend across.
            for nb in &mut counters.put_budgets {
                if let Some(old) = budgets
                    .iter()
                    .find(|o| o.reset_duration == nb.reset_duration)
                {
                    nb.current_usage = old.current_usage;
                    nb.last_reset = old.last_reset.clone();
                }
            }
            if let (Some(old), Some(nr)) = (&rate, counters.put_rate_limits.first_mut()) {
                nr.token_current_usage = old.token_current_usage;
                nr.token_last_reset = old.token_last_reset.clone();
                nr.request_current_usage = old.request_current_usage;
                nr.request_last_reset = old.request_last_reset.clone();
            }
            state.store.save_copy(&copy, &counters).await?;
            for x in &budgets {
                state.store.doc_delete(KIND_BUDGET, &x.id).await?;
            }
            if let Some(r) = &rl {
                state.store.doc_delete(KIND_RATE_LIMIT, r).await?;
            }
            clear_entity_rate_limit(&state, &gov, &org, kind, &id).await?;
        }
        plan
    };
    if !dry_run {
        reload(&state).await;
    }
    ok(json!({ "dry_run": dry_run, "plan": result }))
}

async fn clear_entity_rate_limit(
    state: &AppState,
    gov: &GovernanceData,
    org: &OrgData,
    kind: &str,
    id: &str,
) -> Result<(), ApiErr> {
    match kind {
        holder::TEAM => {
            if let Some(mut t) = gov.team(Some(id)).cloned() {
                t.rate_limit_id = None;
                state.store.put_team(&t).await?;
            }
        }
        holder::BUSINESS_UNIT => {
            if let Some(mut b) = org.business_unit(id).cloned() {
                b.rate_limit_id = None;
                state.store.put_business_unit(&b).await?;
            }
        }
        _ => {
            if let Some(mut c) = gov.customer(Some(id)).cloned() {
                c.rate_limit_id = None;
                state.store.put_customer(&c).await?;
            }
        }
    }
    Ok(())
}

async fn entity_override(
    State(state): State<SharedState>,
    caller: Caller,
    Path((id, bid)): Path<(String, String)>,
    body: Option<Bytes>,
    kind: &'static str,
) -> ApiResult {
    if !Access::of(&state, &caller).can("AccessProfiles", "Update") {
        return Err(err(403, "Missing permission: AccessProfiles Update"));
    }
    let gov = state.store.load_governance().await?;
    let org = load_org(&state).await?;
    entity_limits(&gov, &org, &caller, kind, &id)?;
    let c = org
        .entity_copy(kind, &id)
        .cloned()
        .ok_or_else(|| err(404, "No access profile is attached"))?;
    copy_override(&state, &c, &bid, body.as_ref()).await
}

// ============================================================ limits

fn counters_json(gov: &GovernanceData, c: &ProfileCopy) -> Value {
    let budgets: Vec<Value> = gov
        .budgets
        .iter()
        .filter(|b| b.profile_copy_id.as_deref() == Some(&c.id))
        .map(|b| {
            json!({
                "id": b.id,
                "scope": b.scope,
                "max_limit_usd": b.max_limit,
                "effective_max_limit_usd": b.effective_limit(),
                "current_usage_usd": b.current_usage,
                "remaining_usd": (b.effective_limit() - b.current_usage).max(0.0),
                "reset_duration": b.reset_duration,
                "last_reset": b.last_reset,
                "override_active": b.effective_limit() > b.max_limit,
            })
        })
        .collect();
    let rls: Vec<Value> = c
        .rate_limit_ids
        .iter()
        .filter_map(|(scope, id)| {
            let r = gov.rate_limit(Some(id))?;
            let mut v = to_v(r);
            v["scope"] = json!(scope);
            Some(v)
        })
        .collect();
    json!({
        "id": c.id,
        "access_profile_id": c.profile_id,
        "name": c.name,
        "source": c.source,
        "active": c.is_active,
        "expires_at": c.expires_at,
        "allow_all_providers": c.policy.allow_all_providers,
        "providers": c.policy.provider_configs.iter().map(|p| json!({
            "provider": p.provider_name,
            "all_models_allowed": p.all_models_allowed,
            "allowed_models": p.allowed_models,
        })).collect::<Vec<_>>(),
        "budgets": budgets,
        "rate_limits": rls,
    })
}

/// Everything a user is charged against: their own profiles and every team,
/// business unit and customer above them (legacy limits or profile).
fn limits_json(gov: &GovernanceData, org: &OrgData, u: &User) -> Value {
    let profiles: Vec<Value> = org
        .copies_of(holder::USER, &u.id)
        .into_iter()
        .map(|c| counters_json(gov, c))
        .collect();
    let mut groups: Vec<Value> = Vec::new();
    let mut levels: Vec<(&str, String, String)> = Vec::new();
    for t in u.team_ids().filter_map(|t| gov.team(Some(t))) {
        levels.push((holder::TEAM, t.id.clone(), t.name.clone()));
    }
    for b in u.business_unit_ids().filter_map(|b| org.business_unit(b)) {
        levels.push((holder::BUSINESS_UNIT, b.id.clone(), b.name.clone()));
    }
    for c in ogr_framework::configstore::org::user_customers(gov, org, u) {
        if let Some(c) = gov.customer(Some(&c)) {
            levels.push((holder::CUSTOMER, c.id.clone(), c.name.clone()));
        }
    }
    for (kind, id, name) in levels {
        let (legacy, rl) = match kind {
            holder::TEAM => (
                gov.budgets_where(|b| b.team_id.as_deref() == Some(&id)),
                gov.team(Some(&id)).and_then(|t| t.rate_limit_id.clone()),
            ),
            holder::BUSINESS_UNIT => (
                gov.budgets_where(|b| b.business_unit_id.as_deref() == Some(&id)),
                org.business_unit(&id).and_then(|b| b.rate_limit_id.clone()),
            ),
            _ => (
                gov.budgets_where(|b| b.customer_id.as_deref() == Some(&id)),
                gov.customer(Some(&id))
                    .and_then(|c| c.rate_limit_id.clone()),
            ),
        };
        groups.push(json!({
            "kind": kind,
            "id": id,
            "name": name,
            "access_profile": org.entity_copy(kind, &id).map(|c| counters_json(gov, c)),
            "budgets": legacy,
            "rate_limit": gov.rate_limit(rl.as_deref()),
        }));
    }
    json!({
        "user_id": u.id,
        "name": u.name,
        "email": u.email,
        "profiles": profiles,
        "groups": groups,
    })
}

async fn my_limits(State(state): State<SharedState>, caller: Caller) -> ApiResult {
    let gov = load(&state).await?;
    let org = load_org(&state).await?;
    let uid = caller
        .user_id()
        .ok_or_else(|| err(404, "The local admin has no personal limits"))?;
    let u = org.user(uid).ok_or_else(|| err(404, "User not found"))?;
    ok(limits_json(&gov, &org, u))
}

async fn user_limits(
    State(state): State<SharedState>,
    caller: Caller,
    Path(uid): Path<String>,
) -> ApiResult {
    let gov = load(&state).await?;
    let org = load_org(&state).await?;
    visible_user(&org, &gov, &caller, &uid)?;
    ok(limits_json(&gov, &org, org.user(&uid).expect("visible")))
}

/// What creating a key will do for the caller: members without
/// `VirtualKeys CreateStandalone` who hold a profile get a key governed by it.
async fn vk_creation_policy(State(state): State<SharedState>, caller: Caller) -> ApiResult {
    let org = load_org(&state).await?;
    let access = Access::from_org(&org, &caller);
    let governed = match &access.user {
        Some(u) if !access.can("VirtualKeys", "CreateStandalone") => org
            .copies_of(holder::USER, &u.id)
            .first()
            .map(|c| c.name.clone()),
        _ => None,
    };
    ok(json!({
        "has_access_profile": governed.is_some(),
        "profile_name": governed,
        "can_create_standalone": access.can("VirtualKeys", "CreateStandalone"),
    }))
}
