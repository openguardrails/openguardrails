//! Decision (System-1) request type (Bifrost `core/schemas/decision.go`).
//!
//! A decision request asks a list of questions about some evidence (`input`).
//! It is the one shape every decision route converts into and every provider
//! converts out of: a route speaking another wire shape (TypeSafe's
//! named-question map) converts at its edge, and a provider that cannot express
//! part of a request rejects it on its own attempt.
//!
//! Wire conventions follow Bifrost exactly (custom (un)marshalers included):
//! - `input` is a string (text), an array (messages), an object (structured) or
//!   `null`;
//! - question text (`instructions`, descriptions) is a string, an object/array
//!   (structured) or `null`;
//! - predicate `criteria` keeps an explicit `null` side apart from an absent one;
//! - a part's `data` is a base64 file (string) or a structured object/array.
//!
//! OpenGuardrails extension: the `span` question type (TypeSafe System One
//! `span`), answered with `spans[{path,start,end,text,confidence}]` where `path`
//! is a JSON pointer into the state.
//!
//! Differences from Bifrost's `BifrostDecisionRequest`: the provider is part of
//! `model` (`provider/model`) and `fallbacks` are `provider/model` strings, as
//! in every other OpenGuardrails request type.

use std::collections::{BTreeMap, HashSet};

use base64::Engine as _;
use serde::de::{self, Deserializer};
use serde::ser::{self, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{ChatMessage, ChatRequest, ChatResponse, Choice, Role, Usage};

// ================================================================ request

/// A decision request (Bifrost `BifrostDecisionRequest`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionRequest {
    /// `provider/model` (or a bare model listed on a provider key).
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub input: DecisionInput,
    /// In the order asked.
    #[serde(default)]
    pub questions: Vec<DecisionQuestion>,
    /// Stable end-user identifier, forwarded by providers that accept one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety_identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallbacks: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options: Option<Value>,
    /// Native extensions (unknown top-level fields), forwarded by providers
    /// that speak a native wire shape.
    #[serde(flatten)]
    pub extra_params: Map<String, Value>,
}

/// How a question is decided, and what an answer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DecisionType {
    /// Probability that a condition is true (TypeSafe `noul`).
    #[default]
    Predicate,
    /// One of the question's choices.
    Choice,
    /// Probability-weighted rubric score over the question's level indexes.
    Score,
    /// Edges of a box around what the instructions describe in an image.
    Box,
    /// Spans of the state that match the instructions (OpenGuardrails
    /// extension; TypeSafe System One `span`).
    Span,
    /// A question the model declined to answer (answers only).
    Refusal,
}

impl DecisionType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Predicate => "predicate",
            Self::Choice => "choice",
            Self::Score => "score",
            Self::Box => "box",
            Self::Span => "span",
            Self::Refusal => "refusal",
        }
    }

    /// Whether the type is valid on a question.
    pub fn is_question_type(self) -> bool {
        !matches!(self, Self::Refusal)
    }
}

// ================================================================== input

/// The evidence a decision is judged on. `Null` is an explicit null, which
/// providers that accept one forward as such. An array always reads back as
/// messages.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum DecisionInput {
    #[default]
    Null,
    Text(String),
    Messages(Vec<DecisionInputMessage>),
    /// A JSON object (or an array built in code, e.g. a TypeSafe array state).
    Structured(Value),
}

impl DecisionInput {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn messages(&self) -> &[DecisionInputMessage] {
        match self {
            Self::Messages(m) => m,
            _ => &[],
        }
    }

    /// Whether any message part is an asset: an image or audio sent under an ID.
    pub fn has_asset_parts(&self) -> bool {
        self.messages()
            .iter()
            .flat_map(|m| m.content.parts())
            .any(DecisionInputPart::is_asset)
    }

    /// Type of the first message or tool-output part that is not textual
    /// (`"untyped"` for a part without a type), or `None` when every part is
    /// text, output text, a refusal or JSON.
    pub fn non_text_part_type(&self) -> Option<String> {
        for m in self.messages() {
            let parts = match &m.output {
                Some(o) => o.parts(),
                None => m.content.parts(),
            };
            for p in parts {
                if p.kind.is_empty() {
                    return Some("untyped".into());
                }
                if !p.is_textual() {
                    return Some(p.kind.clone());
                }
            }
        }
        None
    }

    /// The input as a plain JSON value (text, messages, structured, null).
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

impl Serialize for DecisionInput {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => s.serialize_none(),
            Self::Text(t) => s.serialize_str(t),
            Self::Messages(m) => m.serialize(s),
            Self::Structured(v) => v.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for DecisionInput {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Ok(match v {
            Value::Null => Self::Null,
            Value::String(s) => Self::Text(s),
            Value::Array(_) => Self::Messages(serde_json::from_value(v).map_err(|e| {
                de::Error::custom(format!(
                    "decision input array must be a list of messages: {e}"
                ))
            })?),
            Value::Object(_) => Self::Structured(v),
            _ => {
                return Err(de::Error::custom(
                    "decision input must be a string, an array of messages, or an object",
                ));
            }
        })
    }
}

/// Decision input item types.
pub mod item_type {
    pub const MESSAGE: &str = "message";
    pub const FUNCTION_CALL: &str = "function_call";
    pub const FUNCTION_CALL_OUTPUT: &str = "function_call_output";
    pub const CUSTOM_TOOL_CALL: &str = "custom_tool_call";
    pub const CUSTOM_TOOL_CALL_OUTPUT: &str = "custom_tool_call_output";
}

/// One item of a decision input: a message (`type` absent or `"message"`)
/// with role/content, or a tool call / tool output.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionInputMessage {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(default, skip_serializing_if = "DecisionInputContent::is_none")]
    pub content: DecisionInputContent,
    /// Assistant message: `commentary` or `final_answer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<DecisionInputContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl DecisionInputMessage {
    /// A plain text message.
    pub fn text(role: &str, text: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: DecisionInputContent::Text(text.into()),
            ..Default::default()
        }
    }

    /// Whether this item is a message (not a tool call or output).
    pub fn is_message(&self) -> bool {
        self.kind.as_deref().is_none_or(|k| k == item_type::MESSAGE)
    }
}

/// A message body or tool output: a text string or an array of parts.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum DecisionInputContent {
    #[default]
    None,
    Text(String),
    Parts(Vec<DecisionInputPart>),
}

impl DecisionInputContent {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn parts(&self) -> &[DecisionInputPart] {
        match self {
            Self::Parts(p) => p,
            _ => &[],
        }
    }

    /// Text of the content: the string, or the text parts joined by newlines.
    pub fn text(&self) -> String {
        match self {
            Self::None => String::new(),
            Self::Text(t) => t.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|p| match (&p.text, &p.refusal) {
                    (Some(t), _) => Some(t.to_text()),
                    (None, Some(r)) => Some(r.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

impl Serialize for DecisionInputContent {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::None => s.serialize_none(),
            Self::Text(t) => s.serialize_str(t),
            Self::Parts(p) => p.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for DecisionInputContent {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        match v {
            Value::Null => Ok(Self::None),
            Value::String(s) => Ok(Self::Text(s)),
            Value::Array(_) => serde_json::from_value(v).map(Self::Parts).map_err(|_| {
                de::Error::custom("decision message content must be a string or an array of parts")
            }),
            _ => Err(de::Error::custom(
                "decision message content must be a string or an array of parts",
            )),
        }
    }
}

/// Decision input part types.
pub mod part_type {
    pub const TEXT: &str = "input_text";
    pub const IMAGE: &str = "input_image";
    pub const JSON: &str = "input_json";
    pub const OUTPUT_TEXT: &str = "output_text";
    pub const REFUSAL: &str = "refusal";
    /// Audio, video or a document, read by Gemini decisions.
    pub const FILE: &str = "input_file";
}

/// One content part of a decision input message or tool output.
///
/// `id`, `data` and `name` are read only by TypeSafe-family providers: an
/// image part with an `id` is an asset placed wherever the id is referenced.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionInputPart {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<DecisionText>,
    /// Inline image: base64 data URL or HTTP(S) URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// TypeSafe asset reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// TypeSafe asset file, or an `input_json` part's object or array.
    #[serde(default, skip_serializing_if = "DecisionData::is_none")]
    pub data: DecisionData,
    /// TypeSafe multipart file part name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// `input_file`: its media type, and its URL when it is not in `data`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_breakpoint: Option<Value>,
}

impl DecisionInputPart {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            kind: part_type::TEXT.into(),
            text: Some(DecisionText::Text(text.into())),
            ..Default::default()
        }
    }

    /// An image, or an audio or video `input_file`, sent by reference.
    pub fn is_asset(&self) -> bool {
        self.id.is_some() && (self.kind == part_type::IMAGE || self.is_audio() || self.is_video())
    }

    /// An `input_file` part whose media type is video.
    pub fn is_video(&self) -> bool {
        self.kind == part_type::FILE
            && self
                .mime_type
                .as_deref()
                .is_some_and(|m| m.trim().to_ascii_lowercase().starts_with("video/"))
    }

    /// An `input_file` part whose media type is audio.
    pub fn is_audio(&self) -> bool {
        self.kind == part_type::FILE
            && self
                .mime_type
                .as_deref()
                .is_some_and(|m| m.trim().to_ascii_lowercase().starts_with("audio/"))
    }

    /// Read as text: input/output text, a refusal or JSON.
    pub fn is_textual(&self) -> bool {
        matches!(
            self.kind.as_str(),
            part_type::TEXT | part_type::OUTPUT_TEXT | part_type::REFUSAL | part_type::JSON
        )
    }
}

/// A part's `data`: a TypeSafe asset's file (base64 on the wire) or an
/// `input_json` part's structured value.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum DecisionData {
    #[default]
    None,
    File(Vec<u8>),
    Structured(Value),
}

impl DecisionData {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn file(&self) -> Option<&[u8]> {
        match self {
            Self::File(f) => Some(f),
            _ => None,
        }
    }
}

impl Serialize for DecisionData {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::None => s.serialize_none(),
            Self::File(f) => s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(f)),
            Self::Structured(v) => v.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for DecisionData {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        match v {
            Value::Null => Ok(Self::None),
            Value::Object(_) | Value::Array(_) => Ok(Self::Structured(v)),
            Value::String(s) => base64::engine::general_purpose::STANDARD
                .decode(s.as_bytes())
                .map(Self::File)
                .map_err(|e| de::Error::custom(format!("data is not valid base64: {e}"))),
            _ => Err(de::Error::custom(
                "decision part data must be base64 text, an object, or an array",
            )),
        }
    }
}

// ============================================================== questions

/// A piece of question text: a string, or a structured value (object or
/// array) that TypeSafe-family models accept as given and other providers
/// receive as JSON text. `Null` is an explicit null.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum DecisionText {
    #[default]
    Null,
    Text(String),
    Structured(Value),
}

impl DecisionText {
    pub fn new(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    /// The text, the structured value, or null.
    pub fn value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Text(t) => Value::String(t.clone()),
            Self::Structured(v) => v.clone(),
        }
    }

    /// Plain text: the string, a structured value as sorted JSON, null as "".
    pub fn to_text(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Text(t) => t.clone(),
            Self::Structured(v) => v.to_string(),
        }
    }

    /// Read a JSON value: null → Null, string → Text, object/array → Structured.
    pub fn from_value(v: Value) -> Result<Self, String> {
        match v {
            Value::Null => Ok(Self::Null),
            Value::String(s) => Ok(Self::Text(s)),
            Value::Object(_) | Value::Array(_) => Ok(Self::Structured(v)),
            _ => Err("decision text must be a string, object, or array".into()),
        }
    }
}

/// Text of an optional decision text (`None` and null render empty).
pub fn text_of(t: &Option<DecisionText>) -> String {
    t.as_ref().map(DecisionText::to_text).unwrap_or_default()
}

/// Value of an optional decision text (`None` is null).
pub fn value_of(t: &Option<DecisionText>) -> Value {
    t.as_ref().map(DecisionText::value).unwrap_or(Value::Null)
}

impl Serialize for DecisionText {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.value().serialize(s)
    }
}

impl<'de> Deserialize<'de> for DecisionText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::from_value(Value::deserialize(d)?).map_err(de::Error::custom)
    }
}

/// One question of a decision request. `criteria` applies to predicate
/// questions, `choices` to choice questions, `levels` to score questions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionQuestion {
    #[serde(rename = "type")]
    pub kind: DecisionType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<DecisionText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria: Option<DecisionCriteria>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<DecisionChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<Vec<DecisionLevel>>,
}

impl DecisionQuestion {
    pub fn choices(&self) -> &[DecisionChoice] {
        self.choices.as_deref().unwrap_or_default()
    }

    pub fn levels(&self) -> &[DecisionLevel] {
        self.levels.as_deref().unwrap_or_default()
    }
}

/// A predicate question's outcomes. `None` = not sent; `Some(Null)` = sent as
/// null (forwarded as null).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionCriteria {
    #[serde(
        rename = "true",
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub true_: Option<DecisionText>,
    #[serde(
        rename = "false",
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub false_: Option<DecisionText>,
}

/// Deserialize a present field (even `null`) as `Some`.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DecisionText>, D::Error> {
    DecisionText::deserialize(d).map(Some)
}

/// One selectable value of a choice question (a string or a boolean).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionChoice {
    pub value: DecisionScalar,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<DecisionText>,
}

impl DecisionChoice {
    pub fn new(value: &str, description: Option<DecisionText>) -> Self {
        Self {
            value: DecisionScalar::Str(value.into()),
            description,
        }
    }

    /// Option name for a provider that keys choices by name: the string, or
    /// `"true"`/`"false"` for a boolean.
    pub fn key(&self) -> Result<String, String> {
        match &self.value {
            DecisionScalar::Str(s) => Ok(s.clone()),
            DecisionScalar::Bool(b) => Ok(b.to_string()),
            _ => Err("choice value must be exactly one of a string or a boolean".into()),
        }
    }
}

/// One ordered level of a score question.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionLevel {
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<DecisionText>,
}

/// A JSON string, boolean or number (null when unset).
#[derive(Debug, Clone, Default, PartialEq)]
pub enum DecisionScalar {
    #[default]
    Null,
    Str(String),
    Bool(bool),
    Num(f64),
}

impl DecisionScalar {
    /// Distribution key: the string, `"true"`/`"false"`, or the number.
    pub fn key(&self) -> Option<String> {
        match self {
            Self::Null => None,
            Self::Str(s) => Some(s.clone()),
            Self::Bool(b) => Some(b.to_string()),
            Self::Num(n) => Some(format_num(*n)),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// Go `strconv.FormatFloat(n, 'f', -1, 64)`.
fn format_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

impl Serialize for DecisionScalar {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => s.serialize_none(),
            Self::Str(v) => s.serialize_str(v),
            Self::Bool(b) => s.serialize_bool(*b),
            Self::Num(n) => {
                if !n.is_finite() {
                    return Err(ser::Error::custom("decision scalar is not finite"));
                }
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    s.serialize_i64(*n as i64)
                } else {
                    s.serialize_f64(*n)
                }
            }
        }
    }
}

impl<'de> Deserialize<'de> for DecisionScalar {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match Value::deserialize(d)? {
            Value::Null => Ok(Self::Null),
            Value::String(s) => Ok(Self::Str(s)),
            Value::Bool(b) => Ok(Self::Bool(b)),
            Value::Number(n) => Ok(Self::Num(n.as_f64().unwrap_or_default())),
            _ => Err(de::Error::custom(
                "decision scalar must be a string, boolean, or number",
            )),
        }
    }
}

// ================================================================ answers

/// One entry of an answer's probability distribution.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionProbability {
    pub value: DecisionScalar,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub probability: f64,
}

/// A box answer: edges as fractions (0..1) of the image, from the top-left.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionBox {
    pub top: f64,
    pub bottom: f64,
    pub left: f64,
    pub right: f64,
}

/// One span of a span answer (OpenGuardrails extension). `path` is a JSON
/// pointer to the string in the state; `start`/`end` are character offsets.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionSpan {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub start: u64,
    #[serde(default)]
    pub end: u64,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

/// One answer of a decision response, in the order of the request's questions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionAnswer {
    #[serde(rename = "type")]
    pub kind: DecisionType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probability: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<DecisionScalar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probabilities: Vec<DecisionProbability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub legend: Map<String, Value>,
    #[serde(rename = "box", default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<DecisionBox>,
    /// Span answers (OpenGuardrails extension).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spans: Option<Vec<DecisionSpan>>,
    // Laya-specific fields, passed through.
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

/// Response of a decision request. Answers follow the question order.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DecisionResponse {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub answers: Vec<DecisionAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Bifrost `BifrostResponseExtraFields` (`request_type`, `provider`,
    /// `original_model_requested`, `resolved_model_used`, `latency`, …).
    #[serde(default)]
    pub extra_fields: Map<String, Value>,
    /// Checkpoint routing report (Laya), passed through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<Value>,
    /// Provider body verbatim for the native drop-in route; never serialized.
    #[serde(skip)]
    pub native_response: Option<Value>,
}

impl DecisionResponse {
    /// The answer to the named question.
    pub fn answer(&self, name: &str) -> Option<&DecisionAnswer> {
        self.answers
            .iter()
            .find(|a| a.name.as_deref() == Some(name))
    }
}

// ================================================================== names

/// A distinct name for each question, in order: its own name, or
/// `question_<position>` for an unnamed one (suffixed until unique). A name
/// used by more than one question is an error.
pub fn question_names(questions: &[DecisionQuestion]) -> Result<Vec<String>, String> {
    let names: Vec<Option<&str>> = questions.iter().map(|q| q.name.as_deref()).collect();
    assign_names(&names)
}

/// A distinct name for each answer: its own name, or the generated name of
/// the question at the same position. Repeated names keep the first; the
/// rest take generated names.
pub fn answer_names(answers: &[DecisionAnswer]) -> Vec<String> {
    let mut seen = HashSet::new();
    let names: Vec<Option<&str>> = answers
        .iter()
        .map(|a| a.name.as_deref().filter(|n| seen.insert(n.to_string())))
        .collect();
    assign_names(&names).unwrap_or_default()
}

fn assign_names(names: &[Option<&str>]) -> Result<Vec<String>, String> {
    let mut taken = HashSet::new();
    for n in names.iter().flatten() {
        if !taken.insert(n.to_string()) {
            return Err(format!("question name {n:?} is used more than once"));
        }
    }
    let mut out = Vec::with_capacity(names.len());
    for (i, n) in names.iter().enumerate() {
        if let Some(n) = n {
            out.push(n.to_string());
            continue;
        }
        let mut candidate = format!("question_{}", i + 1);
        let mut suffix = 2;
        while taken.contains(&candidate) {
            candidate = format!("question_{}_{suffix}", i + 1);
            suffix += 1;
        }
        taken.insert(candidate.clone());
        out.push(candidate);
    }
    Ok(out)
}

// ==================================================== keyed conversions
// (Bifrost `core/providers/utils/decisionkeys.go`)

/// A score level's description for a provider without level labels: an
/// index-labelled level keeps its description; another label is folded in.
pub fn level_description(index: usize, level: &DecisionLevel) -> Value {
    let description = value_of(&level.description);
    if level.label.is_empty() || level.label == index.to_string() {
        return description;
    }
    match description {
        Value::Null => Value::String(level.label.clone()),
        Value::String(t) => Value::String(format!("{}: {t}", level.label)),
        other => serde_json::json!({"label": level.label, "description": other}),
    }
}

/// A score answer's legend (level index → description) built from the
/// question's levels.
pub fn score_legend(question: &DecisionQuestion) -> Map<String, Value> {
    question
        .levels()
        .iter()
        .enumerate()
        .map(|(i, l)| (i.to_string(), level_description(i, l)))
        .collect()
}

/// The value of the choice keyed `key` (a boolean choice answers with its
/// boolean), or `key` as a string when no choice matches.
pub fn choice_for_key(question: &DecisionQuestion, key: &str) -> DecisionScalar {
    question
        .choices()
        .iter()
        .find(|c| c.key().is_ok_and(|k| k == key))
        .map(|c| c.value.clone())
        .unwrap_or_else(|| DecisionScalar::Str(key.into()))
}

/// Order a distribution keyed by option name (choice) or level index (score)
/// by the question's choices or levels; unmatched keys follow, sorted.
pub fn probabilities_from_keys(
    question: &DecisionQuestion,
    probabilities: &BTreeMap<String, f64>,
) -> Vec<DecisionProbability> {
    if probabilities.is_empty() {
        return vec![];
    }
    let mut ordered = Vec::with_capacity(probabilities.len());
    let mut used = HashSet::new();
    match question.kind {
        DecisionType::Choice => {
            for c in question.choices() {
                let Ok(k) = c.key() else { continue };
                if let Some(p) = probabilities.get(&k)
                    && used.insert(k)
                {
                    ordered.push(DecisionProbability {
                        value: c.value.clone(),
                        label: None,
                        probability: *p,
                    });
                }
            }
        }
        DecisionType::Score => {
            for (i, l) in question.levels().iter().enumerate() {
                let k = i.to_string();
                if let Some(p) = probabilities.get(&k) {
                    let label = if l.label.is_empty() {
                        k.clone()
                    } else {
                        l.label.clone()
                    };
                    ordered.push(DecisionProbability {
                        value: DecisionScalar::Num(i as f64),
                        label: Some(label),
                        probability: *p,
                    });
                    used.insert(k);
                }
            }
        }
        _ => {}
    }
    for (k, p) in probabilities {
        if used.contains(k) {
            continue;
        }
        let value = match question.kind {
            DecisionType::Score => k
                .parse::<f64>()
                .map(DecisionScalar::Num)
                .unwrap_or_else(|_| DecisionScalar::Str(k.clone())),
            DecisionType::Predicate if k == "true" || k == "false" => {
                DecisionScalar::Bool(k == "true")
            }
            _ => DecisionScalar::Str(k.clone()),
        };
        ordered.push(DecisionProbability {
            value,
            label: None,
            probability: *p,
        });
    }
    ordered
}

/// Key a distribution by option name or level index.
pub fn keyed_probabilities(probabilities: &[DecisionProbability]) -> BTreeMap<String, f64> {
    probabilities
        .iter()
        .filter_map(|p| p.value.key().map(|k| (k, p.probability)))
        .collect()
}

// ========================================================= chat proxies

impl DecisionRequest {
    /// Validate the parts every provider relies on (Bifrost `DecisionRequest`).
    pub fn validate(&self) -> Result<(), String> {
        if self.questions.is_empty() {
            return Err("questions not provided for decision request".into());
        }
        question_names(&self.questions)?;
        Ok(())
    }

    /// The input rendered as chat-style `{role, content}` messages, for
    /// plugins that work on messages (logging, routing, governance).
    pub fn input_messages(&self) -> Vec<(String, String)> {
        match &self.input {
            DecisionInput::Null => vec![],
            DecisionInput::Text(t) => vec![("user".into(), t.clone())],
            DecisionInput::Structured(v) => vec![("user".into(), v.to_string())],
            DecisionInput::Messages(ms) => ms
                .iter()
                .map(|m| {
                    if m.is_message() {
                        let role = if m.role.is_empty() { "user" } else { &m.role };
                        (role.to_string(), m.content.text())
                    } else {
                        (
                            "tool".to_string(),
                            serde_json::to_string(m).unwrap_or_default(),
                        )
                    }
                })
                .collect(),
        }
    }
}

impl DecisionRequest {
    /// A chat-shaped stand-in for plugins built around chat requests
    /// (logging, governance): the input as messages, the questions under
    /// `extra.questions` (Bifrost logs a decision's questions as its params).
    pub fn chat_proxy(&self) -> ChatRequest {
        let messages = self
            .input_messages()
            .into_iter()
            .map(|(role, text)| {
                let role = match role.as_str() {
                    "system" => Role::System,
                    "developer" => Role::Developer,
                    "assistant" => Role::Assistant,
                    "tool" => Role::Tool,
                    _ => Role::User,
                };
                ChatMessage::text(role, text)
            })
            .collect();
        let mut extra = Map::new();
        extra.insert(
            "questions".into(),
            serde_json::to_value(&self.questions).unwrap_or_default(),
        );
        ChatRequest {
            model: self.model.clone(),
            messages,
            fallbacks: self.fallbacks.clone(),
            extra,
            ..Default::default()
        }
    }
}

impl DecisionResponse {
    /// A chat-shaped stand-in: one assistant message whose content is the
    /// answers as JSON, with the decision's usage.
    pub fn chat_proxy(&self) -> ChatResponse {
        ChatResponse {
            id: self.id.clone(),
            model: self.model.clone(),
            choices: vec![Choice {
                message: ChatMessage::text(
                    Role::Assistant,
                    serde_json::to_string(&self.answers).unwrap_or_default(),
                ),
                finish_reason: Some("stop".into()),
                ..Default::default()
            }],
            usage: self.usage.clone(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn input_shapes_round_trip() {
        for (raw, want) in [
            (json!("hi"), DecisionInput::Text("hi".into())),
            (json!(null), DecisionInput::Null),
            (json!({"a": 1}), DecisionInput::Structured(json!({"a": 1}))),
        ] {
            let got: DecisionInput = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(got, want);
            assert_eq!(serde_json::to_value(&got).unwrap(), raw);
        }
        let m: DecisionInput = serde_json::from_value(json!([
            {"role": "user", "content": "hello"},
            {"role": "user", "content": [{"type": "input_text", "text": "x"}, {"type": "input_image", "id": "a", "data": "AAEC"}]},
            {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"}
        ]))
        .unwrap();
        assert_eq!(m.messages().len(), 3);
        assert!(m.has_asset_parts());
        assert_eq!(m.non_text_part_type().as_deref(), Some("input_image"));
        let part = &m.messages()[1].content.parts()[1];
        assert_eq!(part.data, DecisionData::File(vec![0, 1, 2]));
        let back = serde_json::to_value(&m).unwrap();
        assert_eq!(back[1]["content"][1]["data"], json!("AAEC"));
        assert!(back[2].get("content").is_none());
        assert!(serde_json::from_value::<DecisionInput>(json!(3)).is_err());
        assert!(serde_json::from_value::<DecisionInput>(json!([1])).is_err());
    }

    #[test]
    fn criteria_keep_explicit_null() {
        let c: DecisionCriteria =
            serde_json::from_value(json!({"false": null, "other": 1})).unwrap();
        assert_eq!(c.true_, None);
        assert_eq!(c.false_, Some(DecisionText::Null));
        assert_eq!(serde_json::to_value(&c).unwrap(), json!({"false": null}));
        let q: DecisionQuestion = serde_json::from_value(
            json!({"type": "predicate", "instructions": {"q": 1}, "criteria": {"true": "yes"}}),
        )
        .unwrap();
        assert_eq!(
            q.instructions,
            Some(DecisionText::Structured(json!({"q": 1})))
        );
        assert!(serde_json::from_value::<DecisionText>(json!(5)).is_err());
    }

    #[test]
    fn scalars_and_choice_keys() {
        let c: DecisionChoice = serde_json::from_value(json!({"value": true})).unwrap();
        assert_eq!(c.key().unwrap(), "true");
        let c: DecisionChoice = serde_json::from_value(json!({"value": 2})).unwrap();
        assert!(c.key().is_err());
        assert_eq!(DecisionScalar::Num(2.0).key().as_deref(), Some("2"));
        assert_eq!(DecisionScalar::Num(0.5).key().as_deref(), Some("0.5"));
        assert_eq!(
            serde_json::to_value(DecisionScalar::Num(1.0)).unwrap(),
            json!(1)
        );
    }

    #[test]
    fn names_are_generated_and_unique() {
        let q = |n: Option<&str>| DecisionQuestion {
            name: n.map(String::from),
            ..Default::default()
        };
        let names = question_names(&[q(None), q(Some("question_1")), q(None)]).unwrap();
        assert_eq!(names, vec!["question_1_2", "question_1", "question_3"]);
        assert!(question_names(&[q(Some("a")), q(Some("a"))]).is_err());
        let a = |n: Option<&str>| DecisionAnswer {
            name: n.map(String::from),
            ..Default::default()
        };
        assert_eq!(
            answer_names(&[a(Some("x")), a(Some("x"))]),
            vec!["x", "question_2"]
        );
    }

    #[test]
    fn keyed_probabilities_follow_question_order() {
        let q = DecisionQuestion {
            kind: DecisionType::Score,
            levels: Some(vec![
                DecisionLevel {
                    label: "low".into(),
                    description: None,
                },
                DecisionLevel {
                    label: String::new(),
                    description: Some(DecisionText::new("high")),
                },
            ]),
            ..Default::default()
        };
        let probs = BTreeMap::from([("1".to_string(), 0.75), ("0".to_string(), 0.25)]);
        let ordered = probabilities_from_keys(&q, &probs);
        assert_eq!(ordered[0].label.as_deref(), Some("low"));
        assert_eq!(ordered[1].label.as_deref(), Some("1"));
        assert_eq!(ordered[1].value, DecisionScalar::Num(1.0));
        assert_eq!(keyed_probabilities(&ordered), probs);
        assert_eq!(level_description(0, &q.levels()[0]), json!("low"));
        assert_eq!(score_legend(&q)["1"], json!("high"));
    }

    #[test]
    fn answers_serialize_like_bifrost() {
        let a = DecisionAnswer {
            kind: DecisionType::Span,
            name: Some("s".into()),
            spans: Some(vec![DecisionSpan {
                path: "/messages/0/text".into(),
                start: 1,
                end: 3,
                text: "ab".into(),
                confidence: Some(0.9),
            }]),
            ..Default::default()
        };
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["type"], "span");
        assert_eq!(v["spans"][0]["path"], "/messages/0/text");
        assert!(v.get("legend").is_none() && v.get("probabilities").is_none());
        let r = DecisionResponse {
            model: "m".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            json!({"model": "m", "answers": [], "extra_fields": {}})
        );
    }

    #[test]
    fn chat_proxies() {
        let r = DecisionRequest {
            model: "p/m".into(),
            input: DecisionInput::Messages(vec![DecisionInputMessage::text("assistant", "hi")]),
            questions: vec![DecisionQuestion::default()],
            ..Default::default()
        };
        let c = r.chat_proxy();
        assert_eq!(c.messages[0].role, Role::Assistant);
        assert_eq!(c.extra["questions"][0]["type"], "predicate");
        let resp = DecisionResponse {
            answers: vec![DecisionAnswer::default()],
            usage: Some(Usage {
                prompt_tokens: 3,
                ..Default::default()
            }),
            ..Default::default()
        };
        let p = resp.chat_proxy();
        assert!(p.choices[0].message.text_content().contains("predicate"));
        assert_eq!(p.usage.unwrap().prompt_tokens, 3);
    }

    #[test]
    fn request_extra_params_flatten() {
        let r: DecisionRequest = serde_json::from_value(json!({
            "model": "typesafe/jev-latest", "input": "x",
            "questions": [{"type": "predicate"}], "min_confidence": 0.5
        }))
        .unwrap();
        assert_eq!(r.extra_params["min_confidence"], json!(0.5));
        assert!(r.validate().is_ok());
        assert_eq!(r.input_messages(), vec![("user".into(), "x".into())]);
    }
}
