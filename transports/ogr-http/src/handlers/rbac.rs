//! Roles and permissions (Bifrost Enterprise `rbac`): system roles (Admin,
//! Developer, Viewer) whose permissions can be edited but which cannot be
//! deleted, custom roles, each with a data access scope and per-resource
//! overrides. Also the startup bootstrap of roles, business units and access
//! profiles declared in config.json.

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    routing::{get, post},
};
use ogr_framework::configstore::org::{
    AccessProfile, BusinessUnit, KIND_ROLE, Permission, Role, holder, new_copy, source,
};
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use super::governance::{now, opt_str, reload};
use super::identity::{
    self, Access, Caller, DAC_RESOURCES, RESOURCES, SCOPES, SYSTEM_ROLES, all_permissions,
    operations_of, permission_id,
};
use super::org::load_org;
use crate::state::{AppState, SharedState};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/governance/rbac/roles",
            get(list_roles).post(create_role),
        )
        .route(
            "/api/governance/rbac/roles/{id}",
            get(get_role).put(update_role).delete(delete_role),
        )
        .route(
            "/api/governance/rbac/roles/{id}/permissions",
            get(role_permissions).put(set_role_permissions),
        )
        .route(
            "/api/governance/rbac/roles/{id}/duplicate",
            post(duplicate_role),
        )
        .route("/api/governance/rbac/resources", get(list_resources))
        .route("/api/governance/rbac/operations", get(list_operations))
        .route("/api/governance/rbac/permissions", get(list_permissions))
}

fn perm_json(p: &Permission) -> Value {
    json!({ "id": permission_id(p), "resource": p.resource, "operation": p.operation })
}

fn role_json(org: &ogr_framework::configstore::OrgData, r: &Role) -> Value {
    json!({
        "id": r.id,
        "name": r.name,
        "description": r.description,
        "is_system_role": r.is_system_role,
        "dac": r.dac,
        "entity_dac": r.entity_dac,
        "permissions": r.permissions.iter().map(perm_json).collect::<Vec<_>>(),
        "permission_count": r.permissions.len(),
        "user_count": org.users.iter().filter(|u| u.role_id.as_deref() == Some(&r.id)).count(),
        "access_profiles": r.access_profile_ids.iter().filter_map(|p| org.access_profile(p)).map(|p| json!({"id": p.id, "name": p.name})).collect::<Vec<_>>(),
        "created_by": r.created_by,
        "created_at": r.created_at,
        "updated_at": r.updated_at,
    })
}

/// A role's `dac` and `entity_dac`, when given.
type DacFields = (Option<String>, Option<Map<String, Value>>);

fn check_dac(p: &Map<String, Value>) -> Result<DacFields, ApiErr> {
    let dac = match opt_str(p, "dac") {
        Some(d) if SCOPES.contains(&d.as_str()) => Some(d),
        Some(d) => {
            return Err(err(
                400,
                format!("invalid dac {d}; one of {}", SCOPES.join(", ")),
            ));
        }
        None => None,
    };
    let entity = match p.get("entity_dac") {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => {
            for (k, v) in m {
                if !DAC_RESOURCES.contains(&k.as_str()) {
                    return Err(err(
                        400,
                        format!("entity_dac: {k} does not take a scope override"),
                    ));
                }
                if !v.as_str().is_some_and(|s| SCOPES.contains(&s)) {
                    return Err(err(400, format!("entity_dac: invalid scope for {k}")));
                }
            }
            Some(m.clone())
        }
        _ => return Err(err(400, "entity_dac must be an object")),
    };
    Ok((dac, entity))
}

/// Permissions from `permission_ids` (catalog ids) or `permissions` (pairs).
fn parse_permissions(p: &Map<String, Value>) -> Result<Option<Vec<Permission>>, ApiErr> {
    let catalog = all_permissions();
    if let Some(ids) = p.get("permission_ids").and_then(Value::as_array) {
        let mut out = Vec::new();
        for id in ids {
            let i = id
                .as_u64()
                .ok_or_else(|| err(400, "permission_ids must be numbers"))?
                as usize;
            let perm = catalog
                .get(i.wrapping_sub(1))
                .ok_or_else(|| err(400, format!("unknown permission id {i}")))?;
            out.push(perm.clone());
        }
        return Ok(Some(out));
    }
    if let Some(list) = p.get("permissions").and_then(Value::as_array) {
        let mut out = Vec::new();
        for x in list {
            let perm: Permission = serde_json::from_value(x.clone())
                .map_err(|_| err(400, "permissions must be [{resource, operation}]"))?;
            if !catalog.contains(&perm) {
                return Err(err(
                    400,
                    format!("unknown permission {} {}", perm.resource, perm.operation),
                ));
            }
            out.push(perm);
        }
        return Ok(Some(out));
    }
    Ok(None)
}

fn valid_name(n: &str) -> bool {
    !n.trim().is_empty() && n.len() <= 100
}

async fn list_roles(State(state): State<SharedState>, caller: Caller) -> ApiResult {
    let gov = super::governance::load(&state).await?;
    let org = load_org(&state).await?;
    let access = Access::from_org(&org, &caller);
    let vis = access.visibility(&gov, &org, "RBAC");
    // Own role, roles their members hold, and roles created by people they see.
    let member_roles: Vec<&str> = org
        .users
        .iter()
        .filter(|u| vis.sees_user(&u.id))
        .filter_map(|u| u.role_id.as_deref())
        .collect();
    let roles: Vec<Value> = org
        .roles
        .iter()
        .filter(|r| {
            vis.all
                || r.is_system_role && member_roles.contains(&r.id.as_str())
                || member_roles.contains(&r.id.as_str())
                || r.created_by
                    .as_deref()
                    .is_some_and(|c| vis.creators.contains(c))
        })
        .map(|r| role_json(&org, r))
        .collect();
    ok(json!({ "roles": roles, "count": roles.len() }))
}

async fn get_role(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let org = load_org(&state).await?;
    let r = org.role(&id).ok_or_else(|| err(404, "Role not found"))?;
    ok(json!({ "role": role_json(&org, r) }))
}

fn next_role_id(org: &ogr_framework::configstore::OrgData) -> String {
    let max = org
        .roles
        .iter()
        .filter_map(|r| r.id.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    (max + 1).to_string()
}

async fn create_role(State(state): State<SharedState>, caller: Caller, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let role = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let name = opt_str(&p, "name")
            .filter(|n| valid_name(n))
            .ok_or_else(|| err(400, "name is required"))?;
        if org.role_by_name(&name).is_some() {
            return Err(err(409, format!("a role named {name} already exists")));
        }
        let (dac, entity_dac) = check_dac(&p)?;
        let ts = now();
        let role = Role {
            id: next_role_id(&org),
            name,
            description: opt_str(&p, "description").unwrap_or_default(),
            is_system_role: false,
            permissions: parse_permissions(&p)?.unwrap_or_default(),
            dac: dac.unwrap_or_else(|| "all-data".into()),
            entity_dac: entity_dac.unwrap_or_default(),
            access_profile_ids: Vec::new(),
            created_by: caller.user_id().map(String::from),
            created_at: ts.clone(),
            updated_at: ts,
        };
        state.store.put_role(&role).await?;
        role
    };
    reload(&state).await;
    let org = load_org(&state).await?;
    ok(json!({ "message": "Role created", "role": role_json(&org, &role) }))
}

async fn update_role(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let role = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let mut r = org
            .role(&id)
            .cloned()
            .ok_or_else(|| err(404, "Role not found"))?;
        if let Some(n) = opt_str(&p, "name") {
            if r.is_system_role && n != r.name {
                return Err(err(403, "system roles cannot be renamed"));
            }
            if org
                .roles
                .iter()
                .any(|x| x.name.eq_ignore_ascii_case(&n) && x.id != id)
            {
                return Err(err(409, format!("a role named {n} already exists")));
            }
            r.name = n;
        }
        if let Some(d) = p.get("description").and_then(Value::as_str) {
            r.description = d.to_string();
        }
        let (dac, entity_dac) = check_dac(&p)?;
        if let Some(d) = dac {
            r.dac = d;
        }
        if let Some(e) = entity_dac {
            r.entity_dac = e;
        }
        if let Some(perms) = parse_permissions(&p)? {
            r.permissions = perms;
        }
        lockout_guard(&state, &caller, &r).await?;
        r.updated_at = now();
        state.store.put_role(&r).await?;
        r
    };
    reload(&state).await;
    let org = load_org(&state).await?;
    super::org::audit(&state, &caller, "role.updated", "role", &id, Value::Null).await;
    ok(json!({ "message": "Role updated", "role": role_json(&org, &role) }))
}

/// A user may not remove their own ability to manage roles.
async fn lockout_guard(state: &AppState, caller: &Caller, r: &Role) -> Result<(), ApiErr> {
    let access = Access::of(state, caller);
    if access.role.as_ref().is_some_and(|mine| mine.id == r.id) && !r.allows("RBAC", "Update") {
        return Err(err(400, "you cannot remove RBAC Update from your own role"));
    }
    Ok(())
}

async fn delete_role(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let r = org.role(&id).ok_or_else(|| err(404, "Role not found"))?;
        if r.is_system_role {
            return Err(err(403, "system roles cannot be deleted"));
        }
        if org.users.iter().any(|u| u.role_id.as_deref() == Some(&id)) {
            return Err(err(
                409,
                "the role is assigned to users: give them another role first",
            ));
        }
        state.store.doc_delete(KIND_ROLE, &id).await?;
    }
    reload(&state).await;
    ok(json!({ "message": "Role deleted" }))
}

async fn role_permissions(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let org = load_org(&state).await?;
    let r = org.role(&id).ok_or_else(|| err(404, "Role not found"))?;
    ok(json!({ "permissions": r.permissions.iter().map(perm_json).collect::<Vec<_>>() }))
}

async fn set_role_permissions(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let perms = parse_permissions(&p)?
        .ok_or_else(|| err(400, "permission_ids or permissions is required"))?;
    {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let mut r = org
            .role(&id)
            .cloned()
            .ok_or_else(|| err(404, "Role not found"))?;
        r.permissions = perms;
        lockout_guard(&state, &caller, &r).await?;
        r.updated_at = now();
        state.store.put_role(&r).await?;
    }
    reload(&state).await;
    super::org::audit(
        &state,
        &caller,
        "role.permissions_updated",
        "role",
        &id,
        Value::Null,
    )
    .await;
    role_permissions(State(state), Path(id)).await
}

async fn duplicate_role(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = if body.is_empty() {
        Map::new()
    } else {
        parse_object(&body)?
    };
    let role = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let src = org.role(&id).ok_or_else(|| err(404, "Role not found"))?;
        let name = opt_str(&p, "name").unwrap_or_else(|| format!("{}_copy", src.name));
        if org.role_by_name(&name).is_some() {
            return Err(err(409, format!("a role named {name} already exists")));
        }
        let ts = now();
        let role = Role {
            id: next_role_id(&org),
            name,
            description: src.description.clone(),
            is_system_role: false,
            permissions: src.permissions.clone(),
            dac: src.dac.clone(),
            entity_dac: src.entity_dac.clone(),
            access_profile_ids: Vec::new(),
            created_by: caller.user_id().map(String::from),
            created_at: ts.clone(),
            updated_at: ts,
        };
        state.store.put_role(&role).await?;
        role
    };
    reload(&state).await;
    let org = load_org(&state).await?;
    ok(json!({ "message": "Role duplicated", "role": role_json(&org, &role) }))
}

async fn list_resources() -> ApiResult {
    let list: Vec<Value> = RESOURCES
        .iter()
        .enumerate()
        .map(|(i, r)| json!({ "id": i + 1, "name": r, "operations": operations_of(r), "supports_dac": DAC_RESOURCES.contains(r) }))
        .collect();
    ok(json!({ "resources": list }))
}

async fn list_operations() -> ApiResult {
    let list: Vec<Value> = identity::OPERATIONS
        .iter()
        .enumerate()
        .map(|(i, o)| json!({ "id": i + 1, "name": o }))
        .collect();
    ok(json!({ "operations": list }))
}

async fn list_permissions() -> ApiResult {
    let list: Vec<Value> = all_permissions().iter().map(perm_json).collect();
    ok(json!({ "permissions": list, "scopes": SCOPES }))
}

// ============================================================ bootstrap

/// Make sure the system roles exist (their permissions are only set when they
/// are first created), then apply config.json's `governance.roles`,
/// `governance.business_units` and `access_profiles` (created when new) and
/// the `access_profile` of declared teams, business units and customers.
pub async fn bootstrap(state: &AppState) -> anyhow::Result<()> {
    let _w = state.store.write_lock.lock().await;
    let org = state.store.load_org().await?;
    let ts = now();
    for (id, name, desc) in SYSTEM_ROLES {
        if org.role(id).is_none() && org.role_by_name(name).is_none() {
            state
                .store
                .put_role(&Role {
                    id: (*id).into(),
                    name: (*name).into(),
                    description: (*desc).into(),
                    is_system_role: true,
                    permissions: identity::system_role_permissions(name),
                    dac: "all-data".into(),
                    created_at: ts.clone(),
                    updated_at: ts.clone(),
                    ..Default::default()
                })
                .await?;
        }
    }
    let Some(cfg) = state.config.as_ref().map(|c| c.raw.clone()) else {
        return Ok(());
    };
    // Identity provider (Bifrost's `scim_config`), when none is saved yet.
    if let Some(sc) = cfg.get("scim_config")
        && state.store.identity_config().await?.updated_at.is_empty()
        && let Some(mut ic) = ogr_framework::configstore::identity::from_config_json(sc)
    {
        match ic.validate() {
            Ok(()) => {
                ic.updated_at = ts.clone();
                state.store.put_identity_config(&ic).await?;
            }
            Err(e) => tracing::warn!(error = %e, "skipping scim_config from config.json"),
        }
    }
    let arr = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
    // Access profiles first: roles and entities name them.
    for p in arr(cfg.get("access_profiles")) {
        let org = state.store.load_org().await?;
        let Some(name) = p.get("name").and_then(Value::as_str) else {
            continue;
        };
        if org.access_profile_by_name(name).is_some() {
            continue;
        }
        let mut prof = AccessProfile {
            id: uuid::Uuid::new_v4().to_string(),
            is_active: true,
            version: 1,
            created_at: ts.clone(),
            updated_at: ts.clone(),
            ..Default::default()
        };
        match super::access_profiles::apply_config_body(&mut prof, &p) {
            Ok(()) => state.store.put_access_profile(&prof).await?,
            Err(e) => {
                tracing::warn!(profile = name, error = %e.1, "skipping access profile from config.json")
            }
        }
    }
    let gov_cfg = cfg.get("governance").cloned().unwrap_or(Value::Null);
    for r in arr(gov_cfg.get("roles")) {
        let org = state.store.load_org().await?;
        let Some(name) = r.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(obj) = r.as_object() else { continue };
        let (dac, entity_dac) = match check_dac(obj) {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!(role = name, error = %e.1, "skipping role from config.json");
                continue;
            }
        };
        let perms = match parse_permissions(obj) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(role = name, error = %e.1, "skipping role from config.json");
                continue;
            }
        };
        let mut role = org.role_by_name(name).cloned().unwrap_or_else(|| Role {
            id: next_role_id(&org),
            name: name.to_string(),
            created_at: ts.clone(),
            ..Default::default()
        });
        if let Some(d) = r.get("description").and_then(Value::as_str) {
            role.description = d.into();
        }
        if let Some(d) = dac {
            role.dac = d;
        } else if role.dac.is_empty() {
            role.dac = "all-data".into();
        }
        if let Some(e) = entity_dac {
            role.entity_dac = e;
        }
        if let Some(p) = perms {
            role.permissions = p;
        }
        let names: Option<Vec<String>> = r
            .get("access_profiles")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .or_else(|| {
                r.get("access_profile")
                    .and_then(Value::as_str)
                    .map(|s| vec![s.to_string()])
            });
        if let Some(names) = names {
            role.access_profile_ids = names
                .iter()
                .filter_map(|n| org.access_profile_by_name(n).map(|p| p.id.clone()))
                .collect();
        }
        role.updated_at = ts.clone();
        state.store.put_role(&role).await?;
    }
    let bus = arr(gov_cfg.get("business_units"));
    for b in bus {
        let org = state.store.load_org().await?;
        let (Some(id), Some(name)) = (
            b.get("id").and_then(Value::as_str),
            b.get("name").and_then(Value::as_str),
        ) else {
            continue;
        };
        if org.business_unit(id).is_some() {
            continue;
        }
        state
            .store
            .put_business_unit(&BusinessUnit {
                id: id.into(),
                name: name.into(),
                customer_ids: b
                    .get("customer_ids")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                rate_limit_id: b
                    .get("rate_limit_id")
                    .and_then(Value::as_str)
                    .map(String::from),
                calendar_aligned: b
                    .get("calendar_aligned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                created_at: ts.clone(),
                updated_at: ts.clone(),
                ..Default::default()
            })
            .await?;
    }
    // Entities naming an access profile.
    for (key, kind) in [
        ("teams", holder::TEAM),
        ("business_units", holder::BUSINESS_UNIT),
        ("customers", holder::CUSTOMER),
    ] {
        for e in arr(gov_cfg.get(key)) {
            let (Some(id), Some(pname)) = (
                e.get("id").and_then(Value::as_str),
                e.get("access_profile").and_then(Value::as_str),
            ) else {
                continue;
            };
            let org = state.store.load_org().await?;
            let gov = state.store.load_governance().await?;
            if org.entity_copy(kind, id).is_some() {
                continue;
            }
            let Some(p) = org.access_profile_by_name(pname) else {
                tracing::warn!(
                    entity = id,
                    profile = pname,
                    "unknown access profile in config.json"
                );
                continue;
            };
            let legacy = match kind {
                holder::TEAM => {
                    gov.budgets.iter().any(|b| b.team_id.as_deref() == Some(id))
                        || gov
                            .team(Some(id))
                            .is_some_and(|t| t.rate_limit_id.is_some())
                }
                holder::BUSINESS_UNIT => {
                    gov.budgets
                        .iter()
                        .any(|b| b.business_unit_id.as_deref() == Some(id))
                        || org
                            .business_unit(id)
                            .is_some_and(|b| b.rate_limit_id.is_some())
                }
                _ => {
                    gov.budgets
                        .iter()
                        .any(|b| b.customer_id.as_deref() == Some(id))
                        || gov
                            .customer(Some(id))
                            .is_some_and(|c| c.rate_limit_id.is_some())
                }
            };
            if legacy {
                tracing::warn!(
                    entity = id,
                    "entity has legacy limits; migrate them before attaching an access profile"
                );
                continue;
            }
            let (copy, counters) = new_copy(p, kind, id, source::MANUAL);
            state.store.save_copy(&copy, &counters).await?;
        }
    }
    Ok(())
}
