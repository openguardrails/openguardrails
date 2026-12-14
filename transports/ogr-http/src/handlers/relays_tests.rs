//! HTTP-level relay tests: a mock upstream API, the management API, the
//! relay gateway with governance, streaming, and Relay Logs.

use std::time::Duration;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::RawQuery,
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use http_body_util::BodyExt;
use ogr_framework::configstore::{AuthConfig, VirtualKey};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::SharedState;

async fn spawn(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

fn h(headers: &HeaderMap, k: &str) -> Value {
    headers
        .get(k)
        .and_then(|v| v.to_str().ok())
        .map(|v| json!(v))
        .unwrap_or(Value::Null)
}

/// The upstream API: echoes what it received and reports credits used.
async fn upstream() -> String {
    async fn search(headers: HeaderMap, RawQuery(q): RawQuery, body: Bytes) -> Json<Value> {
        Json(json!({
            "usage": {"credits": 4},
            "seen": {
                "authorization": h(&headers, "authorization"),
                "x-team": h(&headers, "x-team"),
                "x-api-key": h(&headers, "x-api-key"),
                "x-ogr-vk": h(&headers, "x-ogr-vk"),
                "cookie": h(&headers, "cookie"),
                "query": q,
                "body": String::from_utf8_lossy(&body),
            }
        }))
    }
    async fn events() -> Response {
        let body =
            "data: {\"credits\":1}\n\ndata: {\"text\":\"hello\"}\n\ndata: {\"credits\":3}\n\n";
        ([("content-type", "text/event-stream")], body).into_response()
    }
    async fn fail() -> Response {
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error": "slow down"})),
        )
            .into_response()
    }
    spawn(
        Router::new()
            .route("/v1/search", post(search))
            .route("/v1/results/{id}", get(search))
            .route("/v1/stream", post(events))
            .route("/v1/fail", post(fail)),
    )
    .await
}

async fn state_with_auth(auth: bool) -> SharedState {
    let logs = ogr_framework::logstore::LogStore::open_memory()
        .await
        .unwrap();
    let state = crate::state::test_state(Some(logs)).await;
    if auth {
        state
            .store
            .set_auth_config(&AuthConfig {
                admin_username: "admin".into(),
                admin_password: "hash".into(),
                is_enabled: true,
            })
            .await
            .unwrap();
    }
    super::bootstrap(&state).await.unwrap();
    state
}

fn app(state: &SharedState) -> Router {
    super::routes().with_state(state.clone())
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Bytes) {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, bytes)
}

fn json_of(b: &Bytes) -> Value {
    serde_json::from_slice(b).unwrap_or(Value::Null)
}

fn relay_body(base: &str) -> Value {
    json!({
        "name": "web-search",
        "description": "Web search",
        "base_url": format!("{base}/v1"),
        "auth": {"type": "bearer"},
        "credential": {"value": "upstream-secret-123456"},
        "extra_headers": {"X-Team": "research"},
        "usage": {"cost_per_request": 0.001, "units_path": "usage.credits", "cost_per_unit": 0.008},
        "routes": [
            {"method": "POST", "path": "/search"},
            {"method": "GET", "path": "/results/*"},
            {"method": "DELETE", "path": "/results/*", "enabled": false},
            {"method": "POST", "path": "/stream"},
            {"method": "POST", "path": "/fail"}
        ]
    })
}

async fn add_vk(state: &SharedState, id: &str, value: &str, grants: &[&str]) {
    let vk = VirtualKey {
        id: id.into(),
        name: format!("key {id}"),
        value: value.into(),
        is_active: true,
        relay_grants: grants.iter().map(|g| json!({ "relay_name": g })).collect(),
        ..Default::default()
    };
    state.store.put_virtual_key(&vk).await.unwrap();
    state.governance.reload().await.unwrap();
}

async fn wait_logs(state: &SharedState, n: i64) -> Value {
    let store = state.relays.logs().unwrap();
    for _ in 0..100 {
        let v = store
            .search(&Default::default(), &Default::default())
            .await
            .unwrap();
        if v["pagination"]["total_count"].as_i64().unwrap_or(0) >= n {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("relay logs did not reach {n}");
}

#[tokio::test]
async fn crud_redacts_and_guards_dial_changes() {
    let base = upstream().await;
    // Without dashboard auth, pointing a credential at a base URL is refused.
    let open = state_with_auth(false).await;
    let (st, _, b) = call(
        &app(&open),
        "POST",
        "/api/relays",
        &[],
        Some(relay_body(&base)),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{}", String::from_utf8_lossy(&b));
    assert!(
        json_of(&b)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("base_url")
    );

    let state = state_with_auth(true).await;
    let app = app(&state);
    let (st, _, b) = call(&app, "POST", "/api/relays", &[], Some(relay_body(&base))).await;
    assert_eq!(st, StatusCode::CREATED, "{}", String::from_utf8_lossy(&b));
    let created = json_of(&b);
    assert_eq!(created["url"], "/relay/web-search");
    let masked = created["credential"]["value"]["value"].as_str().unwrap();
    assert!(masked.contains("****") && !masked.contains("secret-123"));

    let (st, _, _) = call(&app, "POST", "/api/relays", &[], Some(relay_body(&base))).await;
    assert_eq!(st, StatusCode::CONFLICT);
    let mut bad = relay_body(&base);
    bad["name"] = json!("bad/name");
    let (st, _, _) = call(&app, "POST", "/api/relays", &[], Some(bad)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Update with the redacted credential echoed back keeps the stored secret.
    let mut upd = created.clone();
    upd["description"] = json!("changed");
    let (st, _, b) = call(&app, "PUT", "/api/relays/web-search", &[], Some(upd)).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert_eq!(
        state
            .relays
            .get("web-search")
            .await
            .unwrap()
            .credential_value(),
        "upstream-secret-123456"
    );
    let (st, _, b) = call(&app, "GET", "/api/relays?search=WEB&limit=10", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let v = json_of(&b);
    assert_eq!(v["total_count"], 1);
    assert_eq!(v["relays"][0]["description"], "changed");
    let (st, _, _) = call(&app, "GET", "/api/relays/nope", &[], None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Deleting cascades virtual-key grants.
    add_vk(&state, "vk1", "sk-ogr-one", &["web-search", "other"]).await;
    let (st, _, _) = call(&app, "DELETE", "/api/relays/web-search", &[], None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let vks = state.store.load_governance().await.unwrap().virtual_keys;
    assert_eq!(vks[0].relay_grants, vec![json!({"relay_name": "other"})]);
}

#[tokio::test]
async fn relays_calls_with_credential_governance_pricing_and_logs() {
    let base = upstream().await;
    let state = state_with_auth(true).await;
    let app = app(&state);
    let (st, _, _) = call(&app, "POST", "/api/relays", &[], Some(relay_body(&base))).await;
    assert_eq!(st, StatusCode::CREATED);
    add_vk(&state, "vk-ok", "sk-ogr-granted", &["web-search"]).await;
    add_vk(&state, "vk-no", "sk-ogr-denied", &[]).await;

    // Granted key: forwarded with the relay's credential, caller credentials stripped.
    let (st, headers, b) = call(
        &app,
        "POST",
        "/relay/web-search/search?q=rust",
        &[
            ("authorization", "Bearer sk-ogr-granted"),
            ("x-api-key", "caller-key"),
            ("cookie", "session=1"),
            ("x-team", "mine"),
        ],
        Some(json!({"query": "rust"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    assert!(headers.contains_key("x-ogr-request-id"));
    let v = json_of(&b);
    assert_eq!(v["seen"]["authorization"], "Bearer upstream-secret-123456");
    assert_eq!(v["seen"]["x-team"], "research");
    assert_eq!(v["seen"]["x-api-key"], Value::Null);
    assert_eq!(v["seen"]["cookie"], Value::Null);
    assert_eq!(v["seen"]["query"], "q=rust");
    assert_eq!(v["seen"]["body"], "{\"query\":\"rust\"}");

    // Key without a grant: refused before the upstream.
    let (st, _, b) = call(
        &app,
        "POST",
        "/relay/web-search/search",
        &[("x-ogr-vk", "sk-ogr-denied")],
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(json_of(&b)["error"]["type"], "relay_blocked");
    // Unknown key.
    let (st, _, _) = call(
        &app,
        "POST",
        "/relay/web-search/search",
        &[("x-ogr-vk", "sk-ogr-nope")],
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // No route, disabled route, unknown relay.
    let (st, _, _) = call(
        &app,
        "POST",
        "/relay/web-search/other",
        &[],
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, b) = call(&app, "DELETE", "/relay/web-search/results/1", &[], None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert!(
        json_of(&b)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("disabled")
    );
    let (st, _, _) = call(&app, "GET", "/relay/missing/x", &[], None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // Unbilled GET without a key (unrestricted), and an upstream error passed through.
    let (st, _, _) = call(&app, "GET", "/relay/web-search/results/abc", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, b) = call(&app, "POST", "/relay/web-search/fail", &[], Some(json!({}))).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json_of(&b)["error"], "slow down");

    // Rows: the granted call (priced), the refusal, the unknown key, the GET, the 429.
    let all = wait_logs(&state, 5).await;
    let logs = all["logs"].as_array().unwrap();
    let priced = logs
        .iter()
        .find(|l| l["virtual_key_id"] == "vk-ok")
        .expect("granted call logged");
    assert_eq!(priced["status"], "success");
    assert_eq!(priced["route_path"], "/search");
    assert!((priced["cost"].as_f64().unwrap() - 0.033).abs() < 1e-9);
    assert_eq!(priced["billed_units"], 4.0);
    assert_eq!(priced["request_body"], "{\"query\":\"rust\"}");
    let denied = logs.iter().find(|l| l["status_code"] == 403).unwrap();
    assert_eq!(denied["status"], "error");
    assert_eq!(denied["error_details"]["error"]["type"], "relay_blocked");
    let get_row = logs.iter().find(|l| l["method"] == "GET").unwrap();
    assert_eq!(get_row["billable"], false);
    assert!(get_row.get("cost").is_none());
    let failed = logs.iter().find(|l| l["status_code"] == 429).unwrap();
    assert_eq!(failed["status"], "error");
    assert!(failed.get("cost").is_none());

    // Relay Logs API.
    let id = priced["id"].as_str().unwrap();
    let (st, _, b) = call(&app, "GET", &format!("/api/relay-logs/{id}"), &[], None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(json_of(&b)["relay_name"], "web-search");
    let (st, _, b) = call(
        &app,
        "GET",
        "/api/relay-logs?relay_names=web-search&status=success&billable=true&limit=10&offset=0&sort_by=cost&order=desc",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(json_of(&b)["pagination"]["total_count"], 1);
    let (st, _, b) = call(
        &app,
        "GET",
        "/api/relay-logs/stats?period=1h&compare_to_previous=true",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let s = json_of(&b);
    assert_eq!(s["total_requests"], 5);
    assert_eq!(s["has_previous_period"], true);
    assert_eq!(s["previous"]["total_requests"], 0);
    let (st, _, b) = call(
        &app,
        "GET",
        "/api/relay-logs/histogram?period=1h",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(json_of(&b)["bucket_size_seconds"], 60);
    let (st, _, b) = call(
        &app,
        "GET",
        "/api/relay-logs/histogram/latency?period=1h",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(json_of(&b)["buckets"].as_array().unwrap().len() >= 60);
    let (st, _, b) = call(
        &app,
        "GET",
        "/api/relay-logs/filterdata?dimensions=relay_names,virtual_keys",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let fd = json_of(&b);
    assert_eq!(fd["relay_names"], json!(["web-search"]));
    assert!(fd.get("methods").is_none());
    let (st, _, b) = call(&app, "GET", "/api/relay-logs/top-endpoints", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(json_of(&b)["endpoints"][0]["count"], 5);
    let (st, _, _) = call(&app, "GET", "/api/relay-logs?period=2y", &[], None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _) = call(
        &app,
        "DELETE",
        "/api/relay-logs",
        &[],
        Some(json!({ "ids": [id] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = call(&app, "GET", &format!("/api/relay-logs/{id}"), &[], None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sse_replies_stream_and_are_priced_when_they_end() {
    let base = upstream().await;
    let state = state_with_auth(true).await;
    let app = app(&state);
    let mut body = relay_body(&base);
    body["usage"] = json!({"units_path": "credits", "cost_per_unit": 0.5});
    let (st, _, _) = call(&app, "POST", "/api/relays", &[], Some(body)).await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, headers, b) = call(
        &app,
        "POST",
        "/relay/web-search/stream",
        &[],
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/event-stream");
    assert_eq!(headers["cache-control"], "no-cache");
    assert!(String::from_utf8_lossy(&b).contains("\"credits\":3"));
    let logs = wait_logs(&state, 1).await;
    let row = &logs["logs"][0];
    assert_eq!(row["streamed"], true);
    assert_eq!(row["units"], 3.0);
    assert!((row["cost"].as_f64().unwrap() - 1.5).abs() < 1e-9);
    assert_eq!(row["bytes_out"], b.len());
}

#[tokio::test]
async fn usage_preview_tests_saved_and_unsaved_configs() {
    let base = upstream().await;
    let state = state_with_auth(true).await;
    let app = app(&state);
    let (st, _, _) = call(&app, "POST", "/api/relays", &[], Some(relay_body(&base))).await;
    assert_eq!(st, StatusCode::CREATED);
    let sample = json!({
        "method": "POST", "path": "/search", "status_code": 200,
        "response_content_type": "application/json",
        "response_body": "{\"usage\":{\"credits\":4}}"
    });
    let (st, _, b) = call(
        &app,
        "POST",
        "/api/relays/usage-preview",
        &[],
        Some(json!({"name": "web-search", "sample": sample})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let p = json_of(&b);
    assert_eq!(p["route_index"], 0);
    assert_eq!(p["counted"], true);
    assert!((p["cost"].as_f64().unwrap() - 0.033).abs() < 1e-9);
    let mut cfg = relay_body(&base);
    cfg["usage"]["cost_per_unit"] = json!(0.01);
    let (st, _, b) = call(
        &app,
        "POST",
        "/api/relays/usage-preview",
        &[],
        Some(json!({"config": cfg, "sample": sample})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!((json_of(&b)["cost"].as_f64().unwrap() - 0.041).abs() < 1e-9);
    let (st, _, _) = call(
        &app,
        "POST",
        "/api/relays/usage-preview",
        &[],
        Some(json!({"sample": sample})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // The OpenAPI fetch refuses private addresses.
    let (st, _, _) = call(
        &app,
        "POST",
        "/api/relays/openapi-spec",
        &[],
        Some(json!({"spec_url": format!("{base}/openapi.json")})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn config_json_relays_are_loaded_at_startup() {
    let logs = ogr_framework::logstore::LogStore::open_memory()
        .await
        .unwrap();
    let state = crate::state::test_state(Some(logs)).await;
    let cfg = json!({
        "relays": [
            relay_body("https://api.example.com"),
            {"name": "broken", "base_url": "not a url"}
        ]
    });
    state
        .relays
        .bootstrap(ogr_relays::RelayBootstrap {
            config: Some(&cfg),
            logs: None,
            content_logging: true,
            log_retention_days: None,
        })
        .await
        .unwrap();
    assert_eq!(state.relays.names(), vec!["web-search"]);
}
