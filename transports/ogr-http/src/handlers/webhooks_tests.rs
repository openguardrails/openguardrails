//! `/api/webhooks` HTTP tests against a mock receiver.

use std::sync::{Arc, Mutex};

use axum::{Router, body::Bytes, extract::State, http::StatusCode, routing::post};
use serde_json::{Value, json};

use crate::handlers::async_inference::tests::{gateway, spawn};

async fn call(method: &str, url: &str, body: Option<Value>) -> (u16, Value) {
    let c = reqwest::Client::new();
    let mut r = c.request(method.parse().unwrap(), url);
    if let Some(b) = body {
        r = r.json(&b);
    }
    let r = r.send().await.unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

#[derive(Clone, Default)]
struct Count(Arc<Mutex<usize>>);

async fn ok(State(c): State<Count>, _b: Bytes) -> StatusCode {
    *c.0.lock().unwrap() += 1;
    StatusCode::OK
}

#[tokio::test]
async fn crud_secret_once_and_validation() {
    let (gw, _) = gateway().await;
    let base = format!("{gw}/api/webhooks");
    // https to a public literal address passes the address policy without DNS.
    let body = json!({
        "name": "orders", "url": "https://1.1.1.1/hook",
        "events": ["async_job.completed"], "headers": {"Authorization": "Bearer s3cret"},
        "include_response": false, "allow_private_network": false, "disabled": false,
        "max_retries": 0, "retry_backoff_initial_seconds": 0, "retry_backoff_max_seconds": 0,
        "attempt_timeout_seconds": 0, "max_response_payload_kbs": 0, "max_concurrent_deliveries": 0,
        "secret": "whsec_ignored_from_api"
    });
    let (code, created) = call("POST", &base, Some(body.clone())).await;
    assert_eq!(code, 201, "{created}");
    let secret = created["secret"].as_str().unwrap();
    assert!(secret.starts_with("whsec_") && secret != "whsec_ignored_from_api");
    let ep = &created["endpoint"];
    let id = ep["id"].as_str().unwrap().to_string();
    assert_eq!(ep["headers"]["Authorization"]["value"], "<REDACTED>");
    assert!(ep.get("secret").is_none());
    assert!(ep.get("max_retries").is_none(), "zero knobs are omitted");
    assert_eq!(ep["consecutive_failures"], 0);

    let (code, _) = call("POST", &base, Some(body.clone())).await;
    assert_eq!(code, 409);

    // Update keeps the masked header, changes the rest.
    let mut upd = body.clone();
    upd["headers"] = json!({"Authorization": {"value": "<REDACTED>", "type": "plain_text"}});
    upd["events"] = json!(["async_job.completed", "async_job.failed"]);
    upd["max_retries"] = json!(2);
    let (code, v) = call("PUT", &format!("{base}/{id}"), Some(upd)).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["max_retries"], 2);
    assert_eq!(v["events"].as_array().unwrap().len(), 2);

    let (code, v) = call(
        "GET",
        &format!("{base}?event=async_job.failed&search=ORD"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(v["total_count"], 1);
    assert_eq!(v["limit"], 25);
    let (code, _) = call("GET", &format!("{base}?event=bogus"), None).await;
    assert_eq!(code, 400);
    let (code, v) = call("GET", &format!("{base}?disabled=true"), None).await;
    assert_eq!((code, v["total_count"].as_i64()), (200, Some(0)));

    let (code, v) = call("POST", &format!("{base}/{id}/rotate-secret"), None).await;
    assert_eq!(code, 200);
    assert_ne!(v["secret"].as_str().unwrap(), secret);

    // Validation.
    for bad in [
        json!({"name": "", "url": "https://1.1.1.1/", "events": ["async_job.completed"]}),
        json!({"name": "x", "url": "https://1.1.1.1/", "events": []}),
        json!({"name": "x", "url": "http://1.1.1.1/", "events": ["async_job.completed"]}),
        json!({"name": "x", "url": "https://10.0.0.1/", "events": ["async_job.completed"]}),
        json!({"name": "x", "url": "https://1.1.1.1/", "events": ["async_job.completed"], "headers": {"webhook-id": "x"}}),
    ] {
        let (code, v) = call("POST", &base, Some(bad)).await;
        assert_eq!(code, 400, "{v}");
    }
    // Private-network endpoints need dashboard auth.
    let (code, v) = call(
        "POST",
        &base,
        Some(json!({"name": "p", "url": "http://127.0.0.1:9/", "events": ["async_job.completed"], "allow_private_network": true})),
    )
    .await;
    assert_eq!(code, 403, "{v}");

    let (code, v) = call(
        "GET",
        &format!("{gw}/api/webhooks/deliveries?status_class=3xx"),
        None,
    )
    .await;
    assert_eq!(code, 400, "{v}");
    let (code, v) = call(
        "GET",
        &format!("{gw}/api/webhooks/deliveries?period=24h"),
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(v["pagination"]["total_count"], 0);
    let (code, _) = call(
        "POST",
        &format!("{gw}/api/webhooks/deliveries/nope/redeliver"),
        None,
    )
    .await;
    assert_eq!(code, 404);

    let (code, v) = call("DELETE", &format!("{base}/{id}"), None).await;
    assert_eq!((code, v["status"].as_str()), (200, Some("success")));
    let (code, _) = call("GET", &format!("{base}/{id}"), None).await;
    assert_eq!(code, 404);
}

#[tokio::test]
async fn test_fire_and_private_network_guard() {
    let (gw, state) = gateway().await;
    let hits = Count::default();
    let rx = spawn(
        Router::new()
            .route("/hook", post(ok))
            .with_state(hits.clone()),
    )
    .await;
    let req: ogr_webhooks::EndpointRequest = serde_json::from_value(json!({
        "name": "local", "url": format!("{rx}/hook"), "events": ["async_job.failed"],
        "allow_private_network": true
    }))
    .unwrap();
    let (ep, _) = state.webhooks.create(&req).await.unwrap();
    // Without dashboard auth, a private-network endpoint cannot be test-fired.
    let (code, _) = call("POST", &format!("{gw}/api/webhooks/{}/test", ep.id), None).await;
    assert_eq!(code, 403);
    // Delivery to it is still possible through the service (scheduled deliveries).
    let r = state.webhooks.deliver_test(&ep, "async_job.failed").await;
    assert_eq!(r.status_code, 200);
    assert_eq!(*hits.0.lock().unwrap(), 1);
    // A strict endpoint tests normally; unsubscribed events are refused.
    let (code, created) = call(
        "POST",
        &format!("{gw}/api/webhooks"),
        Some(json!({"name": "pub", "url": "https://1.1.1.1/", "events": ["async_job.completed"]})),
    )
    .await;
    assert_eq!(code, 201);
    let id = created["endpoint"]["id"].as_str().unwrap();
    let (code, _) = call(
        "POST",
        &format!("{gw}/api/webhooks/{id}/test"),
        Some(json!({"event": "async_job.failed"})),
    )
    .await;
    assert_eq!(code, 400);
}
