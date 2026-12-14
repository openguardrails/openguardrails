//! Business units (Bifrost Enterprise `teams-business-units-customers`): CRUD, members, customer links and a
//! user's business units. Lists follow the caller's data access scope.

use std::collections::HashMap;

use axum::{
    Router,
    body::Bytes,
    extract::{Path, Query, State},
    routing::{delete, get},
};
use ogr_framework::configstore::GovernanceData;
use ogr_framework::configstore::governance::{KIND_BUDGET, KIND_RATE_LIMIT};
use ogr_framework::configstore::org::{BusinessUnit, KIND_BUSINESS_UNIT, OrgData, holder, source};
use serde_json::{Value, json};

use crate::handlers::config::{ApiResult, err, ok, parse_object};
use crate::handlers::governance::{
    apply_rate_limit, bool_field, budget_list_req, budgets_json, load, new_id, now, opt_str,
    reconcile_budgets, reload, rl_json, save_budgets, str_list, to_v, validate_rate_limit_req,
};
use crate::handlers::identity::Caller;
use crate::handlers::org::*;
use crate::state::{AppState, SharedState};

type Q = Query<HashMap<String, String>>;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/governance/users/{user_id}/business-units",
            get(user_business_units).put(set_user_business_units),
        )
        .route(
            "/api/governance/business-units",
            get(list_business_units).post(create_business_unit),
        )
        .route(
            "/api/governance/business-units/{bu_id}",
            get(get_business_unit)
                .put(update_business_unit)
                .delete(delete_business_unit),
        )
        .route(
            "/api/governance/business-units/{bu_id}/users",
            get(bu_users).post(add_bu_user),
        )
        .route(
            "/api/governance/business-units/{bu_id}/users/{user_id}",
            delete(remove_bu_user),
        )
        .route(
            "/api/governance/business-units/{bu_id}/customers",
            get(bu_customers).post(add_bu_customer),
        )
        .route(
            "/api/governance/business-units/{bu_id}/customers/{customer_id}",
            delete(remove_bu_customer),
        )
}

pub(crate) fn bu_json(gov: &GovernanceData, org: &OrgData, b: &BusinessUnit) -> Value {
    let mut v = to_v(b);
    let customers: Vec<Value> = b
        .customer_ids
        .iter()
        .filter_map(|c| gov.customer(Some(c)))
        .map(|c| json!({"id": c.id, "name": c.name}))
        .collect();
    v["customers"] = Value::Array(customers);
    v["user_count"] = json!(org.members_of_business_unit(&b.id).len());
    v["customer_count"] = json!(b.customer_ids.len());
    v["budgets"] = budgets_json(gov, |x| x.business_unit_id.as_deref() == Some(&b.id));
    if let Some(r) = rl_json(gov, b.rate_limit_id.as_deref()) {
        v["rate_limit"] = r;
    }
    v["virtual_key_count"] = json!(
        gov.virtual_keys
            .iter()
            .filter(|k| k.business_unit_id.as_deref() == Some(&b.id))
            .count()
    );
    if let Some(c) = org.entity_copy(holder::BUSINESS_UNIT, &b.id) {
        v["access_profile"] = crate::handlers::access_profiles::copy_json(gov, c);
    }
    v
}

pub(crate) async fn list_business_units(
    State(state): State<SharedState>,
    caller: Caller,
    Query(q): Q,
) -> ApiResult {
    let (gov, org, _, vis) = scoped(&state, &caller, "BusinessUnits").await?;
    let mut items: Vec<&BusinessUnit> = org
        .business_units
        .iter()
        .filter(|b| vis.sees_business_unit(&b.id))
        .filter(|b| search_hit(&q, &[&b.name]))
        .filter(|b| {
            q.get("customer_id")
                .is_none_or(|c| b.customer_ids.contains(c))
        })
        .collect();
    items.sort_by_key(|b| b.name.to_lowercase());
    let total = items.len();
    let all = !q.contains_key("limit");
    let (limit, offset) = if all { (total.max(1), 0) } else { page(&q) };
    let list: Vec<Value> = items
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|b| bu_json(&gov, &org, b))
        .collect();
    ok(json!({
        "business_units": list,
        "count": list.len(),
        "total_count": total,
        "limit": limit,
        "offset": offset,
    }))
}

pub(crate) async fn get_business_unit(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, _, vis) = scoped(&state, &caller, "BusinessUnits").await?;
    let b = org
        .business_unit(&id)
        .filter(|b| vis.sees_business_unit(&b.id))
        .ok_or_else(|| not_found("Business unit"))?;
    ok(json!({ "business_unit": bu_json(&gov, &org, b) }))
}

pub(crate) async fn render_bu(state: &AppState, id: &str, message: &str) -> ApiResult {
    let gov = load(state).await?;
    let org = load_org(state).await?;
    let b = org
        .business_unit(id)
        .ok_or_else(|| not_found("Business unit"))?;
    ok(json!({ "message": message, "business_unit": bu_json(&gov, &org, b) }))
}

pub(crate) async fn create_business_unit(
    State(state): State<SharedState>,
    caller: Caller,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let id = {
        let _w = state.store.write_lock.lock().await;
        let org = load_org(&state).await?;
        let name = opt_str(&p, "name").ok_or_else(|| err(400, "Business unit name is required"))?;
        if org
            .business_units
            .iter()
            .any(|b| b.name.eq_ignore_ascii_case(&name))
        {
            return Err(err(
                409,
                format!("a business unit named {name} already exists"),
            ));
        }
        validate_rate_limit_req(p.get("rate_limit"))?;
        let gov = state.store.load_governance().await?;
        let customer_ids = str_list(p.get("customer_ids").unwrap_or(&Value::Null))?;
        for c in &customer_ids {
            if gov.customer(Some(c)).is_none() {
                return Err(err(400, format!("customer {c} not found")));
            }
        }
        let calendar = bool_field(&p, "calendar_aligned").unwrap_or(false);
        let id = opt_str(&p, "id").unwrap_or_else(new_id);
        if org.business_unit(&id).is_some() {
            return Err(err(409, format!("business unit {id} already exists")));
        }
        let budgets = match budget_list_req(&p) {
            Some(bs) => {
                reconcile_budgets(&[], &bs, calendar, &|b| {
                    b.business_unit_id = Some(id.clone())
                })?
                .0
            }
            None => vec![],
        };
        let ts = now();
        let bu = BusinessUnit {
            id: id.clone(),
            name,
            customer_ids,
            rate_limit_id: apply_rate_limit(&state.store, None, p.get("rate_limit"), calendar)
                .await?,
            calendar_aligned: calendar,
            created_by: caller.user_id().map(String::from),
            created_at: ts.clone(),
            updated_at: ts,
        };
        save_budgets(&state.store, &budgets, &[]).await?;
        state.store.put_business_unit(&bu).await?;
        id
    };
    reload(&state).await;
    render_bu(&state, &id, "Business unit created successfully").await
}

pub(crate) async fn update_business_unit(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let (gov, org, _, vis) = scoped(&state, &caller, "BusinessUnits").await?;
        let mut b = org
            .business_unit(&id)
            .filter(|b| vis.sees_business_unit(&b.id))
            .cloned()
            .ok_or_else(|| not_found("Business unit"))?;
        if let Some(name) = opt_str(&p, "name")
            && name != b.name
        {
            return Err(err(400, "business unit names cannot be changed"));
        }
        refuse_limits_with_profile(&org, holder::BUSINESS_UNIT, &id, &p)?;
        validate_rate_limit_req(p.get("rate_limit"))?;
        if let Some(c) = bool_field(&p, "calendar_aligned") {
            b.calendar_aligned = c;
        }
        if let Some(v) = p.get("customer_ids") {
            let ids = str_list(v)?;
            for c in &ids {
                if gov.customer(Some(c)).is_none() {
                    return Err(err(400, format!("customer {c} not found")));
                }
            }
            b.customer_ids = ids;
        }
        let calendar = b.calendar_aligned;
        b.rate_limit_id = apply_rate_limit(
            &state.store,
            b.rate_limit_id.clone(),
            p.get("rate_limit"),
            calendar,
        )
        .await?;
        if let Some(bs) = budget_list_req(&p) {
            let current = gov.budgets_where(|x| x.business_unit_id.as_deref() == Some(&id));
            let bid = id.clone();
            let (put, del) = reconcile_budgets(&current, &bs, calendar, &move |x| {
                x.business_unit_id = Some(bid.clone())
            })?;
            save_budgets(&state.store, &put, &del).await?;
        }
        b.updated_at = now();
        state.store.put_business_unit(&b).await?;
        if bool_field(&p, "reset_budget_usage").unwrap_or(false) {
            let bid = id.clone();
            crate::handlers::governance::reset_owner_budgets(&state, move |x| {
                x.business_unit_id.as_deref() == Some(&bid)
            })
            .await?;
        }
    }
    reload(&state).await;
    render_bu(&state, &id, "Business unit updated successfully").await
}

pub(crate) async fn delete_business_unit(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    {
        let _w = state.store.write_lock.lock().await;
        let (gov, org, _, vis) = scoped(&state, &caller, "BusinessUnits").await?;
        let b = org
            .business_unit(&id)
            .filter(|b| vis.sees_business_unit(&b.id))
            .cloned()
            .ok_or_else(|| not_found("Business unit"))?;
        for u in org.members_of_business_unit(&id) {
            let mut u = u.clone();
            u.business_units.retain(|m| m.id != id);
            state.store.put_user(&u).await?;
        }
        if let Some(c) = org.entity_copy(holder::BUSINESS_UNIT, &id) {
            state.store.delete_copy(&gov, c).await?;
        }
        for x in gov
            .budgets
            .iter()
            .filter(|x| x.business_unit_id.as_deref() == Some(&id))
        {
            state.store.doc_delete(KIND_BUDGET, &x.id).await?;
        }
        if let Some(r) = &b.rate_limit_id {
            state.store.doc_delete(KIND_RATE_LIMIT, r).await?;
        }
        unown_keys(&state, &gov, |k| k.business_unit_id.as_deref() == Some(&id)).await?;
        state.store.doc_delete(KIND_BUSINESS_UNIT, &id).await?;
    }
    reload(&state).await;
    ok(json!({ "message": "Business unit deleted successfully" }))
}

pub(crate) async fn bu_users(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    Query(q): Q,
) -> ApiResult {
    let (gov, org, access, vis) = scoped(&state, &caller, "BusinessUnits").await?;
    if org.business_unit(&id).is_none() || !vis.sees_business_unit(&id) {
        return Err(not_found("Business unit"));
    }
    let users = access.visibility(&gov, &org, "Users");
    let members: Vec<Value> = org
        .members_of_business_unit(&id)
        .into_iter()
        .filter(|u| users.sees_user(&u.id))
        .filter(|u| search_hit(&q, &[&u.name, &u.email]))
        .map(|u| {
            let m = u
                .business_units
                .iter()
                .find(|m| m.id == id)
                .expect("member");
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
    ok(json!({ "users": members, "count": members.len(), "total_count": members.len() }))
}

pub(crate) async fn add_bu_user(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    add_member(&state, &caller, holder::BUSINESS_UNIT, &id, &body).await?;
    reload(&state).await;
    ok(json!({ "message": "User added successfully" }))
}

pub(crate) async fn remove_bu_user(
    State(state): State<SharedState>,
    caller: Caller,
    Path((id, uid)): Path<(String, String)>,
) -> ApiResult {
    remove_member(&state, &caller, holder::BUSINESS_UNIT, &id, &uid).await?;
    reload(&state).await;
    ok(json!({ "message": "User removed successfully" }))
}

pub(crate) async fn bu_customers(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (gov, org, _, vis) = scoped(&state, &caller, "BusinessUnits").await?;
    let b = org
        .business_unit(&id)
        .filter(|b| vis.sees_business_unit(&b.id))
        .ok_or_else(|| not_found("Business unit"))?;
    ok(json!({ "customers": customers_list(&gov, &b.customer_ids) }))
}

pub(crate) async fn add_bu_customer(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let c = opt_str(&p, "customer_id").ok_or_else(|| err(400, "customer_id is required"))?;
    link_customer(&state, &caller, holder::BUSINESS_UNIT, &id, &c, true).await?;
    reload(&state).await;
    ok(json!({ "message": "Customer linked successfully" }))
}

pub(crate) async fn remove_bu_customer(
    State(state): State<SharedState>,
    caller: Caller,
    Path((id, c)): Path<(String, String)>,
) -> ApiResult {
    link_customer(&state, &caller, holder::BUSINESS_UNIT, &id, &c, false).await?;
    reload(&state).await;
    ok(json!({ "message": "Customer unlinked successfully" }))
}

pub(crate) async fn user_business_units(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult {
    let (_, org, _, vis) = scoped(&state, &caller, "Users").await?;
    let u = visible_user(&org, &vis, &id)?;
    let list = memberships_json(&u.business_units, |b| {
        org.business_unit(b).map(|b| b.name.clone())
    });
    ok(json!({ "business_units": list }))
}

pub(crate) async fn set_user_business_units(
    State(state): State<SharedState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let ids = str_list(p.get("business_unit_ids").unwrap_or(&Value::Null))?;
    {
        let _w = state.store.write_lock.lock().await;
        let (gov, org, access, vis) = scoped(&state, &caller, "Users").await?;
        let bu_vis = access.visibility(&gov, &org, "BusinessUnits");
        let mut u = visible_user(&org, &vis, &id)?.clone();
        check_groups(&gov, &org, &bu_vis, &[], &ids)?;
        u.business_units =
            replace_memberships(&u.business_units, &ids, |b| bu_vis.sees_business_unit(b));
        u.updated_at = now();
        state.store.put_user(&u).await?;
    }
    reload(&state).await;
    render_user(&state, &id, "Business units updated successfully").await
}
