//! Single sign-on: OIDC authorization code + PKCE with JWKS validation,
//! just-in-time provisioning and the identity configuration API. Sign-in
//! applies the mapping rules, falling back to `default_role_id` for a new user
//! no rule assigns a role (`crate::handlers::identity_sync`).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::Engine as _;
use ogr_framework::configstore::identity::IdentityConfig;
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use super::governance::{bool_field, now, opt_str, reload};
use super::identity::Caller;
use super::org::audit;
use crate::state::{AppState, SharedState};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/session/oidc/status", get(status))
        .route("/api/session/oidc/login", get(login))
        .route("/api/session/oidc/callback", get(callback))
        .route("/api/governance/identity", get(get_config).put(put_config))
        .route("/api/governance/identity/verify", post(verify))
}

pub const REFUSED: &str = "Access denied: no role is assigned to this user. Ask an admin to add you, or to set a default role for single sign-on.";
const REDACTED: &str = "<redacted>";

// ============================================================ OIDC

struct Pending {
    verifier: String,
    nonce: String,
    redirect: String,
    redirect_uri: String,
    at: Instant,
}

static PENDING: LazyLock<Mutex<HashMap<String, Pending>>> = LazyLock::new(Default::default);

fn random_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn pkce_challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_default()
}

/// The provider's OIDC discovery document.
async fn discovery(cfg: &IdentityConfig) -> Result<Value, ApiErr> {
    let issuer = cfg
        .issuer()
        .ok_or_else(|| err(400, "the provider's issuer settings are incomplete"))?;
    let url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let resp = http()
        .get(&url)
        .send()
        .await
        .map_err(|e| err(502, format!("cannot reach the identity provider: {e}")))?;
    if !resp.status().is_success() {
        return Err(err(
            502,
            format!("discovery at {url} returned {}", resp.status()),
        ));
    }
    resp.json()
        .await
        .map_err(|e| err(502, format!("invalid discovery document: {e}")))
}

fn endpoint(doc: &Value, k: &str) -> Result<String, ApiErr> {
    doc.get(k)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| err(502, format!("the discovery document has no {k}")))
}

fn callback_uri(cfg: &IdentityConfig, headers: &HeaderMap) -> String {
    if let Some(u) = cfg.config.extra.get("redirectUri").and_then(Value::as_str) {
        return u.to_string();
    }
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    let proto = h("x-forwarded-proto").unwrap_or("http");
    let host = h("x-forwarded-host").or(h("host")).unwrap_or("localhost");
    format!("{proto}://{host}/api/session/oidc/callback")
}

fn safe_redirect(r: Option<&String>) -> String {
    r.filter(|r| r.starts_with('/') && !r.starts_with("//"))
        .cloned()
        .unwrap_or_else(|| "/".into())
}

async fn status(State(state): State<SharedState>) -> ApiResult {
    let cfg = state.store.identity_config().await?;
    ok(json!({
        "enabled": cfg.enabled,
        "provider": if cfg.enabled { cfg.provider.as_str() } else { "" },
        "login_url": "/api/session/oidc/login",
    }))
}

async fn login(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiErr> {
    let cfg = state.store.identity_config().await?;
    if !cfg.enabled {
        return Err(err(404, "Single sign-on is not enabled"));
    }
    let doc = discovery(&cfg).await?;
    let auth = endpoint(&doc, "authorization_endpoint")?;
    let (st, verifier, nonce) = (random_token(), random_token(), random_token());
    let redirect_uri = callback_uri(&cfg, &headers);
    let mut url = url::Url::parse(&auth).map_err(|e| err(502, e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &cfg.config.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", &cfg.scopes())
        .append_pair("state", &st)
        .append_pair("nonce", &nonce)
        .append_pair("code_challenge", &pkce_challenge(&verifier))
        .append_pair("code_challenge_method", "S256");
    {
        let mut p = PENDING.lock().expect("pending");
        p.retain(|_, v| v.at.elapsed() < Duration::from_secs(600));
        p.insert(
            st,
            Pending {
                verifier,
                nonce,
                redirect: safe_redirect(q.get("redirect")),
                redirect_uri,
                at: Instant::now(),
            },
        );
    }
    Ok(Redirect::to(url.as_str()).into_response())
}

/// Validate a JWT against the provider's JWKS.
pub(crate) async fn validate_jwt(
    cfg: &IdentityConfig,
    doc: &Value,
    token: &str,
    audiences: &[String],
) -> Result<Map<String, Value>, String> {
    use jsonwebtoken::{DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
    let header = decode_header(token).map_err(|e| format!("invalid token: {e}"))?;
    let jwks_uri = doc
        .get("jwks_uri")
        .and_then(Value::as_str)
        .ok_or("the discovery document has no jwks_uri")?;
    let set: JwkSet = http()
        .get(jwks_uri)
        .send()
        .await
        .map_err(|e| format!("fetching JWKS: {e}"))?
        .json()
        .await
        .map_err(|_| "jwks keys not found".to_string())?;
    let jwk = match &header.kid {
        Some(k) => set.find(k),
        None => set.keys.first(),
    }
    .ok_or("jwks keys not found")?;
    let key = DecodingKey::from_jwk(jwk).map_err(|e| format!("unusable JWKS key: {e}"))?;
    let mut v = Validation::new(header.alg);
    v.set_audience(audiences);
    // Entra's `common` tenant issues per-tenant issuers.
    let multi_tenant = cfg.provider == "entra" && cfg.config.tenant_id.as_deref() == Some("common");
    if !multi_tenant && let Some(i) = doc.get("issuer").and_then(Value::as_str) {
        v.set_issuer(&[i]);
    }
    decode::<Map<String, Value>>(token, &key, &v)
        .map(|d| d.claims)
        .map_err(|e| match e.kind() {
            jsonwebtoken::errors::ErrorKind::InvalidAudience => "invalid audience".into(),
            _ => format!("invalid token: {e}"),
        })
}

/// JWT bookkeeping claims that are not user attributes.
const TOKEN_CLAIMS: &[&str] = &[
    "iss",
    "aud",
    "exp",
    "iat",
    "nbf",
    "nonce",
    "at_hash",
    "c_hash",
    "sid",
    "auth_time",
    "jti",
    "azp",
    "typ",
    "session_state",
    "acr",
    "amr",
    "uti",
    "rh",
    "ver",
    "tid",
    "aio",
];

fn fail(msg: &str) -> Response {
    let enc: String = url::form_urlencoded::byte_serialize(msg.as_bytes()).collect();
    Redirect::to(&format!("/login?sso_error={enc}")).into_response()
}

async fn callback(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    match sign_in(&state, &q).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e.1, "single sign-on failed");
            fail(&e.1)
        }
    }
}

async fn sign_in(state: &AppState, q: &HashMap<String, String>) -> Result<Response, ApiErr> {
    if let Some(e) = q.get("error") {
        let d = q.get("error_description").cloned().unwrap_or_default();
        return Err(err(401, format!("{e} {d}").trim().to_string()));
    }
    let pending = q
        .get("state")
        .and_then(|s| PENDING.lock().expect("pending").remove(s))
        .filter(|p| p.at.elapsed() < Duration::from_secs(600))
        .ok_or_else(|| err(400, "sign-in expired or was not started here; try again"))?;
    let code = q.get("code").ok_or_else(|| err(400, "missing code"))?;
    let cfg = state.store.identity_config().await?;
    if !cfg.enabled {
        return Err(err(404, "Single sign-on is not enabled"));
    }
    let doc = discovery(&cfg).await?;
    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code.clone()),
        ("redirect_uri", pending.redirect_uri.clone()),
        ("client_id", cfg.config.client_id.clone()),
        ("code_verifier", pending.verifier.clone()),
    ];
    if let Some(s) = cfg.config.client_secret.as_ref().filter(|s| !s.is_empty()) {
        form.push(("client_secret", s.clone()));
    }
    let form_body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form.iter().map(|(k, v)| (*k, v.as_str())))
        .finish();
    let tokens: Value = http()
        .post(endpoint(&doc, "token_endpoint")?)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .map_err(|e| err(502, format!("token exchange failed: {e}")))?
        .json()
        .await
        .map_err(|e| err(502, format!("token exchange failed: {e}")))?;
    if let Some(e) = tokens.get("error").and_then(Value::as_str) {
        return Err(err(401, e.to_string()));
    }
    let id_token = tokens.get("id_token").and_then(Value::as_str);
    let access = tokens.get("access_token").and_then(Value::as_str);
    let (token, audiences) = if cfg.reads_access_token() {
        (
            access,
            vec![
                cfg.audience(),
                cfg.config.client_id.clone(),
                "account".into(),
            ],
        )
    } else {
        (id_token, vec![cfg.config.client_id.clone(), cfg.audience()])
    };
    let token = token.ok_or_else(|| err(502, "the provider returned no token"))?;
    let mut claims = validate_jwt(&cfg, &doc, token, &audiences)
        .await
        .map_err(|e| err(401, e))?;
    if let Some(n) = claims.get("nonce").and_then(Value::as_str)
        && n != pending.nonce
    {
        return Err(err(401, "invalid nonce"));
    }
    // Keycloak: merge the ID token's profile claims (email, name).
    if cfg.reads_access_token()
        && let Some(it) = id_token
        && let Ok(extra) =
            validate_jwt(&cfg, &doc, it, std::slice::from_ref(&cfg.config.client_id)).await
    {
        for (k, v) in extra {
            claims.entry(k).or_insert(v);
        }
    }
    let exp = claims.get("exp").and_then(Value::as_i64);
    let sub_field = cfg.config.user_id_field.as_deref().unwrap_or("sub");
    let sub = claims
        .get(sub_field)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| {
            err(
                401,
                format!("Claim \"{sub_field}\" is not present in the token"),
            )
        })?;
    let email = ["email", "preferred_username", "upn", "unique_name"]
        .iter()
        .find_map(|k| claims.get(*k).and_then(Value::as_str))
        .filter(|e| e.contains('@'))
        .map(str::to_lowercase)
        .ok_or_else(|| err(401, "the token carries no email"))?;
    let name = claims
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    for k in TOKEN_CLAIMS {
        claims.remove(*k);
    }
    let user_id = {
        let _w = state.store.write_lock.lock().await;
        let org = state.store.load_org().await?;
        let existing = org
            .users
            .iter()
            .find(|u| u.external_id.as_deref() == Some(&sub))
            .or_else(|| org.user_by_email(&email))
            .cloned();
        if cfg.scim_only() && existing.is_none() {
            return Err(err(403, "Provisioning is managed by SCIM"));
        }
        if let Some(u) = &existing
            && !u.active
        {
            return Err(err(403, "this account is deactivated"));
        }
        let signed_in = super::identity_sync::sign_in_user(
            state, &cfg, &org, existing, &sub, &email, &name, claims,
        )
        .await?;
        match signed_in {
            Some(id) => id,
            None => {
                drop(_w);
                notify_refused(state, &email).await;
                return Err(err(403, REFUSED));
            }
        }
    };
    reload(state).await;
    // The session lasts the longer of minSessionDuration and the token's lifetime.
    let min = cfg
        .config
        .min_session_duration
        .as_deref()
        .and_then(ogr_framework::configstore::identity::duration_minutes)
        .unwrap_or(30);
    let token_left = exp.map_or(0, |e| (e - chrono::Utc::now().timestamp()) / 60);
    let ttl = chrono::Duration::minutes(min.max(token_left));
    let session = uuid::Uuid::new_v4().to_string();
    state
        .store
        .create_user_session(&session, ttl, Some(&user_id))
        .await?;
    let _ = super::org::touch_login(state, &user_id).await;
    let mut resp = Redirect::to(&pending.redirect).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        super::session::session_cookie(&session, ttl.num_seconds()),
    );
    Ok(resp)
}

/// Record a refused sign-in (admins see it in the audit log), at most once an
/// hour per email.
async fn notify_refused(state: &AppState, email: &str) {
    static SEEN: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);
    {
        let mut s = SEEN.lock().expect("seen");
        if s.get(email)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3600))
        {
            return;
        }
        s.insert(email.to_string(), Instant::now());
    }
    audit(
        state,
        &Caller::default(),
        "user.sign_in_refused",
        "user",
        email,
        json!({ "email": email, "reason": REFUSED }),
    )
    .await;
}

// ============================================================ config API

const SECRET_KEYS: &[&str] = &[
    "clientSecret",
    "apiToken",
    "serviceAccountClientSecret",
    "serviceAccountJson",
];

fn config_json(cfg: &IdentityConfig, headers: &HeaderMap) -> Value {
    let mut c = serde_json::to_value(&cfg.config).unwrap_or(Value::Null);
    if let Some(o) = c.as_object_mut() {
        for k in SECRET_KEYS {
            if o.get(*k)
                .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()))
            {
                o.insert((*k).into(), json!(REDACTED));
            }
        }
    }
    json!({
        "enabled": cfg.enabled,
        "provider": cfg.provider,
        "config": c,
        "trusted_networks": cfg.trusted_networks,
        "default_role_id": cfg.default_role_id,
        "issuer": cfg.issuer(),
        "callback_url": callback_uri(cfg, headers),
        "scim": {
            "enabled": cfg.scim_enabled,
            "base_url": callback_uri(cfg, headers).replace("/api/session/oidc/callback", "/scim/v2"),
            "token_set": cfg.scim_token_hash.is_some(),
            "token_prefix": cfg.scim_token_prefix,
        },
        "updated_at": cfg.updated_at,
    })
}

async fn get_config(State(state): State<SharedState>, headers: HeaderMap) -> ApiResult {
    let cfg = state.store.identity_config().await?;
    ok(config_json(&cfg, &headers))
}

async fn put_config(
    State(state): State<SharedState>,
    caller: Caller,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let p = parse_object(&body)?;
    let cfg = {
        let _w = state.store.write_lock.lock().await;
        let old = state.store.identity_config().await?;
        let mut cfg = old.clone();
        if let Some(e) = bool_field(&p, "enabled") {
            cfg.enabled = e;
        }
        if let Some(pr) = opt_str(&p, "provider") {
            cfg.provider = pr;
        }
        match p.get("default_role_id") {
            None => {}
            Some(Value::Null) => cfg.default_role_id = None,
            Some(Value::String(r)) if r.is_empty() => cfg.default_role_id = None,
            Some(Value::String(r)) => {
                if state.governance.org().role(r).is_none() {
                    return Err(err(400, format!("role {r} not found")));
                }
                cfg.default_role_id = Some(r.clone());
            }
            Some(_) => return Err(err(400, "default_role_id must be a role id")),
        }
        if let Some(s) = p
            .get("scim_enabled")
            .or_else(|| p.get("scim").and_then(|s| s.get("enabled")))
            .and_then(Value::as_bool)
        {
            cfg.scim_enabled = s;
        }
        if let Some(t) = p.get("trusted_networks") {
            cfg.trusted_networks = t
                .as_array()
                .cloned()
                .ok_or_else(|| err(400, "trusted_networks must be an array"))?;
            for n in &cfg.trusted_networks {
                let cidr = n.get("cidr").and_then(Value::as_str).unwrap_or("");
                let ip = cidr.split('/').next().unwrap_or("");
                if ip.parse::<std::net::IpAddr>().is_err() {
                    return Err(err(
                        400,
                        format!("trusted network {cidr} must be an IP or CIDR"),
                    ));
                }
            }
        }
        if let Some(c) = p.get("config") {
            let mut c = c.clone();
            // Secrets sent back redacted keep their stored value.
            let prev = serde_json::to_value(&old.config).unwrap_or(Value::Null);
            if let Some(o) = c.as_object_mut() {
                for k in SECRET_KEYS {
                    if o.get(*k).and_then(Value::as_str) == Some(REDACTED) {
                        match prev.get(*k) {
                            Some(v) => o.insert((*k).into(), v.clone()),
                            None => o.remove(*k),
                        };
                    }
                }
            }
            cfg.config = serde_json::from_value(c).map_err(|e| err(400, e.to_string()))?;
        }
        cfg.validate().map_err(|e| err(400, e))?;
        cfg.updated_at = now();
        state.store.put_identity_config(&cfg).await?;
        cfg
    };
    audit(
        &state,
        &caller,
        "identity.config_updated",
        "identity",
        &cfg.provider,
        Value::Null,
    )
    .await;
    ok(json!({ "message": "Identity provider saved", "identity": config_json(&cfg, &headers) }))
}

/// Check the provider: discovery and the JWKS load.
async fn verify(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let mut cfg = state.store.identity_config().await?;
    if !body.is_empty() {
        let p = parse_object(&body)?;
        if let Some(pr) = opt_str(&p, "provider") {
            cfg.provider = pr;
        }
        if let Some(c) = p.get("config") {
            let mut c = c.clone();
            let prev = serde_json::to_value(&cfg.config).unwrap_or(Value::Null);
            if let Some(o) = c.as_object_mut() {
                for k in SECRET_KEYS {
                    if o.get(*k).and_then(Value::as_str) == Some(REDACTED)
                        && let Some(v) = prev.get(*k)
                    {
                        o.insert((*k).into(), v.clone());
                    }
                }
            }
            cfg.config = serde_json::from_value(c).map_err(|e| err(400, e.to_string()))?;
        }
    }
    cfg.enabled = true;
    cfg.validate().map_err(|e| err(400, e))?;
    let doc = discovery(&cfg).await?;
    let jwks_uri = endpoint(&doc, "jwks_uri")?;
    let jwks: Value = http()
        .get(&jwks_uri)
        .send()
        .await
        .map_err(|e| err(502, format!("fetching JWKS: {e}")))?
        .json()
        .await
        .map_err(|_| err(502, "jwks keys not found"))?;
    let keys = jwks
        .get("keys")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if keys == 0 {
        return Err(err(502, "jwks keys not found"));
    }
    ok(json!({
        "ok": true,
        "issuer": doc.get("issuer"),
        "authorization_endpoint": doc.get("authorization_endpoint"),
        "token_endpoint": doc.get("token_endpoint"),
        "userinfo_endpoint": doc.get("userinfo_endpoint"),
        "jwks_uri": jwks_uri,
        "jwks_keys": keys,
    }))
}
