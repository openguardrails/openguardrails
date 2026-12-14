//! Shape tests for the management API (providers, config, governance, session),
//! run against the full router including the auth middleware.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ogr_core::Engine;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::{AppState, SharedState};

async fn app_with(config: Option<Value>) -> (Router, SharedState) {
    let db = ogr_framework::db::open_memory().await.unwrap();
    let engine = Arc::new(Engine::default());
    let mcp = Arc::new(ogr_mcp::McpManager::new(engine.clone(), Some(db.clone())));
    let store = ogr_framework::configstore::ConfigStore::new(db.clone())
        .await
        .unwrap();
    if let Some(c) = &config {
        store.seed_if_empty(c).await.unwrap();
    }
    let governance = ogr_governance::Governance::new(store.clone())
        .await
        .unwrap();
    let state: SharedState = Arc::new(AppState {
        app_dir: std::env::temp_dir(),
        catalog: ogr_modelcatalog::ModelCatalog::embedded(),
        config: None,
        guardrails: ogr_guardrails_gateway::GuardrailService::new(db.clone()),
        relays: ogr_relays::RelayService::new(db.clone()),
        webhooks: ogr_webhooks::WebhookService::new(db.clone()),
        async_jobs: ogr_webhooks::AsyncJobs::new(db.clone()),
        edge: ogr_edge_control::EdgeService::new(db.clone()),
        sandboxes: Default::default(),
        rss: crate::handlers::rss::RssService::new(db.clone()),
        db,
        plugins: crate::plugins::PluginManager::new(engine.clone(), store.clone()),
        engine,
        mcp,
        observability: Default::default(),
        store,
        governance,
        agents: Default::default(),
        adaptive: Default::default(),
        cluster: Default::default(),
        responses: Default::default(),
    });
    crate::handlers::providers::reload_providers(&state)
        .await
        .unwrap();
    crate::handlers::rbac::bootstrap(&state).await.unwrap();
    state.governance.reload().await.unwrap();
    (crate::server::router(state.clone()), state)
}

async fn app() -> Router {
    app_with(None).await.0
}

async fn call_h(
    app: &Router,
    method: &str,
    uri: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, Value, axum::http::HeaderMap) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v, headers)
}

async fn call(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let (s, v, _) = call_h(app, method, uri, body, &[]).await;
    (s, v)
}

#[tokio::test]
async fn config_version_and_unknown_routes() {
    let app = app().await;
    let (s, v) = call(&app, "GET", "/api/version", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v.as_str().unwrap().starts_with('v'));

    let (s, v) = call(&app, "GET", "/api/config?from_db=true", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    for k in [
        "client_config",
        "framework_config",
        "is_db_connected",
        "is_logs_connected",
    ] {
        assert!(v.get(k).is_some(), "missing {k}");
    }
    assert!(v.get("auth_config").is_none(), "no admin yet");
    assert_eq!(v["client_config"]["initial_pool_size"], 1000);

    let (s, v) = call(
        &app,
        "PUT",
        "/api/config",
        json!({"client_config": {"drop_excess_requests": true, "allowed_origins": ["http://a"]}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["message"], "configuration updated successfully");
    let (_, v) = call(&app, "GET", "/api/config", Value::Null).await;
    assert_eq!(v["client_config"]["drop_excess_requests"], true);
    assert_eq!(v["client_config"]["allowed_origins"], json!(["http://a"]));

    // routing_input is validated on write; errors name the field.
    let (s, v) = call(
        &app,
        "PUT",
        "/api/config",
        json!({"client_config": {"routing_input": {"skip_user_messages_matching": ["("]}}}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        v.to_string()
            .contains("routing_input.skip_user_messages_matching[0]"),
        "{v}"
    );
    let ri = json!({"skip_user_messages_matching": ["^__ogr_test_never__"],
        "strip_blocks": [{"start": "<__ogr_test>", "end": "</__ogr_test>"}]});
    let (s, v) = call(
        &app,
        "PUT",
        "/api/config",
        json!({"client_config": {"routing_input": ri}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // The applied selector is a process global that every test's app() reload
    // resets concurrently, so assert on the stored config, not the global.
    let (_, v) = call(&app, "GET", "/api/config", Value::Null).await;
    assert_eq!(v["client_config"]["routing_input"], ri);
    call(
        &app,
        "PUT",
        "/api/config",
        // Empty lists turn it off (a null field leaves a stored value).
        json!({"client_config": {"routing_input": {"skip_user_messages_matching": [], "strip_blocks": []}}}),
    )
    .await;

    let (s, v) = call(&app, "GET", "/api/does-not-exist", Value::Null).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["is_ogr_error"], false);
    assert_eq!(v["status_code"], 404);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not found")
    );

    let (s, v) = call(&app, "GET", "/api/session/is-auth-enabled", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["is_auth_enabled"], false);
    assert_eq!(v["auth_type"], "none");
    let (_, v) = call(&app, "GET", "/api/plugins", Value::Null).await;
    assert!(v["plugins"].is_array());
}

#[tokio::test]
async fn custom_ngila_provider_can_be_created_and_updated() {
    let app = app().await;
    let custom = json!({"base_provider_type": "ngila", "is_key_less": true});
    let (status, provider) = call(
        &app,
        "POST",
        "/api/providers",
        json!({
            "provider": "local-judge",
            "network_config": {"base_url": "http://localhost:18101/v1"},
            "custom_provider_config": custom
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    assert_eq!(provider["provider_status"], "active");
    assert_eq!(provider["custom_provider_config"], custom);

    let (status, provider) = call(
        &app,
        "PUT",
        "/api/providers/local-judge",
        json!({"custom_provider_config": {"base_provider_type": "ngila", "is_key_less": false}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    assert_eq!(provider["provider_status"], "active");
    assert_eq!(provider["custom_provider_config"]["is_key_less"], false);
}

#[tokio::test]
async fn custom_provider_models_come_from_its_own_endpoint() {
    use axum::{Json, routing::get};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let upstream = Router::new().route(
            "/v1/models",
            get(|| async { Json(json!({"data": [{"id": "local/custom-model"}]})) }),
        );
        axum::serve(listener, upstream).await.unwrap();
    });
    let app = app().await;
    let (status, provider) = call(
        &app,
        "POST",
        "/api/providers",
        json!({
            "provider": "local-models",
            "network_config": {"base_url": base_url},
            "custom_provider_config": {"base_provider_type": "openai", "is_key_less": true}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");

    let (status, models) = call(
        &app,
        "GET",
        "/api/models?provider=local-models&unfiltered=true",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        models,
        json!({"total": 1, "models": [{"name": "local/custom-model", "provider": "local-models"}]})
    );

    let (status, provider) = call(
        &app,
        "PUT",
        "/api/providers/local-models",
        json!({
            "custom_provider_config": {
                "base_provider_type": "openai", "is_key_less": true,
                "allowed_requests": {"list_models": false}
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{provider}");
    let (status, models) = call(
        &app,
        "GET",
        "/api/models?provider=local-models",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(models, json!({"total": 0, "models": []}));
}

#[tokio::test]
async fn provider_and_key_crud() {
    let app = app().await;
    // Keyless custom OpenAI-compatible provider.
    let (s, v) = call(
        &app,
        "POST",
        "/api/providers",
        json!({
            "provider": "qwen",
            "network_config": {"base_url": "http://localhost:18101/v1"},
            "custom_provider_config": {"base_provider_type": "openai", "is_key_less": true}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["name"], "qwen");
    assert_eq!(v["network_config"]["base_url"], "http://localhost:18101/v1");
    assert_eq!(
        v["network_config"]["default_request_timeout_in_seconds"],
        300
    );
    assert_eq!(
        v["concurrency_and_buffer_size"],
        json!({"concurrency": 1000, "buffer_size": 5000})
    );
    assert!(v["provider_status"].is_string());
    let (s, _) = call(
        &app,
        "POST",
        "/api/providers",
        json!({"provider": "qwen", "custom_provider_config": {"base_provider_type": "openai"}}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(
        &app,
        "POST",
        "/api/providers/qwen/keys",
        json!({"name": "x", "value": "y"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "keyless providers take no keys");

    // Standard provider + keys with redaction.
    let (s, _) = call(&app, "PUT", "/api/providers/openai", json!({"network_config": {}, "concurrency_and_buffer_size": {"concurrency": 10, "buffer_size": 100}})).await;
    assert_eq!(s, StatusCode::OK);
    let (s, k) = call(
        &app,
        "POST",
        "/api/providers/openai/keys",
        json!({"name": "main", "value": "sk-abcdefghijklmnopqrstuvwxyz", "models": ["gpt-4o"], "weight": 1.0}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{k}");
    let key_id = k["id"].as_str().unwrap().to_string();
    assert_eq!(k["value"]["value"], format!("sk-a{}wxyz", "*".repeat(24)));
    assert_eq!(k["value"]["type"], "plain_text");
    let (_, list) = call(&app, "GET", "/api/providers/openai/keys", Value::Null).await;
    assert_eq!(list["total"], 1);
    // Round-tripping the redacted value keeps the secret.
    let mut upd = k.clone();
    upd["weight"] = json!(0.5);
    let (s, k2) = call(
        &app,
        "PUT",
        &format!("/api/providers/openai/keys/{key_id}"),
        upd,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(k2["weight"], 0.5);
    assert_eq!(k2["value"]["value"], k["value"]["value"]);
    // env references are kept as references.
    let (_, k3) = call(
        &app,
        "POST",
        "/api/providers/openai/keys",
        json!({"name": "envkey", "value": "env.OGR_TEST_NOT_SET"}),
    )
    .await;
    assert_eq!(k3["value"]["ref"], "env.OGR_TEST_NOT_SET");
    assert_eq!(k3["value"]["type"], "env");

    let (_, all) = call(&app, "GET", "/api/keys", Value::Null).await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    assert!(all[0].get("key_id").is_some() && all[0].get("provider").is_some());

    let (_, v) = call(&app, "GET", "/api/providers", Value::Null).await;
    assert_eq!(v["total"], 2);
    assert_eq!(v["providers"][0]["name"], "openai");
    assert!(v["providers"][0].get("keys").is_none());

    let (_, m) = call(&app, "GET", "/api/models?provider=openai", Value::Null).await;
    // The env key lists no models, so it serves every model too.
    assert_eq!(m["models"][0]["name"], "gpt-4o");
    assert_eq!(m["models"][0]["accessible_by_keys"][0], json!(key_id));

    let (s, v) = call(
        &app,
        "DELETE",
        &format!("/api/providers/openai/keys/{key_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["id"], key_id);
    let (s, v) = call(&app, "DELETE", "/api/providers/qwen", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!({"name": "qwen"}));
    let (s, _) = call(&app, "GET", "/api/providers/qwen", Value::Null).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn governance_crud_shapes() {
    let app = app().await;
    let (s, c) = call(
        &app,
        "POST",
        "/api/governance/customers",
        json!({"name": "Acme", "budgets": [{"max_limit": 100, "reset_duration": "1M"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{c}");
    assert_eq!(c["message"], "Customer created successfully");
    let cid = c["customer"]["id"].as_str().unwrap().to_string();
    assert_eq!(c["customer"]["budgets"][0]["max_limit"], 100.0);

    let (s, t) = call(&app, "POST", "/api/governance/teams", json!({"name": "Eng", "customer_id": cid, "rate_limit": {"request_max_limit": 10, "request_reset_duration": "1m"}})).await;
    assert_eq!(s, StatusCode::OK, "{t}");
    let tid = t["team"]["id"].as_str().unwrap().to_string();
    assert_eq!(t["team"]["customer"]["name"], "Acme");
    assert_eq!(t["team"]["rate_limit"]["request_max_limit"], 10);

    let (s, vk) = call(
        &app,
        "POST",
        "/api/governance/virtual-keys",
        json!({
            "name": "agent",
            "team_id": tid,
            "provider_configs": [{"provider": "openai", "allowed_models": ["gpt-4o"], "budgets": [{"max_limit": 5, "reset_duration": "1d"}]}],
            "budgets": [{"max_limit": 10, "reset_duration": "1w"}],
            "rate_limit": {"token_max_limit": 1000, "token_reset_duration": "1h"}
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{vk}");
    let v = &vk["virtual_key"];
    let vid = v["id"].as_str().unwrap().to_string();
    assert!(v["value"].as_str().unwrap().starts_with("sk-ogr-"));
    assert_eq!(v["is_active"], true);
    assert_eq!(v["team"]["name"], "Eng");
    assert_eq!(v["budgets"][0]["reset_duration"], "1w");
    assert_eq!(v["rate_limit"]["token_max_limit"], 1000);
    assert_eq!(v["provider_configs"][0]["allow_all_keys"], true);
    assert_eq!(v["provider_configs"][0]["budgets"][0]["max_limit"], 5.0);
    assert!(v.get("previous_value").is_none());

    let (s, _) = call(
        &app,
        "POST",
        "/api/governance/virtual-keys",
        json!({"name": "both", "team_id": tid, "customer_id": cid}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, e) = call(
        &app,
        "POST",
        "/api/governance/virtual-keys",
        json!({"name": "bad", "budgets": [{"max_limit": 1, "reset_duration": "soon"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        e["error"]["message"]
            .as_str()
            .unwrap()
            .contains("reset_duration")
    );

    let (_, list) = call(
        &app,
        "GET",
        "/api/governance/virtual-keys?limit=10&offset=0",
        Value::Null,
    )
    .await;
    assert_eq!(list["count"], 1);
    assert_eq!(list["total_count"], 1);
    assert_eq!(list["limit"], 10);
    assert_eq!(list["offset"], 0);
    let (_, one) = call(
        &app,
        "GET",
        &format!("/api/governance/virtual-keys/{vid}"),
        Value::Null,
    )
    .await;
    assert_eq!(one["virtual_mcp_ids"], json!([]));

    // Update: rename, drop rate limit, change budget limit (usage kept), deactivate.
    let (s, up) = call(
        &app,
        "PUT",
        &format!("/api/governance/virtual-keys/{vid}"),
        json!({"name": "agent-2", "is_active": false, "rate_limit": {"token_max_limit": null, "token_reset_duration": null}, "budgets": [{"max_limit": 20, "reset_duration": "1w"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{up}");
    assert_eq!(up["virtual_key"]["name"], "agent-2");
    assert_eq!(up["virtual_key"]["is_active"], false);
    assert!(up["virtual_key"].get("rate_limit").is_none());
    assert_eq!(up["virtual_key"]["budgets"][0]["max_limit"], 20.0);
    assert_eq!(up["virtual_key"]["budgets"][0]["id"], v["budgets"][0]["id"]);

    let old_value = up["virtual_key"]["value"].clone();
    let (_, rot) = call(
        &app,
        "POST",
        &format!("/api/governance/virtual-keys/{vid}/rotate"),
        Value::Null,
    )
    .await;
    assert_eq!(rot["message"], "Virtual key rotated successfully");
    assert_ne!(rot["virtual_key"]["value"], old_value);

    let bid = v["budgets"][0]["id"].as_str().unwrap();
    let (s, ov) = call(
        &app,
        "PUT",
        &format!("/api/governance/virtual-keys/{vid}/budgets/{bid}/override"),
        json!({"amount": 5, "mode": "cycles", "cycles": 2}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{ov}");
    assert_eq!(ov["effective_max_limit"], 25.0);

    let (_, b) = call(&app, "GET", "/api/governance/budgets", Value::Null).await;
    assert_eq!(b["count"], 3);
    let (_, r) = call(&app, "GET", "/api/governance/rate-limits", Value::Null).await;
    assert_eq!(r["count"], 1);

    let (_, teams) = call(&app, "GET", "/api/governance/teams", Value::Null).await;
    assert_eq!(teams["teams"][0]["virtual_key_count"], 1);
    let (_, custs) = call(&app, "GET", "/api/governance/customers", Value::Null).await;
    assert_eq!(custs["customers"][0]["team_count"], 1);

    let (_, mc) = call(&app, "POST", "/api/governance/model-configs", json!({"model_name": "gpt-4o", "provider": "openai", "rate_limit": {"request_max_limit": 5, "request_reset_duration": "1m"}})).await;
    assert_eq!(mc["message"], "Model config created successfully");
    let (_, pg) = call(
        &app,
        "PUT",
        "/api/governance/providers/openai",
        json!({"budgets": [{"max_limit": 50, "reset_duration": "1M"}]}),
    )
    .await;
    assert_eq!(pg["provider"]["budgets"][0]["max_limit"], 50.0);
    let (_, mcs) = call(&app, "GET", "/api/governance/model-configs", Value::Null).await;
    assert_eq!(
        mcs["total_count"], 1,
        "provider governance is not listed as a model config"
    );

    let (_, po) = call(&app, "POST", "/api/governance/pricing-overrides", json!({"name": "gpt", "scope_kind": "global", "match_type": "wildcard", "pattern": "gpt-*", "request_types": [], "patch": {"input_cost_per_token": 0.000001}})).await;
    assert!(po["pricing_override"]["pricing_patch"].is_string());

    let (s, rr) = call(&app, "POST", "/api/routing/rules", json!({"name": "r1", "cel_expression": "model == 'x'", "targets": [{"provider": "openai", "model": "gpt-4o", "weight": 1}], "scope": "global", "priority": 1})).await;
    assert_eq!(s, StatusCode::OK, "{rr}");
    let rid = rr["rule"]["id"].as_str().unwrap();
    let (_, rules) = call(&app, "GET", "/api/governance/routing-rules", Value::Null).await;
    assert_eq!(rules["rules"][0]["id"], rid);
    let (_, one) = call(
        &app,
        "GET",
        &format!("/api/routing/rules/{rid}"),
        Value::Null,
    )
    .await;
    assert_eq!(one["rule"]["enabled"], true);

    let (s, d) = call(
        &app,
        "DELETE",
        &format!("/api/governance/customers/{cid}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(d["message"], "Customer deleted successfully");
    let (_, t) = call(
        &app,
        "GET",
        &format!("/api/governance/teams/{tid}"),
        Value::Null,
    )
    .await;
    assert!(t["team"].get("customer_id").is_none());
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/governance/virtual-keys/{vid}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, b) = call(&app, "GET", "/api/governance/budgets", Value::Null).await;
    assert_eq!(b["count"], 1, "only the provider-governance budget remains");
}

#[tokio::test]
async fn dashboard_auth() {
    let (app, _) = app_with(Some(json!({
        "auth_config": {"admin_username": "admin", "admin_password": "s3cret-pw", "is_enabled": true}
    })))
    .await;
    let (_, v) = call(&app, "GET", "/api/session/is-auth-enabled", Value::Null).await;
    assert_eq!(v["is_auth_enabled"], true);
    assert_eq!(v["has_valid_token"], false);
    let (s, v) = call(&app, "GET", "/api/providers", Value::Null).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["message"], "Unauthorized");
    // Public routes stay open.
    let (s, _) = call(&app, "GET", "/api/version", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(&app, "GET", "/health", Value::Null).await;
    assert_eq!(s, StatusCode::OK);

    let (s, _) = call(
        &app,
        "POST",
        "/api/session/login",
        json!({"username": "admin", "password": "wrong"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v, h) = call_h(
        &app,
        "POST",
        "/api/session/login",
        json!({"username": "admin", "password": "s3cret-pw"}),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["message"], "Login successful");
    let cookie = h["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let (s, _, _) = call_h(
        &app,
        "GET",
        "/api/providers",
        Value::Null,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, v, _) = call_h(
        &app,
        "GET",
        "/api/session/is-auth-enabled",
        Value::Null,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(v["has_valid_token"], true);

    // Basic auth for agents.
    let basic = format!(
        "Basic {}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            "admin:s3cret-pw"
        )
    );
    let (s, _, _) = call_h(
        &app,
        "GET",
        "/api/governance/virtual-keys",
        Value::Null,
        &[("authorization", &basic)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // GET /api/config reports auth without the password.
    let (_, v, _) = call_h(
        &app,
        "GET",
        "/api/config",
        Value::Null,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(v["auth_config"]["admin_username"]["value"], "admin");
    assert_eq!(v["auth_config"]["admin_password"]["value"], "<redacted>");

    let (s, _, _) = call_h(
        &app,
        "POST",
        "/api/session/logout",
        Value::Null,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = call_h(
        &app,
        "GET",
        "/api/providers",
        Value::Null,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn config_json_seed_is_served() {
    let (app, state) = app_with(Some(json!({
        "providers": {
            "qwen": {"keys": [], "network_config": {"base_url": "http://localhost:18101/v1"},
                     "custom_provider_config": {"base_provider_type": "openai", "is_key_less": true}}
        },
        "governance": {"virtual_keys": [{"id": "vk1", "name": "seeded", "value": "sk-ogr-seeded",
            "provider_configs": [{"provider": "qwen", "allowed_models": ["*"]}]}]}
    })))
    .await;
    let (_, v) = call(&app, "GET", "/api/providers/qwen", Value::Null).await;
    assert_eq!(v["custom_provider_config"]["is_key_less"], true);
    let (_, v) = call(&app, "GET", "/api/governance/virtual-keys/vk1", Value::Null).await;
    assert_eq!(v["virtual_key"]["value"], "sk-ogr-seeded");
    assert_eq!(v["virtual_key"]["provider_configs"][0]["provider"], "qwen");
    assert!(state.governance.find_virtual_key("sk-ogr-seeded").is_some());
}

#[tokio::test]
async fn branding_reads_are_public_and_writes_need_a_session() {
    use base64::Engine as _;
    let (app, _) = app_with(Some(json!({
        "auth_config": {"admin_username": "admin", "admin_password": "s3cret-pw", "is_enabled": true}
    })))
    .await;
    let (s, v) = call(&app, "GET", "/api/branding", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        v,
        json!({"enabled": false, "has_logo": false, "has_icon": false})
    );
    let (s, _) = call(&app, "GET", "/api/branding/logo", Value::Null).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    let logo = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png)
    );
    let (s, _) = call(&app, "PUT", "/api/branding", json!({ "logo": logo })).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = call(&app, "DELETE", "/api/branding", Value::Null).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (_, _, h) = call_h(
        &app,
        "POST",
        "/api/session/login",
        json!({"username": "admin", "password": "s3cret-pw"}),
        &[],
    )
    .await;
    let cookie = h["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let auth = [("cookie", cookie.as_str())];
    let (s, v, _) = call_h(&app, "PUT", "/api/branding", json!({ "logo": logo }), &auth).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["enabled"], true);
    assert_eq!(v["has_logo"], true);
    assert_eq!(v["has_icon"], false);
    let url = v["logo_url"].as_str().unwrap().to_string();
    assert!(url.starts_with("/api/branding/logo?v="), "{url}");
    let (s, v, _) = call_h(
        &app,
        "PUT",
        "/api/branding",
        json!({"icon": "PHN2Zz48L3N2Zz4=", "icon_mime": "text/html"}),
        &auth,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");

    // The image is public, versioned and locked down.
    let (s, _, h) = call_h(&app, "GET", &url, Value::Null, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["content-type"], "image/png");
    assert!(h["cache-control"].to_str().unwrap().contains("immutable"));
    assert!(
        h["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("sandbox")
    );
    let (_, _, h) = call_h(&app, "GET", "/api/branding/logo?v=old", Value::Null, &[]).await;
    assert_eq!(h["cache-control"], "no-cache");

    // Clearing the only slot turns branding off; DELETE resets everything.
    let (_, v, _) = call_h(&app, "PUT", "/api/branding", json!({"logo": ""}), &auth).await;
    assert_eq!(v["enabled"], false);
    call_h(&app, "PUT", "/api/branding", json!({ "icon": logo }), &auth).await;
    let (s, v, _) = call_h(&app, "DELETE", "/api/branding", Value::Null, &auth).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["enabled"], false);
    let (_, v) = call(&app, "GET", "/api/branding", Value::Null).await;
    assert_eq!(v["has_icon"], false);
}

#[path = "org_api_tests.rs"]
mod org_api_tests;

#[tokio::test]
async fn first_run_builder_then_enterprise() {
    let (app, state) = app_with(None).await;
    let (_, v) = call(&app, "GET", "/api/session/is-auth-enabled", Value::Null).await;
    assert_eq!(v["setup_required"], true);
    assert_eq!(v["deployment_mode"], Value::Null);

    let (s, _) = call(&app, "POST", "/api/session/setup", json!({"mode": "nope"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Builder: open dashboard, open inference.
    let (s, v) = call(
        &app,
        "POST",
        "/api/session/setup",
        json!({"mode": "builder"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v) = call(&app, "GET", "/api/session/is-auth-enabled", Value::Null).await;
    assert_eq!(v["setup_required"], false);
    assert_eq!(v["deployment_mode"], "builder");
    assert_eq!(v["is_auth_enabled"], false);
    assert_eq!(v["inference_auth_enforced"], false);
    assert_eq!(
        state.store.client_config()["enforce_auth_on_inference"],
        false
    );
    let (s, _) = call(&app, "GET", "/api/providers", Value::Null).await;
    assert_eq!(s, StatusCode::OK);

    // Enterprise needs a real password.
    let (s, _) = call(
        &app,
        "POST",
        "/api/session/setup",
        json!({"mode": "enterprise", "username": "admin", "password": "short"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, v, h) = call_h(
        &app,
        "POST",
        "/api/session/setup",
        json!({"mode": "enterprise", "username": "admin", "password": "long-enough-pw"}),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(state.store.client_config()["enforce_auth_on_inference"] == true);
    let cookie = h["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    // Signed in by the setup; everyone else is asked to log in.
    let (s, _, _) = call_h(
        &app,
        "GET",
        "/api/providers",
        Value::Null,
        &[("cookie", &cookie)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(&app, "GET", "/api/providers", Value::Null).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Setup is no longer open to anyone.
    let (s, _) = call(
        &app,
        "POST",
        "/api/session/setup",
        json!({"mode": "builder"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (_, v) = call(&app, "GET", "/api/session/is-auth-enabled", Value::Null).await;
    assert_eq!(v["deployment_mode"], "enterprise");
    let (s, _) = call(
        &app,
        "POST",
        "/api/session/login",
        json!({"username": "admin", "password": "long-enough-pw"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn ngila_provider_is_built_in() {
    let (app, state) = app_with(None).await;
    assert!(state.store.ensure_ngila_provider().await.unwrap());
    assert!(
        !state.store.ensure_ngila_provider().await.unwrap(),
        "added once"
    );
    let keys = state.store.list_keys(Some("ngila")).await.unwrap();
    assert_eq!(keys[0].data["value"], "env.NGILA_API_KEY");
    let (s, v) = call(&app, "DELETE", "/api/providers/ngila", Value::Null).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

#[tokio::test]
async fn ngila_key_is_pasted_in() {
    let (app, _) = app_with(None).await;
    let (s, v) = call(
        &app,
        "PUT",
        "/api/providers/ngila/api-key",
        json!({"value": "has space"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = call(
        &app,
        "PUT",
        "/api/providers/ngila/api-key",
        json!({"value": "ngk-test"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["ready"], true);
    assert_eq!(v["key_source"], "pasted");
    let (_, v) = call(&app, "GET", "/api/providers/ngila/api-key", Value::Null).await;
    assert_eq!(v["model_name"], "Ngila-Judge");
}

#[tokio::test]
async fn policies_scoped_to_a_team_follow_the_agents_key() {
    let (app, state) = app_with(None).await;
    state
        .guardrails
        .bootstrap(None, &state.engine)
        .await
        .unwrap();
    let mut keys = Vec::new();
    for name in ["platform", "support"] {
        let (s, t) = call(&app, "POST", "/api/governance/teams", json!({"name": name})).await;
        assert_eq!(s, StatusCode::OK, "{t}");
        let tid = t["team"]["id"].as_str().unwrap().to_string();
        let (s, vk) = call(
            &app,
            "POST",
            "/api/governance/virtual-keys",
            json!({"name": name, "team_id": tid}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{vk}");
        keys.push((
            tid,
            vk["virtual_key"]["value"].as_str().unwrap().to_string(),
        ));
    }
    state.governance.reload().await.unwrap();
    // A second agent-action policy, for the platform team only.
    let (s, v) = call(
        &app,
        "PUT",
        "/api/guardrails/policies/platform-actions",
        json!({"name": "platform-actions", "template": "agent_action", "apply_to": ["tool_call"],
            "scope": {"teams": [keys[0].0]},
            "detect": {"type": "agent_action", "hard_block": ["Bash(make deploy*)"]}}),
    )
    .await;
    assert!(s.is_success(), "{v}");
    let deploy = |key: &str| {
        json!({"surface": "claude_code", "phase": "tool_call", "tool_name": "Bash",
            "tool_input": {"command": "make deploy-prod"}, "virtual_key": key})
    };
    let (_, v) = call(&app, "POST", "/api/guardrails/evaluate", deploy(&keys[0].1)).await;
    assert_eq!(v["decision"], json!("hard_block"), "{v}");
    let (_, v) = call(&app, "POST", "/api/guardrails/evaluate", deploy(&keys[1].1)).await;
    assert_eq!(v["decision"], json!("allow"), "{v}");
}
