//! Ngila (`ngila`): Ngila-Judge, the Ngila API's System One model, which reads
//! text, images, audio and video. The gateway's routing and guardrails ask it
//! by default (`ngila/ngila-judge`), so the provider is always configured.
//!
//! Ngila-Judge has its own contract (<https://ngila.ai/docs/api/system-one>);
//! it is not TypeSafe's Jev wire, though both post to `/v1/systemone`:
//!
//! - questions are `noul`, `choice`, `score`, `box` and `span`; a span
//!   question takes no criteria and answers with matches located by a JSON
//!   Pointer into the state and Unicode code-point offsets;
//! - assets are images (PNG, JPEG as `jpg`), audio (WAV, FLAC, MP3) and video
//!   (MP4, MOV, WebM, MKV), sent as multipart file parts; a request carrying
//!   audio or video takes only noul, choice and score questions;
//! - a file may be 16 MiB, a request 32 MiB;
//! - no TypeSafe image opt-in header; errors are `{detail, code, param}`.
//!
//! Defaults: base URL `https://api.ngila.ai`, model `ngila-judge`, key
//! `env.NGILA_API_KEY`.
//!
//! Xiangxin (`xiangxin`, 象信) serves its System One model on the same
//! contract at `https://api.xiangxinai.cn` (model `xiangxin`); it is the
//! same provider with another [`Service`]. Users add it with their own key.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ogr_core::provider::ChunkStream;
use ogr_core::{Context, Key, Provider, ProviderConfig};
use ogr_schemas::decision::{
    self, DecisionAnswer, DecisionBox, DecisionInput, DecisionInputContent, DecisionInputPart,
    DecisionQuestion, DecisionRequest, DecisionResponse, DecisionSpan, DecisionType,
};
use ogr_schemas::{ChatRequest, ChatResponse, Model, ModelList, OgrError, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::common::{HttpClient, join_url, network_error};

pub const DEFAULT_BASE_URL: &str = "https://api.ngila.ai";
/// The Ngila API's model id.
pub const DEFAULT_MODEL: &str = "ngila-judge";
/// The model's display name.
pub const MODEL_DISPLAY_NAME: &str = "Ngila-Judge";
/// Where a user signs up (Google sign-in) and creates an API key.
pub const CONSOLE_URL: &str = "https://console.ngila.ai";
/// Xiangxin's hosted endpoint and model id.
pub const XIANGXIN_BASE_URL: &str = "https://api.xiangxinai.cn";
pub const XIANGXIN_MODEL: &str = "xiangxin";
pub const SYSTEMONE_PATH: &str = "/v1/systemone";
pub const MODELS_PATH: &str = "/v1/models";
/// One uploaded file.
pub const FILE_LIMIT: usize = 16 * 1024 * 1024;
/// The whole request.
pub const REQUEST_LIMIT: usize = 32 * 1024 * 1024;

// ================================================================ wire

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NgilaQuestion {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Value>,
}

/// One asset: its kind and format, and the multipart file part holding it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NgilaAsset {
    #[serde(rename = "type")]
    pub kind: String,
    pub format: String,
    pub part: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct NgilaRequest {
    pub model: String,
    pub state: Value,
    pub questions: BTreeMap<String, NgilaQuestion>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub assets: BTreeMap<String, NgilaAsset>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NgilaAnswer {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noul: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legend: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probabilities: Option<BTreeMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(rename = "box", default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<DecisionBox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spans: Option<Vec<DecisionSpan>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NgilaUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NgilaResponse {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub answers: BTreeMap<String, NgilaAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<NgilaUsage>,
}

// ====================================================== neutral → Ngila

fn bad(msg: impl Into<String>) -> OgrError {
    OgrError::bad_request(msg)
}

fn structured(v: &Value) -> bool {
    matches!(v, Value::String(_) | Value::Object(_) | Value::Array(_))
}

/// Ngila's name for a question type.
pub fn native_type(t: DecisionType) -> Option<&'static str> {
    Some(match t {
        DecisionType::Predicate => "noul",
        DecisionType::Choice => "choice",
        DecisionType::Score => "score",
        DecisionType::Box => "box",
        DecisionType::Span => "span",
        DecisionType::Refusal => return None,
    })
}

/// A file to upload as a multipart part.
#[derive(Debug, Clone, PartialEq)]
pub struct FilePart {
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

/// `(kind, format)` of a file Ngila accepts, from its first bytes (the Ngila
/// clients' `sniff`).
pub fn sniff(b: &[u8]) -> Option<(&'static str, &'static str)> {
    let at = |from: usize, to: usize| b.get(from..to).unwrap_or_default();
    if b.starts_with(b"\x89PNG") {
        return Some(("image", "png"));
    }
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image", "jpg"));
    }
    if at(0, 4) == b"RIFF" && at(8, 12) == b"WAVE" {
        return Some(("audio", "wav"));
    }
    if b.starts_with(b"fLaC") {
        return Some(("audio", "flac"));
    }
    if b.starts_with(b"ID3")
        || (b.len() > 1 && b[0] == 0xFF && b[1] & 0xE0 == 0xE0 && b[1] & 0x06 != 0)
    {
        return Some(("audio", "mp3"));
    }
    const NOT_VIDEO: &[&[u8]] = &[
        b"M4A ", b"M4B ", b"M4P ", b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm",
        b"hevs", b"mif1", b"msf1", b"avif", b"avis",
    ];
    if at(4, 8) == b"ftyp" && !NOT_VIDEO.contains(&at(8, 12)) {
        return Some(("video", if at(8, 10) == b"qt" { "mov" } else { "mp4" }));
    }
    if b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        let head = &b[..b.len().min(64)];
        let webm = head.windows(4).any(|w| w == b"webm");
        return Some(("video", if webm { "webm" } else { "mkv" }));
    }
    None
}

/// The format a declared media type names, for a part whose bytes do not tell.
fn format_from_mime(kind: &str, mime: &str) -> Option<&'static str> {
    let sub = mime.trim().to_ascii_lowercase();
    let sub = sub.split('/').nth(1).unwrap_or_default().to_string();
    Some(match (kind, sub.as_str()) {
        ("image", "png") => "png",
        ("image", "jpeg" | "jpg") => "jpg",
        ("audio", "wav" | "x-wav" | "wave") => "wav",
        ("audio", "flac" | "x-flac") => "flac",
        ("audio", "mpeg" | "mp3") => "mp3",
        ("video", "mp4") => "mp4",
        ("video", "quicktime") => "mov",
        ("video", "webm") => "webm",
        ("video", "x-matroska" | "matroska") => "mkv",
        _ => return None,
    })
}

fn declared_kind(p: &DecisionInputPart) -> &'static str {
    if p.is_audio() {
        "audio"
    } else if p.is_video() {
        "video"
    } else {
        "image"
    }
}

fn asset_of(p: &DecisionInputPart, part: String) -> Result<(NgilaAsset, FilePart), OgrError> {
    let id = p.id.as_deref().unwrap_or_default();
    let Some(data) = p.data.file() else {
        return Err(bad(format!(
            "asset {id:?} has no data; send the file base64-encoded in data"
        )));
    };
    if data.len() > FILE_LIMIT {
        return Err(bad(format!(
            "asset {id:?} is {:.1} MiB; Ngila takes files up to 16 MiB",
            data.len() as f64 / 1_048_576.0
        )));
    }
    let declared = declared_kind(p);
    let (kind, format) = match sniff(data) {
        Some(found) => found,
        None => {
            let format = p
                .mime_type
                .as_deref()
                .and_then(|m| format_from_mime(declared, m))
                .ok_or_else(|| {
                    bad(format!(
                        "asset {id:?} is not a format Ngila reads: images PNG or JPEG, audio WAV, FLAC or MP3, video MP4, MOV, WebM or MKV"
                    ))
                })?;
            (declared, format)
        }
    };
    Ok((
        NgilaAsset {
            kind: kind.into(),
            format: format.into(),
            part: part.clone(),
        },
        FilePart {
            name: part,
            content_type: format!("{kind}/{format}"),
            data: data.to_vec(),
        },
    ))
}

/// The input without its asset parts, the assets, and their files.
type Split = (DecisionInput, BTreeMap<String, NgilaAsset>, Vec<FilePart>);

/// Move the input's asset parts into assets (uploaded as `file-<n>` parts).
/// A single message left with one text part gives that text back as the state.
fn split_assets(input: &DecisionInput) -> Result<Split, OgrError> {
    let mut assets = BTreeMap::new();
    let mut files = Vec::new();
    if !input.has_asset_parts() {
        return Ok((input.clone(), assets, files));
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
            let (asset, file) = asset_of(p, format!("file-{}", files.len()))?;
            assets.insert(id, asset);
            files.push(file);
        }
        if !kept.is_empty() {
            let mut m = m.clone();
            m.content = DecisionInputContent::Parts(kept);
            messages.push(m);
        }
    }
    let input = match messages.as_slice() {
        [] => DecisionInput::Null,
        [m] if m.content.parts().len() == 1
            && m.content.parts()[0].kind == decision::part_type::TEXT =>
        {
            match decision::value_of(&m.content.parts()[0].text) {
                Value::Null => DecisionInput::Null,
                Value::String(s) => DecisionInput::Text(s),
                other => DecisionInput::Structured(other),
            }
        }
        _ => DecisionInput::Messages(messages),
    };
    Ok((input, assets, files))
}

fn question(name: &str, q: &DecisionQuestion) -> Result<NgilaQuestion, OgrError> {
    let kind = native_type(q.kind).ok_or_else(|| {
        bad(format!(
            "question {name:?} has type {:?}, which Ngila does not answer; use predicate, choice, score, box or span",
            q.kind.as_str()
        ))
    })?;
    let mut out = NgilaQuestion {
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
        out.instructions = Some(instructions);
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
                out.criteria = Some(Value::Object(sides));
            }
        }
        DecisionType::Choice => {
            let mut m = Map::new();
            for (i, c) in q.choices.iter().flatten().enumerate() {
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
                    "question {name:?} is a choice without options"
                )));
            }
            out.criteria = Some(Value::Object(m));
        }
        DecisionType::Score => {
            let levels = q.levels.as_deref().unwrap_or_default();
            if levels.is_empty() {
                return Err(bad(format!(
                    "question {name:?} is a score without levels (an ordered array of level descriptions)"
                )));
            }
            out.criteria = Some(Value::Array(
                levels
                    .iter()
                    .enumerate()
                    .map(|(i, l)| decision::level_description(i, l))
                    .collect(),
            ));
        }
        DecisionType::Span => {
            if out.instructions.is_none() {
                return Err(bad(format!(
                    "question {name:?} is a span question and needs instructions saying what to find"
                )));
            }
        }
        DecisionType::Box | DecisionType::Refusal => {}
    }
    Ok(out)
}

/// The Ngila request for a neutral one, and the files to upload with it.
pub fn to_ngila_request(req: &DecisionRequest) -> Result<(NgilaRequest, Vec<FilePart>), OgrError> {
    to_native_request(req, DEFAULT_MODEL)
}

/// The native request, `default_model` standing in for an empty model.
pub fn to_native_request(
    req: &DecisionRequest,
    default_model: &str,
) -> Result<(NgilaRequest, Vec<FilePart>), OgrError> {
    if req.questions.is_empty() {
        return Err(bad("decision request requires at least one question"));
    }
    let (input, assets, files) = split_assets(&req.input)?;
    if let Some(t) = input.non_text_part_type() {
        return Err(bad(format!(
            "decision input carries an {t:?} part that the System One model cannot read; send media as asset parts with an id"
        )));
    }
    let state = input.to_value();
    if !state.is_null() && !structured(&state) {
        return Err(bad("state must be a string, object, or array"));
    }
    let timed = assets
        .values()
        .any(|a| a.kind == "audio" || a.kind == "video");
    let names = decision::question_names(&req.questions).map_err(bad)?;
    let mut questions = BTreeMap::new();
    for (q, name) in req.questions.iter().zip(&names) {
        if timed && matches!(q.kind, DecisionType::Box | DecisionType::Span) {
            return Err(bad(format!(
                "question {name:?}: with audio or video the System One model answers only predicate, choice and score questions"
            )));
        }
        questions.insert(name.clone(), question(name, q)?);
    }
    let model = match req.model.trim() {
        "" => default_model.to_string(),
        m => m.to_string(),
    };
    Ok((
        NgilaRequest {
            model,
            state,
            questions,
            assets,
        },
        files,
    ))
}

// ====================================================== Ngila → neutral

/// The neutral response for an Ngila one, answers in question order.
pub fn to_decision_response(
    native: &NgilaResponse,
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
        let missing = |what: &str| {
            fail(format!(
                "{provider} {expected} answer for question {name:?} carries no {what}"
            ))
        };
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
            ..Default::default()
        };
        match q.kind {
            DecisionType::Predicate => {
                let v = a.noul.ok_or_else(|| missing("value"))?;
                if !(0.0..=1.0).contains(&v) {
                    return Err(fail(format!(
                        "{provider} noul answer for question {name:?} is outside [0,1]: {v}"
                    )));
                }
                out.probability = Some(v);
            }
            DecisionType::Choice => {
                let c = a.choice.as_ref().ok_or_else(|| missing("value"))?;
                out.choice = Some(decision::choice_for_key(q, c));
            }
            DecisionType::Score => out.score = Some(a.score.ok_or_else(|| missing("value"))?),
            DecisionType::Box => out.bbox = Some(a.bbox.ok_or_else(|| missing("box"))?),
            // An empty list is an answer: no passage matched.
            DecisionType::Span => out.spans = Some(a.spans.clone().unwrap_or_default()),
            DecisionType::Refusal => {}
        }
        answers.push(out);
    }
    Ok(DecisionResponse {
        id: native.id.clone(),
        model: native.model.clone(),
        answers,
        usage: native.usage.as_ref().map(|u| Usage {
            prompt_tokens: u.input_tokens,
            completion_tokens: u.output_tokens,
            total_tokens: u.input_tokens + u.output_tokens,
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// An Ngila error body: `{"detail": message, "code": …, "param": …}`, or
/// FastAPI's validation array in `detail`.
pub fn parse_error(status: u16, body: &[u8]) -> OgrError {
    let hint = match status {
        401 => Some(format!("check the Ngila API key; get one at {CONSOLE_URL}")),
        402 => Some(format!("add credit at {CONSOLE_URL}/billing")),
        _ => None,
    };
    parse_error_with(status, body, "Ngila", hint)
}

/// A Xiangxin error body (the Ngila shape).
pub fn parse_xiangxin_error(status: u16, body: &[u8]) -> OgrError {
    let hint = (status == 401).then(|| "check the XiangXin AI API key".to_string());
    parse_error_with(status, body, "XiangXin AI", hint)
}

fn parse_error_with(status: u16, body: &[u8], label: &str, hint: Option<String>) -> OgrError {
    let raw: Option<Value> = serde_json::from_slice(body).ok();
    let v = raw.clone().unwrap_or(Value::Null);
    let mut message = match v.get("detail") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|it| {
                let msg = it.get("msg")?.as_str()?;
                let loc: Vec<&str> = it
                    .get("loc")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|s| *s != "body")
                    .collect();
                Some(if loc.is_empty() {
                    msg.to_string()
                } else {
                    format!("{}: {msg}", loc.join("."))
                })
            })
            .collect::<Vec<_>>()
            .join("; "),
        _ => String::new(),
    };
    if message.is_empty() {
        message = if body.is_empty() {
            format!("{label} API request failed")
        } else {
            String::from_utf8_lossy(body).chars().take(500).collect()
        };
    }
    if let Some(h) = hint {
        message = format!("{message} ({h})");
    }
    let mut e = OgrError::upstream(status, message, None);
    if let Some(code) = v.get("code").and_then(Value::as_str) {
        e.error.kind = Some(code.to_string());
    }
    if let Some(r) = raw {
        e.extra_fields = Some(json!({"native_error_response": r}));
    }
    e
}

/// The JSON body as the `request` part, then each file.
fn multipart(json_body: &[u8], files: &[FilePart]) -> (Vec<u8>, String) {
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
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{0}\"; filename=\"{0}\"\r\nContent-Type: {1}\r\n\r\n",
                f.name, f.content_type
            )
            .as_bytes(),
        );
        out.extend_from_slice(&f.data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (out, format!("multipart/form-data; boundary={boundary}"))
}

// ============================================================== provider

/// A service speaking the Ngila contract: its name in messages, hosted
/// endpoint and default model.
pub struct Service {
    /// The service's name in error messages.
    pub label: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    /// The default model's display name in the model list.
    pub model_name: &'static str,
    pub model_description: &'static str,
    /// Upstream error parser (key and billing hints differ).
    pub parse_error: fn(u16, &[u8]) -> OgrError,
}

pub const NGILA: Service = Service {
    label: "Ngila AI",
    base_url: DEFAULT_BASE_URL,
    default_model: DEFAULT_MODEL,
    model_name: MODEL_DISPLAY_NAME,
    model_description: "Ngila-Judge: the System One model that reads text, images, audio and video, behind the gateway's routing and guardrails",
    parse_error,
};

pub const XIANGXIN: Service = Service {
    label: "XiangXin AI",
    base_url: XIANGXIN_BASE_URL,
    default_model: XIANGXIN_MODEL,
    model_name: "xiangxin",
    model_description: "XiangXin AI's System One model (象信), on the Ngila System One contract",
    parse_error: parse_xiangxin_error,
};

/// `ngila`: Ngila-Judge over the Ngila API (or a private Ngila deployment
/// at another base URL); `xiangxin`: Xiangxin's model on the same contract.
pub struct NgilaProvider {
    name: String,
    service: &'static Service,
    base_url: String,
    use_pinned_models: bool,
    custom: Option<ogr_core::provider::CustomProviderConfig>,
    http: HttpClient,
}

impl NgilaProvider {
    pub fn new(name: &str, config: &ProviderConfig) -> Result<Self, String> {
        Self::for_service(name, &NGILA, config)
    }

    pub fn for_service(
        name: &str,
        service: &'static Service,
        config: &ProviderConfig,
    ) -> Result<Self, String> {
        let configured = config
            .network_config
            .base_url
            .clone()
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .filter(|b| !b.is_empty());
        Ok(Self {
            name: name.to_string(),
            service,
            use_pinned_models: configured.is_none() && config.custom_provider_config.is_none(),
            base_url: configured.unwrap_or_else(|| service.base_url.to_string()),
            custom: config.custom_provider_config.clone(),
            http: HttpClient::new(config)?,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn url(&self, operation: &str, default_path: &str) -> Result<String, OgrError> {
        let settings = self.custom.as_ref().map(|config| &config.extra);
        if settings
            .and_then(|extra| extra.get("allowed_requests"))
            .and_then(|allowed| allowed.get(operation))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return Err(bad(format!(
                "{operation} is not allowed for provider {}",
                self.name
            ))
            .with_code("unsupported_operation"));
        }
        let path = settings
            .and_then(|extra| extra.get("request_path_overrides"))
            .and_then(|overrides| overrides.get(operation))
            .and_then(Value::as_str)
            .unwrap_or(default_path);
        Ok(join_url(&self.base_url, path))
    }

    fn unsupported(&self, op: &str) -> OgrError {
        bad(format!(
            "{op} is not supported by {} ({} answers System One decisions only)",
            self.name, self.service.model_name
        ))
        .with_code("unsupported_operation")
    }

    fn auth(&self, key: Option<&Key>) -> Vec<(&'static str, String)> {
        key.map(|k| k.value.trim())
            .filter(|v| !v.is_empty())
            .map(|v| vec![("authorization", format!("Bearer {v}"))])
            .unwrap_or_default()
    }
}

#[async_trait]
impl Provider for NgilaProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn requires_key(&self) -> bool {
        !self
            .custom
            .as_ref()
            .is_some_and(|config| config.is_key_less)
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
        let url = self.url("decisions", SYSTEMONE_PATH)?;
        let (native, files) = to_native_request(req, self.service.default_model)?;
        let json_body =
            serde_json::to_vec(&native).map_err(|e| OgrError::internal(e.to_string()))?;
        let (payload, content_type) = if files.is_empty() {
            (json_body, "application/json".to_string())
        } else {
            multipart(&json_body, &files)
        };
        if payload.len() > REQUEST_LIMIT {
            return Err(bad(format!(
                "the {} request is {:.1} MiB; the limit is 32 MiB. Send fewer or smaller files",
                self.service.label,
                payload.len() as f64 / 1_048_576.0
            )));
        }
        let headers = self.auth(key);
        let resp = self
            .http
            .send_parsed(
                false,
                |c| {
                    let mut rb = c
                        .post(&url)
                        .header("content-type", content_type.as_str())
                        .body(payload.clone());
                    for (k, v) in &headers {
                        rb = rb.header(*k, v.as_str());
                    }
                    rb
                },
                self.service.parse_error,
            )
            .await?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(network_error)?;
        let body: Value = serde_json::from_slice(&bytes).map_err(|e| {
            OgrError::upstream(
                status,
                format!("failed to decode the {} response: {e}", self.service.label),
                Some(Value::String(String::from_utf8_lossy(&bytes).into_owned())),
            )
        })?;
        let decoded: NgilaResponse = serde_json::from_value(body.clone()).map_err(|e| {
            OgrError::upstream(
                502,
                format!("failed to decode the {} response: {e}", self.service.label),
                Some(body.clone()),
            )
        })?;
        let mut out = to_decision_response(&decoded, req, &self.name)?;
        out.native_response = Some(body);
        Ok(out)
    }

    /// `GET /v1/models` (`{"data": [{"id"}]}`). Built-in providers on the default
    /// endpoint also list their pinned model, including when the call fails.
    async fn list_models(&self, _ctx: &Context, key: Option<&Key>) -> Result<ModelList, OgrError> {
        let url = self.url("list_models", MODELS_PATH)?;
        let headers = self.auth(key);
        let live = self
            .http
            .send_json(|c| {
                let mut rb = c.get(&url);
                for (k, v) in &headers {
                    rb = rb.header(*k, v.as_str());
                }
                rb
            })
            .await;
        let mut ids: Vec<String> = match live {
            Ok(v) => v
                .get("data")
                .or_else(|| v.get("models"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    m.get("id")
                        .or_else(|| m.get("name"))?
                        .as_str()
                        .map(String::from)
                })
                .collect(),
            Err(e) if self.use_pinned_models => {
                tracing::warn!(provider = %self.name, error = %e.error.message, "model listing failed, listing the default model");
                vec![]
            }
            Err(e) => return Err(e),
        };
        let default_model = self.service.default_model;
        if self.use_pinned_models && !ids.iter().any(|i| i == default_model) {
            ids.insert(0, default_model.to_string());
        }
        Ok(ModelList {
            object: "list".into(),
            data: ids
                .into_iter()
                .map(|id| {
                    let mut extra = Map::new();
                    if id == default_model {
                        extra.insert("name".into(), json!(self.service.model_name));
                        extra.insert("description".into(), json!(self.service.model_description));
                    }
                    Model {
                        id,
                        object: "model".into(),
                        owned_by: self.name.clone(),
                        extra,
                        ..Default::default()
                    }
                })
                .collect(),
        })
    }
}

#[cfg(test)]
#[path = "ngila_tests.rs"]
mod tests;
