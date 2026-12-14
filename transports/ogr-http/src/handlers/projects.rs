//! Projects (Bifrost Enterprise `projects`).
//!
//! CRUD for projects and their rosters, a user's projects, and the
//! `governance.projects` section of `config.json`. Every route needs the
//! `Projects` RBAC resource; visibility follows the caller's data access
//! scope, with membership as a path of its own (a user sees projects they
//! created or belong to, and only the part of each roster their scope covers).
//! Enforcement is in `ogr_governance::projects`.

use std::collections::{HashMap, HashSet};

use axum::{
    Router,
    body::Bytes,
    extract::{Path, Query, State},
    routing::{get, put},
};
use ogr_framework::configstore::org::OrgData;
use ogr_framework::configstore::{Budget, GovernanceData, RateLimit};
use ogr_framework::projects::{
    BudgetShare, Project, ProjectData, ProjectMember, RateLimitShare, membership, rebuild, rule,
    share, split,
};
use serde_json::{Map, Value, json};

use crate::handlers::access_profiles::{check_budget_line, check_rate_limit};
use crate::handlers::config::{ApiErr, ApiResult, err, ok, parse_object};
use crate::handlers::governance::{bool_field, new_id, now, opt_str, reload, to_v};
use crate::handlers::identity::{Caller, Visibility};
use crate::handlers::org::{audit, not_found, scoped, visible_user};
use crate::state::{AppState, SharedState};

type Q = Query<HashMap<String, String>>;

const RESOURCE: &str = "Projects";

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/governance/projects",
            get(list_projects).post(create_project),
        )
        .route(
            "/api/governance/projects/{project_id}",
            get(get_project).put(update_project).delete(delete_project),
        )
        .route(
            "/api/governance/projects/{project_id}/members",
            get(list_members).post(add_members),
        )
        .route(
            "/api/governance/projects/{project_id}/members/{member_id}",
            put(set_member_caps).delete(remove_member),
        )
        .route(
            "/api/governance/users/{user_id}/projects",
            get(user_projects),
        )
}

fn bad(msg: impl Into<String>) -> ApiErr {
    err(400, msg)
}

// ============================================================ parsing

fn one_of(b: &Map<String, Value>, k: &str, all: &[&str], slot: &mut String) -> Result<(), ApiErr> {
    if let Some(v) = b.get(k).filter(|v| !v.is_null()) {
        let s = v.as_str().unwrap_or("");
        if !all.contains(&s) {
            return Err(bad(format!("{k} must be one of {}", all.join(", "))));
        }
        *slot = s.to_string();
    }
    Ok(())
}

fn array(b: &Map<String, Value>, k: &str) -> Result<Option<Vec<Value>>, ApiErr> {
    match b.get(k) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(Vec::new())),
        Some(Value::Array(a)) => Ok(Some(a.clone())),
        Some(_) => Err(bad(format!("{k} must be an array"))),
    }
}

/// Read a project body onto `p`: a field the body omits is kept, an explicit
/// `null` clears it.
fn apply_body(p: &mut Project, b: &Map<String, Value>) -> Result<(), ApiErr> {
    if b.contains_key("members") {
        return Err(bad(
            "members are not part of a project body: add them with POST /api/governance/projects/{project_id}/members",
        ));
    }
    if let Some(n) = b.get("name").filter(|v| !v.is_null()) {
        let n = n
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad("name must be a non-empty string"))?;
        p.name = n.to_string();
    }
    match b.get("description") {
        Some(Value::Null) => p.description.clear(),
        Some(Value::String(d)) => p.description = d.clone(),
        _ => {}
    }
    if let Some(a) = bool_field(b, "is_active") {
        p.is_active = a;
    }
    match b.get("expires_at") {
        Some(Value::Null) => p.expires_at = None,
        Some(Value::String(e)) if e.is_empty() => p.expires_at = None,
        Some(Value::String(e)) => {
            ogr_framework::configstore::governance::parse_time(e)
                .ok_or_else(|| bad("expires_at must be an RFC3339 timestamp"))?;
            p.expires_at = Some(e.clone());
        }
        Some(_) => return Err(bad("expires_at must be an RFC3339 timestamp or null")),
        None => {}
    }
    one_of(
        b,
        "membership_mode",
        membership::ALL,
        &mut p.membership_mode,
    )?;
    one_of(b, "access_rule", rule::ALL, &mut p.access_rule)?;
    one_of(
        b,
        "accounting_mode",
        ogr_framework::projects::accounting::ALL,
        &mut p.accounting_mode,
    )?;
    one_of(b, "split_policy", split::ALL, &mut p.split_policy)?;
    if let Some(c) = bool_field(b, "calendar_aligned") {
        p.calendar_aligned = c;
    }
    match b.get("disable_content_logging") {
        Some(Value::Null) => p.disable_content_logging = None,
        Some(Value::Bool(d)) => p.disable_content_logging = Some(*d),
        Some(_) => return Err(bad("disable_content_logging must be true, false or null")),
        None => {}
    }
    if let Some(list) = array(b, "budgets")? {
        for x in &list {
            check_budget_line(x, "budgets")?;
        }
        p.budgets = serde_json::from_value(Value::Array(list)).map_err(|e| bad(e.to_string()))?;
    }
    if let Some(v) = b.get("rate_limit") {
        check_rate_limit(v, "rate_limit")?;
        p.rate_limit = serde_json::from_value(v.clone()).map_err(|e| bad(e.to_string()))?;
    }
    if let Some(list) = array(b, "provider_configs")? {
        let mut pcs = Vec::new();
        for pc in list {
            let mut pc = pc;
            let obj = pc
                .as_object_mut()
                .ok_or_else(|| bad("provider_configs entries must be objects"))?;
            if !obj.contains_key("provider_name")
                && let Some(n) = obj.get("provider").cloned()
            {
                obj.insert("provider_name".into(), n);
            }
            let name = obj
                .get("provider_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            for x in obj
                .get("budgets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                check_budget_line(x, &format!("provider_configs[{name}].budgets"))?;
            }
            if let Some(r) = obj.get("rate_limit") {
                check_rate_limit(r, &format!("provider_configs[{name}].rate_limit"))?;
            }
            for mb in obj
                .get("model_budgets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let m = mb.get("model").and_then(Value::as_str).unwrap_or("");
                for x in mb
                    .get("budgets")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    check_budget_line(x, &format!("provider_configs[{name}].model_budgets[{m}]"))?;
                }
                if let Some(r) = mb.get("rate_limit") {
                    check_rate_limit(
                        r,
                        &format!("provider_configs[{name}].model_budgets[{m}].rate_limit"),
                    )?;
                }
            }
            // A null key list means the default (every key).
            if obj.get("key_ids").is_some_and(Value::is_null) {
                obj.remove("key_ids");
            }
            pcs.push(serde_json::from_value(pc).map_err(|e| bad(e.to_string()))?);
        }
        p.provider_configs = pcs;
    }
    for (k, slot) in [
        ("mcp_configs", &mut p.mcp_configs),
        ("virtual_mcps", &mut p.virtual_mcps),
        ("relay_grants", &mut p.relay_grants),
    ] {
        if let Some(list) = array(b, k)? {
            *slot = list;
        }
    }
    Ok(())
}

/// Key ids must exist and belong to the provider they are listed under.
async fn check_keys(state: &AppState, p: &Project) -> Result<(), ApiErr> {
    if p.provider_configs
        .iter()
        .all(|pc| pc.keys().is_none_or(<[String]>::is_empty))
    {
        return Ok(());
    }
    let keys = state.store.list_keys(None).await?;
    for pc in &p.provider_configs {
        for id in pc.keys().into_iter().flatten() {
            match keys.iter().find(|k| &k.id == id) {
                None => {
                    return Err(bad(format!(
                        "provider_configs[{}].key_ids: key {id} does not exist",
                        pc.provider_name
                    )));
                }
                Some(k) if k.provider != pc.provider_name => {
                    return Err(bad(format!(
                        "provider_configs[{}].key_ids: key {id} belongs to provider {}",
                        pc.provider_name, k.provider
                    )));
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

// ============================================================ rendering

fn budget_v(gov: &GovernanceData, id: &str) -> Option<Value> {
    let b = gov.budget(id)?;
    let mut v = to_v(b);
    v["effective_max_limit"] = json!(b.effective_limit());
    Some(v)
}

fn rl_v(gov: &GovernanceData, id: Option<&String>) -> Value {
    id.and_then(|id| gov.rate_limit(Some(id)))
        .map(to_v)
        .unwrap_or(Value::Null)
}

/// The tightest of a set of counters: `{scope, kind, used, limit, percent}`.
fn tightest(gov: &GovernanceData, budgets: &[String], rls: &[String]) -> Value {
    let mut best: Option<(f64, Value)> = None;
    let mut consider = |pct: f64, v: Value| {
        if best.as_ref().is_none_or(|(b, _)| pct > *b) {
            best = Some((pct, v));
        }
    };
    for b in budgets.iter().filter_map(|id| gov.budget(id)) {
        let limit = b.effective_limit();
        let pct = if limit > 0.0 {
            b.current_usage / limit * 100.0
        } else {
            100.0
        };
        consider(
            pct,
            json!({"scope": b.scope, "kind": "budget", "id": b.id, "used": b.current_usage, "limit": limit, "percent": pct, "reset_duration": b.reset_duration}),
        );
    }
    for r in rls.iter().filter_map(|id| gov.rate_limit(Some(id))) {
        if let Some(max) = r.token_max_limit {
            let pct = if max > 0 {
                r.token_current_usage as f64 / max as f64 * 100.0
            } else {
                100.0
            };
            consider(
                pct,
                json!({"kind": "tokens", "id": r.id, "used": r.token_current_usage, "limit": max, "percent": pct, "reset_duration": r.token_reset_duration}),
            );
        }
        if let Some(max) = r.request_max_limit {
            let pct = if max > 0 {
                r.request_current_usage as f64 / max as f64 * 100.0
            } else {
                100.0
            };
            consider(
                pct,
                json!({"kind": "requests", "id": r.id, "used": r.request_current_usage, "limit": max, "percent": pct, "reset_duration": r.request_reset_duration}),
            );
        }
    }
    best.map(|(_, v)| v).unwrap_or(Value::Null)
}

/// A project with live counters in place of its budget lines.
fn project_json(gov: &GovernanceData, data: &ProjectData, vis: &Visibility, p: &Project) -> Value {
    let mut v = to_v(p);
    let o = v.as_object_mut().expect("object");
    o.remove("config_hash");
    let lines = |ids: &[String]| -> Value {
        Value::Array(ids.iter().filter_map(|id| budget_v(gov, id)).collect())
    };
    let ids_of = |list: &[ogr_framework::configstore::org::ProfileBudgetLine]| -> Vec<String> {
        list.iter().map(|l| l.id.clone()).collect()
    };
    o.insert("budgets".into(), lines(&ids_of(&p.budgets)));
    o.insert(
        "rate_limit".into(),
        rl_v(gov, p.rate_limit_ids.get("global")),
    );
    let pcs: Vec<Value> = p
        .provider_configs
        .iter()
        .map(|pc| {
            let mut x = to_v(pc);
            x["budgets"] = lines(&ids_of(&pc.budgets));
            x["rate_limit"] = rl_v(gov, p.rate_limit_ids.get(&format!("provider:{}", pc.provider_name)));
            x["model_budgets"] = Value::Array(
                pc.model_budgets
                    .iter()
                    .map(|mb| {
                        json!({
                            "model": mb.model,
                            "budgets": lines(&ids_of(&mb.budgets)),
                            "rate_limit": rl_v(gov, p.rate_limit_ids.get(&format!("model:{}/{}", pc.provider_name, mb.model))),
                        })
                    })
                    .collect(),
            );
            x
        })
        .collect();
    o.insert("provider_configs".into(), Value::Array(pcs));
    let roster = data.members_of(&p.id);
    o.insert("member_count".into(), json!(roster.len()));
    o.insert(
        "visible_member_count".into(),
        json!(roster.iter().filter(|m| vis.sees_user(&m.user_id)).count()),
    );
    o.insert("status".into(), json!(p.status()));
    o.insert("permits_nothing".into(), json!(p.permits_nothing()));
    o.insert(
        "empty_roster".into(),
        json!(!p.is_open() && roster.is_empty()),
    );
    let (b, r) = p.counter_ids();
    o.insert("tightest".into(), tightest(gov, &b, &r));
    o.insert(
        "use_headers".into(),
        json!({"x-ogr-project-id": p.id, "x-ogr-project-name": p.name}),
    );
    v
}

fn member_json(gov: &GovernanceData, org: &OrgData, m: &ProjectMember) -> Value {
    let user = org.user(&m.user_id);
    let mut v = to_v(m);
    let o = v.as_object_mut().expect("object");
    o.insert(
        "user_name".into(),
        json!(user.map(|u| u.name.clone()).unwrap_or_default()),
    );
    o.insert(
        "user_email".into(),
        json!(user.map(|u| u.email.clone()).unwrap_or_default()),
    );
    let shares: Vec<Value> = m
        .budget_shares
        .iter()
        .map(|s| {
            let mut x = to_v(s);
            if let Some(b) = gov.budget(&s.budget_id) {
                x["scope"] = json!(b.scope);
                x["max_limit"] = json!(b.max_limit);
                x["current_usage"] = json!(b.current_usage);
                x["reset_duration"] = json!(b.reset_duration);
                x["last_reset"] = json!(b.last_reset);
            }
            x
        })
        .collect();
    o.insert("budget_shares".into(), Value::Array(shares));
    let rls: Vec<Value> = m
        .rate_limit_shares
        .iter()
        .map(|s| {
            let mut x = to_v(s);
            if let Some(r) = gov.rate_limit(Some(&s.rate_limit_id)) {
                for k in [
                    "token_max_limit",
                    "token_current_usage",
                    "token_reset_duration",
                    "request_max_limit",
                    "request_current_usage",
                    "request_reset_duration",
                ] {
                    x[k] = to_v(r)[k].clone();
                }
            }
            x
        })
        .collect();
    o.insert("rate_limit_shares".into(), Value::Array(rls));
    let (b, r) = m.counter_ids();
    o.insert("tightest".into(), tightest(gov, &b, &r));
    v
}

// ============================================================ visibility

/// Projects are visible when created by someone in scope or holding someone in scope.
fn sees(vis: &Visibility, data: &ProjectData, p: &Project) -> bool {
    vis.all
        || p.created_by
            .as_deref()
            .is_some_and(|c| vis.creators.contains(c))
        || data
            .members_of(&p.id)
            .iter()
            .any(|m| vis.sees_user(&m.user_id))
}

fn find<'a>(data: &'a ProjectData, vis: &Visibility, id: &str) -> Result<&'a Project, ApiErr> {
    data.find(id)
        .filter(|p| sees(vis, data, p))
        .ok_or_else(|| not_found("Project"))
}

struct Scope {
    gov: GovernanceData,
    org: OrgData,
    vis: Visibility,
    data: ProjectData,
}

async fn scope(state: &AppState, caller: &Caller) -> Result<Scope, ApiErr> {
    let (gov, org, _, vis) = scoped(state, caller, RESOURCE).await?;
    let data = state.store.load_projects().await?;
    Ok(Scope {
        gov,
        org,
        vis,
        data,
    })
}

// ============================================================ persistence

/// Rebuild a project's counters and its members' slices, then save
/// everything. `before` is the live (overlaid) governance data.
async fn save(
    state: &AppState,
    p: &mut Project,
    members: &mut [ProjectMember],
    before: &GovernanceData,
    reset: &HashSet<String>,
) -> Result<(), ApiErr> {
    let counters = rebuild(p, members, before, reset);
    // Counters an edit rewrote on purpose (reset, new window, realigned)
    // must not be overwritten by the live usage on reload.
    let changed_b: Vec<String> = counters
        .put_budgets
        .iter()
        .filter(|b| {
            before.budget(&b.id).is_some_and(|o: &Budget| {
                o.current_usage != b.current_usage || o.last_reset != b.last_reset
            })
        })
        .map(|b| b.id.clone())
        .collect();
    let changed_r: Vec<String> = counters
        .put_rate_limits
        .iter()
        .filter(|r| {
            before.rate_limit(Some(&r.id)).is_some_and(|o: &RateLimit| {
                o.token_current_usage != r.token_current_usage
                    || o.request_current_usage != r.request_current_usage
                    || o.token_last_reset != r.token_last_reset
                    || o.request_last_reset != r.request_last_reset
            })
        })
        .map(|r| r.id.clone())
        .collect();
    state.store.save_counters(&counters).await?;
    for m in members.iter() {
        state.store.put_project_member(m).await?;
    }
    p.updated_at = now();
    state.store.put_project(p).await?;
    state.governance.forget_usage(&changed_b, &changed_r);
    Ok(())
}

async fn render(state: &AppState, caller: &Caller, id: &str, message: &str) -> ApiResult {
    let s = scope(state, caller).await?;
    // The caller just changed it: show it even if their scope would not.
    let p = s.data.project(id).ok_or_else(|| not_found("Project"))?;
    ok(json!({ "message": message, "project": project_json(&s.gov, &s.data, &s.vis, p) }))
}

// ============================================================ projects

async fn list_projects(State(state): State<SharedState>, caller: Caller, Query(q): Q) -> ApiResult {
    let s = scope(&state, &caller).await?;
    let search = q
        .get("search")
        .map(|x| x.trim().to_lowercase())
        .unwrap_or_default();
    let active = q.get("is_active").map(|x| x == "true");
    let mut items: Vec<&Project> = s
        .data
        .projects
        .iter()
        .filter(|p| sees(&s.vis, &s.data, p))
        .filter(|p| {
            search.is_empty()
                || p.name.to_lowercase().contains(&search)
                || p.description.to_lowercase().contains(&search)
        })
        .filter(|p| active.is_none_or(|a| p.is_active == a))
        .collect();
    items.sort_by_key(|p| p.name.to_lowercase());
    let total = items.len();
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .filter(|l| *l > 0)
        .unwrap_or(25)
        .min(100);
    let offset = match (q.get("offset"), q.get("page")) {
        (Some(o), _) => o.parse().unwrap_or(0),
        (None, Some(pg)) => pg.parse::<usize>().unwrap_or(1).saturating_sub(1) * limit,
        _ => 0,
    };
    let list: Vec<Value> = items
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|p| project_json(&s.gov, &s.data, &s.vis, p))
        .collect();
    ok(
        json!({ "projects": list, "count": list.len(), "total_count": total, "limit": limit, "offset": offset }),
    )
}

async fn get_project(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let s = scope(&state, &caller).await?;
    let p = find(&s.data, &s.vis, &id)?;
    ok(json!({ "project": project_json(&s.gov, &s.data, &s.vis, p) }))
}

async fn create_project(
    State(state): State<SharedState>,
    caller: Caller,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    if b.get("access_rule").is_none_or(Value::is_null) {
        return Err(bad(
            "access_rule is required: intersect (Restrict) or union (Extend)",
        ));
    }
    let id = {
        let _w = state.store.write_lock.lock().await;
        let data = state.store.load_projects().await?;
        let gov = crate::handlers::governance::load(&state).await?;
        let ts = now();
        let mut p = Project {
            id: new_id(),
            is_active: true,
            membership_mode: membership::EXPLICIT.into(),
            accounting_mode: ogr_framework::projects::accounting::BOTH.into(),
            split_policy: split::NONE.into(),
            created_by: caller.user_id().map(String::from),
            created_at: ts.clone(),
            updated_at: ts,
            ..Default::default()
        };
        apply_body(&mut p, &b)?;
        if p.name.is_empty() {
            return Err(bad("name is required"));
        }
        if data.by_name(&p.name).is_some() {
            return Err(err(
                409,
                format!("a project named {} already exists", p.name),
            ));
        }
        p.validate(0).map_err(bad)?;
        check_keys(&state, &p).await?;
        save(&state, &mut p, &mut [], &gov, &HashSet::new()).await?;
        p.id
    };
    audit(
        &state,
        &caller,
        "project.created",
        "project",
        &id,
        Value::Null,
    )
    .await;
    reload(&state).await;
    render(&state, &caller, &id, "Project created").await
}

/// Budget line ids a body restates (for `reset_budget_usage`).
fn restated_ids(p: &Project) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut add = |l: &ogr_framework::configstore::org::ProfileBudgetLine| {
        if !l.id.is_empty() {
            out.insert(l.id.clone());
        }
    };
    p.budgets.iter().for_each(&mut add);
    for pc in &p.provider_configs {
        pc.budgets.iter().for_each(&mut add);
        for mb in &pc.model_budgets {
            mb.budgets.iter().for_each(&mut add);
        }
    }
    out
}

async fn update_project(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    let pid = {
        let _w = state.store.write_lock.lock().await;
        let s = scope(&state, &caller).await?;
        let mut p = find(&s.data, &s.vis, &id)?.clone();
        let before = p.clone();
        apply_body(&mut p, &b)?;
        if p.name != before.name && s.data.by_name(&p.name).is_some() {
            return Err(err(
                409,
                format!("a project named {} already exists", p.name),
            ));
        }
        let mut members: Vec<ProjectMember> =
            s.data.members_of(&p.id).into_iter().cloned().collect();
        if p.is_open() && !members.is_empty() {
            return Err(err(
                409,
                "the project has members: remove them before opening its membership (an open project has no roster)",
            ));
        }
        p.validate(members.len()).map_err(bad)?;
        check_keys(&state, &p).await?;
        let reset = if bool_field(&b, "reset_budget_usage") == Some(true) {
            restated_ids(&p)
        } else {
            HashSet::new()
        };
        save(&state, &mut p, &mut members, &s.gov, &reset).await?;
        p.id
    };
    audit(
        &state,
        &caller,
        "project.updated",
        "project",
        &pid,
        Value::Null,
    )
    .await;
    reload(&state).await;
    render(&state, &caller, &pid, "Project updated").await
}

async fn delete_project(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let pid = {
        let _w = state.store.write_lock.lock().await;
        let s = scope(&state, &caller).await?;
        let p = find(&s.data, &s.vis, &id)?.clone();
        state.store.delete_project(&s.gov, &s.data, &p).await?;
        p.id
    };
    audit(
        &state,
        &caller,
        "project.deleted",
        "project",
        &pid,
        Value::Null,
    )
    .await;
    reload(&state).await;
    ok(json!({ "message": "Project deleted" }))
}

// ============================================================ members

async fn list_members(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let s = scope(&state, &caller).await?;
    let p = find(&s.data, &s.vis, &id)?;
    let list: Vec<Value> = s
        .data
        .members_of(&p.id)
        .into_iter()
        .filter(|m| s.vis.sees_user(&m.user_id))
        .map(|m| member_json(&s.gov, &s.org, m))
        .collect();
    ok(json!({
        "members": list,
        "count": list.len(),
        "membership_mode": p.membership_mode,
        "split_policy": p.split_policy,
    }))
}

/// The users a members body names: `{members: [{user_id}]}`, `{user_ids}`,
/// `{user_id}`, or `{team_id}` (the team's current roster, as a snapshot).
fn named_users(b: &Map<String, Value>, org: &OrgData) -> Result<Vec<String>, ApiErr> {
    let mut out: Vec<String> = Vec::new();
    for m in b
        .get("members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let u = m
            .get("user_id")
            .and_then(Value::as_str)
            .or_else(|| m.as_str())
            .ok_or_else(|| bad("members: each entry needs a user_id"))?;
        out.push(u.to_string());
    }
    for u in b
        .get("user_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        out.push(
            u.as_str()
                .ok_or_else(|| bad("user_ids must be strings"))?
                .to_string(),
        );
    }
    if let Some(u) = opt_str(b, "user_id") {
        out.push(u);
    }
    if let Some(t) = opt_str(b, "team_id") {
        out.extend(org.members_of_team(&t).iter().map(|u| u.id.clone()));
    }
    let mut seen = HashSet::new();
    out.retain(|u| seen.insert(u.clone()));
    if out.is_empty() {
        return Err(bad(
            "name at least one user: {\"members\": [{\"user_id\": \"…\"}]} or {\"team_id\": \"…\"}",
        ));
    }
    Ok(out)
}

async fn add_members(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let b = parse_object(&body)?;
    let (pid, added, equal) = {
        let _w = state.store.write_lock.lock().await;
        let s = scope(&state, &caller).await?;
        let mut p = find(&s.data, &s.vis, &id)?.clone();
        if p.is_open() {
            return Err(err(
                409,
                "an open project admits every caller and has no roster",
            ));
        }
        let users = named_users(&b, &s.org)?;
        let mut members: Vec<ProjectMember> =
            s.data.members_of(&p.id).into_iter().cloned().collect();
        let mut added = Vec::new();
        for u in users {
            visible_user(&s.org, &s.vis, &u)?;
            if members.iter().any(|m| m.user_id == u) {
                continue;
            }
            let ts = now();
            members.push(ProjectMember {
                id: new_id(),
                project_id: p.id.clone(),
                user_id: u.clone(),
                created_by: caller.user_id().map(String::from),
                created_at: ts.clone(),
                updated_at: ts,
                ..Default::default()
            });
            added.push(u);
        }
        p.validate(members.len()).map_err(bad)?;
        save(&state, &mut p, &mut members, &s.gov, &HashSet::new()).await?;
        (p.id, added, p.split_policy == split::EQUAL)
    };
    audit(
        &state,
        &caller,
        "project.members_added",
        "project",
        &pid,
        json!({"user_ids": added}),
    )
    .await;
    reload(&state).await;
    let s = scope(&state, &caller).await?;
    let list: Vec<Value> = s
        .data
        .members_of(&pid)
        .into_iter()
        .filter(|m| s.vis.sees_user(&m.user_id))
        .map(|m| member_json(&s.gov, &s.org, m))
        .collect();
    ok(json!({
        "message": format!("{} member(s) added", added.len()),
        "added_user_ids": added,
        "members": list,
        // Redivision runs synchronously: every slice is already recalculated.
        "redivided": equal,
        "redivision_job_id": Value::Null,
    }))
}

fn find_member<'a>(
    data: &'a ProjectData,
    p: &Project,
    member: &str,
) -> Result<&'a ProjectMember, ApiErr> {
    data.members_of(&p.id)
        .into_iter()
        .find(|m| m.id == member || m.user_id == member)
        .ok_or_else(|| not_found("Project member"))
}

fn parse_share_type(v: Option<&Value>, field: &str) -> Result<String, ApiErr> {
    let t = v.and_then(Value::as_str).unwrap_or(share::PERCENT);
    if t != share::PERCENT && t != share::AMOUNT {
        return Err(bad(format!("{field} must be percent or amount")));
    }
    Ok(t.to_string())
}

fn parse_share_value(v: Option<&Value>, kind: &str, field: &str) -> Result<f64, ApiErr> {
    let x = v
        .and_then(Value::as_f64)
        .ok_or_else(|| bad(format!("{field} is required")))?;
    if x < 0.0 || (kind == share::PERCENT && x > 100.0) {
        return Err(bad(format!(
            "{field} must be between 0 and 100 percent, or a non-negative amount"
        )));
    }
    Ok(x)
}

/// `PUT …/members/{member_id}`: the member's complete statement of caps
/// (only under `split_policy: none`).
async fn set_member_caps(
    State(state): State<SharedState>,
    caller: Caller,
    Path((id, member)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult {
    let b = if body.is_empty() {
        Map::new()
    } else {
        parse_object(&body)?
    };
    let pid = {
        let _w = state.store.write_lock.lock().await;
        let s = scope(&state, &caller).await?;
        let mut p = find(&s.data, &s.vis, &id)?.clone();
        let target = find_member(&s.data, &p, &member)?;
        if !s.vis.sees_user(&target.user_id) {
            return Err(not_found("Project member"));
        }
        if p.split_policy == split::EQUAL {
            return Err(err(
                409,
                "the equal split owns member caps: switch split_policy to none to cap members by hand",
            ));
        }
        let (budget_ids, rl_ids) = p.counter_ids();
        let mut bs = Vec::new();
        for x in b
            .get("budget_shares")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let src = x
                .get("source_budget_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !budget_ids.iter().any(|i| i == src) {
                return Err(bad(format!(
                    "budget_shares: {src:?} is not one of this project's budgets"
                )));
            }
            let t = parse_share_type(x.get("share_type"), "budget_shares.share_type")?;
            bs.push(BudgetShare {
                source_budget_id: src.into(),
                share_value: parse_share_value(
                    x.get("share_value"),
                    &t,
                    "budget_shares.share_value",
                )?,
                share_type: t,
                budget_id: target
                    .budget_shares
                    .iter()
                    .find(|s| s.source_budget_id == src)
                    .map(|s| s.budget_id.clone())
                    .unwrap_or_default(),
            });
        }
        let mut rs = Vec::new();
        for x in b
            .get("rate_limit_shares")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let src = x
                .get("source_rate_limit_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !rl_ids.iter().any(|i| i == src) {
                return Err(bad(format!(
                    "rate_limit_shares: {src:?} is not one of this project's rate limits"
                )));
            }
            let mut share = RateLimitShare {
                source_rate_limit_id: src.into(),
                rate_limit_id: target
                    .rate_limit_shares
                    .iter()
                    .find(|s| s.source_rate_limit_id == src)
                    .map(|s| s.rate_limit_id.clone())
                    .unwrap_or_default(),
                ..Default::default()
            };
            if x.get("token_share").is_some_and(|v| !v.is_null()) {
                let t = parse_share_type(x.get("token_share_type"), "token_share_type")?;
                share.token_share =
                    Some(parse_share_value(x.get("token_share"), &t, "token_share")?);
                share.token_share_type = Some(t);
            }
            if x.get("request_share").is_some_and(|v| !v.is_null()) {
                let t = parse_share_type(x.get("request_share_type"), "request_share_type")?;
                share.request_share = Some(parse_share_value(
                    x.get("request_share"),
                    &t,
                    "request_share",
                )?);
                share.request_share_type = Some(t);
            }
            rs.push(share);
        }
        let mut members: Vec<ProjectMember> =
            s.data.members_of(&p.id).into_iter().cloned().collect();
        let m = members
            .iter_mut()
            .find(|m| m.id == target.id)
            .expect("member");
        m.budget_shares = bs;
        m.rate_limit_shares = rs;
        save(&state, &mut p, &mut members, &s.gov, &HashSet::new()).await?;
        p.id
    };
    audit(
        &state,
        &caller,
        "project.member_caps_set",
        "project",
        &pid,
        json!({"member": member}),
    )
    .await;
    reload(&state).await;
    let s = scope(&state, &caller).await?;
    let p = s.data.project(&pid).ok_or_else(|| not_found("Project"))?;
    let m = find_member(&s.data, p, &member)?;
    ok(json!({ "message": "Member caps updated", "member": member_json(&s.gov, &s.org, m) }))
}

async fn remove_member(
    State(state): State<SharedState>,
    caller: Caller,
    Path((id, member)): Path<(String, String)>,
) -> ApiResult {
    let (pid, equal) = {
        let _w = state.store.write_lock.lock().await;
        let s = scope(&state, &caller).await?;
        let mut p = find(&s.data, &s.vis, &id)?.clone();
        let target = find_member(&s.data, &p, &member)?.clone();
        if !s.vis.sees_user(&target.user_id) {
            return Err(not_found("Project member"));
        }
        state.store.delete_project_member(&target).await?;
        let mut members: Vec<ProjectMember> = s
            .data
            .members_of(&p.id)
            .into_iter()
            .filter(|m| m.id != target.id)
            .cloned()
            .collect();
        // Only an equal split redivides; under none the others are untouched.
        if p.split_policy == split::EQUAL {
            save(&state, &mut p, &mut members, &s.gov, &HashSet::new()).await?;
        }
        (p.id, p.split_policy == split::EQUAL)
    };
    audit(
        &state,
        &caller,
        "project.member_removed",
        "project",
        &pid,
        json!({"member": member}),
    )
    .await;
    reload(&state).await;
    ok(json!({ "message": "Member removed", "redivided": equal }))
}

/// `GET /api/governance/users/{user_id}/projects`: the projects a user is on.
async fn user_projects(
    State(state): State<SharedState>,
    caller: Caller,
    Path(uid): Path<String>,
) -> ApiResult {
    let s = scope(&state, &caller).await?;
    visible_user(&s.org, &s.vis, &uid)?;
    let list: Vec<Value> = s
        .data
        .members
        .iter()
        .filter(|m| m.user_id == uid)
        .filter_map(|m| {
            let p = s.data.project(&m.project_id)?;
            let mut v = project_json(&s.gov, &s.data, &s.vis, p);
            v["membership"] = member_json(&s.gov, &s.org, m);
            Some(v)
        })
        .collect();
    ok(json!({ "projects": list, "count": list.len() }))
}

// ============================================================ config.json

fn hash(v: &Value) -> String {
    ogr_framework::configstore::org::hash_secret(&v.to_string())
}

/// Reconcile `governance.projects` from `config.json` by name: a name the
/// database lacks is created; one it has is updated only when its
/// declaration changed since it was last applied (so dashboard edits survive
/// until the file changes). Members cannot be declared.
pub async fn bootstrap(state: &AppState) {
    if let Some(raw) = state.config.as_ref().map(|c| c.raw.clone()) {
        apply_config(state, &raw).await;
    }
}

/// Reconcile the `governance.projects` of a `config.json` document.
pub async fn apply_config(state: &AppState, cfg: &Value) {
    let Some(list) = cfg
        .pointer("/governance/projects")
        .and_then(Value::as_array)
        .cloned()
    else {
        return;
    };
    for decl in list {
        let name = decl
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Err(e) = reconcile(state, &decl).await {
            tracing::warn!(project = %name, error = %e.1, "skipping project from config.json");
        }
    }
}

async fn reconcile(state: &AppState, decl: &Value) -> Result<(), ApiErr> {
    let b = decl
        .as_object()
        .ok_or_else(|| bad("a project must be an object"))?;
    let name = opt_str(b, "name").ok_or_else(|| bad("name is required"))?;
    let h = hash(decl);
    let _w = state.store.write_lock.lock().await;
    let data = state.store.load_projects().await?;
    let gov = crate::handlers::governance::load(state).await?;
    let (mut p, mut members) = match data.by_name(&name) {
        Some(p) if p.config_hash.as_deref() == Some(h.as_str()) => return Ok(()),
        Some(p) => (
            p.clone(),
            data.members_of(&p.id).into_iter().cloned().collect(),
        ),
        None => {
            if b.get("access_rule").is_none_or(Value::is_null) {
                return Err(bad("access_rule is required"));
            }
            let ts = now();
            (
                Project {
                    id: new_id(),
                    is_active: true,
                    membership_mode: membership::EXPLICIT.into(),
                    accounting_mode: ogr_framework::projects::accounting::BOTH.into(),
                    split_policy: split::NONE.into(),
                    created_at: ts.clone(),
                    updated_at: ts,
                    ..Default::default()
                },
                Vec::new(),
            )
        }
    };
    apply_body(&mut p, b)?;
    p.validate(members.len()).map_err(bad)?;
    check_keys(state, &p).await?;
    p.config_hash = Some(h);
    save(state, &mut p, &mut members, &gov, &HashSet::new()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_parsing() {
        let mut p = Project::default();
        let b = json!({
            "name": " claude-eval ",
            "access_rule": "union",
            "disable_content_logging": true,
            "provider_configs": [{"provider": "anthropic", "all_models_allowed": true}],
        });
        apply_body(&mut p, b.as_object().unwrap()).unwrap();
        assert_eq!(p.name, "claude-eval");
        assert_eq!(p.provider_configs[0].provider_name, "anthropic");
        assert_eq!(
            p.provider_configs[0].key_ids,
            vec!["*".to_string()],
            "keys default to all"
        );
        assert_eq!(p.disable_content_logging, Some(true));
        apply_body(
            &mut p,
            json!({"disable_content_logging": null})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            p.disable_content_logging, None,
            "null clears back to inherit"
        );
        assert!(apply_body(&mut p, json!({"members": []}).as_object().unwrap()).is_err());
        assert!(
            apply_body(
                &mut p,
                json!({"access_rule": "sideways"}).as_object().unwrap()
            )
            .is_err()
        );
    }
}
