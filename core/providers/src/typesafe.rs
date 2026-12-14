//! TypeSafe System One (Bifrost `core/providers/typesafe`): the `POST
//! /v1/systemone` wire format, its conversions to and from the neutral
//! decision shape, and the providers that speak it natively:
//!
//! - `typesafe`: `https://api.typesafe.ai` (jev models; pinned catalog).
//!
//! Ngila-Judge has its own contract and provider: see [`crate::ngila`].
//!
//! Every other operation is unsupported (Bifrost `unsupported.go`).
//!
//! The wire format is treated like "OpenAI-compatible": vLLM, SGLang, Ollama,
//! Baseten, OpenRouter, Perplexity serve the same body (see [`crate::decision_hosts`]).
//!
//! OpenGuardrails extension: `span` questions/answers pass through.

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use base64::Engine as _;
use ogr_core::provider::ChunkStream;
use ogr_core::{Context, Key, Provider, ProviderConfig};
use ogr_schemas::decision::{
    self, DecisionAnswer, DecisionBox, DecisionCriteria, DecisionData, DecisionInput,
    DecisionInputContent, DecisionInputMessage, DecisionInputPart, DecisionLevel, DecisionQuestion,
    DecisionRequest, DecisionResponse, DecisionScalar, DecisionSpan, DecisionText, DecisionType,
    part_type,
};
use ogr_schemas::{ChatRequest, ChatResponse, Model, ModelList, OgrError, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::common::{HttpClient, join_url, network_error};

pub const TYPESAFE_DEFAULT_BASE_URL: &str = "https://api.typesafe.ai";
pub const SYSTEMONE_PATH: &str = "/v1/systemone";
pub const MODELS_PATH: &str = "/v1/models";
/// Turns on images and box questions, which TypeSafe serves only to requests
/// that send it.
pub const IMAGES_HEADER: &str = "TypeSafe-Danger-Zone-Images";
/// TypeSafe's documented cap on choice options.
pub const MAX_CHOICE_OPTIONS: usize = 255;

pub const NOUL: &str = "noul";
pub const CHOICE: &str = "choice";
pub const SCORE: &str = "score";
pub const BOX: &str = "box";
pub const SPAN: &str = "span";

/// Native question type for a neutral one.
pub fn native_type(t: DecisionType) -> Option<&'static str> {
    Some(match t {
        DecisionType::Predicate => NOUL,
        DecisionType::Choice => CHOICE,
        DecisionType::Score => SCORE,
        DecisionType::Box => BOX,
        DecisionType::Span => SPAN,
        DecisionType::Refusal => return None,
    })
}

// ================================================================ wire

/// One named question of a systemone request. Decoding reads `kind` as the
/// type when `type` is absent (the deprecated `/v1/decisions` map body).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TypesafeQuestion {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Value>,
}

impl<'de> Deserialize<'de> for TypesafeQuestion {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(rename = "type", default)]
            kind: Option<String>,
            #[serde(rename = "kind", default)]
            legacy: Option<String>,
            #[serde(default)]
            instructions: Option<Value>,
            #[serde(default)]
            criteria: Option<Value>,
        }
        let r = Raw::deserialize(d)?;
        Ok(Self {
            kind: r
                .kind
                .filter(|k| !k.is_empty())
                .or(r.legacy)
                .unwrap_or_default(),
            instructions: r.instructions.filter(|v| !v.is_null()),
            criteria: r.criteria.filter(|v| !v.is_null()),
        })
    }
}

/// One image of a systemone request: base64 in `data_base64`, or (multipart)
/// the file part named by `part`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TypesafeAsset {
    #[serde(rename = "type", default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub format: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_base64: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub part: String,
    /// Bytes of the multipart file part named by `part`.
    #[serde(skip)]
    pub data: Option<Vec<u8>>,
}

/// The body of `POST /v1/systemone`.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TypesafeDecisionRequest {
    pub state: Value,
    pub model: String,
    pub questions: BTreeMap<String, TypesafeQuestion>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub assets: BTreeMap<String, TypesafeAsset>,
    /// Native extensions (unknown top-level fields), forwarded as given.
    #[serde(flatten)]
    pub extra_params: Map<String, Value>,
    /// Whether `state` was present on decode (an explicit null is valid).
    #[serde(skip)]
    pub state_set: bool,
}

impl TypesafeDecisionRequest {
    /// Decode a native body, recording whether `state` was sent and keeping
    /// unknown top-level fields as extensions.
    pub fn from_value(v: Value) -> Result<Self, String> {
        let Value::Object(mut o) = v else {
            return Err("request body must be a JSON object".into());
        };
        let state_set = o.contains_key("state");
        let state = o.remove("state").unwrap_or(Value::Null);
        let model = match o.remove("model") {
            Some(Value::String(s)) => s,
            None | Some(Value::Null) => String::new(),
            Some(_) => return Err("model must be a string".into()),
        };
        let questions = match o.remove("questions") {
            Some(Value::Null) | None => BTreeMap::new(),
            Some(q) => serde_json::from_value(q).map_err(|e| format!("invalid questions: {e}"))?,
        };
        let assets = match o.remove("assets") {
            Some(Value::Null) | None => BTreeMap::new(),
            Some(a) => serde_json::from_value(a).map_err(|e| format!("invalid assets: {e}"))?,
        };
        Ok(Self {
            state,
            model,
            questions,
            assets,
            extra_params: o,
            state_set,
        })
    }
}

/// One answer of a systemone response.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TypesafeAnswer {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noul: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probabilities: Option<BTreeMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legend: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(rename = "box", default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<DecisionBox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spans: Option<Vec<DecisionSpan>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstention: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstention_threshold: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_confidence: Option<bool>,
}

/// Token usage. TypeSafe bills input tokens only.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TypesafeUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_tokens_dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_questions: Option<Vec<String>>,
}

/// The body of a successful systemone response.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TypesafeDecisionResponse {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub object: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<u64>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub answers: BTreeMap<String, TypesafeAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TypesafeUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<Value>,
}

// ====================================================== neutral → native

fn bad(msg: impl Into<String>) -> OgrError {
    OgrError::bad_request(msg)
}

/// String, object or array (TypeSafe's documented shapes for state,
/// instructions and descriptions).
fn structured(v: &Value) -> bool {
    matches!(v, Value::String(_) | Value::Object(_) | Value::Array(_))
}

/// Convert a neutral decision request into the systemone body: the input
/// becomes the state, each question is keyed by its name, choices become an
/// option → description map, levels an ordered array of descriptions. Image
/// parts with an id become assets; inline images are rejected (a systemone
/// endpoint would read them as text).
pub fn to_typesafe_request(req: &DecisionRequest) -> Result<TypesafeDecisionRequest, OgrError> {
    if req.questions.is_empty() {
        return Err(bad("decision request requires at least one question"));
    }
    let (input, assets) = typesafe_assets(&req.input)?;
    if let Some(t) = input.non_text_part_type() {
        return Err(bad(format!(
            "decision input carries an {t:?} part, which this provider cannot read; route the request to a provider that accepts it"
        )));
    }
    let state = input.to_value();
    if !state.is_null() && !structured(&state) {
        return Err(bad("state must be a string, object, or array"));
    }
    let names = decision::question_names(&req.questions).map_err(bad)?;
    let mut questions = BTreeMap::new();
    for (q, name) in req.questions.iter().zip(&names) {
        questions.insert(name.clone(), to_typesafe_question(name, q)?);
    }
    Ok(TypesafeDecisionRequest {
        state,
        model: req.model.clone(),
        questions,
        assets,
        extra_params: req.extra_params.clone(),
        state_set: true,
    })
}

fn to_typesafe_question(name: &str, q: &DecisionQuestion) -> Result<TypesafeQuestion, OgrError> {
    let kind = native_type(q.kind).ok_or_else(|| {
        bad(format!(
            "question {name:?} has unsupported type {:?}; expected predicate, choice, score, box, or span",
            q.kind.as_str()
        ))
    })?;
    let mut native = TypesafeQuestion {
        kind: kind.into(),
        ..Default::default()
    };
    let instructions = decision::value_of(&q.instructions);
    if !instructions.is_null() {
        if !structured(&instructions) {
            return Err(bad(format!(
                "question {name:?} instructions must be a string, object, or array"
            )));
        }
        native.instructions = Some(instructions);
    }
    match q.kind {
        DecisionType::Predicate => {
            if let Some(c) = &q.criteria {
                let mut sides = Map::new();
                if let Some(t) = &c.true_ {
                    sides.insert("true".into(), t.value());
                }
                if let Some(f) = &c.false_ {
                    sides.insert("false".into(), f.value());
                }
                native.criteria = Some(Value::Object(sides));
            }
        }
        DecisionType::Choice => {
            let Some(choices) = &q.choices else {
                return Err(bad(format!(
                    "question {name:?} has kind choice and requires criteria options"
                )));
            };
            let mut m = Map::new();
            for (i, c) in choices.iter().enumerate() {
                let o = c
                    .key()
                    .map_err(|e| bad(format!("question {name:?} choice {i}: {e}")))?;
                if m.contains_key(&o) {
                    return Err(bad(format!(
                        "question {name:?} has more than one choice {o:?}"
                    )));
                }
                m.insert(o, decision::value_of(&c.description));
            }
            if m.is_empty() {
                return Err(bad(format!(
                    "question {name:?} has kind choice and requires criteria options"
                )));
            }
            if m.len() > MAX_CHOICE_OPTIONS {
                return Err(bad(format!(
                    "question {name:?} has {} choice options; Typesafe allows at most {MAX_CHOICE_OPTIONS}",
                    m.len()
                )));
            }
            native.criteria = Some(Value::Object(m));
        }
        DecisionType::Score => {
            let Some(levels) = &q.levels else {
                return Err(bad(format!(
                    "question {name:?} has kind score and requires criteria as an ordered array of level descriptions"
                )));
            };
            let descs: Vec<Value> = levels
                .iter()
                .enumerate()
                .map(|(i, l)| decision::level_description(i, l))
                .collect();
            native.criteria = Some(Value::Array(descs));
        }
        _ => {}
    }
    Ok(native)
}

/// Move the input's asset parts into the `assets` map. A single message left
/// with a single text part (the shape the systemone route builds from a state)
/// gives that text back as the state.
pub fn typesafe_assets(
    input: &DecisionInput,
) -> Result<(DecisionInput, BTreeMap<String, TypesafeAsset>), OgrError> {
    let mut assets = BTreeMap::new();
    if !input.has_asset_parts() {
        return Ok((input.clone(), assets));
    }
    let mut messages = Vec::new();
    for m in input.messages() {
        let DecisionInputContent::Parts(parts) = &m.content else {
            messages.push(m.clone());
            continue;
        };
        let mut kept = Vec::new();
        for p in parts {
            if !p.is_asset() {
                kept.push(p.clone());
                continue;
            }
            let id = p.id.clone().unwrap_or_default();
            if assets.contains_key(&id) {
                return Err(bad(format!(
                    "asset id {id:?} is used by more than one asset part"
                )));
            }
            assets.insert(id, typesafe_asset(p)?);
        }
        if !kept.is_empty() {
            let mut m = m.clone();
            m.content = DecisionInputContent::Parts(kept);
            messages.push(m);
        }
    }
    let input = match messages.as_slice() {
        [] => DecisionInput::Null,
        [m] if m.content.parts().len() == 1 && m.content.parts()[0].kind == part_type::TEXT => {
            input_from_state(decision::value_of(&m.content.parts()[0].text))
        }
        _ => DecisionInput::Messages(messages),
    };
    Ok((input, assets))
}

fn typesafe_asset(p: &DecisionInputPart) -> Result<TypesafeAsset, OgrError> {
    let id = p.id.as_deref().unwrap_or_default();
    let Some(file) = p.data.file() else {
        return Err(bad(format!(
            "asset {id:?} has no data; send the file base64-encoded in data, or as a multipart file part its name points at"
        )));
    };
    if p.is_video() {
        return Err(bad(format!(
            "asset {id:?} is a video, which TypeSafe does not read; route the request to ngila"
        )));
    }
    // Audio: `{type: "audio", format: <subtype>}`, the image asset's shape.
    if p.is_audio() {
        let mime = p
            .mime_type
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let format = match mime.trim_start_matches("audio/") {
            "mpeg" => "mp3".to_string(),
            "x-wav" | "wave" => "wav".to_string(),
            f => f.to_string(),
        };
        return Ok(TypesafeAsset {
            kind: "audio".into(),
            format,
            data_base64: base64::engine::general_purpose::STANDARD.encode(file),
            ..Default::default()
        });
    }
    if let Some(name) = &p.name {
        return Ok(TypesafeAsset {
            kind: "image".into(),
            part: name.clone(),
            ..Default::default()
        });
    }
    Ok(TypesafeAsset {
        kind: "image".into(),
        format: image_type(file).trim_start_matches("image/").to_string(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(file),
        ..Default::default()
    })
}

/// Media type read from an image's bytes (Go `http.DetectContentType`, for
/// the formats TypeSafe accepts).
pub fn image_type(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

/// Whether the request needs [`IMAGES_HEADER`]: it carries assets or asks a
/// box question.
pub fn uses_images(req: &DecisionRequest) -> bool {
    req.input.has_asset_parts() || req.questions.iter().any(|q| q.kind == DecisionType::Box)
}

/// Whether `network_config.beta_header_overrides` allows [`IMAGES_HEADER`].
pub fn images_header_allowed(config: &ProviderConfig) -> bool {
    config
        .network_config
        .extra
        .get("beta_header_overrides")
        .and_then(|o| o.get(IMAGES_HEADER.to_ascii_lowercase()))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

// ====================================================== native → neutral

/// Convert a systemone response back into the neutral shape, matching each
/// answer to its question by name and keeping the question order.
pub fn to_decision_response(
    native: &TypesafeDecisionResponse,
    req: &DecisionRequest,
    provider: &str,
) -> Result<DecisionResponse, OgrError> {
    let fail = |m: String| OgrError::upstream(502, m, None);
    let names = decision::question_names(&req.questions).map_err(fail)?;
    let mut answers = Vec::with_capacity(req.questions.len());
    for (q, name) in req.questions.iter().zip(&names) {
        let a = native.answers.get(name).ok_or_else(|| {
            fail(format!(
                "{provider} returned no answer for question {name:?}"
            ))
        })?;
        let expected = native_type(q.kind).unwrap_or_default();
        if a.kind != expected {
            return Err(fail(format!(
                "{provider} answered question {name:?} as {:?}; expected {expected:?}",
                a.kind
            )));
        }
        let mut out = DecisionAnswer {
            kind: q.kind,
            name: q.name.clone(),
            confidence: a.confidence,
            probabilities: a
                .probabilities
                .as_ref()
                .map(|p| decision::probabilities_from_keys(q, p))
                .unwrap_or_default(),
            legend: a.legend.clone().unwrap_or_default(),
            answer_confidence: a.answer_confidence,
            action: a.action.clone(),
            abstention: a.abstention.clone(),
            abstention_threshold: a.abstention_threshold,
            low_confidence: a.low_confidence,
            ..Default::default()
        };
        match q.kind {
            DecisionType::Predicate => {
                let v = a.noul.ok_or_else(|| {
                    fail(format!(
                        "{provider} noul answer for question {name:?} carries no value"
                    ))
                })?;
                if !(0.0..=1.0).contains(&v) {
                    return Err(fail(format!(
                        "{provider} noul answer for question {name:?} is outside [0,1]: {v}"
                    )));
                }
                out.probability = Some(v);
            }
            DecisionType::Choice => {
                let c = a.choice.as_ref().ok_or_else(|| {
                    fail(format!(
                        "{provider} choice answer for question {name:?} carries no value"
                    ))
                })?;
                out.choice = Some(decision::choice_for_key(q, c));
            }
            DecisionType::Score => {
                out.score = Some(a.score.ok_or_else(|| {
                    fail(format!(
                        "{provider} score answer for question {name:?} carries no value"
                    ))
                })?);
            }
            DecisionType::Box => {
                out.bbox = Some(a.bbox.ok_or_else(|| {
                    fail(format!(
                        "{provider} box answer for question {name:?} carries no box"
                    ))
                })?);
            }
            DecisionType::Span => {
                out.spans = Some(a.spans.clone().ok_or_else(|| {
                    fail(format!(
                        "{provider} span answer for question {name:?} carries no spans"
                    ))
                })?);
            }
            DecisionType::Refusal => {}
        }
        answers.push(out);
    }
    Ok(DecisionResponse {
        id: native.id.clone(),
        model: native.model.clone(),
        answers,
        usage: native.usage.as_ref().map(usage_from_native),
        routing: native.routing.clone(),
        ..Default::default()
    })
}

fn usage_from_native(u: &TypesafeUsage) -> Usage {
    let mut extra = Map::new();
    if let Some(v) = u.state_tokens {
        extra.insert("state_tokens".into(), json!(v));
    }
    if let Some(v) = u.state_tokens_dropped {
        extra.insert("state_tokens_dropped".into(), json!(v));
    }
    if let Some(v) = u.truncated {
        extra.insert("truncated".into(), json!(v));
    }
    if let Some(v) = &u.truncated_questions {
        extra.insert("truncated_questions".into(), json!(v));
    }
    Usage {
        prompt_tokens: u.input_tokens,
        completion_tokens: u.output_tokens,
        total_tokens: u.input_tokens + u.output_tokens,
        extra,
    }
}

fn usage_to_native(u: &Usage) -> TypesafeUsage {
    let get = |k: &str| u.extra.get(k).cloned();
    TypesafeUsage {
        input_tokens: u.prompt_tokens,
        output_tokens: u.completion_tokens,
        state_tokens: get("state_tokens").and_then(|v| v.as_u64()),
        state_tokens_dropped: get("state_tokens_dropped").and_then(|v| v.as_u64()),
        truncated: get("truncated").and_then(|v| v.as_bool()),
        truncated_questions: get("truncated_questions")
            .and_then(|v| serde_json::from_value(v).ok()),
    }
}

// ======================================================= route conversions

/// A state as a neutral input: a string is text, null is empty, anything else
/// (object or array) is structured.
pub fn input_from_state(state: Value) -> DecisionInput {
    match state {
        Value::Null => DecisionInput::Null,
        Value::String(s) => DecisionInput::Text(s),
        other => DecisionInput::Structured(other),
    }
}

fn to_text(v: &Option<Value>, what: impl Fn() -> String) -> Result<Option<DecisionText>, OgrError> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(v) => DecisionText::from_value(v.clone())
            .map(Some)
            .map_err(|_| bad(what())),
    }
}

/// Normalize TypeSafe's named questions into a list sorted by name: noul →
/// predicate (criteria kept, an explicit null side included), choice options
/// → choices sorted by option, score levels → levels labelled by index, box
/// drops criteria, span passes through.
pub fn to_decision_questions(
    questions: &BTreeMap<String, TypesafeQuestion>,
) -> Result<Vec<DecisionQuestion>, OgrError> {
    let mut out = Vec::with_capacity(questions.len());
    for (name, q) in questions {
        let instructions = to_text(&q.instructions, || {
            format!("question {name:?} instructions must be a string, object, or array")
        })?;
        let mut c = DecisionQuestion {
            name: Some(name.clone()),
            instructions,
            ..Default::default()
        };
        match q.kind.as_str() {
            NOUL => {
                c.kind = DecisionType::Predicate;
                if let Some(crit) = &q.criteria {
                    let Value::Object(sides) = crit else {
                        return Err(bad(format!(
                            "question {name:?} criteria must be a map of descriptions"
                        )));
                    };
                    let mut dc = DecisionCriteria::default();
                    for (k, v) in sides {
                        let t = DecisionText::from_value(v.clone()).map_err(|_| {
                            bad(format!(
                                "question {name:?} criteria description for {k:?} must be a string, object, or array"
                            ))
                        })?;
                        match k.as_str() {
                            "true" => dc.true_ = Some(t),
                            "false" => dc.false_ = Some(t),
                            other => {
                                return Err(bad(format!(
                                    "question {name:?} noul criteria allows only \"true\" and \"false\" keys, got {other:?}"
                                )));
                            }
                        }
                    }
                    c.criteria = Some(dc);
                }
            }
            CHOICE => {
                c.kind = DecisionType::Choice;
                if let Some(crit) = &q.criteria {
                    let Value::Object(opts) = crit else {
                        return Err(bad(format!(
                            "question {name:?} criteria must be a map of descriptions"
                        )));
                    };
                    let mut choices = Vec::new();
                    for (o, d) in opts {
                        let description = to_text(&Some(d.clone()), || {
                            format!(
                                "question {name:?} criteria description for {o:?} must be a string, object, or array"
                            )
                        })?;
                        choices.push(decision::DecisionChoice {
                            value: DecisionScalar::Str(o.clone()),
                            description,
                        });
                    }
                    c.choices = Some(choices);
                }
            }
            SCORE => {
                c.kind = DecisionType::Score;
                if let Some(crit) = &q.criteria {
                    let Value::Array(levels) = crit else {
                        return Err(bad(format!(
                            "question {name:?} has kind score and requires criteria as an ordered array of level descriptions"
                        )));
                    };
                    let mut out = Vec::new();
                    for (i, l) in levels.iter().enumerate() {
                        let description = to_text(&Some(l.clone()), || {
                            format!(
                                "question {name:?} score criteria level {i} must be a string, object, or array"
                            )
                        })?;
                        out.push(DecisionLevel {
                            label: i.to_string(),
                            description,
                        });
                    }
                    c.levels = Some(out);
                }
            }
            BOX => c.kind = DecisionType::Box,
            SPAN => c.kind = DecisionType::Span,
            other => {
                return Err(bad(format!(
                    "question {name:?} has unsupported kind {other:?}; expected noul, choice, score, box, or span"
                )));
            }
        }
        out.push(c);
    }
    Ok(out)
}

/// Convert a native systemone request (the `/typesafe/v1/systemone` route)
/// into the neutral shape. An explicit null state is valid; only an absent one
/// is rejected.
pub fn to_decision_request(native: TypesafeDecisionRequest) -> Result<DecisionRequest, OgrError> {
    if native.state.is_null() && !native.state_set {
        return Err(bad("state is required"));
    }
    if native.questions.is_empty() {
        return Err(bad("at least one question is required"));
    }
    let questions = to_decision_questions(&native.questions)?;
    let input = if native.assets.is_empty() {
        input_from_state(native.state)
    } else {
        input_with_assets(native.state, &native.assets)?
    };
    Ok(DecisionRequest {
        model: native.model,
        input,
        questions,
        extra_params: native.extra_params,
        ..Default::default()
    })
}

/// A state sent with assets: one user message whose text part is the state,
/// followed by an `input_image` part per asset (sorted by id).
fn input_with_assets(
    state: Value,
    assets: &BTreeMap<String, TypesafeAsset>,
) -> Result<DecisionInput, OgrError> {
    let text = match state {
        Value::String(s) => DecisionText::Text(s),
        Value::Null => DecisionText::Null,
        other => DecisionText::Structured(other),
    };
    let mut parts = vec![DecisionInputPart {
        kind: part_type::TEXT.into(),
        text: Some(text),
        ..Default::default()
    }];
    for (id, a) in assets {
        let audio = a.kind == "audio";
        if !a.kind.is_empty() && a.kind != "image" && !audio {
            return Err(bad(format!(
                "asset {id:?} has type {:?}; assets are images or audio",
                a.kind
            )));
        }
        let mut p = DecisionInputPart {
            kind: if audio {
                part_type::FILE
            } else {
                part_type::IMAGE
            }
            .into(),
            id: Some(id.clone()),
            mime_type: audio.then(|| format!("audio/{}", a.format)),
            ..Default::default()
        };
        if !a.part.is_empty() {
            let Some(data) = &a.data else {
                return Err(bad(format!(
                    "asset {id:?} names part {:?}, which needs a multipart request",
                    a.part
                )));
            };
            p.name = Some(a.part.clone());
            p.data = DecisionData::File(data.clone());
        } else {
            let data = base64::engine::general_purpose::STANDARD
                .decode(a.data_base64.as_bytes())
                .map_err(|_| bad(format!("asset {id:?} data_base64 is not valid base64")))?;
            p.data = DecisionData::File(data);
        }
        parts.push(p);
    }
    Ok(DecisionInput::Messages(vec![DecisionInputMessage {
        role: "user".into(),
        content: DecisionInputContent::Parts(parts),
        ..Default::default()
    }]))
}

/// Neutral answers keyed by name in TypeSafe's native shape.
pub fn to_typesafe_answers(answers: &[DecisionAnswer]) -> BTreeMap<String, TypesafeAnswer> {
    let names = decision::answer_names(answers);
    answers
        .iter()
        .zip(names)
        .map(|(a, name)| {
            let mut n = TypesafeAnswer {
                confidence: a.confidence,
                probabilities: (!a.probabilities.is_empty())
                    .then(|| decision::keyed_probabilities(&a.probabilities)),
                legend: (!a.legend.is_empty()).then(|| a.legend.clone()),
                answer_confidence: a.answer_confidence,
                action: a.action.clone(),
                abstention: a.abstention.clone(),
                abstention_threshold: a.abstention_threshold,
                low_confidence: a.low_confidence,
                ..Default::default()
            };
            match a.kind {
                DecisionType::Predicate => {
                    n.kind = NOUL.into();
                    n.noul = a.probability;
                }
                DecisionType::Choice => {
                    n.kind = CHOICE.into();
                    n.choice = a.choice.as_ref().and_then(DecisionScalar::key);
                }
                DecisionType::Score => {
                    n.kind = SCORE.into();
                    n.score = a.score;
                }
                DecisionType::Box => {
                    n.kind = BOX.into();
                    n.bbox = a.bbox;
                }
                DecisionType::Span => {
                    n.kind = SPAN.into();
                    n.spans = a.spans.clone();
                }
                DecisionType::Refusal => n.kind = "refusal".into(),
            }
            (name, n)
        })
        .collect()
}

/// A neutral response in TypeSafe's native shape (`structured_decision`).
pub fn to_native_response(resp: &DecisionResponse) -> TypesafeDecisionResponse {
    TypesafeDecisionResponse {
        id: resp.id.clone(),
        object: "structured_decision".into(),
        created: Some(chrono::Utc::now().timestamp().max(0) as u64),
        model: resp.model.clone(),
        answers: to_typesafe_answers(&resp.answers),
        usage: resp.usage.as_ref().map(usage_to_native),
        routing: resp.routing.clone(),
    }
}

// ================================================================ errors

/// Parse a TypeSafe error body: `message`, `error.message`, `detail` (string,
/// `{error_type, message}` or a validation array), or a Cloudflare `errors[]`
/// envelope. The compacted body is kept as `extra_fields.native_error_response`
/// so the native route can relay it.
pub fn parse_typesafe_error(status: u16, body: &[u8]) -> OgrError {
    let raw: Option<Value> = serde_json::from_slice(body).ok();
    let v = raw.clone().unwrap_or(Value::Null);
    let mut message = v
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if message.is_empty() {
        message = v
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| v.get("error").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
    }
    let (detail, error_type) = describe_detail(v.get("detail"));
    if message.is_empty() {
        message = detail;
    }
    let envelope = message.is_empty()
        && v.get("errors")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
    if envelope {
        message = v["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e.get("message").and_then(Value::as_str))
            .filter(|m| !m.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
    }
    if message.is_empty() {
        message = if body.is_empty() {
            "Typesafe API request failed".into()
        } else {
            String::from_utf8_lossy(body).chars().take(500).collect()
        };
    }
    let mut e = OgrError::upstream(status, message, None);
    if !error_type.is_empty() {
        e.error.kind = Some(error_type);
    }
    if !envelope && let Some(r) = raw {
        e.extra_fields = Some(json!({"native_error_response": r}));
    }
    e
}

fn describe_detail(detail: Option<&Value>) -> (String, String) {
    match detail {
        Some(Value::String(s)) => (s.clone(), String::new()),
        Some(Value::Object(o)) => (
            o.get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            o.get("error_type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
        ),
        Some(Value::Array(items)) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|it| {
                    let msg = it.get("msg")?.as_str()?;
                    let loc: Vec<String> = it
                        .get("loc")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter(|s| *s != "body")
                        .map(String::from)
                        .collect();
                    Some(if loc.is_empty() {
                        msg.to_string()
                    } else {
                        format!("{}: {msg}", loc.join("."))
                    })
                })
                .collect();
            (parts.join("; "), String::new())
        }
        _ => (String::new(), String::new()),
    }
}

/// The error body the native `/typesafe` route relays: the provider's own body
/// when it came from a TypeSafe-wire provider, else `{"detail": {error_type,
/// message}}`.
pub fn native_error_body(e: &OgrError) -> Value {
    if let Some(r) = e
        .extra_fields
        .as_ref()
        .and_then(|x| x.get("native_error_response"))
    {
        return r.clone();
    }
    let kind = e
        .error
        .kind
        .clone()
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| "api_error".into());
    let msg = if e.error.message.is_empty() {
        "Typesafe API request failed".to_string()
    } else {
        e.error.message.clone()
    };
    json!({"detail": {"error_type": kind, "message": msg}})
}

// ================================================================== send

/// A multipart file part to send: an asset that arrived as one.
struct FilePart {
    name: String,
    content_type: &'static str,
    data: Vec<u8>,
}

fn file_parts(input: &DecisionInput) -> Vec<FilePart> {
    input
        .messages()
        .iter()
        .flat_map(|m| m.content.parts())
        .filter(|p| p.is_asset() && p.name.is_some())
        .filter_map(|p| {
            let data = p.data.file()?.to_vec();
            Some(FilePart {
                name: p.name.clone().unwrap_or_default(),
                content_type: image_type(&data),
                data,
            })
        })
        .collect()
}

fn quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The JSON body as the first part (`request`), then each file part.
fn multipart_body(json_body: &[u8], files: &[FilePart]) -> (Vec<u8>, String) {
    let boundary = format!("ogr-{}", uuid::Uuid::new_v4().simple());
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"request\"\r\nContent-Type: application/json\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(json_body);
    out.extend_from_slice(b"\r\n");
    for f in files {
        let n = quote(&f.name);
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{n}\"; filename=\"{n}\"\r\nContent-Type: {}\r\n\r\n",
                f.content_type
            )
            .as_bytes(),
        );
        out.extend_from_slice(&f.data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (out, format!("multipart/form-data; boundary={boundary}"))
}

/// The systemone body inside a Cloudflare Workers AI `{result, success}`
/// envelope; `Err` when the envelope declares `success: false`.
pub fn unwrap_result_envelope(body: Value) -> Result<Value, Value> {
    if body.get("answers").is_some() {
        return Ok(body);
    }
    if body.get("success") == Some(&Value::Bool(false)) {
        return Err(body);
    }
    match body.get("result") {
        Some(r @ Value::Object(_)) => Ok(r.clone()),
        _ => Ok(body),
    }
}

/// A finished upstream decision call: the decoded body and response headers.
pub struct Reply {
    pub body: Value,
    pub headers: reqwest::header::HeaderMap,
}

/// POST a systemone-shaped JSON body (`body`) to `url`, as multipart when the
/// input carries file-part assets, and decode the reply.
pub async fn post_decision(
    http: &HttpClient,
    url: &str,
    body: &Value,
    input: &DecisionInput,
    headers: &[(String, String)],
    parse: fn(u16, &[u8]) -> OgrError,
) -> Result<Reply, OgrError> {
    let json_body = serde_json::to_vec(body).map_err(|e| OgrError::internal(e.to_string()))?;
    let files = file_parts(input);
    let (payload, content_type) = if files.is_empty() {
        (json_body, "application/json".to_string())
    } else {
        multipart_body(&json_body, &files)
    };
    let resp = http
        .send_parsed(
            false,
            |c| {
                let mut rb = c
                    .post(url)
                    .header("content-type", content_type.as_str())
                    .body(payload.clone());
                for (k, v) in headers {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                rb
            },
            parse,
        )
        .await?;
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = resp.bytes().await.map_err(network_error)?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|e| {
        OgrError::upstream(
            status,
            format!("failed to decode decision response: {e}"),
            Some(Value::String(String::from_utf8_lossy(&bytes).into_owned())),
        )
    })?;
    Ok(Reply { body, headers })
}

/// Send `req` to a systemone endpoint and convert the reply (Bifrost
/// `HandleTypesafeDecisionRequest`). `native` is the converted body.
#[allow(clippy::too_many_arguments)]
pub async fn handle_systemone(
    http: &HttpClient,
    url: &str,
    req: &DecisionRequest,
    native: Value,
    headers: &[(String, String)],
    provider: &str,
    parse: fn(u16, &[u8]) -> OgrError,
    keep_native: bool,
) -> Result<DecisionResponse, OgrError> {
    let reply = post_decision(http, url, &native, &req.input, headers, parse).await?;
    let body = match unwrap_result_envelope(reply.body) {
        Ok(b) => b,
        Err(b) => {
            let mut e = parse(502, b.to_string().as_bytes());
            e.status_code = Some(502);
            return Err(e);
        }
    };
    let decoded: TypesafeDecisionResponse = serde_json::from_value(body.clone()).map_err(|e| {
        OgrError::upstream(
            502,
            format!("failed to decode decision response: {e}"),
            Some(body.clone()),
        )
    })?;
    let mut resp = to_decision_response(&decoded, req, provider)?;
    if keep_native {
        resp.native_response = Some(body);
    }
    Ok(resp)
}

// ============================================================== provider

/// Which System One service a [`TypesafeProvider`] fronts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemOneService {
    Typesafe,
}

impl SystemOneService {
    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Typesafe => TYPESAFE_DEFAULT_BASE_URL,
        }
    }

    /// Pinned catalog `(id, description, release_date)` merged into the live
    /// listing on the default endpoint.
    pub fn pinned(self) -> &'static [(&'static str, &'static str, &'static str)] {
        match self {
            Self::Typesafe => &[
                (
                    "jev-1.13.0",
                    "TypeSafe's System One Model: Jev, version 1.13.0",
                    "2026-09-10T18:38:01.391457+00:00",
                ),
                (
                    "jev-1.14.0",
                    "TypeSafe's System One Model: Jev, version 1.14.0, which also answers box questions",
                    "2026-09-10T18:39:06.057655+00:00",
                ),
                (
                    "jev-latest",
                    "The latest iteration of TypeSafe's System One Model: Jev",
                    "2026-09-10T18:38:01.391457+00:00",
                ),
                (
                    "jev-preview",
                    "A preview version of `jev-latest`: should be better in most ways",
                    "2026-09-10T18:39:06.057655+00:00",
                ),
            ],
        }
    }
}

/// `typesafe`: the native TypeSafe System One provider.
pub struct TypesafeProvider {
    name: String,
    service: SystemOneService,
    base_url: String,
    use_pinned_models: bool,
    keyless: bool,
    images_header: bool,
    http: HttpClient,
    path_overrides: HashMap<String, String>,
    allowed: Option<Map<String, Value>>,
}

impl TypesafeProvider {
    pub fn new(
        name: &str,
        service: SystemOneService,
        config: &ProviderConfig,
    ) -> Result<Self, String> {
        let custom = config.custom_provider_config.as_ref();
        let configured = config
            .network_config
            .base_url
            .clone()
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .filter(|b| !b.is_empty());
        Ok(Self {
            name: name.to_string(),
            service,
            use_pinned_models: configured.is_none() && custom.is_none(),
            base_url: configured.unwrap_or_else(|| service.default_base_url().to_string()),
            keyless: custom.is_some_and(|c| c.is_key_less),
            images_header: images_header_allowed(config),
            http: HttpClient::new(config)?,
            path_overrides: custom
                .and_then(|c| c.extra.get("request_path_overrides"))
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            allowed: custom
                .and_then(|c| c.extra.get("allowed_requests"))
                .and_then(Value::as_object)
                .cloned(),
        })
    }

    fn check_allowed(&self, op: &str) -> Result<(), OgrError> {
        if let Some(a) = &self.allowed
            && a.get(op).and_then(Value::as_bool) == Some(false)
        {
            return Err(
                bad(format!("{op} is not allowed for provider {}", self.name))
                    .with_code("unsupported_operation"),
            );
        }
        Ok(())
    }

    fn url(&self, op: &str, default: &str) -> String {
        let path = self
            .path_overrides
            .get(op)
            .map(String::as_str)
            .unwrap_or(default);
        join_url(&self.base_url, path)
    }

    fn unsupported(&self, op: &str) -> OgrError {
        bad(format!(
            "{op} is not supported by {} provider (System One providers serve decisions only)",
            self.name
        ))
        .with_code("unsupported_operation")
    }

    fn auth(&self, key: Option<&Key>) -> Vec<(String, String)> {
        key.map(|k| k.value.as_str())
            .filter(|v| !v.is_empty())
            .map(|v| vec![("authorization".to_string(), format!("Bearer {v}"))])
            .unwrap_or_default()
    }
}

#[async_trait]
impl Provider for TypesafeProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn requires_key(&self) -> bool {
        !self.keyless
    }

    async fn chat(
        &self,
        _: &Context,
        _: Option<&Key>,
        _: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        Err(self.unsupported("chat_completion"))
    }

    async fn chat_stream(
        &self,
        _: &Context,
        _: Option<&Key>,
        _: &ChatRequest,
    ) -> Result<ChunkStream, OgrError> {
        Err(self.unsupported("chat_completion_stream"))
    }

    fn decision_native(&self, _model: &str) -> bool {
        true
    }

    async fn decision(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &DecisionRequest,
    ) -> Result<DecisionResponse, OgrError> {
        self.check_allowed("decisions")?;
        let native = to_typesafe_request(req)?;
        let mut headers = self.auth(key);
        if uses_images(req) && self.images_header {
            headers.push((IMAGES_HEADER.to_string(), "true".to_string()));
        }
        let body = serde_json::to_value(&native).map_err(|e| OgrError::internal(e.to_string()))?;
        handle_systemone(
            &self.http,
            &self.url("decisions", SYSTEMONE_PATH),
            req,
            body,
            &headers,
            &self.name,
            parse_typesafe_error,
            true,
        )
        .await
    }

    /// The native `GET /v1/models` catalog (`{"models": [{name, …}]}`, or an
    /// OpenAI-style `{"data": [{id}]}` from a self-hosted server). On the
    /// default endpoint the pinned catalog is merged in and stands in when
    /// the call fails.
    async fn list_models(&self, _ctx: &Context, key: Option<&Key>) -> Result<ModelList, OgrError> {
        self.check_allowed("list_models")?;
        let url = self.url("list_models", MODELS_PATH);
        let headers = self.auth(key);
        let live = self
            .http
            .send_json(|c| {
                let mut rb = c.get(&url);
                for (k, v) in &headers {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                rb
            })
            .await;
        let mut entries: Vec<(String, String, String)> = match live {
            Ok(v) => {
                let items = v
                    .get("models")
                    .or_else(|| v.get("data"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                items
                    .iter()
                    .filter_map(|m| {
                        let id = m.get("name").or_else(|| m.get("id"))?.as_str()?.to_string();
                        let s = |k: &str| {
                            m.get(k)
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string()
                        };
                        Some((id, s("description"), s("release_date")))
                    })
                    .collect()
            }
            Err(e) if self.use_pinned_models => {
                tracing::warn!(provider = %self.name, error = %e.error.message, "live model listing failed, serving the pinned catalog");
                vec![]
            }
            Err(e) => return Err(e),
        };
        if self.use_pinned_models {
            for (id, d, r) in self.service.pinned() {
                if !entries.iter().any(|(e, _, _)| e == id) {
                    entries.push((id.to_string(), d.to_string(), r.to_string()));
                }
            }
        }
        Ok(ModelList {
            object: "list".into(),
            data: entries
                .into_iter()
                .map(|(id, description, release_date)| {
                    let mut extra = Map::new();
                    extra.insert("name".into(), json!(id));
                    if !description.is_empty() {
                        extra.insert("description".into(), json!(description));
                    }
                    if !release_date.is_empty() {
                        extra.insert("release_date".into(), json!(release_date));
                    }
                    Model {
                        id,
                        object: "model".into(),
                        owned_by: "typesafe".into(),
                        extra,
                        ..Default::default()
                    }
                })
                .collect(),
        })
    }
}

#[cfg(test)]
#[path = "typesafe_tests.rs"]
pub(crate) mod tests;
