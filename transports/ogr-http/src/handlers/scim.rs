//! Inbound SCIM 2.0 (RFC 7643/7644) under `/scim/v2`, authenticated with the
//! provisioning token from `POST /api/governance/identity/scim-token`.
//!
//! Every write re-evaluates the user's role, memberships and access profiles
//! against the mapping rules before answering. `active: false` removes the
//! user's keys, profiles and memberships but keeps their stored data, so
//! reactivating restores them; DELETE removes the user.

// Handlers answer SCIM error bodies directly (Result<_, Response>).
#![allow(clippy::result_large_err)]

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use ogr_framework::configstore::identity::KIND_SCIM_GROUP;
use ogr_framework::configstore::identity_mapping::{ScimGroup, scim_attributes};
use ogr_framework::configstore::org::{User, hash_secret, holder, source};
use serde_json::{Map, Value, json};

use crate::handlers::governance::{new_id, now};
use crate::state::{AppState, SharedState};

const USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const ENTERPRISE: &str = "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User";
const LIST: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const ERROR: &str = "urn:ietf:params:scim:api:messages:2.0:Error";
const PATCH: &str = "urn:ietf:params:scim:api:messages:2.0:PatchOp";

type Q = Query<HashMap<String, String>>;
type R = Result<Response, Response>;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/scim/v2/ServiceProviderConfig",
            get(service_provider_config),
        )
        .route("/scim/v2/ResourceTypes", get(resource_types))
        .route("/scim/v2/Schemas", get(schemas))
        .route("/scim/v2/Users", get(list_users).post(create_user))
        .route(
            "/scim/v2/Users/{id}",
            get(get_user)
                .put(replace_user)
                .patch(patch_user)
                .delete(delete_user),
        )
        .route("/scim/v2/Groups", get(list_groups).post(create_group))
        .route(
            "/scim/v2/Groups/{id}",
            get(get_group)
                .put(replace_group)
                .patch(patch_group)
                .delete(delete_group),
        )
}

// ============================================================ plumbing

fn scim(status: StatusCode, body: Value) -> Response {
    let mut r = (status, Json(body)).into_response();
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/scim+json"),
    );
    r
}

fn error(status: u16, detail: impl Into<String>, scim_type: Option<&str>) -> Response {
    let mut b = json!({"schemas": [ERROR], "status": status.to_string(), "detail": detail.into()});
    if let Some(t) = scim_type {
        b["scimType"] = json!(t);
    }
    scim(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        b,
    )
}

fn internal(e: impl std::fmt::Display) -> Response {
    error(500, e.to_string(), None)
}

impl From<crate::handlers::config::ApiErr> for Response {
    fn from(e: crate::handlers::config::ApiErr) -> Self {
        error(e.0.as_u16(), e.1, None)
    }
}

/// Bearer token check. 401 when SCIM is off, the token is missing or wrong.
async fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let cfg = state.store.identity_config().await.map_err(internal)?;
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    match (cfg.scim_enabled, token, cfg.scim_token_hash) {
        (true, Some(t), Some(h)) if hash_secret(t) == h => Ok(()),
        _ => Err(error(401, "Unauthorized", None)),
    }
}

fn base(headers: &HeaderMap) -> String {
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    let proto = h("x-forwarded-proto").unwrap_or("http");
    let host = h("x-forwarded-host").or(h("host")).unwrap_or("localhost");
    format!("{proto}://{host}/scim/v2")
}

fn parse(body: &Bytes) -> Result<Map<String, Value>, Response> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .ok_or_else(|| error(400, "the body must be a JSON object", Some("invalidSyntax")))
}

/// `attr eq "value"` (the filters identity providers send). Others are refused.
fn parse_filter(f: &str) -> Result<(String, String), Response> {
    let parts: Vec<&str> = f.splitn(3, ' ').collect();
    match parts.as_slice() {
        [attr, op, val] if op.eq_ignore_ascii_case("eq") => {
            Ok((attr.to_string(), val.trim().trim_matches('"').to_string()))
        }
        _ => Err(error(
            400,
            format!("unsupported filter: {f}"),
            Some("invalidFilter"),
        )),
    }
}

fn paged(q: &HashMap<String, String>, items: Vec<Value>) -> Response {
    let total = items.len();
    let start = q
        .get("startIndex")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let count = q
        .get("count")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .min(1000);
    let page: Vec<Value> = items.into_iter().skip(start - 1).take(count).collect();
    scim(
        StatusCode::OK,
        json!({
            "schemas": [LIST],
            "totalResults": total,
            "startIndex": start,
            "itemsPerPage": page.len(),
            "Resources": page,
        }),
    )
}

// ============================================================ discovery

async fn service_provider_config(State(state): State<SharedState>, headers: HeaderMap) -> R {
    authorize(&state, &headers).await?;
    Ok(scim(
        StatusCode::OK,
        json!({
            "schemas": ["urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig"],
            "documentationUri": "https://openguardrails.com/docs",
            "patch": {"supported": true},
            "bulk": {"supported": false, "maxOperations": 0, "maxPayloadSize": 0},
            "filter": {"supported": true, "maxResults": 1000},
            "changePassword": {"supported": false},
            "sort": {"supported": false},
            "etag": {"supported": false},
            "authenticationSchemes": [{
                "type": "oauthbearertoken",
                "name": "OAuth Bearer Token",
                "description": "The provisioning token from the OpenGuardrails dashboard",
                "primary": true
            }],
        }),
    ))
}

async fn resource_types(State(state): State<SharedState>, headers: HeaderMap) -> R {
    authorize(&state, &headers).await?;
    let b = base(&headers);
    Ok(paged(
        &HashMap::new(),
        vec![
            json!({"schemas": ["urn:ietf:params:scim:schemas:core:2.0:ResourceType"], "id": "User", "name": "User",
                   "endpoint": "/Users", "schema": USER_SCHEMA,
                   "schemaExtensions": [{"schema": ENTERPRISE, "required": false}],
                   "meta": {"location": format!("{b}/ResourceTypes/User"), "resourceType": "ResourceType"}}),
            json!({"schemas": ["urn:ietf:params:scim:schemas:core:2.0:ResourceType"], "id": "Group", "name": "Group",
                   "endpoint": "/Groups", "schema": GROUP_SCHEMA,
                   "meta": {"location": format!("{b}/ResourceTypes/Group"), "resourceType": "ResourceType"}}),
        ],
    ))
}

async fn schemas(State(state): State<SharedState>, headers: HeaderMap) -> R {
    authorize(&state, &headers).await?;
    let attr = |name: &str, kind: &str| {
        json!({"name": name, "type": kind, "multiValued": false, "required": false,
               "mutability": "readWrite", "returned": "default", "uniqueness": "none"})
    };
    Ok(paged(
        &HashMap::new(),
        vec![
            json!({"id": USER_SCHEMA, "name": "User", "attributes": [
                attr("userName", "string"), attr("displayName", "string"), attr("name", "complex"),
                attr("emails", "complex"), attr("active", "boolean"), attr("title", "string"),
                attr("userType", "string"), attr("externalId", "string")]}),
            json!({"id": GROUP_SCHEMA, "name": "Group", "attributes": [
                attr("displayName", "string"), attr("members", "complex"), attr("externalId", "string")]}),
            json!({"id": ENTERPRISE, "name": "EnterpriseUser", "attributes": [
                attr("department", "string"), attr("costCenter", "string"), attr("organization", "string"),
                attr("division", "string"), attr("employeeNumber", "string"), attr("manager", "complex")]}),
        ],
    ))
}

// ============================================================ users

/// The SCIM representation of a user, rebuilt from stored attributes.
fn user_resource(u: &User, groups: &[ScimGroup], b: &str) -> Value {
    let a = &u.attributes;
    let mut v = json!({
        "schemas": [USER_SCHEMA, ENTERPRISE],
        "id": u.id,
        "userName": a.get("userName").cloned().unwrap_or(json!(u.email)),
        "displayName": if u.name.is_empty() { json!(u.email) } else { json!(u.name) },
        "emails": [{"value": u.email, "primary": true, "type": "work"}],
        "active": u.active,
        "groups": groups.iter().filter(|g| g.member_ids.contains(&u.id))
            .map(|g| json!({"value": g.id, "display": g.display_name, "$ref": format!("{b}/Groups/{}", g.id)}))
            .collect::<Vec<_>>(),
        "meta": {"resourceType": "User", "created": u.created_at, "lastModified": u.updated_at,
                 "location": format!("{b}/Users/{}", u.id)},
    });
    if let Some(x) = &u.external_id {
        v["externalId"] = json!(x);
    }
    for k in ["name", "title", "userType"] {
        if let Some(x) = a.get(k) {
            v[k] = x.clone();
        }
    }
    let mut ext = Map::new();
    for k in [
        "department",
        "costCenter",
        "organization",
        "division",
        "employeeNumber",
    ] {
        if let Some(x) = a.get(k) {
            ext.insert(k.into(), x.clone());
        }
    }
    if let Some(m) = a.get("manager") {
        ext.insert("manager".into(), json!({"value": m}));
    }
    v[ENTERPRISE] = Value::Object(ext);
    v
}

fn email_of(r: &Map<String, Value>) -> Option<String> {
    let primary = r.get("emails").and_then(Value::as_array).and_then(|es| {
        es.iter()
            .find(|e| e.get("primary").and_then(Value::as_bool) == Some(true))
            .or_else(|| es.first())
            .and_then(|e| e.get("value"))
            .and_then(Value::as_str)
    });
    primary
        .or_else(|| r.get("userName").and_then(Value::as_str))
        .filter(|e| e.contains('@'))
        .map(str::to_lowercase)
}

fn display_of(r: &Map<String, Value>) -> Option<String> {
    r.get("displayName")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            let n = r.get("name")?;
            n.get("formatted")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| {
                    let g = n.get("givenName").and_then(Value::as_str).unwrap_or("");
                    let f = n.get("familyName").and_then(Value::as_str).unwrap_or("");
                    Some(format!("{g} {f}").trim().to_string()).filter(|s| !s.is_empty())
                })
        })
}

/// Rebuild the user's SCIM-sourced fields from a full resource.
fn apply_resource(u: &mut User, r: &Map<String, Value>) -> Result<(), Response> {
    let email = email_of(r).ok_or_else(|| {
        error(
            400,
            "userName or emails must carry an email",
            Some("invalidValue"),
        )
    })?;
    u.email = email;
    if let Some(n) = display_of(r) {
        u.name = n;
    }
    if let Some(x) = r.get("externalId").and_then(Value::as_str) {
        u.external_id = Some(x.to_string());
    }
    u.attributes = scim_attributes(r);
    if let Some(a) = r.get("active").and_then(Value::as_bool) {
        u.active = a;
    }
    Ok(())
}

/// Save a user pushed by SCIM and re-evaluate them (deactivated users lose
/// keys, profiles and memberships).
async fn save_and_sync(state: &AppState, u: &mut User, was_active: bool) -> Result<(), Response> {
    u.updated_at = now();
    state.store.put_user(u).await.map_err(internal)?;
    if u.active {
        super::identity_sync::resync(state, &u.id, source::SCIM).await?;
    } else if was_active {
        deprovision(state, &u.id).await?;
    }
    Ok(())
}

/// Remove what a deactivated user holds; their stored data stays.
async fn deprovision(state: &AppState, id: &str) -> Result<(), Response> {
    let gov = state.store.load_governance().await.map_err(internal)?;
    let org = state.store.load_org().await.map_err(internal)?;
    for c in org.copies_of(holder::USER, id) {
        state.store.delete_copy(&gov, c).await.map_err(internal)?;
    }
    for k in gov
        .virtual_keys
        .iter()
        .filter(|k| k.user_id.as_deref() == Some(id))
    {
        crate::handlers::org::delete_vk_docs(state, &gov, &k.id).await?;
    }
    if let Some(mut u) = org.user(id).cloned() {
        u.teams.clear();
        u.business_units.clear();
        u.role_id = None;
        state.store.put_user(&u).await.map_err(internal)?;
    }
    state
        .store
        .delete_user_sessions(id)
        .await
        .map_err(internal)?;
    Ok(())
}

async fn list_users(State(state): State<SharedState>, headers: HeaderMap, Query(q): Q) -> R {
    authorize(&state, &headers).await?;
    let org = state.store.load_org().await.map_err(internal)?;
    let groups = state.store.list_scim_groups().await.map_err(internal)?;
    let filter = q.get("filter").map(|f| parse_filter(f)).transpose()?;
    let b = base(&headers);
    let items = org
        .users
        .iter()
        .filter(|u| match &filter {
            None => true,
            Some((a, v)) => match a.as_str() {
                "userName" => {
                    u.email.eq_ignore_ascii_case(v)
                        || u.attributes
                            .get("userName")
                            .and_then(Value::as_str)
                            .is_some_and(|x| x.eq_ignore_ascii_case(v))
                }
                "externalId" => u.external_id.as_deref() == Some(v.as_str()),
                "emails.value" | "emails" => u.email.eq_ignore_ascii_case(v),
                "id" => u.id == *v,
                _ => false,
            },
        })
        .map(|u| user_resource(u, &groups, &b))
        .collect();
    Ok(paged(&q, items))
}

async fn get_user(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> R {
    authorize(&state, &headers).await?;
    let org = state.store.load_org().await.map_err(internal)?;
    let groups = state.store.list_scim_groups().await.map_err(internal)?;
    let u = org
        .user(&id)
        .ok_or_else(|| error(404, format!("User {id} not found"), None))?;
    Ok(scim(
        StatusCode::OK,
        user_resource(u, &groups, &base(&headers)),
    ))
}

async fn render_user(state: &AppState, headers: &HeaderMap, id: &str, status: StatusCode) -> R {
    let org = state.store.load_org().await.map_err(internal)?;
    let groups = state.store.list_scim_groups().await.map_err(internal)?;
    let u = org
        .user(id)
        .ok_or_else(|| error(404, "User not found", None))?;
    Ok(scim(status, user_resource(u, &groups, &base(headers))))
}

async fn create_user(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> R {
    authorize(&state, &headers).await?;
    let r = parse(&body)?;
    let id = {
        let _w = state.store.write_lock.lock().await;
        let org = state.store.load_org().await.map_err(internal)?;
        let email = email_of(&r).ok_or_else(|| {
            error(
                400,
                "userName or emails must carry an email",
                Some("invalidValue"),
            )
        })?;
        if org.user_by_email(&email).is_some() {
            return Err(error(
                409,
                format!("a user with email {email} already exists"),
                Some("uniqueness"),
            ));
        }
        let ts = now();
        let mut u = User {
            id: new_id(),
            source: source::SCIM.into(),
            active: true,
            created_at: ts.clone(),
            ..Default::default()
        };
        apply_resource(&mut u, &r)?;
        save_and_sync(&state, &mut u, true).await?;
        u.id
    };
    crate::handlers::governance::reload(&state).await;
    render_user(&state, &headers, &id, StatusCode::CREATED).await
}

async fn replace_user(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> R {
    authorize(&state, &headers).await?;
    let r = parse(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let org = state.store.load_org().await.map_err(internal)?;
        let mut u = org
            .user(&id)
            .cloned()
            .ok_or_else(|| error(404, "User not found", None))?;
        let was = u.active;
        apply_resource(&mut u, &r)?;
        if org.users.iter().any(|x| x.email == u.email && x.id != id) {
            return Err(error(409, "email already in use", Some("uniqueness")));
        }
        save_and_sync(&state, &mut u, was).await?;
    }
    crate::handlers::governance::reload(&state).await;
    render_user(&state, &headers, &id, StatusCode::OK).await
}

/// Apply one PATCH operation to a resource object (RFC 7644 §3.5.2, the
/// subset identity providers send: add/replace/remove on simple and
/// extension paths, value objects without a path, and `members` filters).
fn patch_op(res: &mut Map<String, Value>, op: &Value) -> Result<(), Response> {
    let kind = op
        .get("op")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .ok_or_else(|| error(400, "op is required", Some("invalidSyntax")))?;
    let path = op.get("path").and_then(Value::as_str);
    let value = op.get("value").cloned().unwrap_or(Value::Null);
    match (kind.as_str(), path) {
        ("add" | "replace", None) => {
            let obj = value
                .as_object()
                .ok_or_else(|| error(400, "value must be an object", Some("invalidValue")))?;
            for (k, v) in obj {
                set_path(res, k, v.clone(), kind == "add");
            }
        }
        ("add" | "replace", Some(p)) => set_path(res, p, value, kind == "add"),
        ("remove", Some(p)) => remove_path(res, p, &value),
        ("remove", None) => return Err(error(400, "remove needs a path", Some("noTarget"))),
        _ => {
            return Err(error(
                400,
                format!("unsupported op {kind}"),
                Some("invalidSyntax"),
            ));
        }
    }
    Ok(())
}

/// `members` and `emails` adds append; extension paths (`urn:…:User:department`)
/// and dotted paths (`name.givenName`) set nested fields.
fn set_path(res: &mut Map<String, Value>, path: &str, value: Value, add: bool) {
    if let Some((urn, field)) = path.rsplit_once(':').filter(|(u, _)| u.starts_with("urn:")) {
        let ext = res.entry(urn.to_string()).or_insert_with(|| json!({}));
        if let Some(o) = ext.as_object_mut() {
            o.insert(field.to_string(), value);
        }
        return;
    }
    if path.starts_with("emails[") {
        // emails[type eq "work"].value
        res.insert("emails".into(), json!([{"value": value, "primary": true}]));
        return;
    }
    if let Some((head, tail)) = path.split_once('.') {
        let o = res.entry(head.to_string()).or_insert_with(|| json!({}));
        if let Some(o) = o.as_object_mut() {
            o.insert(tail.to_string(), value);
        }
        return;
    }
    if add && let (Some(Value::Array(cur)), Value::Array(new)) = (res.get_mut(path), &value) {
        for v in new {
            if !cur.contains(v) {
                cur.push(v.clone());
            }
        }
        return;
    }
    res.insert(path.to_string(), value);
}

fn remove_path(res: &mut Map<String, Value>, path: &str, value: &Value) {
    // members[value eq "id"]
    if let Some(rest) = path.strip_prefix("members[") {
        let id = rest.split('"').nth(1).unwrap_or("");
        if let Some(Value::Array(m)) = res.get_mut("members") {
            m.retain(|x| x.get("value").and_then(Value::as_str) != Some(id));
        }
        return;
    }
    if path == "members"
        && let Value::Array(gone) = value
    {
        let ids: Vec<&str> = gone
            .iter()
            .filter_map(|g| g.get("value").and_then(Value::as_str))
            .collect();
        if let Some(Value::Array(m)) = res.get_mut("members") {
            m.retain(|x| {
                !x.get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|v| ids.contains(&v))
            });
        }
        return;
    }
    if let Some((urn, field)) = path.rsplit_once(':').filter(|(u, _)| u.starts_with("urn:")) {
        if let Some(Value::Object(o)) = res.get_mut(urn) {
            o.remove(field);
        }
        return;
    }
    res.remove(path);
}

async fn patch_user(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> R {
    authorize(&state, &headers).await?;
    let b = parse(&body)?;
    let ops = b
        .get("Operations")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            error(
                400,
                format!("expected a {PATCH} with Operations"),
                Some("invalidSyntax"),
            )
        })?;
    {
        let _w = state.store.write_lock.lock().await;
        let org = state.store.load_org().await.map_err(internal)?;
        let groups = state.store.list_scim_groups().await.map_err(internal)?;
        let mut u = org
            .user(&id)
            .cloned()
            .ok_or_else(|| error(404, "User not found", None))?;
        let was = u.active;
        let mut res = user_resource(&u, &groups, "")
            .as_object()
            .cloned()
            .unwrap_or_default();
        for op in ops {
            patch_op(&mut res, op)?;
        }
        // Okta sends `"active": "False"` strings at times.
        if let Some(Value::String(s)) = res.get("active").cloned() {
            res.insert("active".into(), json!(s.eq_ignore_ascii_case("true")));
        }
        apply_resource(&mut u, &res)?;
        save_and_sync(&state, &mut u, was).await?;
    }
    crate::handlers::governance::reload(&state).await;
    render_user(&state, &headers, &id, StatusCode::OK).await
}

async fn delete_user(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> R {
    authorize(&state, &headers).await?;
    {
        let _w = state.store.write_lock.lock().await;
        let org = state.store.load_org().await.map_err(internal)?;
        org.user(&id)
            .ok_or_else(|| error(404, "User not found", None))?;
        for mut g in state.store.list_scim_groups().await.map_err(internal)? {
            if g.member_ids.contains(&id) {
                g.member_ids.retain(|m| m != &id);
                state.store.put_scim_group(&g).await.map_err(internal)?;
            }
        }
        crate::handlers::org::remove_user(&state, &id).await?;
    }
    crate::handlers::governance::reload(&state).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ============================================================ groups

fn group_resource(g: &ScimGroup, org: &ogr_framework::configstore::OrgData, b: &str) -> Value {
    let mut v = json!({
        "schemas": [GROUP_SCHEMA],
        "id": g.id,
        "displayName": g.display_name,
        "members": g.member_ids.iter().map(|m| json!({
            "value": m,
            "display": org.user(m).map(|u| u.email.clone()),
            "$ref": format!("{b}/Users/{m}"),
        })).collect::<Vec<_>>(),
        "meta": {"resourceType": "Group", "created": g.created_at, "lastModified": g.updated_at,
                 "location": format!("{b}/Groups/{}", g.id)},
    });
    if let Some(x) = &g.external_id {
        v["externalId"] = json!(x);
    }
    v
}

/// Set a group's members and keep each affected user's `scim_groups` in step,
/// re-evaluating them.
async fn save_group(state: &AppState, g: &ScimGroup, before: &ScimGroup) -> Result<(), Response> {
    state.store.put_scim_group(g).await.map_err(internal)?;
    let org = state.store.load_org().await.map_err(internal)?;
    let all = state.store.list_scim_groups().await.map_err(internal)?;
    let mut touched: Vec<&String> = g.member_ids.iter().chain(&before.member_ids).collect();
    touched.sort();
    touched.dedup();
    for uid in touched {
        let Some(mut u) = org.user(uid).cloned() else {
            continue;
        };
        let names: Vec<String> = all
            .iter()
            .filter(|x| x.member_ids.contains(uid))
            .map(|x| x.display_name.clone())
            .collect();
        if names == u.scim_groups {
            continue;
        }
        u.scim_groups = names.clone();
        // Rules on the groups claim see SCIM groups too.
        u.attributes.insert("groups".into(), json!(names));
        u.updated_at = now();
        state.store.put_user(&u).await.map_err(internal)?;
        if u.active {
            super::identity_sync::resync(state, &u.id, source::SCIM_GROUP).await?;
        }
    }
    Ok(())
}

fn group_from(r: &Map<String, Value>, g: &mut ScimGroup) -> Result<(), Response> {
    if let Some(n) = r.get("displayName").and_then(Value::as_str) {
        g.display_name = n.to_string();
    }
    if g.display_name.is_empty() {
        return Err(error(400, "displayName is required", Some("invalidValue")));
    }
    if let Some(x) = r.get("externalId").and_then(Value::as_str) {
        g.external_id = Some(x.to_string());
    }
    if let Some(m) = r.get("members").and_then(Value::as_array) {
        g.member_ids = m
            .iter()
            .filter_map(|x| x.get("value").and_then(Value::as_str).map(String::from))
            .collect();
        g.member_ids.dedup();
    }
    Ok(())
}

async fn list_groups(State(state): State<SharedState>, headers: HeaderMap, Query(q): Q) -> R {
    authorize(&state, &headers).await?;
    let org = state.store.load_org().await.map_err(internal)?;
    let filter = q.get("filter").map(|f| parse_filter(f)).transpose()?;
    let b = base(&headers);
    let items = state
        .store
        .list_scim_groups()
        .await
        .map_err(internal)?
        .iter()
        .filter(|g| match &filter {
            None => true,
            Some((a, v)) => match a.as_str() {
                "displayName" => g.display_name.eq_ignore_ascii_case(v),
                "externalId" => g.external_id.as_deref() == Some(v.as_str()),
                "id" => g.id == *v,
                _ => false,
            },
        })
        .map(|g| {
            let mut v = group_resource(g, &org, &b);
            if q.get("excludedAttributes")
                .is_some_and(|e| e.contains("members"))
            {
                v.as_object_mut().map(|o| o.remove("members"));
            }
            v
        })
        .collect();
    Ok(paged(&q, items))
}

async fn find_group(state: &AppState, id: &str) -> Result<ScimGroup, Response> {
    state
        .store
        .doc_get::<ScimGroup>(KIND_SCIM_GROUP, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| error(404, format!("Group {id} not found"), None))
}

async fn render_group(state: &AppState, headers: &HeaderMap, id: &str, status: StatusCode) -> R {
    let g = find_group(state, id).await?;
    let org = state.store.load_org().await.map_err(internal)?;
    Ok(scim(status, group_resource(&g, &org, &base(headers))))
}

async fn get_group(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> R {
    authorize(&state, &headers).await?;
    render_group(&state, &headers, &id, StatusCode::OK).await
}

async fn create_group(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> R {
    authorize(&state, &headers).await?;
    let r = parse(&body)?;
    let id = {
        let _w = state.store.write_lock.lock().await;
        let existing = state.store.list_scim_groups().await.map_err(internal)?;
        let ts = now();
        let mut g = ScimGroup {
            id: new_id(),
            created_at: ts.clone(),
            updated_at: ts,
            ..Default::default()
        };
        group_from(&r, &mut g)?;
        if existing
            .iter()
            .any(|x| x.display_name.eq_ignore_ascii_case(&g.display_name))
        {
            return Err(error(
                409,
                format!("group {} already exists", g.display_name),
                Some("uniqueness"),
            ));
        }
        save_group(&state, &g, &ScimGroup::default()).await?;
        g.id
    };
    crate::handlers::governance::reload(&state).await;
    render_group(&state, &headers, &id, StatusCode::CREATED).await
}

async fn replace_group(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> R {
    authorize(&state, &headers).await?;
    let r = parse(&body)?;
    {
        let _w = state.store.write_lock.lock().await;
        let before = find_group(&state, &id).await?;
        let mut g = before.clone();
        g.member_ids.clear();
        group_from(&r, &mut g)?;
        g.updated_at = now();
        save_group(&state, &g, &before).await?;
    }
    crate::handlers::governance::reload(&state).await;
    render_group(&state, &headers, &id, StatusCode::OK).await
}

async fn patch_group(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> R {
    authorize(&state, &headers).await?;
    let b = parse(&body)?;
    let ops = b
        .get("Operations")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            error(
                400,
                format!("expected a {PATCH} with Operations"),
                Some("invalidSyntax"),
            )
        })?;
    {
        let _w = state.store.write_lock.lock().await;
        let org = state.store.load_org().await.map_err(internal)?;
        let before = find_group(&state, &id).await?;
        let mut res = group_resource(&before, &org, "")
            .as_object()
            .cloned()
            .unwrap_or_default();
        if !res.contains_key("members") {
            res.insert("members".into(), json!([]));
        }
        for op in ops {
            patch_op(&mut res, op)?;
        }
        let mut g = before.clone();
        g.member_ids.clear();
        group_from(&res, &mut g)?;
        g.updated_at = now();
        save_group(&state, &g, &before).await?;
    }
    crate::handlers::governance::reload(&state).await;
    // 204 is what Entra expects for group patches; Okta accepts it too.
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn delete_group(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> R {
    authorize(&state, &headers).await?;
    {
        let _w = state.store.write_lock.lock().await;
        let before = find_group(&state, &id).await?;
        state
            .store
            .doc_delete(KIND_SCIM_GROUP, &id)
            .await
            .map_err(internal)?;
        let mut gone = before.clone();
        gone.member_ids.clear();
        // Recompute members' groups without this one.
        let org = state.store.load_org().await.map_err(internal)?;
        let all = state.store.list_scim_groups().await.map_err(internal)?;
        for uid in &before.member_ids {
            let Some(mut u) = org.user(uid).cloned() else {
                continue;
            };
            u.scim_groups = all
                .iter()
                .filter(|x| x.member_ids.contains(uid))
                .map(|x| x.display_name.clone())
                .collect();
            u.attributes.insert("groups".into(), json!(u.scim_groups));
            state.store.put_user(&u).await.map_err(internal)?;
            if u.active {
                super::identity_sync::resync(&state, &u.id, source::SCIM_GROUP).await?;
            }
        }
    }
    crate::handlers::governance::reload(&state).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}
