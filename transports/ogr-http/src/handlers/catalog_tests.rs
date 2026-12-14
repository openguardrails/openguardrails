//! Model catalog, datasheet editor, pricing and complexity API shape tests.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::{SharedState, test_state};

async fn app() -> (Router, SharedState) {
    let state = test_state(None).await;
    state
        .store
        .upsert_provider("openai", &serde_json::Map::new())
        .await
        .unwrap();
    let k = json!({"id": "k1", "name": "main", "value": "sk-x", "models": ["*"]});
    state
        .store
        .insert_key("openai", k.as_object().unwrap())
        .await
        .unwrap();
    crate::handlers::providers::reload_providers(&state)
        .await
        .unwrap();
    (super::routes().with_state(state.clone()), state)
}

async fn call(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn model_details_parameters_and_base() {
    let (app, state) = app().await;
    let (s, v) = call(
        &app,
        "GET",
        "/api/models/details?provider=openai&query=gpt-4o-mini",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let m = &v["models"][0];
    assert_eq!(m["name"], json!("gpt-4o-mini"));
    assert_eq!(m["input_cost_per_token"], json!(1.5e-7));
    assert_eq!(m["accessible_by_keys"], json!(["k1"]));

    // a provider-scoped pricing override strikes through the catalog price
    state
        .store
        .doc_put(
            "pricing_override",
            "po",
            "po",
            &json!({"id": "po", "name": "cheap", "scope_kind": "provider", "provider_id": "openai",
                    "match_type": "exact", "pattern": "gpt-4o-mini",
                    "pricing_patch": "{\"input_cost_per_token\": 1e-7}"}),
        )
        .await
        .unwrap();
    state.governance.reload().await.unwrap();
    let (_, v) = call(
        &app,
        "GET",
        "/api/models/details?provider=openai&query=gpt-4o-mini",
        Value::Null,
    )
    .await;
    let m = &v["models"][0];
    assert_eq!(m["overridden_pricing"]["input_cost_per_token"], json!(1e-7));
    assert_eq!(m["applied_override_id"], json!("po"));
    assert_eq!(
        v["pricing_overrides"]["po"]["patch"]["input_cost_per_token"],
        json!(1e-7)
    );

    let (s, v) = call(
        &app,
        "GET",
        "/api/models/parameters?model=openai/gpt-4o",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["model_parameters"].is_array());
    let (s, _) = call(
        &app,
        "GET",
        "/api/models/parameters?model=nope",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (_, v) = call(
        &app,
        "GET",
        "/api/models/base?query=claude&limit=2",
        Value::Null,
    )
    .await;
    assert_eq!(v["models"].as_array().unwrap().len(), 2);
    assert!(v["total"].as_u64().unwrap() > 2);

    // editorial attributes
    let (s, _) = call(
        &app,
        "PUT",
        "/api/models/catalog",
        json!([{"model": "gpt-4o", "provider": "openai", "additional_attributes": {"tier": "flagship"}}]),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, v) = call(
        &app,
        "GET",
        "/api/models/details?provider=openai&query=gpt-4o&limit=50",
        Value::Null,
    )
    .await;
    let m = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "gpt-4o")
        .unwrap();
    assert_eq!(m["additional_attributes"]["tier"], json!("flagship"));
    let (s, _) = call(
        &app,
        "PUT",
        "/api/models/catalog",
        json!([{"model": "zzz", "provider": "openai"}]),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn datasheet_editor_roundtrip() {
    let (app, state) = app().await;
    let (s, v) = call(
        &app,
        "GET",
        "/api/models/datasheet?provider=anthropic&limit=5",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["count"], json!(5));
    assert!(v["total_count"].as_u64().unwrap() >= 5);

    let (s, v) = call(
        &app,
        "PUT",
        "/api/models/datasheet/overrides",
        json!({"provider": "openai", "model": "gpt-4o", "mode": "chat",
               "pricing_patch": {"output_cost_per_token": 2e-5}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["override"]["id"].as_str().unwrap().to_string();
    let (_, v) = call(
        &app,
        "GET",
        "/api/models/datasheet/entry?provider=openai&model=gpt-4o&mode=chat",
        Value::Null,
    )
    .await;
    assert_eq!(v["effective"]["output_cost_per_token"], json!(2e-5));
    assert_eq!(v["upstream"]["output_cost_per_token"], json!(1e-5));
    assert!(v["effective_params"].is_object());
    // the edit is what the gateway charges
    let usage = ogr_schemas::Usage {
        prompt_tokens: 0,
        completion_tokens: 1000,
        ..Default::default()
    };
    assert!((state.governance.cost(None, "openai", "gpt-4o", &usage) - 0.02).abs() < 1e-12);

    let (_, v) = call(
        &app,
        "GET",
        "/api/models/datasheet?overridden_only=true",
        Value::Null,
    )
    .await;
    assert_eq!(v["total_count"], json!(1));
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/models/datasheet/overrides/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(
        &app,
        "DELETE",
        "/api/models/datasheet/overrides/nope",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = call(
        &app,
        "PUT",
        "/api/models/datasheet/overrides",
        json!({"provider": "openai", "model": "gpt-4o", "bogus": 1}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, v) = call(&app, "POST", "/api/pricing/force-sync", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["status"], json!("success"));
    let (_, v) = call(&app, "GET", "/api/pricing/status", Value::Null).await;
    assert_eq!(v["source"], json!("embedded"));
}

#[tokio::test]
async fn complexity_config_roundtrip() {
    let (app, _) = app().await;
    let (s, v) = call(
        &app,
        "GET",
        "/api/routing/complexity-analyzer-config",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        v["keywords"]["complex_keywords"].as_array().unwrap().len(),
        50
    );

    let mut cfg = v.clone();
    cfg["classifier"] = json!("decision");
    cfg["decision"] = json!({"provider": "openai", "model": "gpt-4o-mini", "previous_message_count": 1,
                             "timeout": "1500ms", "criteria": {"COMPLEX": {"definition": "hard"}}});
    cfg["session"] = json!({"enabled": true});
    let (s, v) = call(&app, "PUT", "/api/routing/complexity-analyzer-config", cfg).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v) = call(
        &app,
        "GET",
        "/api/governance/complexity-analyzer-config",
        Value::Null,
    )
    .await;
    assert_eq!(v["classifier"], json!("decision"));

    let (s, _) = call(
        &app,
        "PUT",
        "/api/routing/complexity-analyzer-config",
        json!({"decision": {"criteria": {"HARD": {}}}}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, v) = call(
        &app,
        "GET",
        "/api/routing/complexity-analyzer-status",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], json!("disabled"));
    assert!(v["decision_defaults"]["criteria"]["SIMPLE"]["definition"].is_string());
    assert!(v["llm_default_prompt"].is_string());

    let (_, v) = call(
        &app,
        "POST",
        "/api/routing/complexity-analyzer-config/reset",
        Value::Null,
    )
    .await;
    assert_eq!(v["classifier"], json!("decision"));
    assert!(v["decision"].get("criteria").is_none());
}
