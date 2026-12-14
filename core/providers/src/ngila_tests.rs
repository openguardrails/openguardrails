use ogr_schemas::decision::{DecisionData, DecisionInputMessage, DecisionLevel, DecisionText};
use serde_json::json;

use super::*;
use crate::typesafe::tests::mock;

fn q(kind: DecisionType, name: &str) -> DecisionQuestion {
    DecisionQuestion {
        kind,
        name: Some(name.into()),
        instructions: Some(DecisionText::new("find it")),
        ..Default::default()
    }
}

fn asset(id: &str, mime: Option<&str>, kind: &str, data: &[u8]) -> DecisionInputPart {
    DecisionInputPart {
        kind: kind.into(),
        id: Some(id.into()),
        mime_type: mime.map(String::from),
        data: DecisionData::File(data.to_vec()),
        ..Default::default()
    }
}

fn with_parts(parts: Vec<DecisionInputPart>, questions: Vec<DecisionQuestion>) -> DecisionRequest {
    DecisionRequest {
        model: DEFAULT_MODEL.into(),
        input: DecisionInput::Messages(vec![DecisionInputMessage {
            role: "user".into(),
            content: DecisionInputContent::Parts(parts),
            ..Default::default()
        }]),
        questions,
        ..Default::default()
    }
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n0000";
const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0];
const MP4: &[u8] = b"\0\0\0\x18ftypisom0000";

#[test]
fn sniffs_the_formats_ngila_reads() {
    assert_eq!(sniff(PNG), Some(("image", "png")));
    assert_eq!(sniff(JPEG), Some(("image", "jpg")));
    assert_eq!(sniff(b"RIFF\0\0\0\0WAVEfmt "), Some(("audio", "wav")));
    assert_eq!(sniff(b"fLaC\0"), Some(("audio", "flac")));
    assert_eq!(sniff(b"ID3\x04"), Some(("audio", "mp3")));
    assert_eq!(sniff(MP4), Some(("video", "mp4")));
    assert_eq!(sniff(b"\0\0\0\x14ftypqt  "), Some(("video", "mov")));
    assert_eq!(sniff(b"\0\0\0\x18ftypheic"), None);
    assert_eq!(sniff(b"GIF89a"), None);
}

#[test]
fn span_and_scalar_questions_convert() {
    let mut score = q(DecisionType::Score, "tone");
    score.levels = Some(vec![
        DecisionLevel {
            label: "0".into(),
            description: Some(DecisionText::new("calm")),
        },
        DecisionLevel {
            label: "1".into(),
            description: Some(DecisionText::new("angry")),
        },
    ]);
    let req = DecisionRequest {
        model: String::new(),
        input: DecisionInput::Structured(json!({"notes": ["Alice Johnson chaired."]})),
        questions: vec![
            q(DecisionType::Span, "names"),
            q(DecisionType::Predicate, "p"),
            score,
        ],
        ..Default::default()
    };
    let (native, files) = to_ngila_request(&req).unwrap();
    assert!(files.is_empty());
    let body = serde_json::to_value(&native).unwrap();
    assert_eq!(body["model"], DEFAULT_MODEL);
    assert_eq!(body["state"], json!({"notes": ["Alice Johnson chaired."]}));
    assert_eq!(
        body["questions"]["names"],
        json!({"type": "span", "instructions": "find it"})
    );
    assert_eq!(body["questions"]["p"]["type"], "noul");
    assert_eq!(
        body["questions"]["tone"]["criteria"],
        json!(["calm", "angry"])
    );
    assert!(body.get("assets").is_none());

    let mut bare = q(DecisionType::Span, "s");
    bare.instructions = None;
    let req = DecisionRequest {
        questions: vec![bare],
        ..req
    };
    assert!(to_ngila_request(&req).is_err());
}

#[test]
fn assets_upload_as_parts_with_ngila_formats() {
    let req = with_parts(
        vec![
            DecisionInputPart::text("look at <photo> and <clip>"),
            asset("<photo>", None, part_type_image(), JPEG),
            asset("<clip>", Some("video/mp4"), decision::part_type::FILE, MP4),
        ],
        vec![q(DecisionType::Predicate, "alarm")],
    );
    let (native, files) = to_ngila_request(&req).unwrap();
    assert_eq!(native.state, json!("look at <photo> and <clip>"));
    // JPEG is "jpg" to Ngila (TypeSafe says "jpeg").
    assert_eq!(native.assets["<photo>"].format, "jpg");
    assert_eq!(native.assets["<clip>"].kind, "video");
    assert_eq!(native.assets["<clip>"].part, files[1].name);
    assert_eq!(files.len(), 2);

    // Audio and video take only noul, choice and score.
    let req = with_parts(
        vec![
            DecisionInputPart::text("<clip>"),
            asset("<clip>", Some("video/mp4"), decision::part_type::FILE, MP4),
        ],
        vec![q(DecisionType::Span, "s")],
    );
    assert!(to_ngila_request(&req).is_err());

    // A GIF is not read.
    let req = with_parts(
        vec![
            DecisionInputPart::text("<g>"),
            asset("<g>", Some("image/gif"), part_type_image(), b"GIF89a"),
        ],
        vec![q(DecisionType::Box, "b")],
    );
    assert!(to_ngila_request(&req).is_err());
}

fn part_type_image() -> &'static str {
    decision::part_type::IMAGE
}

#[test]
fn errors_carry_detail_and_code() {
    let e = parse_error(413, br#"{"detail": "clip is too large", "code": "file_too_large", "param": "assets[\"<clip>\"]"}"#);
    assert_eq!(e.error.message, "clip is too large");
    assert_eq!(e.error.kind.as_deref(), Some("file_too_large"));
    let e = parse_error(401, br#"{"detail": "invalid key"}"#);
    assert!(e.error.message.contains("console.ngila.ai"));
}

#[tokio::test]
async fn custom_provider_round_trip_with_spans() {
    let (base, seen) = mock(
        "/custom/systemone",
        json!({"id": "r1", "model": "ngila-judge",
               "answers": {
                   "names": {"type": "span", "confidence": 0.99,
                             "spans": [{"path": "/notes/0", "start": 0, "end": 13, "text": "Alice Johnson", "confidence": 0.95}]},
                   "p": {"type": "noul", "noul": 0.2, "probabilities": {"true": 0.2, "false": 0.8}, "confidence": 0.8}},
               "usage": {"input_tokens": 12, "output_tokens": 0}}),
    )
    .await;
    let mut cfg = ProviderConfig::default();
    cfg.network_config.base_url = Some(format!("{base}/"));
    cfg.custom_provider_config = Some(
        serde_json::from_value(json!({
            "base_provider_type": "ngila",
            "request_path_overrides": {"decisions": "/custom/systemone"},
            "allowed_requests": {"list_models": false}
        }))
        .unwrap(),
    );
    let p = crate::create("custom-ngila", &cfg).unwrap();
    assert!(p.decision_native(DEFAULT_MODEL));
    let key = Key {
        value: "ngila-key".into(),
        ..Default::default()
    };
    let req = DecisionRequest {
        model: DEFAULT_MODEL.into(),
        input: DecisionInput::Structured(json!({"notes": ["Alice Johnson chaired."]})),
        questions: vec![
            q(DecisionType::Span, "names"),
            q(DecisionType::Predicate, "p"),
        ],
        ..Default::default()
    };
    let ctx = Context::new(ogr_schemas::RequestType::Decision);
    let r = p.decision(&ctx, Some(&key), &req).await.unwrap();
    let spans = r.answers[0].spans.as_ref().unwrap();
    assert_eq!(spans[0].text, "Alice Johnson");
    assert_eq!(r.answers[1].probability, Some(0.2));
    assert_eq!(r.usage.as_ref().unwrap().prompt_tokens, 12);
    let (h, b) = seen.lock().unwrap()[0].clone();
    assert_eq!(h["authorization"], "Bearer ngila-key");
    assert!(h.get("typesafe-danger-zone-images").is_none());
    let body: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(body["questions"]["names"]["type"], "span");
    assert!(p.chat(&ctx, None, &ChatRequest::default()).await.is_err());
    assert!(p.list_models(&ctx, Some(&key)).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);

    let dflt = NgilaProvider::new("ngila", &ProviderConfig::default()).unwrap();
    assert_eq!(dflt.base_url(), DEFAULT_BASE_URL);
}

#[tokio::test]
async fn xiangxin_speaks_the_same_contract() {
    let (base, seen) = mock(
        "/v1/systemone",
        json!({"id": "x1", "model": "xiangxin",
               "answers": {"p": {"type": "noul", "noul": 0.9, "probabilities": {"true": 0.9, "false": 0.1}, "confidence": 0.9}},
               "usage": {"input_tokens": 7, "output_tokens": 0}}),
    )
    .await;
    let mut cfg = ProviderConfig::default();
    cfg.network_config.base_url = Some(base);
    let p = crate::create("xiangxin", &cfg).unwrap();
    let key = Key {
        value: "xx-key".into(),
        ..Default::default()
    };
    // no model: Xiangxin's default fills in
    let req = DecisionRequest {
        input: DecisionInput::Structured(json!({"t": "hello"})),
        questions: vec![q(DecisionType::Predicate, "p")],
        ..Default::default()
    };
    let ctx = Context::new(ogr_schemas::RequestType::Decision);
    let r = p.decision(&ctx, Some(&key), &req).await.unwrap();
    assert_eq!(r.answers[0].probability, Some(0.9));
    let (h, b) = seen.lock().unwrap()[0].clone();
    assert_eq!(h["authorization"], "Bearer xx-key");
    let body: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(body["model"], XIANGXIN_MODEL);
    let e = parse_xiangxin_error(401, br#"{"detail": "invalid key"}"#);
    assert!(e.error.message.contains("XiangXin AI") && !e.error.message.contains("ngila"));

    let dflt =
        NgilaProvider::for_service("xiangxin", &XIANGXIN, &ProviderConfig::default()).unwrap();
    assert_eq!(dflt.base_url(), XIANGXIN_BASE_URL);
}
