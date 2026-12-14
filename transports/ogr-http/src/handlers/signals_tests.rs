//! Signals API tests: CRUD and validation, presets, the test endpoints, the
//! routing rule test, the System-1 model setting and `signal` routers.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use ogr_core::{Context, Key, Provider, ProviderConfig, ProviderRegistry};
use ogr_schemas::decision::{DecisionAnswer, DecisionRequest, DecisionResponse, DecisionType};
use ogr_schemas::{ChatRequest, ChatResponse, OgrError};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::{SharedState, test_state};

/// Answers every choice with its first key (p=0.8), every predicate 0.7.
struct Judge;

#[async_trait]
impl Provider for Judge {
    fn name(&self) -> &str {
        "s1"
    }
    fn requires_key(&self) -> bool {
        false
    }
    fn decision_native(&self, _: &str) -> bool {
        true
    }
    async fn decision(
        &self,
        _: &Context,
        _: Option<&Key>,
        req: &DecisionRequest,
    ) -> Result<DecisionResponse, OgrError> {
        Ok(DecisionResponse {
            answers: req
                .questions
                .iter()
                .map(|q| DecisionAnswer {
                    kind: q.kind,
                    name: q.name.clone(),
                    choice: (q.kind == DecisionType::Choice).then(|| q.choices()[0].value.clone()),
                    probability: (q.kind == DecisionType::Predicate).then_some(0.7),
                    confidence: Some(0.8),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }
    async fn chat(
        &self,
        _: &Context,
        _: Option<&Key>,
        _: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        unreachable!()
    }
    async fn chat_stream(
        &self,
        _: &Context,
        _: Option<&Key>,
        _: &ChatRequest,
    ) -> Result<ogr_core::provider::ChunkStream, OgrError> {
        unreachable!()
    }
}

async fn app() -> (Router, SharedState) {
    let state = test_state(None).await;
    let mut reg = ProviderRegistry::default();
    reg.insert("s1", Arc::new(Judge), ProviderConfig::default());
    state.engine.set_providers(reg);
    state.governance.set_engine(Arc::downgrade(&state.engine));
    let app = super::routes()
        .merge(super::super::model_routers::routes())
        .merge(super::super::governance::routes())
        .merge(super::super::projections::routes())
        .merge(super::super::import::routes())
        .merge(super::super::config::routes())
        .with_state(state.clone());
    (app, state)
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

const BASE: &str = "/api/routing/signals";

fn kind() -> Value {
    json!({"name": "kind", "question": {"type": "choice", "instructions": "What kind?",
        "choices": [{"key": "code"}, {"key": "chat"}]}})
}

#[tokio::test]
async fn crud_and_validation() {
    let (a, _) = app().await;
    let (s, v) = call(&a, "POST", BASE, kind()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["signal"]["input"],
        json!({"turns": 1, "include_system": false, "media": false, "scan": false})
    );
    assert!(v["signal"]["created_at"].is_string());
    let (s, _) = call(&a, "POST", BASE, kind()).await;
    assert_eq!(s, 409);
    for bad in [
        json!({"name": "Kind", "question": {"type": "predicate", "instructions": "x"}}),
        json!({"name": "a", "question": {"type": "span", "instructions": "x"}}),
        json!({"name": "a", "question": {"type": "predicate", "instructions": "x"}, "modle": "x"}),
        json!({"preset": "nope"}),
    ] {
        let (s, v) = call(&a, "POST", BASE, bad.clone()).await;
        assert_eq!(s, 400, "{bad} {v}");
    }
    let (s, v) = call(
        &a,
        "PUT",
        &format!("{BASE}/kind"),
        json!({"min_confidence": 0.7, "model": "s1/other"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["signal"]["min_confidence"], json!(0.7));
    assert_eq!(v["signal"]["question"]["choices"][0]["key"], json!("code"));
    let (s, _) = call(
        &a,
        "PUT",
        &format!("{BASE}/kind"),
        json!({"name": "renamed"}),
    )
    .await;
    assert_eq!(s, 400);
    let (s, _) = call(&a, "PUT", &format!("{BASE}/kind"), json!({"timeout_ms": 1})).await;
    assert_eq!(s, 400);
    let (s, v) = call(&a, "GET", BASE, Value::Null).await;
    assert_eq!((s, &v["count"]), (200, &json!(1)));
    assert_eq!(v["system_one"]["default_model"], json!("ngila/ngila-judge"));
    assert_eq!(v["system_one"]["provider_ready"], json!(false));
    let (s, _) = call(&a, "GET", &format!("{BASE}/nope"), Value::Null).await;
    assert_eq!(s, 404);

    // A signal a rule reads is not deleted.
    let (s, v) = call(
        &a,
        "POST",
        "/api/routing/rules",
        json!({"name": "coder", "cel_expression": "signals.kind == 'code'", "targets": [{"model": "m", "weight": 1}]}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = call(&a, "DELETE", &format!("{BASE}/kind"), Value::Null).await;
    assert_eq!(s, 409);
    assert!(v.to_string().contains("coder"), "{v}");
    let rule_id = {
        let (_, v) = call(&a, "GET", "/api/routing/rules", Value::Null).await;
        v["rules"][0]["id"].as_str().unwrap().to_string()
    };
    call(
        &a,
        "DELETE",
        &format!("/api/routing/rules/{rule_id}"),
        Value::Null,
    )
    .await;
    let (s, _) = call(&a, "DELETE", &format!("{BASE}/kind"), Value::Null).await;
    assert_eq!(s, 200);
}

#[tokio::test]
async fn presets_create_ordinary_signals() {
    let (a, _) = app().await;
    let (s, v) = call(&a, "GET", &format!("{BASE}/presets"), Value::Null).await;
    assert_eq!(s, 200);
    let ids: Vec<&str> = v["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "complexity",
            "domain",
            "needs_reasoning",
            "needs_tools",
            "needs",
            "sensitive_data",
            "language",
            "reask",
            "jailbreak",
            "pii",
            "safety",
            "subject",
            "fact_check",
            "user_feedback",
            "turn_relation",
            "modality",
            "refusal"
        ]
    );
    let (s, v) = call(
        &a,
        "POST",
        BASE,
        json!({"preset": "domain", "min_confidence": 0.8}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["signal"]["name"], json!("domain"));
    assert_eq!(v["signal"]["preset"], json!("domain"));
    assert_eq!(v["signal"]["min_confidence"], json!(0.8));
    let (s, v) = call(
        &a,
        "POST",
        BASE,
        json!({"preset": "domain", "name": "topic"}),
    )
    .await;
    assert_eq!((s, &v["signal"]["name"]), (200, &json!("topic")));
}

#[tokio::test]
async fn test_endpoints_ask_the_model() {
    let (a, state) = app().await;
    state
        .store
        .update_client_config(&json!({"system_one": {"default_model": "s1/judge"}}))
        .await
        .unwrap();
    call(&a, "POST", BASE, kind()).await;
    let (s, v) = call(
        &a,
        "POST",
        &format!("{BASE}/kind/test"),
        json!({"text": "hello"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["known"], json!(true));
    assert_eq!(v["value"], json!("code"));
    assert_eq!(v["model"], json!("s1/judge"));
    // An unsaved signal, from an editor.
    let (s, v) = call(
        &a,
        "POST",
        &format!("{BASE}/test"),
        json!({"signal": {"name": "draft", "question": {"type": "predicate", "instructions": "x"}, "threshold": 0.9},
               "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (&v["value"], &v["probability"]),
        (&json!(false), &json!(0.7))
    );
    // A model the gateway does not serve: unknown, with the error.
    let (s, v) = call(
        &a,
        "POST",
        &format!("{BASE}/test"),
        json!({"signal": {"name": "x", "question": {"type": "predicate", "instructions": "x"}, "model": "nope/m"}, "text": "hi"}),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(v["known"], json!(false));
    assert!(v["error"].is_string(), "{v}");
    let (s, _) = call(&a, "POST", &format!("{BASE}/kind/test"), json!({})).await;
    assert_eq!(s, 400);

    // The routing rule test shows the signals in its trace.
    call(
        &a,
        "POST",
        "/api/routing/rules",
        json!({"name": "coder", "cel_expression": "signals.kind == 'code'", "targets": [{"model": "coder", "weight": 1}]}),
    )
    .await;
    let (s, v) = call(
        &a,
        "POST",
        "/api/routing/rules/test",
        json!({"model": "gpt-4o", "text": "write a parser"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["model"], json!("coder"));
    assert_eq!(v["signals"]["kind"], json!("code"));
    assert!(v["trace"].to_string().contains("Signal kind"), "{v}");
    let (s, _) = call(&a, "POST", "/api/routing/rules/test", json!({"text": "x"})).await;
    assert_eq!(s, 400);
}

#[tokio::test]
async fn system_one_model_setting_and_router_defaults() {
    let (a, state) = app().await;
    let (s, _) = call(
        &a,
        "PUT",
        "/api/config",
        json!({"client_config": {"system_one": {"default_model": "nomodel"}}}),
    )
    .await;
    assert_eq!(s, 400);
    let (s, _) = call(
        &a,
        "PUT",
        "/api/config",
        json!({"client_config": {"system_one": {"default_model": "vllm/judge"}}}),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(state.governance.system_one_model(), "vllm/judge");

    // A new router is a decision router on the System-1 model.
    let (s, v) = call(
        &a,
        "POST",
        "/api/routing/model-routers",
        json!({"id": "r", "name": "r"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["classifier"], json!("decision"));
    assert_eq!(v["decision"]["provider"], json!("vllm"));
    assert_eq!(v["decision"]["model"], json!("judge"));

    // A signal router reads an existing choice signal; targets are keyed by choice.
    let body = json!({"id": "s", "name": "s", "classifier": "signal", "signal": "kind"});
    let (s, _) = call(&a, "POST", "/api/routing/model-routers", body.clone()).await;
    assert_eq!(s, 400, "the signal does not exist yet");
    call(&a, "POST", BASE, kind()).await;
    let (s, v) = call(&a, "POST", "/api/routing/model-routers", body).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = call(
        &a,
        "PUT",
        "/api/routing/model-routers/s/targets",
        json!({"targets": [{"key": "code", "model": "coder", "weight": 1}]}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["targets"][0]["key"], json!("code"));
    let (s, _) = call(
        &a,
        "PUT",
        "/api/routing/model-routers/r/targets",
        json!({"targets": [{"key": "code", "model": "coder", "weight": 1}]}),
    )
    .await;
    assert_eq!(s, 400, "a decision router's targets are tiers");
    assert!(
        state
            .governance
            .routers()
            .get("s")
            .unwrap()
            .signal
            .is_some()
    );
    let (s, v) = call(&a, "DELETE", &format!("{BASE}/kind"), Value::Null).await;
    assert_eq!(s, 409, "{v}");
}

#[tokio::test]
async fn projections_actions_and_the_decision_trace() {
    let (a, state) = app().await;
    state
        .store
        .update_client_config(&json!({"system_one": {"default_model": "s1/judge"}}))
        .await
        .unwrap();
    call(&a, "POST", BASE, kind()).await;
    const P: &str = "/api/routing/projections";
    let risk = json!({"name": "risk", "inputs": [{"signal": "kind", "label": "code", "weight": 1.0}],
        "bands": [{"name": "risk_high", "gte": 0.5}]});
    let (s, v) = call(&a, "POST", P, risk.clone()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["projection"]["cel"],
        json!(["risk", "risk_high", "risk_high_p"])
    );
    assert_eq!(call(&a, "POST", P, risk).await.0, 409);
    // A projection named like another one's band: 409.
    let (s, _) = call(
        &a,
        "POST",
        P,
        json!({"name": "risk_high", "inputs": [{"cel": "true"}]}),
    )
    .await;
    assert_eq!(s, 409);
    let (s, _) = call(
        &a,
        "POST",
        P,
        json!({"name": "bad", "inputs": [{"cel": "(("}]}),
    )
    .await;
    assert_eq!(s, 400);
    let (s, v) = call(&a, "PUT", &format!("{P}/risk"), json!({"description": "d"})).await;
    assert_eq!(s, 200, "{v}");
    assert!(v["projection"]["created_at"].is_string(), "{v}");

    // Rules: invalid actions and on_unknown are refused.
    let (s, _) = call(
        &a,
        "POST",
        "/api/routing/rules",
        json!({"name": "x", "targets": [], "actions": [{"type": "nope"}]}),
    )
    .await;
    assert_eq!(s, 400);
    let (s, _) = call(
        &a,
        "POST",
        "/api/routing/rules",
        json!({"name": "x", "targets": [], "on_unknown": "maybe"}),
    )
    .await;
    assert_eq!(s, 400);
    let (s, v) = call(
        &a,
        "POST",
        "/api/routing/rules",
        json!({
            "name": "risky", "cel_expression": "projections.risk_high", "on_unknown": "reject",
            "targets": [{"model": "safe", "weight": 1}],
            "actions": [{"type": "system_prompt", "system_prompt": "Be careful."},
                        {"type": "header_mutation", "add": [{"name": "X-Lane", "value": "risky"}]}]
        }),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    // The signal and the projection are in use.
    assert_eq!(
        call(&a, "DELETE", &format!("{P}/risk"), Value::Null)
            .await
            .0,
        409
    );
    assert_eq!(
        call(&a, "DELETE", &format!("{BASE}/kind"), Value::Null)
            .await
            .0,
        409
    );

    let (s, v) = call(
        &a,
        "POST",
        "/api/routing/rules/test",
        json!({"model": "gpt-4o", "text": "write a parser"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["model"], json!("safe"), "{v}");
    assert_eq!(v["projections"]["risk_high"], json!(true), "{v}");
    assert_eq!(v["decision"]["matched"], json!("risky"));
    assert_eq!(
        v["decision"]["actions"],
        json!(["system_prompt", "header_mutation"])
    );
    assert_eq!(
        v["request"]["messages"][0]["content"],
        json!("Be careful."),
        "{v}"
    );
    assert_eq!(
        v["request"]["headers"]["append"][0],
        json!(["x-lane", "risky"]),
        "{v}"
    );
}

const VSR: &str = r#"
recipes:
  - name: default
    signals:
      systemone:
        - name: kind
          question:
            type: choice
            instructions: What kind?
            choices: [{key: code}, {key: chat}]
      keywords:
        - name: urgent
          operator: OR
          keywords: [urgent]
    decisions:
      - name: coder
        priority: 10
        rules:
          operator: AND
          conditions:
            - {type: systemone, name: kind, label: code}
        modelRefs: [{model: coder}]
      - name: hurry
        priority: 20
        rules:
          operator: OR
          conditions:
            - {type: keyword, name: urgent}
        modelRefs: [{model: fast}, {model: slow}]
        algorithm: {type: multi_factor, multi_factor: {weights: {latency: 1}}}
        plugins:
          - type: header_mutation
            configuration:
              add: [{name: X-Lane, value: hurry}]
entrypoints:
  - model_names: [auto]
    recipe: default
"#;

#[tokio::test]
async fn import_vllm_sr_config() {
    let (a, state) = app().await;
    state
        .store
        .update_client_config(&json!({"system_one": {"default_model": "s1/judge"}}))
        .await
        .unwrap();
    const I: &str = "/api/routing/import/vllm-sr";
    assert_eq!(call(&a, "POST", I, json!({})).await.0, 400);
    assert_eq!(call(&a, "POST", I, json!({"config": "x: ["})).await.0, 400);
    let (s, v) = call(
        &a,
        "POST",
        I,
        json!({"config": VSR, "dry_run": true, "name": "demo"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["applied"], json!(false));
    assert_eq!(v["plan"]["rules"].as_array().unwrap().len(), 2);
    assert!(v["text"].as_str().unwrap().contains("model coder"), "{v}");
    assert_eq!(
        call(&a, "GET", BASE, Value::Null).await.1["count"],
        json!(0)
    );

    let (s, v) = call(&a, "POST", I, json!({"config": VSR, "name": "demo"})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["applied"], json!(true));
    let (_, sigs) = call(&a, "GET", BASE, Value::Null).await;
    assert_eq!(
        sigs["signals"][0]["origin"].as_str().unwrap()[..13],
        *"vllm-sr:demo@"
    );
    // The multi_factor decision's router, on its rule.
    const MR: &str = "/api/routing/model-routers";
    let (_, routers) = call(&a, "GET", MR, Value::Null).await;
    assert_eq!(routers["count"], json!(1), "{routers}");
    let r = &routers["routers"][0];
    assert_eq!(r["id"], json!("vllm-sr-demo-default-hurry"));
    assert_eq!(r["classifier"], json!("multi_factor"));
    assert_eq!(r["targets"].as_array().unwrap().len(), 2, "{r}");
    assert_eq!(
        r["routing"]["cel_expression"],
        json!("routing_rule == \"vllm-sr.demo.default.hurry\"")
    );
    assert_eq!(r["origin"].as_str().unwrap()[..13], *"vllm-sr:demo@");
    let (s, v) = call(
        &a,
        "POST",
        "/api/routing/rules/test",
        json!({"model": "auto", "text": "write a parser"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (&v["model"], &v["rule_name"]),
        (&json!("coder"), &json!("coder")),
        "{v}"
    );
    let (_, v) = call(
        &a,
        "POST",
        "/api/routing/rules/test",
        json!({"model": "auto", "text": "this is urgent"}),
    )
    .await;
    assert_eq!(v["model"], json!("fast"), "{v}");
    assert_eq!(
        v["request"]["headers"]["append"][0],
        json!(["x-lane", "hurry"]),
        "{v}"
    );
    let (_, v) = call(
        &a,
        "POST",
        "/api/routing/rules/test",
        json!({"model": "other", "text": "this is urgent"}),
    )
    .await;
    assert_eq!(v["matched"], json!(false), "{v}");

    // Importing again under the same name replaces the earlier import.
    let smaller = VSR.replace("      - name: hurry", "      - name: rushed");
    let (s, v) = call(&a, "POST", I, json!({"config": smaller, "name": "demo"})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["plan"]["remove"]["rules"].as_array().unwrap().len(),
        1,
        "{v}"
    );
    let (_, rules) = call(&a, "GET", "/api/routing/rules", Value::Null).await;
    let names: Vec<&str> = rules["rules"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["name"].as_str())
        .collect();
    assert!(
        names.contains(&"rushed") && !names.contains(&"hurry"),
        "{names:?}"
    );
    assert_eq!(
        v["plan"]["remove"]["routers"],
        json!(["vllm-sr-demo-default-hurry"])
    );
    let (_, routers) = call(&a, "GET", "/api/routing/model-routers", Value::Null).await;
    assert_eq!(routers["count"], json!(1), "{routers}");
    assert_eq!(
        routers["routers"][0]["id"],
        json!("vllm-sr-demo-default-rushed")
    );
}
