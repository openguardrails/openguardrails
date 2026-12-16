//! `client_credentials` auth against a mock token endpoint and MCP server
//! (Bifrost #10247).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use ogr_core::{Context, Engine};
use ogr_mcp::testing as upstream;
use ogr_mcp::{McpClientConfig, McpManager};
use ogr_schemas::RequestType;
use serde_json::{Value, json};

#[derive(Default)]
struct Server {
    mints: AtomicUsize,
    expires_in: AtomicUsize,
    refuse: std::sync::atomic::AtomicBool,
    form: std::sync::Mutex<String>,
    seen: std::sync::Mutex<Vec<HeaderMap>>,
}

/// Mint `tok-<n>`, for the right client only.
async fn token(State(s): State<Arc<Server>>, headers: HeaderMap, body: String) -> Response {
    let n = s.mints.fetch_add(1, Ordering::SeqCst) + 1;
    *s.form.lock().unwrap() = body;
    // base64("id%3A1:p%40ss"): form-encoded before Basic.
    let ok = headers
        .get("authorization")
        .is_some_and(|h| h == "Basic aWQlM0ExOnAlNDBzcw==");
    if !ok || s.refuse.load(Ordering::SeqCst) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid_client"})),
        )
            .into_response();
    }
    Json(json!({"access_token": format!("tok-{n}"), "expires_in": s.expires_in.load(Ordering::SeqCst)}))
        .into_response()
}

/// An MCP server that takes only the newest token.
async fn mcp(State(s): State<Arc<Server>>, headers: HeaderMap, body: String) -> Response {
    let want = format!("Bearer tok-{}", s.mints.load(Ordering::SeqCst));
    if headers
        .get("authorization")
        .is_none_or(|h| h != want.as_str())
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let msg: Value = serde_json::from_str(&body).unwrap();
    if msg["method"] == "tools/call" {
        s.seen.lock().unwrap().push(headers);
    }
    match upstream::handle(&msg) {
        Some(reply) => Json(reply).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn start(expires_in: usize) -> (String, Arc<Server>) {
    let s = Arc::new(Server::default());
    s.expires_in.store(expires_in, Ordering::SeqCst);
    let app = Router::new()
        .route("/token", post(token))
        .route("/mcp", post(mcp))
        .with_state(s.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, s)
}

fn config(base: &str) -> McpClientConfig {
    serde_json::from_value(json!({
        "name": "svc", "connection_type": "http", "connection_string": format!("{base}/mcp"),
        "auth_type": "client_credentials", "tools_to_execute": ["*"],
        "client_credentials": {"token_url": format!("{base}/token"), "client_id": "id:1",
            "client_secret": "p@ss", "scopes": ["a", "b"]}}))
    .unwrap()
}

async fn call(m: &McpManager) -> bool {
    let mut c = Context::new(RequestType::ChatCompletion);
    let tc = serde_json::from_value(json!({"id": "1", "type": "function",
        "function": {"name": "svc-echo", "arguments": "{\"message\":\"x\"}"}}))
    .unwrap();
    m.execute_chat_tool(&mut c, &tc).await.is_ok()
}

#[tokio::test]
async fn one_token_is_shared_until_it_expires() {
    let (base, s) = start(3600).await;
    let m = McpManager::new(Arc::new(Engine::default()), None);
    m.add_client(config(&base)).await.unwrap();
    assert!(call(&m).await && call(&m).await);
    assert_eq!(s.mints.load(Ordering::SeqCst), 1);
    let form = s.form.lock().unwrap().clone();
    assert!(
        form.contains("grant_type=client_credentials") && form.contains("scope=a+b"),
        "{form}"
    );
    assert!(form.contains("resource=http"), "{form}");
    assert!(
        !form.contains("ss"),
        "the secret is not in a Basic request body: {form}"
    );

    // Short-lived: replaced before the next call, though the session is alive.
    let (base, s) = start(1).await;
    let m = McpManager::new(Arc::new(Engine::default()), None);
    m.add_client(config(&base)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    assert!(call(&m).await);
    assert!(s.mints.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn refused_credentials_back_off() {
    let (base, s) = start(3600).await;
    s.refuse.store(true, Ordering::SeqCst);
    let m = McpManager::new(Arc::new(Engine::default()), None);
    let e = m.add_client(config(&base)).await.unwrap_err();
    assert!(e.message.contains("refused"), "{}", e.message);
    assert!(!e.message.contains("p@ss"));
    let mints = s.mints.load(Ordering::SeqCst);
    let mut cfg = config(&base);
    cfg.id = "same".into();
    let cc = cfg.client_credentials.clone().unwrap();
    let oauth = ogr_mcp::oauth::OAuthService::new(None);
    for _ in 0..3 {
        assert!(
            oauth
                .client_credentials_token("same", "http://x", &cc)
                .await
                .is_err()
        );
    }
    assert_eq!(s.mints.load(Ordering::SeqCst), mints + 1);
}

#[test]
fn validates_redacts_and_keeps_secrets() {
    let cfg = config("http://127.0.0.1:1");
    cfg.validate().unwrap();
    let cc = cfg.client_credentials.clone().unwrap();
    let shown = serde_json::to_string(&cfg.redacted()).unwrap();
    assert!(!shown.contains("p@ss"), "{shown}");
    assert_eq!(cc.updated(cc.redacted()), cc);
    for (k, v) in [
        ("token_url", json!("")),
        ("token_url", json!("http://example.com/token")),
        ("client_id", Value::Null),
        ("client_secret", Value::Null),
        ("private_key", json!("pem")),
        ("auth_method", json!("none")),
    ] {
        let mut j = serde_json::to_value(&cfg).unwrap();
        j["client_credentials"][k] = v.clone();
        let c: McpClientConfig = serde_json::from_value(j).unwrap();
        assert!(c.validate().is_err(), "{k}={v}");
    }
    let mut c = cfg.clone();
    c.client_credentials = None;
    assert!(c.validate().is_err());
}

// Bifrost #10643: Auth0 audience is independent of RFC 8707 resource.
#[tokio::test]
async fn bifrost_auth0_audience() {
    let (base, s) = start(3600).await;
    let mut v = serde_json::to_value(config(&base)).unwrap();
    v["client_credentials"]["audience"] = json!("api one");
    v["client_credentials"]["resource"] = json!("");
    let m = McpManager::new(Arc::new(Engine::default()), None);
    m.add_client(serde_json::from_value(v).unwrap())
        .await
        .unwrap();
    let form = s.form.lock().unwrap().clone();
    assert!(form.contains("audience=api+one") && !form.contains("resource="));
}

// Bifrost #11059: headers are scoped to one call on a shared session.
#[tokio::test]
async fn bifrost_tool_header_filter() {
    let (base, s) = start(3600).await;
    let m = McpManager::new(Arc::new(Engine::default()), None);
    let mut cfg = config(&base);
    cfg.allowed_extra_headers = Some(vec![
        "X-Agent-Token".into(),
        "x-denied".into(),
        "authorization".into(),
    ]);
    m.set_client_config_source(|| {
        Arc::new(json!({"header_filter_config":{"allowlist":["*"],"denylist":["X-Den*"]}}))
    });
    m.add_client(cfg).await.unwrap();
    let mut ctx = Context::new(RequestType::ChatCompletion);
    for name in ["x-agent-token", "x-denied", "x-other", "authorization"] {
        ctx.headers.insert(name.into(), "caller".into());
    }
    let tc = serde_json::from_value(
        json!({"id":"1","type":"function","function":{"name":"svc-echo","arguments":"{}"}}),
    )
    .unwrap();
    m.execute_chat_tool(&mut ctx, &tc).await.unwrap();
    assert!(call(&m).await);
    let seen = s.seen.lock().unwrap();
    assert_eq!(seen[0]["x-agent-token"], "caller");
    assert!(!seen[0].contains_key("x-other") && !seen[0].contains_key("x-denied"));
    assert!(!seen[1].contains_key("x-agent-token"));
}
