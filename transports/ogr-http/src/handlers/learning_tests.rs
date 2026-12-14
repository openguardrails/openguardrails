//! Router learning API tests: subjects, the mode switch, outcomes against request logs
//! (validation, idempotency, conflicts), reset, router validation.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use ogr_framework::logstore::{Log, LogStore};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::{SharedState, test_state};

async fn app() -> (Router, SharedState, LogStore) {
    let logs = LogStore::open_memory().await.unwrap();
    let state = test_state(Some(logs.clone())).await;
    let app = super::routes()
        .merge(super::super::model_routers::routes())
        .merge(super::super::governance::routes())
        .with_state(state.clone());
    (app, state, logs)
}

async fn call(app: &Router, method: &str, path: &str, body: Value) -> (u16, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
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

async fn rule(app: &Router) -> String {
    let (s, v) = call(
        app,
        "POST",
        "/api/governance/routing-rules",
        json!({"name": "pick", "cel_expression": "model == \"auto\"",
               "targets": [{"provider": "openai", "model": "gpt-4o-mini", "weight": 1},
                           {"provider": "openai", "model": "gpt-4o", "weight": 1}]}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    v["rule"]["id"].as_str().unwrap().to_string()
}

async fn log(logs: &LogStore, id: &str, model: &str, meta: Value) {
    logs.insert_log(&Log {
        id: id.into(),
        provider: "openai".into(),
        model: model.into(),
        status: "success".into(),
        routing_rule_id: None,
        metadata: Some(meta),
        timestamp: chrono::Utc::now(),
        created_at: chrono::Utc::now(),
        ..Default::default()
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn subjects_mode_switch_outcomes_and_reset() {
    let (a, _state, logs) = app().await;
    let id = rule(&a).await;
    let subject = format!("rule:{id}");
    let (s, v) = call(&a, "GET", "/api/routing/learning", Value::Null).await;
    assert_eq!(s, 200);
    assert_eq!(v["live"], false);
    assert_eq!(v["subjects"][0]["subject"], json!(subject));
    assert_eq!(v["subjects"][0]["learning"]["mode"], "off");

    // Mode switch through the learning endpoint; bad values are refused.
    let path = format!("/api/routing/learning/{subject}");
    let (s, _) = call(&a, "PUT", &path, json!({"mode": "sometimes"})).await;
    assert_eq!(s, 400);
    let (s, v) = call(
        &a,
        "PUT",
        &path,
        json!({"mode": "observe", "min_samples": 3}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["learning"]["mode"], "observe");
    assert_eq!(v["learning"]["min_samples"], 3.0);
    let (_, v) = call(
        &a,
        "GET",
        &format!("/api/governance/routing-rules/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["rule"]["learning"]["mode"], "observe");

    // An outcome against a log the rule routed.
    let meta = json!({"ogr_learning": {"subject": subject, "candidates": ["openai/gpt-4o-mini", "openai/gpt-4o"]}});
    log(&logs, "log-1", "gpt-4o", meta.clone()).await;
    let (s, _) = call(
        &a,
        "POST",
        "/api/routing/outcomes",
        json!({"log_id": "log-1", "outcome": "maybe"}),
    )
    .await;
    assert_eq!(s, 400);
    let (s, _) = call(
        &a,
        "POST",
        "/api/routing/outcomes",
        json!({"log_id": "nope", "outcome": "success"}),
    )
    .await;
    assert_eq!(s, 404);
    let (s, _) = call(
        &a,
        "POST",
        "/api/routing/outcomes",
        json!({"log_id": "log-1", "outcome": "success", "route": "openai/gpt-4o-mini"}),
    )
    .await;
    assert_eq!(s, 409, "the route did not serve it");
    let body = json!({"log_id": "log-1", "outcome": "success", "reason": "tests pass"});
    let (s, v) = call(&a, "POST", "/api/routing/outcomes", body.clone()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["duplicate"], false);
    assert_eq!(v["outcome"]["counted"], true);
    assert_eq!(v["outcome"]["route"], "openai/gpt-4o");
    let (s, v) = call(&a, "POST", "/api/routing/outcomes", body).await;
    assert_eq!((s, v["duplicate"].clone()), (200, json!(true)));
    let (s, _) = call(
        &a,
        "POST",
        "/api/routing/outcomes",
        json!({"log_id": "log-1", "score": 0.2}),
    )
    .await;
    assert_eq!(s, 409);
    let (s, v) = call(&a, "GET", "/api/routing/outcomes/log-1", Value::Null).await;
    assert_eq!(
        (s, v["outcome"]["outcome"].clone()),
        (200, json!("success"))
    );
    let (_, v) = call(
        &a,
        "GET",
        &format!("/api/routing/outcomes?subject={subject}"),
        Value::Null,
    )
    .await;
    assert_eq!(v["count"], 1);

    let (_, v) = call(&a, "GET", &path, Value::Null).await;
    assert_eq!(v["samples"], 1.0);
    assert_eq!(v["outcomes"][0]["log_id"], "log-1");
    let arm = v["arms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["route"] == "openai/gpt-4o")
        .unwrap()
        .clone();
    assert_eq!(arm["successes"], 1.0);

    // A log no rule or router routed has nothing to learn.
    log(&logs, "log-2", "gpt-4o", json!({})).await;
    let (s, _) = call(
        &a,
        "POST",
        "/api/routing/outcomes",
        json!({"log_id": "log-2", "outcome": "failure"}),
    )
    .await;
    assert_eq!(s, 422);

    let (s, v) = call(&a, "DELETE", &path, Value::Null).await;
    assert_eq!(s, 200, "{v}");
    let (_, v) = call(&a, "GET", &path, Value::Null).await;
    assert_eq!(v["samples"], 0.0);
    let (s, _) = call(&a, "GET", "/api/routing/learning/rule:missing", Value::Null).await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn routers_learn_only_over_candidates() {
    let (a, _state, _logs) = app().await;
    let (s, v) = call(
        &a,
        "POST",
        "/api/routing/model-routers",
        json!({"id": "tiers", "name": "tiers", "classifier": "decision", "learning": {"mode": "observe"}}),
    )
    .await;
    assert_eq!(s, 400, "{v}");
    let (s, v) = call(
        &a,
        "POST",
        "/api/routing/model-routers",
        json!({"id": "mf", "name": "mf", "classifier": "multi_factor", "learning": {"mode": "enforce"},
               "targets": [{"provider": "openai", "model": "gpt-4o-mini"}, {"provider": "openai", "model": "gpt-4o"}]}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["learning"]["mode"], "enforce");
    let (s, v) = call(&a, "GET", "/api/routing/learning/router:mf", Value::Null).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["kind"], "router");
    assert_eq!(v["arms"].as_array().unwrap().len(), 2);
    let (s, v) = call(
        &a,
        "PUT",
        "/api/routing/model-routers/mf",
        json!({"learning": {"mode": "off"}}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["learning"]["mode"], "off");
    let (s, _) = call(
        &a,
        "PUT",
        "/api/routing/model-routers/mf",
        json!({"learning": {"mode": "observe", "half_life": 3}}),
    )
    .await;
    assert_eq!(s, 400);
}
