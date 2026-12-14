//! Ported from Bifrost `core/providers/typesafe/decision_test.go` (the cases
//! that matter for the Rust shapes) plus an HTTP round trip.

use std::sync::{Arc, Mutex};

use axum::{Router, body::Bytes, http::HeaderMap, routing::post};
use ogr_core::provider::CustomProviderConfig;
use ogr_schemas::decision::{DecisionChoice, DecisionLevel};
use serde_json::json;

use super::*;

fn q(kind: DecisionType, name: &str) -> DecisionQuestion {
    DecisionQuestion {
        kind,
        name: Some(name.into()),
        ..Default::default()
    }
}

fn mixed() -> DecisionRequest {
    DecisionRequest {
        model: "jev-latest".into(),
        input: DecisionInput::Text("ticket text".into()),
        questions: vec![
            DecisionQuestion {
                instructions: Some(DecisionText::new("Is it urgent?")),
                criteria: Some(DecisionCriteria {
                    true_: Some(DecisionText::new("urgent")),
                    false_: Some(DecisionText::Null),
                }),
                ..q(DecisionType::Predicate, "urgent")
            },
            DecisionQuestion {
                choices: Some(vec![
                    DecisionChoice::new("billing", Some(DecisionText::new("money"))),
                    DecisionChoice {
                        value: DecisionScalar::Bool(true),
                        description: None,
                    },
                ]),
                ..q(DecisionType::Choice, "category")
            },
            DecisionQuestion {
                levels: Some(vec![
                    DecisionLevel {
                        label: "0".into(),
                        description: Some(DecisionText::new("calm")),
                    },
                    DecisionLevel {
                        label: "angry".into(),
                        description: Some(DecisionText::new("very")),
                    },
                ]),
                ..q(DecisionType::Score, "tone")
            },
            q(DecisionType::Span, "secrets"),
        ],
        ..Default::default()
    }
}

#[test]
fn to_typesafe_request_mixed_kinds() {
    let n = to_typesafe_request(&mixed()).unwrap();
    let v = serde_json::to_value(&n).unwrap();
    assert_eq!(v["state"], json!("ticket text"));
    assert_eq!(v["questions"]["urgent"]["type"], "noul");
    // An explicit null side is kept.
    assert_eq!(
        v["questions"]["urgent"]["criteria"],
        json!({"true": "urgent", "false": null})
    );
    assert_eq!(
        v["questions"]["category"]["criteria"],
        json!({"billing": "money", "true": null})
    );
    assert_eq!(
        v["questions"]["tone"]["criteria"],
        json!(["calm", "angry: very"])
    );
    assert_eq!(v["questions"]["secrets"], json!({"type": "span"}));
    assert!(v.get("assets").is_none());
}

#[test]
fn to_typesafe_request_rejections() {
    let mut r = mixed();
    r.questions = vec![q(DecisionType::Choice, "c")];
    assert!(to_typesafe_request(&r).is_err());
    r.questions = vec![DecisionQuestion {
        choices: Some(vec![]),
        ..q(DecisionType::Choice, "c")
    }];
    assert!(to_typesafe_request(&r).is_err());
    r.questions = vec![DecisionQuestion {
        choices: Some(vec![
            DecisionChoice::new("a", None),
            DecisionChoice::new("a", None),
        ]),
        ..q(DecisionType::Choice, "c")
    }];
    assert!(to_typesafe_request(&r).is_err());
    r.questions = vec![q(DecisionType::Score, "s")];
    assert!(to_typesafe_request(&r).is_err());
    r.questions = vec![q(DecisionType::Refusal, "r")];
    assert!(to_typesafe_request(&r).is_err());
    r.questions = vec![];
    assert!(to_typesafe_request(&r).is_err());
    // An inline image would be read as text.
    let mut r = mixed();
    r.input = serde_json::from_value(json!([{"role": "user", "content": [
        {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]}]))
    .unwrap();
    assert!(to_typesafe_request(&r).is_err());
}

#[test]
fn assets_move_to_the_assets_map() {
    let png = b"\x89PNG\r\n\x1a\nrest".to_vec();
    let mut r = mixed();
    r.input = DecisionInput::Messages(vec![DecisionInputMessage {
        role: "user".into(),
        content: DecisionInputContent::Parts(vec![
            DecisionInputPart::text("look at img1"),
            DecisionInputPart {
                kind: part_type::IMAGE.into(),
                id: Some("img1".into()),
                data: DecisionData::File(png.clone()),
                ..Default::default()
            },
        ]),
        ..Default::default()
    }]);
    assert!(uses_images(&r));
    let n = to_typesafe_request(&r).unwrap();
    assert_eq!(n.state, json!("look at img1"));
    assert_eq!(n.assets["img1"].format, "png");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&n.assets["img1"].data_base64)
            .unwrap(),
        png
    );
    // Round trip through the native route.
    let back = to_decision_request(TypesafeDecisionRequest {
        state: n.state.clone(),
        model: "jev".into(),
        questions: n.questions.clone(),
        assets: n.assets.clone(),
        state_set: true,
        ..Default::default()
    })
    .unwrap();
    assert!(back.input.has_asset_parts());
}

#[test]
fn audio_parts_become_audio_assets() {
    let wav = b"RIFF....WAVEfmt ".to_vec();
    let mut r = mixed();
    r.input = DecisionInput::Messages(vec![DecisionInputMessage {
        role: "user".into(),
        content: DecisionInputContent::Parts(vec![
            DecisionInputPart::text("listen to a1"),
            DecisionInputPart {
                kind: part_type::FILE.into(),
                id: Some("a1".into()),
                mime_type: Some("audio/wav".into()),
                data: DecisionData::File(wav.clone()),
                ..Default::default()
            },
        ]),
        ..Default::default()
    }]);
    let n = to_typesafe_request(&r).unwrap();
    assert_eq!(n.assets["a1"].kind, "audio");
    assert_eq!(n.assets["a1"].format, "wav");
    let back = to_decision_request(TypesafeDecisionRequest {
        state: n.state.clone(),
        model: "jev".into(),
        questions: n.questions.clone(),
        assets: n.assets.clone(),
        state_set: true,
        ..Default::default()
    })
    .unwrap();
    let parts = back.input.messages()[0].content.parts();
    assert!(parts[1].is_audio() && parts[1].is_asset());
    assert_eq!(parts[1].data.file(), Some(&wav[..]));
}

#[test]
fn response_conversion_all_kinds() {
    let req = mixed();
    let native: TypesafeDecisionResponse = serde_json::from_value(json!({
        "id": "d1", "object": "structured_decision", "created": 1, "model": "jev-latest",
        "answers": {
            "urgent": {"type": "noul", "noul": 0.0, "probabilities": {"yes": 0.0, "no": 1.0}},
            "category": {"type": "choice", "choice": "true", "probabilities": {"billing": 0.25, "true": 0.75}, "confidence": 0.5},
            "tone": {"type": "score", "score": 0.5, "legend": {"0": "calm", "1": {"x": 1}}},
            "secrets": {"type": "span", "spans": [{"path": "", "start": 0, "end": 6, "text": "ticket", "confidence": 0.9}]}
        },
        "usage": {"input_tokens": 10, "output_tokens": 0, "state_tokens": 7}
    }))
    .unwrap();
    let r = to_decision_response(&native, &req, "typesafe").unwrap();
    assert_eq!(r.id, "d1");
    assert_eq!(r.answers[0].probability, Some(0.0));
    assert_eq!(r.answers[1].choice, Some(DecisionScalar::Bool(true)));
    assert_eq!(
        r.answers[1].probabilities[0].value,
        DecisionScalar::Str("billing".into())
    );
    assert_eq!(r.answers[2].legend["1"], json!({"x": 1}));
    assert_eq!(r.answers[3].spans.as_ref().unwrap()[0].end, 6);
    let u = r.usage.as_ref().unwrap();
    assert_eq!((u.prompt_tokens, u.total_tokens), (10, 10));
    assert_eq!(u.extra["state_tokens"], json!(7));

    // Back to the native shape.
    let back = to_native_response(&r);
    assert_eq!(back.answers["category"].choice.as_deref(), Some("true"));
    assert_eq!(back.answers["urgent"].noul, Some(0.0));
    assert_eq!(back.usage.as_ref().unwrap().state_tokens, Some(7));

    // Failures: missing answer, wrong type, out of range.
    let mut bad = native.clone();
    bad.answers.remove("tone");
    assert!(to_decision_response(&bad, &req, "t").is_err());
    let mut bad = native.clone();
    bad.answers.get_mut("tone").unwrap().kind = "noul".into();
    assert!(to_decision_response(&bad, &req, "t").is_err());
    let mut bad = native;
    bad.answers.get_mut("urgent").unwrap().noul = Some(1.5);
    assert!(to_decision_response(&bad, &req, "t").is_err());
}

#[test]
fn native_request_null_state_and_kind_alias() {
    let n = TypesafeDecisionRequest::from_value(json!({
        "model": "jev", "state": null,
        "questions": {"b": {"kind": "noul", "criteria": {"false": null}}, "a": {"type": "choice", "criteria": {"y": "yes", "x": null}}},
        "min_confidence": 0.4
    }))
    .unwrap();
    assert!(n.state_set);
    assert_eq!(n.extra_params["min_confidence"], json!(0.4));
    let r = to_decision_request(n).unwrap();
    assert_eq!(r.input, DecisionInput::Null);
    // Sorted by name; choices sorted by option.
    assert_eq!(r.questions[0].name.as_deref(), Some("a"));
    assert_eq!(r.questions[0].choices()[0].key().unwrap(), "x");
    assert_eq!(
        r.questions[1].criteria.as_ref().unwrap().false_,
        Some(DecisionText::Null)
    );
    // Missing state.
    let n = TypesafeDecisionRequest::from_value(
        json!({"model": "m", "questions": {"a": {"type": "noul"}}}),
    )
    .unwrap();
    assert!(to_decision_request(n).is_err());
    let n = TypesafeDecisionRequest::from_value(
        json!({"model": "m", "state": "x", "questions": {"a": {"type": "nope"}}}),
    )
    .unwrap();
    assert!(to_decision_request(n).is_err());
}

#[test]
fn errors_and_envelopes() {
    let e = parse_typesafe_error(
        422,
        br#"{"detail":[{"loc":["body","questions","a"],"msg":"bad"},{"msg":"worse"}]}"#,
    );
    assert_eq!(e.error.message, "questions.a: bad; worse");
    assert_eq!(e.status(), 422);
    assert!(native_error_body(&e)["detail"].is_array());
    let e = parse_typesafe_error(
        401,
        br#"{"detail":{"error_type":"auth","message":"no key"}}"#,
    );
    assert_eq!(
        (e.error.message.as_str(), e.error.kind.as_deref()),
        ("no key", Some("auth"))
    );
    let e = parse_typesafe_error(
        400,
        br#"{"errors":[{"code":1,"message":"a"},{"message":"b"}],"success":false}"#,
    );
    assert_eq!(e.error.message, "a; b");
    assert_eq!(
        native_error_body(&OgrError::bad_request("x")),
        json!({"detail": {"error_type": "invalid_request_error", "message": "x"}})
    );
    assert!(unwrap_result_envelope(json!({"success": false, "errors": []})).is_err());
    assert_eq!(
        unwrap_result_envelope(json!({"result": {"answers": {}}, "success": true})).unwrap(),
        json!({"answers": {}})
    );
    assert_eq!(
        unwrap_result_envelope(json!({"answers": {}, "result": 1})).unwrap(),
        json!({"answers": {}, "result": 1})
    );
}

type Seen = Arc<Mutex<Vec<(HeaderMap, Bytes)>>>;

/// A mock systemone server answering `reply` and recording each request.
pub(crate) async fn mock(path: &'static str, reply: Value) -> (String, Seen) {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let app = Router::new().route(
        path,
        post(move |h: HeaderMap, b: Bytes| {
            let s = s.clone();
            let reply = reply.clone();
            async move {
                s.lock().unwrap().push((h, b));
                axum::Json(reply)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn provider_round_trip_and_openguardrails_defaults() {
    let (base, seen) = mock(
        "/v1/systemone",
        json!({"id": "x1", "object": "structured_decision", "created": 1, "model": "jev-latest",
               "answers": {"p": {"type": "noul", "noul": 0.9}}, "usage": {"input_tokens": 3, "output_tokens": 0}}),
    )
    .await;
    let mut cfg = ProviderConfig::default();
    cfg.network_config.base_url = Some(format!("{base}/"));
    let p = crate::create("typesafe", &cfg).unwrap();
    assert!(p.decision_native("anything"));
    let key = Key {
        value: "sk-test".into(),
        ..Default::default()
    };
    let req = DecisionRequest {
        model: "jev-latest".into(),
        input: DecisionInput::Structured(json!({"phase": "input"})),
        questions: vec![q(DecisionType::Predicate, "p")],
        ..Default::default()
    };
    let ctx = Context::new(ogr_schemas::RequestType::Decision);
    let r = p.decision(&ctx, Some(&key), &req).await.unwrap();
    assert_eq!(r.answers[0].probability, Some(0.9));
    assert_eq!(r.native_response.as_ref().unwrap()["id"], "x1");
    let (h, b) = seen.lock().unwrap()[0].clone();
    assert_eq!(h["authorization"], "Bearer sk-test");
    let body: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(body["state"], json!({"phase": "input"}));
    assert_eq!(body["questions"]["p"]["type"], "noul");
    // Chat is unsupported; the default base URL and pinned catalog apply.
    assert!(p.chat(&ctx, None, &ChatRequest::default()).await.is_err());
    let dflt = TypesafeProvider::new(
        "typesafe",
        SystemOneService::Typesafe,
        &ProviderConfig::default(),
    )
    .unwrap();
    assert_eq!(dflt.base_url, TYPESAFE_DEFAULT_BASE_URL);
    assert!(dflt.use_pinned_models);
    // allowed_requests gate on a custom provider.
    let mut c = cfg.clone();
    c.custom_provider_config = Some(CustomProviderConfig {
        base_provider_type: "typesafe".into(),
        is_key_less: true,
        extra: json!({"allowed_requests": {"decisions": false}})
            .as_object()
            .unwrap()
            .clone(),
    });
    let p = crate::create("my-s1", &c).unwrap();
    assert!(!p.requires_key());
    assert!(p.decision(&ctx, None, &req).await.is_err());
}

#[tokio::test]
async fn multipart_assets_and_images_header() {
    let (base, seen) = mock(
        "/v1/systemone",
        json!({"model": "jev", "answers": {"b": {"type": "box", "box": {"top": 0, "bottom": 1, "left": 0, "right": 1}}}}),
    )
    .await;
    let mut cfg = ProviderConfig::default();
    cfg.network_config.base_url = Some(base);
    let p = crate::create("typesafe", &cfg).unwrap();
    let req = DecisionRequest {
        model: "jev".into(),
        input: DecisionInput::Messages(vec![DecisionInputMessage {
            role: "user".into(),
            content: DecisionInputContent::Parts(vec![
                DecisionInputPart::text("find it in pic"),
                DecisionInputPart {
                    kind: part_type::IMAGE.into(),
                    id: Some("pic".into()),
                    name: Some("file1".into()),
                    data: DecisionData::File(vec![0xFF, 0xD8, 0xFF, 1]),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }]),
        questions: vec![q(DecisionType::Box, "b")],
        ..Default::default()
    };
    let ctx = Context::new(ogr_schemas::RequestType::Decision);
    let r = p.decision(&ctx, None, &req).await.unwrap();
    assert_eq!(r.answers[0].bbox.unwrap().bottom, 1.0);
    let (h, b) = seen.lock().unwrap()[0].clone();
    assert_eq!(h[IMAGES_HEADER], "true");
    assert!(
        h["content-type"]
            .to_str()
            .unwrap()
            .starts_with("multipart/form-data")
    );
    let body = String::from_utf8_lossy(&b);
    assert!(body.contains("name=\"request\""));
    assert!(body.contains("name=\"file1\"; filename=\"file1\""));
    assert!(body.contains("\"part\":\"file1\""));
}
