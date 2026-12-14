//! Model router API tests.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::test_state;

const BASE: &str = "/api/routing/model-routers";

async fn app() -> Router {
    super::routes().with_state(test_state(None).await)
}

async fn call(app: &Router, method: &str, path: &str, body: Value) -> (u16, Value) {
    let req = Request::builder()
        .method(method)
        .uri(format!("{BASE}{path}"))
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn create_update_and_delete() {
    let a = app().await;
    let (s, v) = call(
        &a,
        "POST",
        "",
        json!({"id": "support", "name": "Support", "classifier": "decision", "targets": [{"tier": "SIMPLE"}]}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["routing"],
        json!({"enabled": false, "scope": "global", "priority": 0})
    );
    assert!(v.get("targets").is_none(), "set on their own endpoint");
    assert_eq!(
        v["keywords"]["simple_keywords"].as_array().unwrap().len(),
        50
    );

    // name and id are unique; bodies are strict
    let (s, _) = call(&a, "POST", "", json!({"id": "support", "name": "Other"})).await;
    assert_eq!(s, 409);
    let (s, _) = call(&a, "POST", "", json!({"name": "Support"})).await;
    assert_eq!(s, 409);
    for bad in [
        json!({"name": "x", "clasifier": "decision"}),
        json!({"id": "defaults", "name": "x"}),
        json!({"id": "a b", "name": "x"}),
        json!({"name": ""}),
        json!({"name": "x", "classifier": "llm"}),
    ] {
        let (s, v) = call(&a, "POST", "", bad.clone()).await;
        assert_eq!(s, 400, "{bad} {v}");
    }
    let (s, v) = call(&a, "POST", "", json!({"name": "Second"})).await;
    assert_eq!((s, &v["routing"]["priority"]), (200, &json!(1)));

    // a rename keeps the config
    let (s, v) = call(&a, "PUT", "/support", json!({"description": "d"})).await;
    assert_eq!(
        (s, &v["classifier"], &v["name"]),
        (200, &json!("decision"), &json!("Support"))
    );
    let (_, v) = call(&a, "GET", "", Value::Null).await;
    assert_eq!(v["count"], json!(2));
    let (s, _) = call(&a, "DELETE", "/support", Value::Null).await;
    assert_eq!(s, 200);
    let (s, _) = call(&a, "GET", "/support", Value::Null).await;
    assert_eq!(s, 404);
    let (s, v) = call(&a, "GET", "/defaults", Value::Null).await;
    assert_eq!(s, 200);
    assert!(v["llm_default_prompt"].is_string());
}

#[tokio::test]
async fn targets_and_routing_are_saved_apart() {
    let a = app().await;
    for id in ["a", "b"] {
        let (s, _) = call(&a, "POST", "", json!({"id": id, "name": id})).await;
        assert_eq!(s, 200);
    }
    let (s, _) = call(&a, "PUT", "/a/targets", json!({})).await;
    assert_eq!(s, 400, "a body without targets must not clear them");
    let t =
        json!({"targets": [{"tier": "simple", "provider": "openai", "model": "m", "weight": 1}]});
    let (s, v) = call(&a, "PUT", "/a/targets", t).await;
    assert_eq!((s, &v["targets"][0]["tier"]), (200, &json!("SIMPLE")));

    let (s, v) = call(
        &a,
        "PUT",
        "/a/routing",
        json!({"enabled": true, "cel_expression": "model == 'x'", "query": {"rules": []}}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let (_, v) = call(&a, "PUT", "/a/routing", json!({"enabled": false})).await;
    assert_eq!(v["routing"]["cel_expression"], json!("model == 'x'"));
    assert!(v["routing"].get("query").is_some());
    let (_, v) = call(&a, "PUT", "/a/routing", json!({"cel_expression": ""})).await;
    assert!(v["routing"].get("query").is_none());
    assert_eq!(v["targets"].as_array().unwrap().len(), 1);

    let (s, _) = call(&a, "PUT", "/b/routing", json!({"priority": 0})).await;
    assert_eq!(s, 409);
    let (s, _) = call(
        &a,
        "PUT",
        "/b/routing",
        json!({"scope": "team", "scope_id": "nope"}),
    )
    .await;
    assert_eq!(s, 400);
    let (s, _) = call(
        &a,
        "PUT",
        "/b/routing",
        json!({"cel_expression": "complexity_tier == 'SIMPLE'"}),
    )
    .await;
    assert_eq!(s, 400);
    // A config save leaves both alone.
    let (_, v) = call(&a, "PUT", "/a", json!({"classifier": "decision"})).await;
    assert_eq!(v["targets"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn status_and_classify() {
    let a = app().await;
    call(
        &a,
        "POST",
        "",
        json!({"id": "a", "name": "a", "classifier": "decision"}),
    )
    .await;
    let (s, v) = call(&a, "GET", "/a/status", Value::Null).await;
    assert_eq!((s, &v["state"]), (200, &json!("disabled")));
    let (s, _) = call(&a, "POST", "/a/status/retry", Value::Null).await;
    assert_eq!(s, 409);
    let (s, _) = call(&a, "GET", "/zz/status", Value::Null).await;
    assert_eq!(s, 404);
    for bad in [
        json!({"inputs": []}),
        json!({"inputs": [{"text": " "}]}),
        json!({"inputs": [{"text": "x", "expected_teir": "SIMPLE"}]}),
        json!({"inputs": [{"text": "x", "expected_tier": "HARD"}]}),
        json!({"inputs": [{"text": "x".repeat(33 * 1024)}]}),
    ] {
        let (s, _) = call(&a, "POST", "/a/classify", bad).await;
        assert_eq!(s, 400);
    }
    // No decision model is configured: unclassified, not an error.
    let (s, v) = call(
        &a,
        "POST",
        "/a/classify",
        json!({"inputs": [{"id": "r", "text": "hi", "expected_tier": "simple"}]}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["results"][0]["correct"], json!(false));
    assert_eq!(
        v["summary"]["confusion"]["SIMPLE"]["UNCLASSIFIED"],
        json!(1)
    );
}
