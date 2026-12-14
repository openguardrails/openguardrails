//! Dashboard sessions (Bifrost `handlers/session.go`) and the auth middleware.
//!
//! When dashboard auth is disabled (or no admin exists) everything is open,
//! like Bifrost OSS defaults. When enabled, `/api/*` requires one of:
//! the `token` session cookie, `Authorization: Bearer <session token>`,
//! `Authorization: Bearer $OGR_ADMIN_API_KEY` (non-interactive agents), or
//! `Authorization: Basic admin:password`. Inference routes additionally require
//! credentials when `client_config.enforce_auth_on_inference` is set; a virtual
//! key counts (governance validates it).
//!
//! First run: the dashboard asks whether this is a builder's own machine or
//! an enterprise deployment (`client_config.deployment_mode`) and posts the
//! answer to `/api/session/setup`. Builder: no dashboard login, inference
//! open. Enterprise: the first admin password is set right there, dashboard
//! auth and inference auth go on, and the admin is signed in.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use axum::http::Method;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use ogr_framework::configstore::AuthConfig;
use ogr_framework::configstore::org::API_KEY_PREFIX;

use super::identity::{self, Access, Caller, Who};
use serde_json::{Value, json};

use super::config::{ApiResult, err, ok, parse_object};
use crate::state::{AppState, SharedState};

const SESSION_DAYS: i64 = 30;

/// Read the dashboard as another user (Bifrost `X-Bifrost-View-As`, also accepted).
pub const VIEW_AS_HEADER: &str = "x-ogr-view-as";

/// API routes that never require a credential.
const PUBLIC_ROUTES: &[&str] = &[
    "/api/session/is-auth-enabled",
    "/api/session/login",
    "/api/session/logout",
    "/api/version",
    "/api/governance/virtual-keys/quota",
    // Edge's browser sign-in: it reads the session itself.
    "/api/edge/signin",
    "/api/edge/signin/complete",
    "/health",
];

/// MCP auth endpoints a browser reaches without a dashboard session: the
/// upstream OAuth callback, the client metadata document, and per-user flow
/// pages (the unguessable flow id is the capability, as in Bifrost).
const PUBLIC_PREFIXES: &[&str] = &[
    "/api/oauth/callback",
    "/api/session/oidc/",
    "/api/oauth/client-metadata.json",
    "/api/oauth/per-user/flows/",
    "/api/mcp/per-user-headers/flows/",
];

const INFERENCE_PREFIXES: &[&str] = &[
    "/v1/",
    "/relay/",
    "/openai/",
    "/chatgpt_passthrough/",
    "/anthropic/",
    "/genai/",
    "/litellm/",
    "/langchain/",
    "/pydanticai/",
    "/cohere/",
    "/bedrock/",
    "/mcp",
];

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/session/login", post(login))
        .route("/api/session/logout", post(logout))
        .route("/api/session/is-auth-enabled", get(is_auth_enabled))
        .route("/api/session/ws-ticket", post(ws_ticket))
        .route("/api/session/setup", post(setup))
}

pub const BUILDER: &str = "builder";
pub const ENTERPRISE: &str = "enterprise";
/// Shortest first admin password the setup accepts.
const MIN_PASSWORD_LEN: usize = 8;
/// Kinds of characters a password must mix: uppercase, lowercase, digits, others.
const MIN_PASSWORD_KINDS: usize = 2;

/// How many of uppercase, lowercase, digits and other characters `p` uses.
fn password_kinds(p: &str) -> usize {
    [
        p.chars().any(|c| c.is_ascii_uppercase()),
        p.chars().any(|c| c.is_ascii_lowercase()),
        p.chars().any(|c| c.is_ascii_digit()),
        p.chars().any(|c| !c.is_ascii_alphanumeric()),
    ]
    .into_iter()
    .filter(|&k| k)
    .count()
}

/// `builder`, `enterprise`, or `None` before the first-run choice. A
/// deployment that turned dashboard auth on before modes existed counts as
/// enterprise.
pub(crate) fn deployment_mode(state: &AppState) -> Option<&'static str> {
    match state
        .store
        .client_config()
        .get("deployment_mode")
        .and_then(Value::as_str)
    {
        Some(BUILDER) => Some(BUILDER),
        Some(ENTERPRISE) => Some(ENTERPRISE),
        _ => state
            .store
            .auth_config()
            .filter(|a| a.is_enabled)
            .map(|_| ENTERPRISE),
    }
}

/// POST /api/session/setup — `{mode: "builder"}` or `{mode: "enterprise",
/// username, password}`. Open while dashboard auth is off (a fresh install,
/// or a builder machine, where everyone is admin anyway); once auth is on,
/// the auth middleware asks for an admin credential like any other route.
async fn setup(
    State(state): State<SharedState>,
    body: Bytes,
) -> Result<Response, super::config::ApiErr> {
    let payload = parse_object(&body)?;
    let s = |k: &str| {
        payload
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let mode = s("mode");
    let store = &state.store;
    let _w = store.write_lock.lock().await;
    let existing = store.auth_config();
    match mode.as_str() {
        BUILDER => {
            store
                .update_client_config(&json!({
                    "deployment_mode": BUILDER,
                    "enforce_auth_on_inference": false,
                }))
                .await?;
            if let Some(mut a) = existing.filter(|a| a.is_enabled) {
                a.is_enabled = false;
                store.set_auth_config(&a).await?;
                store.flush_sessions().await?;
            }
            Ok(Json(json!({ "deployment_mode": BUILDER })).into_response())
        }
        ENTERPRISE => {
            let (username, password) = (
                s("username"),
                payload
                    .get("password")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
            let keep = existing
                .as_ref()
                .filter(|a| !a.username().is_empty() && !a.admin_password.is_empty());
            let next = if username.is_empty() && password.is_empty() && keep.is_some() {
                let mut a = keep.cloned().unwrap();
                a.is_enabled = true;
                a
            } else {
                if username.is_empty() {
                    return Err(err(400, "Choose an admin username"));
                }
                if password.chars().count() < MIN_PASSWORD_LEN {
                    return Err(err(
                        400,
                        format!("The admin password needs at least {MIN_PASSWORD_LEN} characters"),
                    ));
                }
                if password_kinds(&password) < MIN_PASSWORD_KINDS {
                    return Err(err(
                        400,
                        "The admin password needs at least two of: uppercase letters, lowercase letters, numbers, special characters",
                    ));
                }
                AuthConfig::from_input(
                    &json!({
                        "admin_username": username,
                        "admin_password": password,
                        "is_enabled": true,
                    }),
                    None,
                )
            };
            store.set_auth_config(&next).await?;
            store
                .update_client_config(&json!({
                    "deployment_mode": ENTERPRISE,
                    "enforce_auth_on_inference": true,
                }))
                .await?;
            // Signed in as the admin who just chose the password.
            let token = uuid::Uuid::new_v4().to_string();
            store
                .create_user_session(&token, chrono::Duration::days(SESSION_DAYS), None)
                .await?;
            let mut resp =
                Json(json!({ "deployment_mode": ENTERPRISE, "token": token })).into_response();
            resp.headers_mut().insert(
                header::SET_COOKIE,
                session_cookie(&token, SESSION_DAYS * 86400),
            );
            Ok(resp)
        }
        _ => Err(err(400, "mode must be \"builder\" or \"enterprise\"")),
    }
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(|t| t.trim().to_string())
}

pub(crate) fn session_token(headers: &HeaderMap) -> Option<String> {
    bearer(headers)
        .filter(|t| !t.is_empty())
        .or_else(|| cookie(headers, "token"))
}

pub(crate) fn session_cookie(token: &str, max_age: i64) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "token={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}"
    ))
    .expect("valid cookie")
}

async fn is_auth_enabled(State(state): State<SharedState>, headers: HeaderMap) -> ApiResult {
    let inference = state
        .store
        .client_config()
        .get("enforce_auth_on_inference")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (enabled, valid) = match state.store.auth_config() {
        None => (false, false),
        Some(a) => {
            let valid = match session_token(&headers) {
                Some(t) => state.store.session_valid(&t).await?,
                None => false,
            };
            (a.is_enabled, valid)
        }
    };
    let mode = deployment_mode(&state);
    ok(json!({
        "is_auth_enabled": enabled,
        "has_valid_token": valid,
        "auth_type": if enabled { "password" } else { "none" },
        "inference_auth_enforced": inference,
        "deployment_mode": mode,
        // The first-run choice (builder or enterprise) is still to be made.
        "setup_required": mode.is_none(),
    }))
}

async fn verify(auth: AuthConfig, user: String, pass: String) -> bool {
    tokio::task::spawn_blocking(move || auth.verify(&user, &pass))
        .await
        .unwrap_or(false)
}

async fn login(
    State(state): State<SharedState>,
    body: Bytes,
) -> Result<Response, super::config::ApiErr> {
    let payload = parse_object(&body)?;
    let s = |k: &str| {
        payload
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let auth = state
        .store
        .auth_config()
        .filter(|a| a.is_enabled)
        .ok_or_else(|| err(403, "Authentication is not enabled"))?;
    let (username, password) = (s("username"), s("password"));
    let owner = if verify(auth, username.clone(), password.clone()).await {
        None
    } else {
        Some(verify_user(&state, &username, &password).await?)
    };
    let token = uuid::Uuid::new_v4().to_string();
    state
        .store
        .create_user_session(
            &token,
            chrono::Duration::days(SESSION_DAYS),
            owner.as_deref(),
        )
        .await?;
    if let Some(u) = &owner {
        let _ = super::org::touch_login(&state, u).await;
    }
    let mut resp = Json(json!({ "message": "Login successful", "token": token, "user_id": owner }))
        .into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        session_cookie(&token, SESSION_DAYS * 86400),
    );
    Ok(resp)
}

/// A user's email + password (local sign-in). Returns the user id.
async fn verify_user(
    state: &AppState,
    email: &str,
    password: &str,
) -> Result<String, super::config::ApiErr> {
    let org = state.governance.org();
    let denied = || err(401, "Invalid username or password");
    let user = org
        .user_by_email(email)
        .filter(|u| u.active)
        .cloned()
        .ok_or_else(denied)?;
    let hash = user.password_hash.clone().ok_or_else(denied)?;
    let pw = password.to_string();
    let ok = tokio::task::spawn_blocking(move || {
        ogr_framework::configstore::auth::verify_password(&pw, &hash)
    })
    .await
    .unwrap_or(false);
    if !ok {
        return Err(denied());
    }
    if user.role_id.as_deref().and_then(|r| org.role(r)).is_none() {
        return Err(err(403, "Access denied: no role is assigned to this user"));
    }
    Ok(user.id)
}

async fn logout(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> Result<Response, super::config::ApiErr> {
    if let Some(t) = session_token(&headers) {
        state.store.delete_session(&t).await?;
    }
    let mut resp = Json(json!({ "message": "Logout successful" })).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, session_cookie("", 0));
    Ok(resp)
}

async fn ws_ticket() -> Json<Value> {
    Json(json!({ "ticket": uuid::Uuid::new_v4().to_string() }))
}

// ---------------------------------------------------------- middleware

/// Successful Basic credentials, keyed by header + stored password hash, so
/// bcrypt runs once per credential (a credential change invalidates entries).
fn basic_cache() -> &'static Mutex<HashSet<String>> {
    static C: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashSet::new()))
}

async fn has_admin_credential(state: &AppState, auth: &AuthConfig, headers: &HeaderMap) -> bool {
    if let Some(auth_header) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(b64) = auth_header.strip_prefix("Basic ") {
            let cache_key = format!("{}|{}", b64.trim(), auth.admin_password);
            if basic_cache().lock().unwrap().contains(&cache_key) {
                return true;
            }
            let Some((user, pass)) = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .ok()
                .and_then(|d| String::from_utf8(d).ok())
                .and_then(|s| {
                    s.split_once(':')
                        .map(|(u, p)| (u.to_string(), p.to_string()))
                })
            else {
                return false;
            };
            let ok = verify(auth.clone(), user, pass).await;
            if ok {
                let mut c = basic_cache().lock().unwrap();
                if c.len() > 1024 {
                    c.clear();
                }
                c.insert(cache_key);
            }
            return ok;
        }
        if let Some(tok) = bearer(headers) {
            if let Ok(api_key) = std::env::var("OGR_ADMIN_API_KEY")
                && !api_key.is_empty()
                && api_key == tok
            {
                return true;
            }
            if state.store.session_valid(&tok).await.unwrap_or(false) {
                return true;
            }
        }
    }
    match cookie(headers, "token") {
        Some(t) => state.store.session_valid(&t).await.unwrap_or(false),
        None => false,
    }
}

fn has_virtual_key(headers: &HeaderMap) -> bool {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
    !h("x-ogr-vk").is_empty()
        || h("x-api-key").starts_with("sk-ogr-")
        || bearer(headers).is_some_and(|b| b.starts_with("sk-ogr-"))
}

fn route_whitelisted(path: &str, routes: &Value) -> bool {
    routes.as_array().is_some_and(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .any(|r| match r.strip_suffix('*') {
                Some(prefix) => path.starts_with(prefix),
                None => path == r,
            })
    })
}

pub async fn auth_middleware(
    State(state): State<SharedState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(auth) = state.store.auth_config().filter(|a| a.is_enabled) else {
        // Auth off: everything is open (view-as still works for checking a
        // user's view).
        return admit(&state, Caller::default(), req, next).await;
    };
    let path = req.uri().path().to_string();
    let is_api = path.starts_with("/api/");
    let is_inference = INFERENCE_PREFIXES.iter().any(|p| path.starts_with(p));
    if (!is_api && !is_inference)
        || PUBLIC_ROUTES.contains(&path.as_str())
        || path.starts_with("/api/skills/serve/")
        || PUBLIC_PREFIXES.iter().any(|p| path.starts_with(p))
        || super::branding::is_public_read(req.method(), &path)
    {
        return next.run(req).await;
    }
    let client = state.store.client_config();
    if route_whitelisted(&path, &client["whitelisted_routes"]) {
        return next.run(req).await;
    }
    if is_inference {
        let enforce = client
            .get("enforce_auth_on_inference")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !enforce || has_virtual_key(req.headers()) {
            return next.run(req).await;
        }
    }
    match resolve_caller(&state, &auth, req.headers()).await {
        Some(caller) if is_inference => {
            let mut req = req;
            req.extensions_mut().insert(caller);
            next.run(req).await
        }
        Some(caller) => admit(&state, caller, req, next).await,
        None => err(401, "Unauthorized").into_response(),
    }
}

/// Who presented which credential (`None`: no valid credential).
async fn resolve_caller(
    state: &AppState,
    auth: &AuthConfig,
    headers: &HeaderMap,
) -> Option<Caller> {
    let local = |via_api_key| Caller {
        who: Who::LocalAdmin,
        via_api_key,
        actor: None,
    };
    if let Some(tok) = bearer(headers) {
        if tok.starts_with(API_KEY_PREFIX) {
            let key = state.store.find_api_key(&tok).await.ok().flatten()?;
            return Some(Caller {
                who: Who::User(key.user_id),
                via_api_key: true,
                actor: None,
            });
        }
        if let Ok(api_key) = std::env::var("OGR_ADMIN_API_KEY")
            && !api_key.is_empty()
            && api_key == tok
        {
            return Some(local(true));
        }
        if let Ok(Some(owner)) = state.store.session_user(&tok).await {
            return Some(match owner {
                None => local(false),
                Some(u) => Caller {
                    who: Who::User(u),
                    via_api_key: false,
                    actor: None,
                },
            });
        }
    }
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| h.starts_with("Basic "))
    {
        return has_admin_credential(state, auth, headers)
            .await
            .then(|| local(false));
    }
    match cookie(headers, "token") {
        Some(t) => match state.store.session_user(&t).await.ok().flatten()? {
            None => Some(local(false)),
            Some(u) => Some(Caller {
                who: Who::User(u),
                via_api_key: false,
                actor: None,
            }),
        },
        None => None,
    }
}

fn header_str<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Apply view-as and the caller's permissions, then run the request with the
/// caller in its extensions.
async fn admit(state: &AppState, mut caller: Caller, mut req: Request, next: Next) -> Response {
    let org = state.governance.org();
    let path = req.uri().path().to_string();
    let target = header_str(&req, VIEW_AS_HEADER)
        .or_else(|| header_str(&req, "x-bifrost-view-as"))
        .map(String::from);
    if let Some(target) = target.filter(|_| path.starts_with("/api/")) {
        if caller.via_api_key && caller.who != Who::LocalAdmin {
            return err(403, "View-as is not available for API keys").into_response();
        }
        if !Access::from_org(&org, &caller).can("Users", "ViewAs") {
            return err(403, "Missing permission: Users ViewAs").into_response();
        }
        if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
            return err(403, "View-as mode is read-only").into_response();
        }
        if org.user(&target).is_none() {
            return err(404, "User not found").into_response();
        }
        caller = Caller {
            who: Who::User(target),
            via_api_key: false,
            actor: Some(caller.who),
        };
    }
    if let Who::User(id) = &caller.who {
        let Some(user) = org.user(id).filter(|u| u.active) else {
            return err(401, "Unauthorized").into_response();
        };
        if user.role_id.as_deref().and_then(|r| org.role(r)).is_none() {
            return err(403, "Access denied: no role is assigned to this user").into_response();
        }
        if let Some((resource, op)) = identity::required(req.method(), &path) {
            let access = Access::from_org(&org, &caller);
            // Decisions and findings can include the original tool input.
            // Enforce the same second permission as the console on every alias.
            if [
                "/api/permissions/decisions",
                "/api/guardrails/content/findings",
                "/api/guardrails/findings",
            ]
            .iter()
            .any(|prefix| {
                path == *prefix
                    || path
                        .strip_prefix(prefix)
                        .is_some_and(|s| s.starts_with('/'))
            }) && path.trim_end_matches('/') != "/api/guardrails/findings/settings"
                && !access.can("Logs", "View")
            {
                return err(403, "Missing permission: Logs View").into_response();
            }
            if !access.can(resource, op) {
                return err(403, format!("Missing permission: {resource} {op}")).into_response();
            }
        }
    }
    req.extensions_mut().insert(caller);
    next.run(req).await
}

#[cfg(test)]
mod password_tests {
    use super::*;

    #[test]
    fn two_kinds_of_characters() {
        assert_eq!(password_kinds("alllowercase"), 1);
        assert_eq!(password_kinds("12345678"), 1);
        assert_eq!(password_kinds("lowercase1"), 2);
        assert_eq!(password_kinds("UPPER-CASE"), 2);
        assert_eq!(password_kinds("Abc123!?"), 4);
    }
}
