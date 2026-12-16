//! Organization, RBAC, view-as, API keys, access profiles and data access
//! scopes, end to end through the router and auth middleware.

use super::*;

const ADMIN: &str = "admin";
const PW: &str = "s3cret-pw";

fn basic() -> String {
    format!(
        "Basic {}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("{ADMIN}:{PW}")
        )
    )
}

async fn as_admin(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let b = basic();
    let (s, v, _) = call_h(app, method, uri, body, &[("authorization", &b)]).await;
    (s, v)
}

async fn with_token(
    app: &Router,
    token: &str,
    method: &str,
    uri: &str,
    body: Value,
    extra: &[(&str, &str)],
) -> (StatusCode, Value) {
    let bearer = format!("Bearer {token}");
    let mut h = vec![("authorization", bearer.as_str())];
    h.extend_from_slice(extra);
    let (s, v, _) = call_h(app, method, uri, body, &h).await;
    (s, v)
}

async fn login(app: &Router, email: &str, password: &str) -> String {
    let (s, v) = call(
        app,
        "POST",
        "/api/session/login",
        json!({"username": email, "password": password}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "login {email}: {v}");
    v["token"].as_str().expect("token").to_string()
}

async fn auth_app() -> Router {
    app_with(Some(json!({
        "auth_config": {"admin_username": ADMIN, "admin_password": PW, "is_enabled": true}
    })))
    .await
    .0
}

async fn create_user(app: &Router, body: Value) -> String {
    let (s, v) = as_admin(app, "POST", "/api/governance/users", body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["user"]["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn system_roles_users_and_rbac() {
    let app = auth_app().await;
    let (s, v) = as_admin(&app, "GET", "/api/governance/rbac/roles", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    let names: Vec<&str> = v["roles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    for n in ["Admin", "Developer", "Viewer"] {
        assert!(names.contains(&n), "{names:?}");
    }
    let (s, _) = as_admin(&app, "DELETE", "/api/governance/rbac/roles/1", Value::Null).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "system roles stay");

    let viewer = create_user(
        &app,
        json!({"email": "Vera@Example.com", "name": "Vera", "role_id": "3", "password": "viewer-pw-1"}),
    )
    .await;
    let (s, _) = as_admin(
        &app,
        "POST",
        "/api/governance/users",
        json!({"email": "vera@example.com"}),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "emails are unique, case-insensitively"
    );

    let tok = login(&app, "vera@example.com", "viewer-pw-1").await;
    let (s, v) = with_token(
        &app,
        &tok,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["user"]["id"], viewer.as_str());
    assert_eq!(v["user"]["role"]["name"], "Viewer");
    let (s, _) = with_token(&app, &tok, "GET", "/api/governance/teams", Value::Null, &[]).await;
    assert_eq!(s, StatusCode::OK, "viewers read");
    let (s, v) = with_token(
        &app,
        &tok,
        "POST",
        "/api/governance/teams",
        json!({"name": "nope"}),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["message"], "Missing permission: Teams Create");
    let (s, v) = with_token(
        &app,
        &tok,
        "GET",
        "/api/governance/users/me/permissions",
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["permissions"].is_object() || v["permissions"].is_array());

    // A user without a role cannot sign in.
    create_user(
        &app,
        json!({"email": "norole@example.com", "password": "norole-pw-1"}),
    )
    .await;
    let (s, _) = call(
        &app,
        "POST",
        "/api/session/login",
        json!({"username": "norole@example.com", "password": "norole-pw-1"}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Custom role: give Viewer-like rights plus Teams Create.
    let (s, v) = as_admin(
        &app,
        "POST",
        "/api/governance/rbac/roles",
        json!({"name": "TeamMaker", "permissions": [
            {"resource": "Teams", "operation": "View"},
            {"resource": "Teams", "operation": "Create"}
        ]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let role = v["role"]["id"].as_str().unwrap().to_string();
    let (s, _) = as_admin(
        &app,
        "PUT",
        &format!("/api/governance/users/{viewer}/role"),
        json!({"role_id": role}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = with_token(
        &app,
        &tok,
        "POST",
        "/api/governance/teams",
        json!({"name": "Made by Vera"}),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _) = as_admin(
        &app,
        "DELETE",
        &format!("/api/governance/rbac/roles/{role}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "role still assigned");

    // Deactivated users lose their sessions.
    let (s, _) = as_admin(
        &app,
        "PUT",
        &format!("/api/governance/users/{viewer}"),
        json!({"active": false}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = with_token(&app, &tok, "GET", "/api/governance/teams", Value::Null, &[]).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn business_units_memberships_and_customers() {
    let app = auth_app().await;
    let (_, v) = as_admin(
        &app,
        "POST",
        "/api/governance/customers",
        json!({"name": "Acme"}),
    )
    .await;
    let acme = v["customer"]["id"].as_str().unwrap().to_string();
    let (s, v) = as_admin(
        &app,
        "POST",
        "/api/governance/business-units",
        json!({"name": "Research", "customer_ids": [acme]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let bu = v["business_unit"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["business_unit"]["customers"][0]["name"], "Acme");
    let (_, v) = as_admin(&app, "POST", "/api/governance/teams", json!({"name": "ML"})).await;
    let team = v["team"]["id"].as_str().unwrap().to_string();

    let u = create_user(
        &app,
        json!({"email": "ann@example.com", "role_id": "2", "team_ids": [team]}),
    )
    .await;
    let (s, _) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/business-units/{bu}/users"),
        json!({"user_id": u}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/business-units/{bu}/users"),
        json!({"user_id": u}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{u}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["user"]["teams"][0]["name"], "ML");
    assert_eq!(v["user"]["business_units"][0]["name"], "Research");
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{u}/customers"),
        Value::Null,
    )
    .await;
    assert_eq!(v["customers"][0]["name"], "Acme");
    assert_eq!(v["customers"][0]["via"][0]["kind"], "business_unit");

    // A second customer through the team.
    let (_, v) = as_admin(
        &app,
        "POST",
        "/api/governance/customers",
        json!({"name": "Globex"}),
    )
    .await;
    let globex = v["customer"]["id"].as_str().unwrap().to_string();
    let (s, _) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/teams/{team}/customers"),
        json!({"customer_id": globex}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{u}/customers"),
        Value::Null,
    )
    .await;
    assert_eq!(v["customers"].as_array().unwrap().len(), 2);

    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users?business_unit_id={bu}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["total_count"], 1);

    // Deleting the business unit drops the membership.
    let (s, _) = as_admin(
        &app,
        "DELETE",
        &format!("/api/governance/business-units/{bu}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{u}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["user"]["business_units"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn view_as_and_api_keys() {
    let app = auth_app().await;
    let dev = create_user(
        &app,
        json!({"email": "dev@example.com", "role_id": "2", "password": "dev-pw-123"}),
    )
    .await;
    let admin_user = create_user(
        &app,
        json!({"email": "boss@example.com", "role_id": "1", "password": "boss-pw-123"}),
    )
    .await;
    let boss = login(&app, "boss@example.com", "boss-pw-123").await;

    let (s, v) = with_token(
        &app,
        &boss,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[("x-ogr-view-as", &dev)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["user"]["id"], dev.as_str());
    assert_eq!(v["viewing_as"], true);
    let (s, v) = with_token(
        &app,
        &boss,
        "POST",
        "/api/governance/teams",
        json!({"name": "x"}),
        &[("x-bifrost-view-as", &dev)],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, _) = with_token(
        &app,
        &boss,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[("x-ogr-view-as", "nobody")],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = with_token(
        &app,
        &boss,
        "POST",
        "/api/governance/users/view-as",
        json!({"user_id": dev}),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, v) = as_admin(
        &app,
        "GET",
        "/api/governance/audit-logs?action=user.view_as_started",
        Value::Null,
    )
    .await;
    assert_eq!(v["total_count"], 1);
    assert_eq!(v["audit_logs"][0]["actor_id"], admin_user.as_str());

    // A developer cannot view as anyone.
    let devtok = login(&app, "dev@example.com", "dev-pw-123").await;
    let (s, _) = with_token(
        &app,
        &devtok,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[("x-ogr-view-as", &admin_user)],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Personal API keys act as their user, and cannot view as.
    let (s, v) = with_token(
        &app,
        &boss,
        "POST",
        "/api/governance/api-keys",
        json!({"name": "ci"}),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let key = v["api_key"]["value"].as_str().unwrap().to_string();
    assert!(key.starts_with("ogr-ak-"));
    let (s, v) = with_token(
        &app,
        &key,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["user"]["id"], admin_user.as_str());
    let (s, _) = with_token(
        &app,
        &key,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[("x-ogr-view-as", &dev)],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (_, v) = with_token(
        &app,
        &boss,
        "GET",
        "/api/governance/api-keys",
        Value::Null,
        &[],
    )
    .await;
    let id = v["api_keys"][0]["id"].as_str().unwrap().to_string();
    assert!(v["api_keys"][0].get("key_hash").is_none());
    let (s, _) = with_token(
        &app,
        &boss,
        "DELETE",
        &format!("/api/governance/api-keys/{id}"),
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = with_token(
        &app,
        &key,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn access_profiles_users_entities_and_roles() {
    let app = auth_app().await;
    let (s, v) = as_admin(
        &app,
        "POST",
        "/api/governance/access-profiles",
        json!({
            "name": "Standard",
            "provider_configs": [{"provider_name": "openai", "allowed_models": ["gpt-4o-mini"]}],
            "budgets": [{"max_limit": 10.0, "reset_duration": "1M"}],
            "rate_limit": {"request_max_limit": 100, "request_reset_duration": "1h"}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let prof = v["access_profile"]["id"].as_str().unwrap().to_string();
    let (s, _) = as_admin(
        &app,
        "POST",
        "/api/governance/access-profiles",
        json!({"name": "Bad", "budgets": [{"max_limit": 1.0, "reset_duration": "7x"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Assigning a profile issues the user a key governed by it.
    let u = create_user(&app, json!({"email": "pat@example.com", "role_id": "2"})).await;
    let (s, v) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/users/{u}/access-profiles"),
        json!({"access_profile_id": prof}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let copy = v["access_profiles"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(
        v["access_profiles"][0]["budget_lines"][0]["max_limit"],
        10.0
    );
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{u}/virtual-keys"),
        Value::Null,
    )
    .await;
    assert_eq!(v["count"], 1, "{v}");
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{u}/limits"),
        Value::Null,
    )
    .await;
    assert_eq!(v["profiles"][0]["budgets"][0]["remaining_usd"], 10.0);

    // Propagate: dry run lists the user; a real run reports applied.
    let (s, v) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/access-profiles/{prof}/propagate"),
        json!({"fields": ["budgets"], "dry_run": true}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["affected_users"], 1);
    assert_eq!(v["applied"], false);

    // The template cannot be deleted while held.
    let (s, _) = as_admin(
        &app,
        "DELETE",
        &format!("/api/governance/access-profiles/{prof}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Removing the last profile reclaims the user's key.
    let (s, v) = as_admin(
        &app,
        "DELETE",
        &format!("/api/governance/users/{u}/access-profiles/{copy}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["deleted_vk_count"], 1);

    // Roles grant profiles; a role-sourced copy cannot be removed by hand.
    let (s, v) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/access-profiles/{prof}/roles"),
        json!({"role_ids": ["2"], "apply_to_existing": true}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["users_applied"], 1);
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{u}/access-profiles"),
        Value::Null,
    )
    .await;
    assert_eq!(v["access_profiles"][0]["source"], "role");
    let rc = v["access_profiles"][0]["id"].as_str().unwrap().to_string();
    let (s, _) = as_admin(
        &app,
        "DELETE",
        &format!("/api/governance/users/{u}/access-profiles/{rc}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, v) = as_admin(
        &app,
        "DELETE",
        &format!("/api/governance/access-profiles/{prof}/roles/2"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{u}/access-profiles"),
        Value::Null,
    )
    .await;
    assert_eq!(v["access_profiles"].as_array().unwrap().len(), 0);

    // Entities: legacy limits block attaching; migrate moves them.
    let (_, v) = as_admin(
        &app,
        "POST",
        "/api/governance/teams",
        json!({"name": "Core", "budgets": [{"max_limit": 50.0, "reset_duration": "1M"}]}),
    )
    .await;
    let team = v["team"]["id"].as_str().unwrap().to_string();
    let (s, v) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/teams/{team}/access-profile"),
        json!({"access_profile_id": prof}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("entity_has_legacy_limits")
    );
    let (s, v) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/teams/{team}/access-profile/migrate"),
        json!({"dry_run": true}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["plan"]["budgets"][0]["max_limit"], 50.0);
    let (s, v) = as_admin(
        &app,
        "POST",
        &format!("/api/governance/teams/{team}/access-profile/migrate"),
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/teams/{team}/access-profile"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["access_profile"]["name"], "Core limits");
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/teams/{team}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        v["team"]["budgets"].as_array().map_or(0, Vec::len),
        0,
        "{v}"
    );
    let (s, _) = as_admin(
        &app,
        "DELETE",
        &format!("/api/governance/teams/{team}/access-profile"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn data_access_scopes_filter_lists() {
    let app = auth_app().await;
    let (_, v) = as_admin(&app, "POST", "/api/governance/teams", json!({"name": "A"})).await;
    let ta = v["team"]["id"].as_str().unwrap().to_string();
    let (_, v) = as_admin(&app, "POST", "/api/governance/teams", json!({"name": "B"})).await;
    let tb = v["team"]["id"].as_str().unwrap().to_string();
    let (_, v) = as_admin(
        &app,
        "POST",
        "/api/governance/rbac/roles",
        json!({"name": "Lead", "dac": "team-data", "permissions": [
            {"resource": "Users", "operation": "View"},
            {"resource": "Teams", "operation": "View"}
        ]}),
    )
    .await;
    let lead_role = v["role"]["id"].as_str().unwrap().to_string();
    create_user(
        &app,
        json!({"email": "lead@example.com", "role_id": lead_role, "team_ids": [ta], "password": "lead-pw-123"}),
    )
    .await;
    create_user(
        &app,
        json!({"email": "mate@example.com", "role_id": "3", "team_ids": [ta]}),
    )
    .await;
    let other = create_user(
        &app,
        json!({"email": "other@example.com", "role_id": "3", "team_ids": [tb]}),
    )
    .await;
    let tok = login(&app, "lead@example.com", "lead-pw-123").await;
    let (_, v) = with_token(&app, &tok, "GET", "/api/governance/users", Value::Null, &[]).await;
    let emails: Vec<&str> = v["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["email"].as_str().unwrap())
        .collect();
    assert_eq!(emails.len(), 2, "{emails:?}");
    assert!(!emails.contains(&"other@example.com"));
    let (s, _) = with_token(
        &app,
        &tok,
        "GET",
        &format!("/api/governance/users/{other}"),
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "out of scope looks absent");
    let (_, v) = with_token(&app, &tok, "GET", "/api/governance/teams", Value::Null, &[]).await;
    let teams: Vec<&str> = v["teams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(teams, ["A"], "{v}");
}

// ======================================================= identity sync

mod idp {
    //! A minimal OIDC provider: discovery, an HS256 JWKS and a token endpoint
    //! returning whatever claims the test set.
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::State,
        routing::{get, post},
    };
    use base64::Engine as _;
    use serde_json::{Value, json};

    pub const SECRET: &[u8] = b"test-idp-secret-0123456789abcdef";

    #[derive(Clone, Default)]
    pub struct Idp {
        pub base: String,
        pub claims: Arc<Mutex<Value>>,
    }

    pub async fn start() -> Idp {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let idp = Idp {
            base: base.clone(),
            claims: Default::default(),
        };
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(|State(i): State<Idp>| async move {
                    Json(json!({
                        "issuer": i.base,
                        "authorization_endpoint": format!("{}/authorize", i.base),
                        "token_endpoint": format!("{}/token", i.base),
                        "jwks_uri": format!("{}/jwks", i.base),
                    }))
                }),
            )
            .route(
                "/jwks",
                get(|| async {
                    let k = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(SECRET);
                    Json(json!({"keys": [{"kty": "oct", "kid": "k1", "alg": "HS256", "k": k}]}))
                }),
            )
            .route(
                "/token",
                post(|State(i): State<Idp>| async move {
                    let claims = i.claims.lock().unwrap().clone();
                    let mut h = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
                    h.kid = Some("k1".into());
                    let t = jsonwebtoken::encode(
                        &h,
                        &claims,
                        &jsonwebtoken::EncodingKey::from_secret(SECRET),
                    )
                    .unwrap();
                    Json(json!({"id_token": t, "access_token": "x", "token_type": "Bearer"}))
                }),
            )
            .with_state(idp.clone());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        idp
    }
}

/// Start an SSO sign-in and finish it with `claims`; returns the callback's
/// status, Location and Set-Cookie.
async fn sso(
    app: &Router,
    idp: &idp::Idp,
    mut claims: Value,
) -> (StatusCode, String, Option<String>) {
    let (s, _, h) = call_h(
        app,
        "GET",
        "/api/session/oidc/login?redirect=/workspace",
        Value::Null,
        &[],
    )
    .await;
    assert!(s.is_redirection(), "login: {s}");
    let loc = url::Url::parse(h["location"].to_str().unwrap()).unwrap();
    let q: std::collections::HashMap<_, _> = loc.query_pairs().into_owned().collect();
    assert_eq!(q["code_challenge_method"], "S256");
    claims["nonce"] = json!(q["nonce"]);
    claims["iss"] = json!(idp.base);
    if claims.get("aud").is_none() {
        claims["aud"] = json!("ogr-client");
    }
    claims["exp"] = json!(chrono::Utc::now().timestamp() + 3600);
    *idp.claims.lock().unwrap() = claims;
    let (s, _, h) = call_h(
        app,
        "GET",
        &format!("/api/session/oidc/callback?code=c&state={}", q["state"]),
        Value::Null,
        &[],
    )
    .await;
    let cookie = h
        .get("set-cookie")
        .map(|c| c.to_str().unwrap().split(';').next().unwrap().to_string());
    (s, h["location"].to_str().unwrap().to_string(), cookie)
}

#[tokio::test]
async fn oidc_sign_in_provisions_and_maps() {
    let app = auth_app().await;
    let idp = idp::start().await;
    let (s, v) = as_admin(
        &app,
        "PUT",
        "/api/governance/identity",
        json!({"enabled": true, "provider": "generic", "config": {
            "clientId": "ogr-client", "clientSecret": "shh", "issuerUrl": idp.base,
            "attributeRoleMappings": [
                {"attribute": "groups", "value": "devs", "role": "Developer"},
                {"attribute": "groups", "value": "admins", "role": "Admin"}
            ],
            "attributeTeamMappings": [{"attribute": "groups", "value": "team-${*}", "team": "${*}"}]
        }}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["identity"]["config"]["clientSecret"], "<redacted>");
    let (_, v) = call(&app, "GET", "/api/session/oidc/status", Value::Null).await;
    assert_eq!(v["enabled"], true);

    let (s, loc, cookie) = sso(
        &app,
        &idp,
        json!({"sub": "u-1", "email": "Sso@Example.com", "name": "Sso User", "groups": ["devs", "team-Alpha"]}),
    )
    .await;
    assert!(s.is_redirection());
    assert_eq!(loc, "/workspace");
    let cookie = cookie.expect("session cookie");
    let (s, v, _) = call_h(
        &app,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["user"]["email"], "sso@example.com");
    assert_eq!(v["user"]["role"]["name"], "Developer");
    assert_eq!(v["user"]["teams"][0]["name"], "Alpha");
    assert_eq!(v["user"]["teams"][0]["source"], "claims");

    // Highest permission count wins; a group leaving removes the team.
    let (_, _, cookie) = sso(
        &app,
        &idp,
        json!({"sub": "u-1", "email": "sso@example.com", "groups": ["devs", "admins"]}),
    )
    .await;
    let (_, v, _) = call_h(
        &app,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[("cookie", &cookie.unwrap())],
    )
    .await;
    assert_eq!(v["user"]["role"]["name"], "Admin");
    assert_eq!(v["user"]["teams"].as_array().unwrap().len(), 0);

    // No matching role: refused and not created.
    let (s, loc, cookie) = sso(
        &app,
        &idp,
        json!({"sub": "u-2", "email": "out@example.com", "groups": ["sales"]}),
    )
    .await;
    assert!(s.is_redirection());
    assert!(loc.starts_with("/login?sso_error=Access"), "{loc}");
    assert!(cookie.is_none());
    let (_, v) = as_admin(
        &app,
        "GET",
        "/api/governance/users?search=out@",
        Value::Null,
    )
    .await;
    assert_eq!(v["total_count"], 0);
    let (_, v) = as_admin(
        &app,
        "GET",
        "/api/governance/audit-logs?action=user.sign_in_refused",
        Value::Null,
    )
    .await;
    assert_eq!(v["total_count"], 1);

    // A token for another audience is refused.
    let (_, loc, cookie) = sso(
        &app,
        &idp,
        json!({"sub": "u-3", "email": "x@example.com", "groups": ["devs"], "aud": "other"}),
    )
    .await;
    assert!(
        loc.contains("invalid%20audience") || loc.contains("invalid+audience"),
        "{loc}"
    );
    assert!(cookie.is_none());
    // A forged state is refused.
    let (s, _, h) = call_h(
        &app,
        "GET",
        "/api/session/oidc/callback?code=c&state=forged",
        Value::Null,
        &[],
    )
    .await;
    assert!(s.is_redirection());
    assert!(h["location"].to_str().unwrap().contains("sso_error"));
}

#[tokio::test]
async fn scim_users_groups_and_reconcile() {
    let app = auth_app().await;
    let (s, v) = as_admin(
        &app,
        "PUT",
        "/api/governance/identity",
        json!({"scim_enabled": true, "provider": "okta", "config": {
            "attributeRoleMappings": [{"attribute": "department", "value": "Eng", "role": "Developer"}],
            "attributeTeamMappings": [{"attribute": "displayName", "value": "Platform", "team": "Platform", "attributeType": "group"}],
            "attributeBusinessUnitMappings": [{"attribute": "division", "value": "*", "businessUnit": "*"}]
        }}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, _, _) = call_h(&app, "GET", "/scim/v2/Users", Value::Null, &[]).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (_, v) = as_admin(
        &app,
        "POST",
        "/api/governance/identity/scim-token",
        Value::Null,
    )
    .await;
    let token = format!("Bearer {}", v["token"].as_str().unwrap());
    let scim = |m: &'static str, u: String, b: Value| {
        let app = app.clone();
        let token = token.clone();
        async move {
            let (s, v, _) = call_h(&app, m, &u, b, &[("authorization", &token)]).await;
            (s, v)
        }
    };
    let (s, v) = scim("GET", "/scim/v2/ServiceProviderConfig".into(), Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["patch"]["supported"], true);

    let (s, v) = scim(
        "POST",
        "/scim/v2/Users".into(),
        json!({
            "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"],
            "userName": "jane@example.com",
            "name": {"givenName": "Jane", "familyName": "Doe"},
            "emails": [{"value": "jane@example.com", "primary": true}],
            "active": true,
            "externalId": "okta-1",
            "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User": {"department": "Eng", "division": "Research"}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let (_, v) = scim(
        "GET",
        "/scim/v2/Users?filter=userName%20eq%20%22jane@example.com%22".into(),
        Value::Null,
    )
    .await;
    assert_eq!(v["totalResults"], 1);
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["user"]["role"]["name"], "Developer");
    assert_eq!(v["user"]["name"], "Jane Doe");
    assert_eq!(v["user"]["business_units"][0]["name"], "Research");

    // Groups map to teams.
    let (s, v) = scim(
        "POST",
        "/scim/v2/Groups".into(),
        json!({"displayName": "Platform", "members": [{"value": id}]}),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let gid = v["id"].as_str().unwrap().to_string();
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["user"]["teams"][0]["name"], "Platform");

    // Deactivate, then reactivate: memberships come back.
    let patch = |active: bool| {
        json!({"schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
               "Operations": [{"op": "replace", "value": {"active": active}}]})
    };
    let (s, v) = scim("PATCH", format!("/scim/v2/Users/{id}"), patch(false)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["active"], false);
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["user"]["teams"].as_array().unwrap().len(), 0);
    assert!(v["user"]["role"].is_null());
    scim("PATCH", format!("/scim/v2/Users/{id}"), patch(true)).await;
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["user"]["role"]["name"], "Developer");
    assert_eq!(v["user"]["teams"][0]["name"], "Platform");

    // Removing the member drops the team.
    let (s, _) = scim(
        "PATCH",
        format!("/scim/v2/Groups/{gid}"),
        json!({"Operations": [{"op": "remove", "path": format!("members[value eq \"{id}\"]")}]}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["user"]["teams"].as_array().unwrap().len(), 0);

    // Rules change: preview, then reconcile.
    let (_, v) = as_admin(
        &app,
        "PUT",
        "/api/governance/identity",
        json!({"config": {"attributeRoleMappings": [{"attribute": "department", "value": "Eng", "role": "Viewer"}]}}),
    )
    .await;
    assert_eq!(
        v["identity"]["config"]["attributeRoleMappings"][0]["role"],
        "Viewer"
    );
    let (_, v) = as_admin(&app, "POST", "/api/governance/identity/preview", json!({})).await;
    assert_eq!(v["users_changing"], 1, "{v}");
    assert_eq!(v["sample"][0]["role_before"], "Developer");
    assert_eq!(v["sample"][0]["role_after"], "Viewer");
    let (_, v) = as_admin(
        &app,
        "POST",
        "/api/governance/identity/reconcile",
        json!({}),
    )
    .await;
    assert_eq!(v["users_changed"], 1, "{v}");
    let (_, v) = as_admin(
        &app,
        "GET",
        &format!("/api/governance/users/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["user"]["role"]["name"], "Viewer");

    let (s, _) = scim("DELETE", format!("/scim/v2/Users/{id}"), Value::Null).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = scim("GET", format!("/scim/v2/Users/{id}"), Value::Null).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

// ======================================================= data access, SSO

async fn admin_app() -> (Router, crate::state::SharedState) {
    app_with(Some(json!({
        "auth_config": {"admin_username": ADMIN, "admin_password": PW, "is_enabled": true}
    })))
    .await
}

#[tokio::test]
async fn scoped_role_sees_its_team_only() {
    let (app, _state) = admin_app().await;
    let (s, v) = as_admin(
        &app,
        "POST",
        "/api/governance/rbac/roles",
        json!({"name": "TeamOnly", "dac": "team-data", "permissions": [{"resource": "Teams", "operation": "View"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let role = v["role"]["id"].as_str().unwrap().to_string();
    let (_, v) = as_admin(&app, "POST", "/api/governance/teams", json!({"name": "A"})).await;
    let a = v["team"]["id"].as_str().unwrap().to_string();
    as_admin(&app, "POST", "/api/governance/teams", json!({"name": "B"})).await;
    create_user(&app, json!({"email": "lead@example.com", "role_id": role, "team_ids": [a], "password": "lead-pw-123"})).await;
    let tok = login(&app, "lead@example.com", "lead-pw-123").await;
    let (_, v) = with_token(&app, &tok, "GET", "/api/governance/teams", Value::Null, &[]).await;
    assert_eq!(
        v["teams"].as_array().unwrap().len(),
        1,
        "team scope applies"
    );
}

#[tokio::test]
async fn sso_falls_back_to_the_default_role() {
    let (app, _state) = admin_app().await;
    let idp = idp::start().await;
    let base = json!({"enabled": true, "provider": "generic",
        "config": {"clientId": "ogr-client", "clientSecret": "shh", "issuerUrl": idp.base}});
    let (s, v) = as_admin(&app, "PUT", "/api/governance/identity", base.clone()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // No default role: unknown users are refused.
    let (_, loc, cookie) = sso(
        &app,
        &idp,
        json!({"sub": "n-1", "email": "new@example.com"}),
    )
    .await;
    assert!(loc.starts_with("/login?sso_error=Access"), "{loc}");
    assert!(cookie.is_none());
    // An admin-added user signs in with their role.
    create_user(&app, json!({"email": "known@example.com", "role_id": "1"})).await;
    let (_, _, cookie) = sso(
        &app,
        &idp,
        json!({"sub": "k-1", "email": "known@example.com"}),
    )
    .await;
    let (_, v, _) = call_h(
        &app,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[("cookie", &cookie.unwrap())],
    )
    .await;
    assert_eq!(v["user"]["role"]["name"], "Admin");
    // With a default role, new users are created with it.
    let (s, v) = as_admin(
        &app,
        "PUT",
        "/api/governance/identity",
        json!({"default_role_id": "3"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["identity"]["default_role_id"], "3");
    let (_, _, cookie) = sso(
        &app,
        &idp,
        json!({"sub": "n-1", "email": "new@example.com", "groups": ["x"]}),
    )
    .await;
    let (_, v, _) = call_h(
        &app,
        "GET",
        "/api/governance/users/me",
        Value::Null,
        &[("cookie", &cookie.unwrap())],
    )
    .await;
    assert_eq!(v["user"]["role"]["name"], "Viewer");
    assert_eq!(v["user"]["teams"].as_array().unwrap().len(), 0);
}

#[path = "projects_api_tests.rs"]
mod projects_api_tests;

#[tokio::test]
async fn adaptive_routing_api() {
    use ogr_core::FailureClass;
    let (app, state) = app_with(Some(json!({
        "auth_config": {"admin_username": ADMIN, "admin_password": PW, "is_enabled": true}
    })))
    .await;
    let (s, v) = as_admin(&app, "GET", "/api/adaptive-routing/config", Value::Null).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["direction_selection_enabled"], true);
    assert_eq!(v["reroute_target"], "pool");
    assert_eq!(v["history_retention_days"], 7);
    // PUT replaces every setting: numbers are required.
    let (s, _) = as_admin(
        &app,
        "PUT",
        "/api/adaptive-routing/config",
        json!({"reroute_failed_directions": true}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let mut cfg = v.clone();
    cfg["reroute_failed_directions"] = json!(true);
    cfg["reroute_target"] = json!("fallbacks");
    let (s, v) = as_admin(&app, "PUT", "/api/adaptive-routing/config", cfg).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["reroute_target"], "fallbacks");
    assert!(state.adaptive.settings().reroute_failed_directions);
    let (_, v) = as_admin(&app, "GET", "/api/adaptive-routing/config", Value::Null).await;
    assert_eq!(v["reroute_failed_directions"], true);

    // Held keys: list, release one model, release all.
    state.adaptive.hold(
        "openai",
        "k1",
        "prod-1",
        "gpt-4o",
        FailureClass::RateLimit,
        "slow down",
        None,
    );
    state.adaptive.hold(
        "openai",
        "k1",
        "prod-1",
        "o3",
        FailureClass::RateLimit,
        "slow down",
        None,
    );
    state.adaptive.hold(
        "azure",
        "a1",
        "eu-1",
        "gpt-4o",
        FailureClass::Credential,
        "bad key",
        None,
    );
    let (_, v) = as_admin(&app, "GET", "/api/adaptive-routing/holds", Value::Null).await;
    assert_eq!(v["holds"].as_array().unwrap().len(), 3);
    let (s, v) = as_admin(
        &app,
        "POST",
        "/api/adaptive-routing/conditions/clear",
        json!({"provider": "openai", "key_id": "k1", "model": "o3"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["released"], 1);
    let (s, _) = as_admin(
        &app,
        "POST",
        "/api/adaptive-routing/conditions/clear",
        json!({"key_id": "k1"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    state.adaptive.tick(&state.engine.providers());
    let (_, v) = as_admin(&app, "GET", "/api/adaptive-routing/state", Value::Null).await;
    assert_eq!(v["holds"].as_array().unwrap().len(), 2, "{v}");
    let (_, v) = as_admin(&app, "GET", "/api/adaptive-routing/incidents", Value::Null).await;
    assert_eq!(v["window_total"], 2, "{v}");
    assert_eq!(
        v["incidents"][0]["status"], "needs_attention",
        "a rejected key needs attention first"
    );
    let id = v["incidents"][0]["id"].as_str().unwrap().to_string();
    let (s, v) = as_admin(
        &app,
        "GET",
        &format!("/api/adaptive-routing/incidents/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["hold"]["key_id"], "a1");
    assert!(
        v["settings"]["reroute_failed_directions"]
            .as_bool()
            .unwrap()
    );
    let (s, _) = as_admin(
        &app,
        "GET",
        "/api/adaptive-routing/incidents/nope",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, v) = as_admin(
        &app,
        "GET",
        "/api/adaptive-routing/dashboard?buckets=12",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["figures"]["incidents"].as_u64().unwrap() >= 2);
    let (s, _) = as_admin(&app, "GET", "/api/adaptive-routing/score", Value::Null).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, v) = as_admin(
        &app,
        "POST",
        "/api/adaptive-routing/conditions/clear",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["released"], 2);
}

// Bifrost #10739: scoped managers only see registrations their role can reach.
#[tokio::test]
async fn bifrost_agent_registration_scope() {
    let (app, state) = app_with(Some(
        json!({"auth_config":{"admin_username":ADMIN,"admin_password":PW,"is_enabled":true}}),
    ))
    .await;
    let (_, role) = as_admin(&app,"POST","/api/governance/rbac/roles",json!({
        "name":"Agent viewer","dac":"own-data","permissions":[{"resource":"AgentGateway","operation":"View"}]
    })).await;
    create_user(
        &app,
        json!({"email":"agent@example.com","role_id":role["role"]["id"],"password":"viewer-123"}),
    )
    .await;
    let token = login(&app, "agent@example.com", "viewer-123").await;
    let gw = crate::handlers::agents::gateway(&state).await.unwrap();
    for (name, public) in [("shared", true), ("private", false)] {
        let req: ogr_a2a::CreateRequest = serde_json::from_value(json!({
            "name":name,"agent_card_url":"https://agent.example.com/card","allow_by_default":public
        }))
        .unwrap();
        gw.store()
            .insert(&req.into_registration().unwrap())
            .await
            .unwrap();
    }
    let (s, v) = with_token(&app, &token, "GET", "/api/agents", Value::Null, &[]).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["count"], 1, "{v}");
    assert_eq!(v["agents"][0]["name"], "shared");
    let (s, _) = with_token(&app, &token, "GET", "/api/agents/private", Value::Null, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        as_admin(&app, "GET", "/api/agents/private", Value::Null)
            .await
            .0,
        StatusCode::OK
    );
}
