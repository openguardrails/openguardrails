//! Organization management: users, team membership, team customer links,
//! virtual key owners, self-service (`/me`), personal API keys and the audit
//! log. Business units and view-as live in `business_units` and `view_as`.
//!
//! Every list is filtered by the caller's data access scope and an
//! out-of-scope id answers 404, as if it did not exist.

use std::collections::{HashMap, HashSet};

use axum::{
    Router,
    body::Bytes,
    extract::{Path, Query, State},
    routing::{delete, get, put},
};
use ogr_framework::configstore::governance::{KIND_BUDGET, KIND_RATE_LIMIT, KIND_VIRTUAL_KEY};
use ogr_framework::configstore::org::{
    ApiKey, AuditEvent, KIND_API_KEY, KIND_USER, Membership, OrgData, User, generate_api_key,
    hash_secret, holder, source, user_customers,
};
use ogr_framework::configstore::{GovernanceData, VkOwner};
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use super::governance::{
    bool_field, budget_list_req, load, new_id, now, opt_str, reload, str_list, to_v,
};
use super::identity::{Access, Caller, Visibility};
use crate::state::{AppState, SharedState};

type Q = Query<HashMap<String, String>>;

pub fn routes() -> Router<SharedState> {
    Router::new()
        // Users
        .route("/api/governance/users", get(list_users).post(create_user))
        .route("/api/governance/users/me", get(me))
        .route("/api/governance/users/me/permissions", get(my_permissions))
        .route(
            "/api/governance/users/email/{email}",
            get(get_user_by_email),
        )
        .route(
            "/api/governance/users/{user_id}",
            get(get_user).put(update_user).delete(delete_user),
        )
        .route("/api/governance/users/{user_id}/role", put(set_user_role))
        .route(
            "/api/governance/users/{user_id}/teams",
            get(user_teams).put(set_user_teams),
        )
        .route(
            "/api/governance/users/{user_id}/customers",
            get(user_customer_list),
        )
        .route(
            "/api/governance/users/{user_id}/virtual-keys",
            get(user_virtual_keys),
        )
        // Team membership and customers
        .route(
            "/api/governance/teams/{team_id}/members",
            get(team_members).post(add_team_member),
        )
        .route(
            "/api/governance/teams/{team_id}/members/{user_id}",
            delete(remove_team_member),
        )
        .route(
            "/api/governance/teams/{team_id}/customers",
            get(team_customers).post(add_team_customer),
        )
        .route(
            "/api/governance/teams/{team_id}/customers/{customer_id}",
            delete(remove_team_customer),
        )
        // Virtual key owners (users)
        .route(
            "/api/governance/virtual-keys/{vk_id}/users",
            get(vk_users).post(attach_vk_users),
        )
        .route(
            "/api/governance/virtual-keys/{vk_id}/users/{user_id}",
            delete(detach_vk_user),
        )
        // Personal API keys
        .route(
            "/api/governance/api-keys",
            get(list_api_keys).post(create_api_key),
        )
        .route("/api/governance/api-keys/{id}", delete(delete_api_key))
        // Audit
        .route("/api/governance/audit-logs", get(list_audit))
}

// ============================================================ helpers

pub(crate) async fn load_org(state: &AppState) -> Result<OrgData, ApiErr> {
    Ok(state.store.load_org().await?)
}

pub(crate) fn not_found(what: &str) -> ApiErr {
    err(404, format!("{what} not found"))
}

pub(crate) fn display_name(u: &User) -> &str {
    if u.name.is_empty() { &u.email } else { &u.name }
}

pub(crate) fn normalize_email(e: &str) -> Result<String, ApiErr> {
    let e = e.trim().to_lowercase();
    if !e.contains('@') || e.len() < 3 {
        return Err(err(400, "a valid email is required"));
    }
    Ok(e)
}

pub(crate) fn membership(id: &str, src: &str) -> Membership {
    Membership {
        id: id.to_string(),
        source: src.to_string(),
        created_at: now(),
    }
}

/// `{id, name, source, synced}` entries of a user's memberships.
pub(crate) fn memberships_json(
    list: &[Membership],
    name: impl Fn(&str) -> Option<String>,
) -> Value {
    Value::Array(
        list.iter()
            .filter_map(|m| {
                Some(json!({
                    "id": m.id,
                    "name": name(&m.id)?,
                    "source": m.source,
                    "synced": source::is_synced(&m.source),
                }))
            })
            .collect(),
    )
}

pub(crate) fn role_json(org: &OrgData, role_id: Option<&str>) -> Value {
    match role_id.and_then(|r| org.role(r)) {
        Some(r) => json!({
            "id": r.id,
            "name": r.name,
            "description": r.description,
            "is_system_role": r.is_system_role,
            "dac": r.dac,
        }),
        None => Value::Null,
    }
}

pub(crate) fn user_json(gov: &GovernanceData, org: &OrgData, u: &User) -> Value {
    let bu_name = |id: &str| org.business_unit(id).map(|b| b.name.clone());
    let profiles: Vec<Value> = org
        .copies_of(holder::USER, &u.id)
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "access_profile_id": c.profile_id,
                "name": c.name,
                "source": c.source,
                "is_active": c.is_active,
            })
        })
        .collect();
    json!({
        "id": u.id,
        "name": u.name,
        "email": u.email,
        "role_id": u.role_id,
        "role": role_json(org, u.role_id.as_deref()),
        "source": u.source,
        "active": u.active,
        "is_service_account": u.service_account,
        "has_password": u.password_hash.is_some(),
        "teams": memberships_json(&u.teams, |id| gov.team(Some(id)).map(|t| t.name.clone())),
        "business_units": memberships_json(&u.business_units, bu_name),
        "access_profile": profiles.first().cloned().unwrap_or(Value::Null),
        "access_profiles": profiles,
        "virtual_key_count": gov
            .virtual_keys
            .iter()
            .filter(|k| k.user_id.as_deref() == Some(&u.id))
            .count(),
        "created_by": u.created_by,
        "last_login_at": u.last_login_at,
        "created_at": u.created_at,
        "updated_at": u.updated_at,
    })
}

pub(crate) fn page(q: &HashMap<String, String>) -> (usize, usize) {
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .filter(|l| *l > 0)
        .unwrap_or(20)
        .min(500);
    let offset = q.get("offset").and_then(|o| o.parse().ok()).unwrap_or(0);
    (limit, offset)
}

pub(crate) fn search_hit(q: &HashMap<String, String>, fields: &[&str]) -> bool {
    match q
        .get("search")
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
    {
        None => true,
        Some(s) => fields.iter().any(|f| f.to_lowercase().contains(&s)),
    }
}

/// The caller's access and visibility of `resource`.
pub(crate) async fn scoped(
    state: &AppState,
    caller: &Caller,
    resource: &str,
) -> Result<(GovernanceData, OrgData, Access, Visibility), ApiErr> {
    let gov = load(state).await?;
    let org = load_org(state).await?;
    let access = Access::from_org(&org, caller);
    let vis = access.visibility(&gov, &org, resource);
    Ok((gov, org, access, vis))
}

pub(crate) fn visible_user<'a>(
    org: &'a OrgData,
    vis: &Visibility,
    id: &str,
) -> Result<&'a User, ApiErr> {
    org.user(id)
        .filter(|u| vis.sees_user(&u.id))
        .ok_or_else(|| not_found("User"))
}

pub(crate) async fn audit(
    state: &AppState,
    caller: &Caller,
    action: &str,
    resource_type: &str,
    resource_id: &str,
    details: Value,
) {
    let org = state.governance.org();
    let actor = caller.actor.as_ref().unwrap_or(&caller.who).clone();
    let actor_email = match &actor {
        super::identity::Who::User(u) => org.user(u).map(|u| u.email.clone()).unwrap_or_default(),
        _ => String::new(),
    };
    let ev = AuditEvent {
        id: new_id(),
        action: action.into(),
        actor_id: match actor {
            super::identity::Who::User(u) => u,
            super::identity::Who::LocalAdmin => "local-admin".into(),
            super::identity::Who::Open => "anonymous".into(),
        },
        actor_email,
        resource_type: resource_type.into(),
        resource_id: resource_id.into(),
        details,
        timestamp: now(),
    };
    if let Err(e) = state.store.audit(&ev).await {
        tracing::warn!(error = %e, action, "writing audit event failed");
    }
}

pub(crate) async fn touch_login(state: &AppState, user_id: &str) -> Result<(), ApiErr> {
    let _w = state.store.write_lock.lock().await;
    if let Some(mut u) = state.store.doc_get::<User>(KIND_USER, user_id).await? {
        u.last_login_at = Some(now());
        state.store.put_user(&u).await?;
    }
    Ok(())
}

// ============================================================ users

pub(crate) async fn list_users(
    State(state): State<SharedState>,
    caller: Caller,
    Query(q): Q,
) -> ApiResult {
    let (gov, org, _, vis) = scoped(&state, &caller, "Users").await?;
    let mut users: Vec<&User> = org
        .users
        .iter()
        .filter(|u| vis.sees_user(&u.id))
        .filter(|u| search_hit(&q, &[&u.name, &u.email]))
        .filter(|u| {
            q.get("role_id")
                .is_none_or(|r| u.role_id.as_ref() == Some(r))
        })
        .filter(|u| {
            q.get("team_id")
                .is_none_or(|t| u.teams.iter().any(|m| &m.id == t))
        })
        .filter(|u| {
            q.get("business_unit_id")
                .is_none_or(|b| u.business_units.iter().any(|m| &m.id == b))
        })
        .collect();
    users.sort_by_key(|u| display_name(u).to_lowercase());
    let total = users.len();
    let (limit, offset) = page(&q);
    let items: Vec<Value> = users
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|u| user_json(&gov, &org, u))
        .collect();
    let pages = total.div_ceil(limit);
    ok(json!({
        "users": items,
        "count": items.len(),
        "total_count": total,
        "total": total,
        "limit": limit,
        "offset": offset,
        "page": offset / limit + 1,
        "total_pages": pages,
        "has_more": offset + items.len() < total,
    }))
}

pub(crate) async fn get_user(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, _, vis) = scoped(&state, &caller, "Users").await?;
    let u = visible_user(&org, &vis, &id)?;
    ok(json!({ "user": user_json(&gov, &org, u) }))
}

pub(crate) async fn get_user_by_email(
    State(state): State<SharedState>,
    caller: Caller,
    Path(email): Path<String>,
) -> ApiResult {
    let (gov, org, _, vis) = scoped(&state, &caller, "Users").await?;
    let u = org
        .user_by_email(&email)
        .filter(|u| vis.sees_user(&u.id))
        .ok_or_else(|| not_found("User"))?;
    ok(json!({ "user": user_json(&gov, &org, u) }))
}

pub(crate) async fn render_user(state: &AppState, id: &str, message: &str) -> ApiResult {
    let gov = load(state).await?;
    let org = load_org(state).await?;
    let u = org.user(id).ok_or_else(|| not_found("User"))?;
    ok(json!({ "message": message, "user": user_json(&gov, &org, u) }))
}

pub(crate) fn hash_password(p: &Map<String, Value>) -> Result<Option<String>, ApiErr> {
    match p.get("password") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.len() >= 8 => {
            Ok(Some(ogr_framework::configstore::auth::hash_password(s)))
        }
        Some(Value::String(_)) => Err(err(400, "password must be at least 8 characters")),
        _ => Err(err(400, "password must be a string")),
    }
}

/// Membership changes an editor may make: the groups must be visible to them.
pub(crate) fn check_groups(
    gov: &GovernanceData,
    org: &OrgData,
    vis: &Visibility,
    team_ids: &[String],
    bu_ids: &[String],
) -> Result<(), ApiErr> {
    for t in team_ids {
        if gov.team(Some(t)).is_none() || !vis.sees_team(t) {
            return Err(err(400, format!("team {t} not found")));
        }
    }
    for b in bu_ids {
        if org.business_unit(b).is_none() || !vis.sees_business_unit(b) {
            return Err(err(400, format!("business unit {b} not found")));
        }
    }
    Ok(())
}

pub(crate) async fn create_user(
    State(state): State<SharedState>,
    caller: Caller,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let id = {
        let _w = state.store.write_lock.lock().await;
        let (gov, org, _, vis) = scoped(&state, &caller, "Users").await?;
        let email = normalize_email(&opt_str(&p, "email").unwrap_or_default())?;
        if org.user_by_email(&email).is_some() {
            return Err(err(
                409,
                format!("a user with email {email} already exists"),
            ));
        }
        let role_id = opt_str(&p, "role_id");
        if let Some(r) = &role_id
            && org.role(r).is_none()
        {
            return Err(err(400, format!("role {r} not found")));
        }
        let team_ids = str_list(p.get("team_ids").unwrap_or(&Value::Null))?;
        let bu_ids = str_list(p.get("business_unit_ids").unwrap_or(&Value::Null))?;
        check_groups(&gov, &org, &vis, &team_ids, &bu_ids)?;
        let ts = now();
        let user = User {
            id: new_id(),
            name: opt_str(&p, "name").unwrap_or_default(),
            email,
            role_id,
            password_hash: hash_password(&p)?,
            source: source::MANUAL.into(),
            active: true,
            service_account: bool_field(&p, "is_service_account").unwrap_or(false),
            teams: team_ids
                .iter()
                .map(|t| membership(t, source::MANUAL))
                .collect(),
            business_units: bu_ids
                .iter()
                .map(|b| membership(b, source::MANUAL))
                .collect(),
            created_by: caller.user_id().map(String::from),
            created_at: ts.clone(),
            updated_at: ts,
            ..Default::default()
        };
        state.store.put_user(&user).await?;
        super::access_profiles::sync_role_profiles(&state, &user.id).await?;
        user.id
    };
    reload(&state).await;
    audit(&state, &caller, "user.created", "user", &id, Value::Null).await;
    render_user(&state, &id, "User created successfully").await
}

pub(crate) async fn update_user(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let (_, org, _, vis) = scoped(&state, &caller, "Users").await?;
        let mut u = visible_user(&org, &vis, &id)?.clone();
        if let Some(name) = p.get("name").and_then(Value::as_str) {
            u.name = name.trim().to_string();
        }
        if let Some(e) = opt_str(&p, "email") {
            let e = normalize_email(&e)?;
            if org.users.iter().any(|x| x.email == e && x.id != id) {
                return Err(err(409, format!("a user with email {e} already exists")));
            }
            u.email = e;
        }
        if let Some(h) = hash_password(&p)? {
            u.password_hash = Some(h);
        }
        let mut deactivated = false;
        if let Some(a) = bool_field(&p, "active") {
            deactivated = u.active && !a;
            u.active = a;
        }
        if let Some(s) = bool_field(&p, "is_service_account") {
            u.service_account = s;
        }
        u.updated_at = now();
        state.store.put_user(&u).await?;
        if deactivated {
            state.store.delete_user_sessions(&id).await?;
        }
    }
    reload(&state).await;
    render_user(&state, &id, "User updated successfully").await
}

/// Remove a user: their keys, profile copies, memberships, sessions and API keys.
pub(crate) async fn remove_user(state: &AppState, id: &str) -> Result<(), ApiErr> {
    let gov = state.store.load_governance().await?;
    let org = state.store.load_org().await?;
    for c in org.copies_of(holder::USER, id) {
        state.store.delete_copy(&gov, c).await?;
    }
    for k in gov
        .virtual_keys
        .iter()
        .filter(|k| k.user_id.as_deref() == Some(id))
    {
        delete_vk_docs(state, &gov, &k.id).await?;
    }
    for k in state.store.list_api_keys().await? {
        if k.user_id == id {
            state.store.doc_delete(KIND_API_KEY, &k.id).await?;
        }
    }
    state.store.delete_user_sessions(id).await?;
    state.store.doc_delete(KIND_USER, id).await?;
    Ok(())
}

/// Delete a virtual key and its counters.
pub(crate) async fn delete_vk_docs(
    state: &AppState,
    gov: &GovernanceData,
    id: &str,
) -> Result<(), ApiErr> {
    let Some(vk) = gov.virtual_keys.iter().find(|v| v.id == id) else {
        return Ok(());
    };
    let pcs: HashSet<i64> = vk.provider_configs.iter().map(|p| p.id).collect();
    for b in gov.budgets.iter().filter(|b| {
        b.virtual_key_id.as_deref() == Some(id)
            || b.provider_config_id.is_some_and(|p| pcs.contains(&p))
    }) {
        state.store.doc_delete(KIND_BUDGET, &b.id).await?;
    }
    for r in vk.rate_limit_id.iter().chain(
        vk.provider_configs
            .iter()
            .filter_map(|p| p.rate_limit_id.as_ref()),
    ) {
        state.store.doc_delete(KIND_RATE_LIMIT, r).await?;
    }
    state.store.doc_delete(KIND_VIRTUAL_KEY, id).await?;
    state.mcp.forget_virtual_key(id).await;
    Ok(())
}

pub(crate) async fn delete_user(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let (_, org, _, vis) = scoped(&state, &caller, "Users").await?;
        let u = visible_user(&org, &vis, &id)?;
        if caller.user_id() == Some(u.id.as_str()) {
            return Err(err(400, "you cannot delete your own account"));
        }
        remove_user(&state, &id).await?;
    }
    reload(&state).await;
    audit(&state, &caller, "user.deleted", "user", &id, Value::Null).await;
    ok(json!({ "message": "User deleted successfully" }))
}

pub(crate) async fn set_user_role(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let role_id = opt_str(&p, "role_id");
    {
        let _w = state.store.write_lock.lock().await;
        let (_, org, _, vis) = scoped(&state, &caller, "Users").await?;
        let mut u = visible_user(&org, &vis, &id)?.clone();
        if let Some(r) = &role_id
            && org.role(r).is_none()
        {
            return Err(err(400, format!("role {r} not found")));
        }
        u.role_id = role_id.clone();
        u.updated_at = now();
        state.store.put_user(&u).await?;
        super::access_profiles::sync_role_profiles(&state, &id).await?;
    }
    reload(&state).await;
    audit(
        &state,
        &caller,
        "user.role_changed",
        "user",
        &id,
        json!({ "role_id": role_id }),
    )
    .await;
    render_user(&state, &id, "Role updated successfully").await
}

pub(crate) async fn user_teams(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, _, vis) = scoped(&state, &caller, "Users").await?;
    let u = visible_user(&org, &vis, &id)?;
    ok(
        json!({ "teams": memberships_json(&u.teams, |t| gov.team(Some(t)).map(|t| t.name.clone())) }),
    )
}

/// Replace a user's memberships of one kind with `ids` (manual). Memberships
/// in groups the editor cannot see are left alone; a synced membership that
/// stays keeps its source.
pub(crate) fn replace_memberships(
    current: &[Membership],
    ids: &[String],
    visible: impl Fn(&str) -> bool,
) -> Vec<Membership> {
    let mut out: Vec<Membership> = current
        .iter()
        .filter(|m| !visible(&m.id) || ids.contains(&m.id))
        .cloned()
        .collect();
    for id in ids {
        if !out.iter().any(|m| &m.id == id) {
            out.push(membership(id, source::MANUAL));
        }
    }
    out
}

pub(crate) async fn set_user_teams(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let ids = str_list(p.get("team_ids").unwrap_or(&Value::Null))?;
    {
        let _w = state.store.write_lock.lock().await;
        let (gov, org, access, vis) = scoped(&state, &caller, "Users").await?;
        let teams_vis = access.visibility(&gov, &org, "Teams");
        let mut u = visible_user(&org, &vis, &id)?.clone();
        check_groups(&gov, &org, &teams_vis, &ids, &[])?;
        u.teams = replace_memberships(&u.teams, &ids, |t| teams_vis.sees_team(t));
        u.updated_at = now();
        state.store.put_user(&u).await?;
    }
    reload(&state).await;
    render_user(&state, &id, "Teams updated successfully").await
}

/// The customers a user reaches, and through which team or business unit.
pub(crate) async fn user_customer_list(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, _, vis) = scoped(&state, &caller, "Users").await?;
    let u = visible_user(&org, &vis, &id)?;
    let mut out: Vec<Value> = Vec::new();
    for cid in user_customers(&gov, &org, u) {
        let Some(c) = gov.customer(Some(&cid)) else {
            continue;
        };
        let mut via: Vec<Value> = Vec::new();
        for t in u.team_ids().filter_map(|t| gov.team(Some(t))) {
            if t.customer_ids().contains(&cid) {
                via.push(json!({"kind": "team", "id": t.id, "name": t.name}));
            }
        }
        for b in u.business_unit_ids().filter_map(|b| org.business_unit(b)) {
            if b.customer_ids.contains(&cid) {
                via.push(json!({"kind": "business_unit", "id": b.id, "name": b.name}));
            }
        }
        out.push(json!({"id": c.id, "name": c.name, "via": via}));
    }
    ok(json!({ "customers": out }))
}

pub(crate) async fn user_virtual_keys(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, access, vis) = scoped(&state, &caller, "Users").await?;
    visible_user(&org, &vis, &id)?;
    let keys = state.store.list_keys(None).await?;
    let vk_vis = access.visibility(&gov, &org, "VirtualKeys");
    let list: Vec<Value> = gov
        .virtual_keys
        .iter()
        .filter(|k| k.user_id.as_deref() == Some(&id) && vk_vis.sees_vk(k))
        .map(|k| super::governance::vk_json(&gov, &org, &keys, k))
        .collect();
    ok(json!({ "virtual_keys": list, "count": list.len() }))
}

// ============================================================ me

pub(crate) async fn me(State(state): State<SharedState>, caller: Caller) -> ApiResult {
    let gov = load(&state).await?;
    let org = load_org(&state).await?;
    let access = Access::from_org(&org, &caller);
    let user = access
        .user
        .as_ref()
        .map(|u| user_json(&gov, &org, u))
        .unwrap_or_else(|| {
            json!({
                "id": caller.actor_id(),
                "name": "Local admin",
                "email": "",
                "is_local_admin": true,
                "role": {"id": null, "name": "Admin", "is_system_role": true},
            })
        });
    ok(json!({
        "user": user,
        "viewing_as": caller.actor.is_some(),
        "permissions": access.permissions_json(),
    }))
}

pub(crate) async fn my_permissions(State(state): State<SharedState>, caller: Caller) -> ApiResult {
    let org = load_org(&state).await?;
    let access = Access::from_org(&org, &caller);
    let entity_dac: Map<String, Value> = super::identity::DAC_RESOURCES
        .iter()
        .map(|r| ((*r).to_string(), json!(access.scope(r))))
        .collect();
    ok(json!({
        "permissions": access.permissions_json(),
        "role_dac": access.scope(""),
        "entity_dac": entity_dac,
        "is_local_admin": access.unrestricted(),
    }))
}

// ======================================================== team members

pub(crate) fn team_visible(gov: &GovernanceData, vis: &Visibility, id: &str) -> Result<(), ApiErr> {
    if gov.team(Some(id)).is_none() || !vis.sees_team(id) {
        return Err(not_found("Team"));
    }
    Ok(())
}

pub(crate) async fn team_members(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, access, vis) = scoped(&state, &caller, "Teams").await?;
    team_visible(&gov, &vis, &id)?;
    let users = access.visibility(&gov, &org, "Users");
    let list: Vec<Value> = org
        .members_of_team(&id)
        .into_iter()
        .filter(|u| users.sees_user(&u.id))
        .map(|u| {
            let m = u.teams.iter().find(|m| m.id == id).expect("member");
            json!({
                "user_id": u.id,
                "user_name": u.name,
                "user_email": u.email,
                "source": m.source,
                "synced": source::is_synced(&m.source),
                "created_at": m.created_at,
            })
        })
        .collect();
    ok(json!({ "members": list, "count": list.len() }))
}

/// Add `user_id` to a team or business unit (manual).
pub(crate) async fn add_member(
    state: &AppState,
    caller: &Caller,
    kind: &str,
    group_id: &str,
    body: &Bytes,
) -> Result<(), ApiErr> {
    let p = parse_object(body)?;
    let uid = opt_str(&p, "user_id").ok_or_else(|| err(400, "user_id is required"))?;
    let _w = state.store.write_lock.lock().await;
    let resource = if kind == holder::TEAM {
        "Teams"
    } else {
        "BusinessUnits"
    };
    let (gov, org, access, vis) = scoped(state, caller, resource).await?;
    if kind == holder::TEAM {
        team_visible(&gov, &vis, group_id)?;
    } else if org.business_unit(group_id).is_none() || !vis.sees_business_unit(group_id) {
        return Err(not_found("Business unit"));
    }
    let users = access.visibility(&gov, &org, "Users");
    let mut u = org
        .user(&uid)
        .filter(|u| users.sees_user(&u.id))
        .cloned()
        .ok_or_else(|| not_found("User"))?;
    let list = if kind == holder::TEAM {
        &mut u.teams
    } else {
        &mut u.business_units
    };
    if list.iter().any(|m| m.id == group_id) {
        return Err(err(409, "the user is already a member"));
    }
    list.push(membership(group_id, source::MANUAL));
    u.updated_at = now();
    state.store.put_user(&u).await?;
    Ok(())
}

pub(crate) async fn remove_member(
    state: &AppState,
    caller: &Caller,
    kind: &str,
    group_id: &str,
    uid: &str,
) -> Result<(), ApiErr> {
    let _w = state.store.write_lock.lock().await;
    let resource = if kind == holder::TEAM {
        "Teams"
    } else {
        "BusinessUnits"
    };
    let (gov, org, access, vis) = scoped(state, caller, resource).await?;
    if kind == holder::TEAM {
        team_visible(&gov, &vis, group_id)?;
    } else if org.business_unit(group_id).is_none() || !vis.sees_business_unit(group_id) {
        return Err(not_found("Business unit"));
    }
    let users = access.visibility(&gov, &org, "Users");
    let mut u = org
        .user(uid)
        .filter(|u| users.sees_user(&u.id))
        .cloned()
        .ok_or_else(|| not_found("User"))?;
    let list = if kind == holder::TEAM {
        &mut u.teams
    } else {
        &mut u.business_units
    };
    let before = list.len();
    list.retain(|m| m.id != group_id);
    if list.len() == before {
        return Err(not_found("Membership"));
    }
    u.updated_at = now();
    state.store.put_user(&u).await?;
    Ok(())
}

pub(crate) async fn add_team_member(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    add_member(&state, &caller, holder::TEAM, &id, &body).await?;
    reload(&state).await;
    ok(json!({ "message": "Member added successfully" }))
}

pub(crate) async fn remove_team_member(
    State(state): State<SharedState>,
    caller: Caller,
    Path((id, uid)): Path<(String, String)>,
) -> ApiResult {
    remove_member(&state, &caller, holder::TEAM, &id, &uid).await?;
    reload(&state).await;
    ok(json!({ "message": "Member removed successfully" }))
}

pub(crate) fn customers_list(gov: &GovernanceData, ids: &[String]) -> Value {
    Value::Array(
        ids.iter()
            .filter_map(|c| gov.customer(Some(c)))
            .map(|c| json!({"id": c.id, "name": c.name}))
            .collect(),
    )
}

pub(crate) async fn team_customers(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, _, _, vis) = scoped(&state, &caller, "Teams").await?;
    team_visible(&gov, &vis, &id)?;
    let t = gov.team(Some(&id)).expect("visible");
    ok(json!({ "customers": customers_list(&gov, &t.customer_ids()) }))
}

pub(crate) async fn link_customer(
    state: &AppState,
    caller: &Caller,
    kind: &str,
    id: &str,
    customer: &str,
    link: bool,
) -> Result<(), ApiErr> {
    let _w = state.store.write_lock.lock().await;
    let resource = if kind == holder::TEAM {
        "Teams"
    } else {
        "BusinessUnits"
    };
    let (gov, org, access, vis) = scoped(state, caller, resource).await?;
    let customers = access.visibility(&gov, &org, "Customers");
    if link && (gov.customer(Some(customer)).is_none() || !customers.sees_customer(customer)) {
        return Err(not_found("Customer"));
    }
    let edit = |ids: &mut Vec<String>| -> Result<(), ApiErr> {
        let has = ids.iter().any(|c| c == customer);
        match (link, has) {
            (true, true) => Err(err(409, "already linked to this customer")),
            (true, false) => {
                ids.push(customer.to_string());
                Ok(())
            }
            (false, false) => Err(not_found("Customer link")),
            (false, true) => {
                ids.retain(|c| c != customer);
                Ok(())
            }
        }
    };
    if kind == holder::TEAM {
        team_visible(&gov, &vis, id)?;
        let mut t = gov.team(Some(id)).cloned().expect("visible");
        let mut ids = t.customer_ids();
        edit(&mut ids)?;
        t.set_customer_ids(ids);
        t.updated_at = now();
        state.store.put_team(&t).await?;
    } else {
        let mut b = org
            .business_unit(id)
            .filter(|b| vis.sees_business_unit(&b.id))
            .cloned()
            .ok_or_else(|| not_found("Business unit"))?;
        edit(&mut b.customer_ids)?;
        b.updated_at = now();
        state.store.put_business_unit(&b).await?;
    }
    Ok(())
}

pub(crate) async fn add_team_customer(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let c = opt_str(&p, "customer_id").ok_or_else(|| err(400, "customer_id is required"))?;
    link_customer(&state, &caller, holder::TEAM, &id, &c, true).await?;
    reload(&state).await;
    ok(json!({ "message": "Customer linked successfully" }))
}

pub(crate) async fn remove_team_customer(
    State(state): State<SharedState>,
    caller: Caller,
    Path((id, c)): Path<(String, String)>,
) -> ApiResult {
    link_customer(&state, &caller, holder::TEAM, &id, &c, false).await?;
    reload(&state).await;
    ok(json!({ "message": "Customer unlinked successfully" }))
}

/// Legacy limits on an entity that holds an access profile are refused.
pub(crate) fn refuse_limits_with_profile(
    org: &OrgData,
    kind: &str,
    id: &str,
    p: &Map<String, Value>,
) -> Result<(), ApiErr> {
    let wants_limits = budget_list_req(p).is_some_and(|b| !b.is_empty())
        || p.get("rate_limit").is_some_and(|r| !r.is_null());
    if wants_limits && org.entity_copy(kind, id).is_some() {
        return Err(err(
            409,
            "this entity is governed by an access profile: edit the profile instead of its own budgets and rate limit",
        ));
    }
    Ok(())
}

/// Unown an entity's keys (`set` clears the field naming the entity).
pub(crate) async fn unown_keys(
    state: &AppState,
    gov: &GovernanceData,
    owned: impl Fn(&ogr_framework::configstore::VirtualKey) -> bool,
) -> Result<(), ApiErr> {
    for k in gov.virtual_keys.iter().filter(|k| owned(k)) {
        let mut k = k.clone();
        // The key keeps its other fields; only its owner goes.
        if matches!(
            k.owner(),
            VkOwner::Team(_) | VkOwner::BusinessUnit(_) | VkOwner::Customer(_)
        ) && owned(&k)
        {
            k.set_owner(VkOwner::None);
        }
        k.updated_at = now();
        state.store.put_virtual_key(&k).await?;
    }
    Ok(())
}

// ============================================================ VK users

pub(crate) async fn vk_users(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, access, vis) = scoped(&state, &caller, "VirtualKeys").await?;
    let vk = gov
        .virtual_keys
        .iter()
        .find(|k| k.id == id && vis.sees_vk(k))
        .ok_or_else(|| not_found("Virtual key"))?;
    let users_vis = access.visibility(&gov, &org, "Users");
    let users: Vec<Value> = vk
        .user_id
        .iter()
        .filter_map(|u| org.user(u))
        .filter(|u| users_vis.sees_user(&u.id))
        .map(|u| user_json(&gov, &org, u))
        .collect();
    ok(json!({ "users": users }))
}

/// Make a user the key's owner (a key has one owner: any team, business unit
/// or customer owner is cleared).
pub(crate) async fn attach_vk_users(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let ids = str_list(p.get("user_ids").unwrap_or(&Value::Null))?;
    let [uid] = ids.as_slice() else {
        return Err(err(
            400,
            "a virtual key has one owner: send exactly one user id",
        ));
    };
    {
        let _w = state.store.write_lock.lock().await;
        let (gov, org, access, vis) = scoped(&state, &caller, "VirtualKeys").await?;
        let mut vk = gov
            .virtual_keys
            .iter()
            .find(|k| k.id == id && vis.sees_vk(k))
            .cloned()
            .ok_or_else(|| not_found("Virtual key"))?;
        let users_vis = access.visibility(&gov, &org, "Users");
        org.user(uid)
            .filter(|u| users_vis.sees_user(&u.id))
            .ok_or_else(|| not_found("User"))?;
        vk.set_owner(VkOwner::User(uid));
        vk.updated_at = now();
        state.store.put_virtual_key(&vk).await?;
        if !bool_field(&p, "preserve_usage").unwrap_or(true) {
            let vid = id.clone();
            super::governance::reset_owner_budgets(&state, move |b| {
                b.virtual_key_id.as_deref() == Some(&vid)
            })
            .await?;
        }
    }
    reload(&state).await;
    ok(json!({ "message": "User assigned to the virtual key" }))
}

pub(crate) async fn detach_vk_user(
    State(state): State<SharedState>,
    caller: Caller,
    Path((id, uid)): Path<(String, String)>,
) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let (gov, _, _, vis) = scoped(&state, &caller, "VirtualKeys").await?;
        let mut vk = gov
            .virtual_keys
            .iter()
            .find(|k| k.id == id && vis.sees_vk(k))
            .cloned()
            .ok_or_else(|| not_found("Virtual key"))?;
        if vk.user_id.as_deref() != Some(&uid) {
            return Err(not_found("Assignment"));
        }
        vk.user_id = None;
        vk.updated_at = now();
        state.store.put_virtual_key(&vk).await?;
    }
    reload(&state).await;
    ok(json!({ "message": "User removed from the virtual key" }))
}

// ============================================================ API keys

pub(crate) fn api_key_json(org: &OrgData, k: &ApiKey) -> Value {
    json!({
        "id": k.id,
        "name": k.name,
        "user_id": k.user_id,
        "user_email": org.user(&k.user_id).map(|u| u.email.clone()),
        "prefix": k.prefix,
        "expires_at": k.expires_at,
        "created_at": k.created_at,
    })
}

pub(crate) async fn list_api_keys(State(state): State<SharedState>, caller: Caller) -> ApiResult {
    let (gov, org, access, _) = scoped(&state, &caller, "APIKeys").await?;
    let vis = access.visibility(&gov, &org, "APIKeys");
    let keys: Vec<Value> = state
        .store
        .list_api_keys()
        .await?
        .iter()
        .filter(|k| vis.all || vis.creators.contains(&k.user_id))
        .map(|k| api_key_json(&org, k))
        .collect();
    ok(json!({ "api_keys": keys }))
}

/// Create a personal API key. The value is returned once.
pub(crate) async fn create_api_key(
    State(state): State<SharedState>,
    caller: Caller,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let org = load_org(&state).await?;
    // A user's key acts as them; the local admin creates keys for a user.
    let user_id = match caller.user_id() {
        Some(u) => u.to_string(),
        None => opt_str(&p, "user_id")
            .ok_or_else(|| err(400, "user_id is required (the user the key acts as)"))?,
    };
    if org.user(&user_id).is_none() {
        return Err(not_found("User"));
    }
    let expires_at = match opt_str(&p, "expires_at") {
        Some(e) => Some(
            ogr_framework::configstore::governance::parse_time(&e)
                .ok_or_else(|| err(400, "expires_at must be an RFC3339 timestamp"))?
                .to_rfc3339(),
        ),
        None => None,
    };
    let value = generate_api_key();
    let key = ApiKey {
        id: new_id(),
        name: opt_str(&p, "name").unwrap_or_else(|| "API key".into()),
        user_id,
        key_hash: hash_secret(&value),
        prefix: value.chars().take(14).collect(),
        expires_at,
        last_used_at: None,
        created_at: now(),
    };
    state.store.put_api_key(&key).await?;
    let mut v = api_key_json(&org, &key);
    v["value"] = json!(value);
    ok(
        json!({ "message": "API key created. Store the value now: it is not shown again.", "api_key": v }),
    )
}

pub(crate) async fn delete_api_key(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, access, _) = scoped(&state, &caller, "APIKeys").await?;
    let vis = access.visibility(&gov, &org, "APIKeys");
    let key = state
        .store
        .list_api_keys()
        .await?
        .into_iter()
        .find(|k| k.id == id && (vis.all || vis.creators.contains(&k.user_id)))
        .ok_or_else(|| not_found("API key"))?;
    state.store.doc_delete(KIND_API_KEY, &key.id).await?;
    ok(json!({ "message": "API key deleted" }))
}

// ============================================================ audit

pub(crate) async fn list_audit(
    State(state): State<SharedState>,
    caller: Caller,
    Query(q): Q,
) -> ApiResult {
    let (gov, org, access, _) = scoped(&state, &caller, "AuditLogs").await?;
    let vis = access.visibility(&gov, &org, "AuditLogs");
    let mut events: Vec<_> = state
        .store
        .list_audit()
        .await?
        .into_iter()
        .filter(|e| vis.all || vis.creators.contains(&e.actor_id))
        .filter(|e| {
            q.get("action")
                .is_none_or(|a| e.action.to_lowercase().contains(&a.to_lowercase()))
        })
        .filter(|e| q.get("resource_id").is_none_or(|r| &e.resource_id == r))
        .collect();
    events.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    let total = events.len();
    let (limit, offset) = page(&q);
    let list: Vec<Value> = events.iter().skip(offset).take(limit).map(to_v).collect();
    ok(
        json!({ "audit_logs": list, "count": list.len(), "total_count": total, "limit": limit, "offset": offset }),
    )
}
