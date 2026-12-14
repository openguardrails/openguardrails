//! Ported from Bifrost `vllm/decision_test.go`, `sgl/decision_test.go`,
//! `openai/decision_test.go` and the host-specific conversions.

use ogr_core::{Context, ProviderConfig};
use ogr_schemas::decision::{DecisionLevel, DecisionQuestion, DecisionScalar};
use serde_json::json;

use super::*;
use crate::typesafe::tests::mock;

fn req(input: Value) -> DecisionRequest {
    DecisionRequest {
        model: "m".into(),
        input: serde_json::from_value(input).unwrap(),
        questions: vec![DecisionQuestion {
            kind: DecisionType::Score,
            name: Some("s".into()),
            levels: Some(vec![
                DecisionLevel {
                    label: "low".into(),
                    description: None,
                },
                DecisionLevel {
                    label: String::new(),
                    description: None,
                },
            ]),
            ..Default::default()
        }],
        safety_identifier: Some("u1".into()),
        ..Default::default()
    }
}

#[test]
fn native_name_rules() {
    assert!(DecisionHost::Vllm.native("anything"));
    assert!(DecisionHost::Ollama.native("nimble-latest"));
    assert!(DecisionHost::Ollama.native("ngila-jev-9"));
    assert!(!DecisionHost::Ollama.native("llama3.2"));
    assert!(DecisionHost::Perplexity.native("pplx-decider-v1.1-27b"));
    assert!(DecisionHost::Baseten.native("decision-models/baseten-joey-2b-latest"));
    assert!(DecisionHost::OpenAi.native("gpt-6-luna-2026-10-01"));
    assert!(!DecisionHost::OpenAi.native("gpt-4o"));
    assert!(!DecisionHost::None.native("x"));
}

#[test]
fn image_splitting() {
    let r = req(json!([{"role": "user", "content": [
        {"type": "input_text", "text": "a"},
        {"type": "input_image", "image_url": "data:image/png;base64,QUJD", "detail": "low"}]}]));
    let (input, images) = split_images(&r.input).unwrap();
    assert_eq!(images, vec!["data:image/png;base64,QUJD"]);
    assert_eq!(input.messages()[0].content.parts().len(), 1);
    let (_, state) = extract_images(&r.input).unwrap();
    assert_eq!(
        state.unwrap(),
        json!(["a", {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD", "detail": "low"}}])
    );
    assert_eq!(ollama_image("data:image/png;base64,QUJD".into()), "QUJD");
    let bad = req(json!([{"role": "user", "content": [{"type": "input_image"}]}]));
    assert!(split_images(&bad.input).is_err());
}

#[test]
fn baseten_wraps_messages() {
    let r = req(
        json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": [{"type": "output_text", "text": "yo"}]}]),
    );
    let DecisionInput::Structured(v) = baseten_input(&r).unwrap() else {
        panic!()
    };
    assert_eq!(
        v["messages"][1]["content"][0],
        json!({"type": "text", "text": "yo"})
    );
    let bad = req(json!([{"role": "system", "content": "x"}]));
    assert!(baseten_input(&bad).is_err());
}

#[test]
fn openai_request_and_response() {
    let mut r = req(json!({"k": 1}));
    r.questions.push(DecisionQuestion {
        kind: DecisionType::Predicate,
        instructions: Some(DecisionText::new("Is it?")),
        criteria: Some(decision::DecisionCriteria {
            true_: Some(DecisionText::new("yes")),
            false_: None,
        }),
        ..Default::default()
    });
    let b = to_openai_request(&r).unwrap();
    assert_eq!(b["input"], json!("{\"k\":1}"));
    assert_eq!(b["questions"][0]["levels"][1]["label"], json!("1"));
    assert_eq!(
        b["questions"][1]["instructions"],
        json!("Is it? Meaning (answer: meaning): true=yes")
    );
    assert_eq!(b["safety_identifier"], json!("u1"));
    let resp = json!({"model": "gpt-6-luna", "answers": [
        {"type": "score", "score": 0.4},
        {"type": "predicate", "probability": 0.2}
    ], "usage": {"input_tokens": 5, "output_tokens": 1}});
    let d = from_openai_response(&resp, &r).unwrap();
    assert_eq!(d.answers[0].name.as_deref(), Some("s"));
    assert_eq!(d.answers[0].legend["0"], json!("low"));
    assert_eq!(d.usage.unwrap().total_tokens, 6);
    let wrong = json!({"answers": [{"type": "choice"}, {"type": "predicate"}]});
    assert!(from_openai_response(&wrong, &r).is_err());
    let mut empty = r.clone();
    empty.input = DecisionInput::Null;
    assert!(to_openai_request(&empty).is_err());
}

#[test]
fn engine_errors() {
    assert_eq!(
        parse_engine_error(404, br#"{"detail":"Not Found"}"#)
            .error
            .message,
        "Not Found"
    );
    assert_eq!(
        parse_engine_error(401, br#"{"error":"Unauthorized"}"#)
            .error
            .message,
        "Unauthorized"
    );
    assert_eq!(
        parse_engine_error(422, br#"{"detail":[{"loc":["body","x"],"msg":"bad"}]}"#)
            .error
            .message,
        "x: bad"
    );
}

#[tokio::test]
async fn vllm_round_trip() {
    let (base, seen) = mock(
        "/v1/systemone",
        json!({"id": "v1", "model": "m", "answers": {"s": {"type": "score", "score": 0.5, "probabilities": {"0": 0.5, "1": 0.5}}}}),
    )
    .await;
    let mut cfg = ProviderConfig::default();
    cfg.network_config.base_url = Some(format!("{base}/v1"));
    let p = crate::create("vllm", &cfg).unwrap();
    let ctx = Context::new(ogr_schemas::RequestType::Decision);
    let r = req(json!([{"role": "user", "content": [
        {"type": "input_text", "text": "a"},
        {"type": "input_image", "image_url": "https://x/img.png"}]}]));
    let d = p.decision(&ctx, None, &r).await.unwrap();
    assert_eq!(d.id, "v1");
    assert_eq!(
        d.answers[0].probabilities[0].value,
        DecisionScalar::Num(0.0)
    );
    let body: Value = serde_json::from_slice(&seen.lock().unwrap()[0].1).unwrap();
    assert_eq!(body["images"], json!(["https://x/img.png"]));
    // Undescribed levels are given their label, or their index.
    assert_eq!(body["questions"]["s"]["criteria"], json!(["low", "1"]));
    // Empty input is rejected locally.
    let mut e = r.clone();
    e.input = DecisionInput::Null;
    assert!(p.decision(&ctx, None, &e).await.is_err());
    // A chat-only provider is unsupported.
    let g = crate::create("groq", &ProviderConfig::default()).unwrap();
    let err = g.decision(&ctx, None, &r).await.unwrap_err();
    assert_eq!(err.error.code.as_deref(), Some("unsupported_operation"));
}

#[tokio::test]
async fn openrouter_user_and_cost() {
    let (base, seen) = mock(
        "/alpha/decisions",
        json!({"id": "or1", "model": "m", "answers": {"s": {"type": "score", "score": 1.0}},
               "usage": {"input_tokens": 2, "output_tokens": 0, "cost": 0.001}}),
    )
    .await;
    let mut cfg = ProviderConfig::default();
    cfg.network_config.base_url = Some(base);
    let p = crate::create("openrouter", &cfg).unwrap();
    let key = Key {
        value: "k".into(),
        ..Default::default()
    };
    let ctx = Context::new(ogr_schemas::RequestType::Decision);
    let d = p
        .decision(&ctx, Some(&key), &req(json!("text")))
        .await
        .unwrap();
    assert_eq!(d.usage.unwrap().extra["cost"]["total_cost"], json!(0.001));
    let body: Value = serde_json::from_slice(&seen.lock().unwrap()[0].1).unwrap();
    assert_eq!(body["user"], json!("u1"));
    assert_eq!(body["state"], json!("text"));
}
