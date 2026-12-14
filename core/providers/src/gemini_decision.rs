//! Gemini Decision models (`gemini-decision-*`) on `POST /v1beta/decisions`
//! (Bifrost `core/providers/gemini/decision.go`). Questions are text only and
//! keyed; the input is a string or Interactions API content blocks.

use std::collections::HashSet;

use base64::Engine as _;
use ogr_schemas::decision::{self, part_type};
use ogr_schemas::{
    DecisionData, DecisionInput, DecisionInputContent, DecisionInputMessage, DecisionInputPart,
    DecisionQuestion, DecisionRequest, DecisionResponse, DecisionText, DecisionType, OgrError,
    Usage,
};
use serde_json::{Map, Value, json};

use crate::typesafe;

/// Whether the model is served on the decisions endpoint.
pub fn is_decision_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.strip_prefix("models/")
        .unwrap_or(&m)
        .starts_with("gemini-decision-")
}

fn bad(m: impl Into<String>) -> OgrError {
    OgrError::bad_request(m)
}

fn native_type(t: DecisionType) -> Option<&'static str> {
    match t {
        DecisionType::Predicate => Some("noul"),
        DecisionType::Choice => Some("choice"),
        DecisionType::Score => Some("score"),
        _ => None,
    }
}

/// The key each question is sent under, in order: its name when Gemini takes
/// it (1 to 64 of `[A-Za-z0-9_-]`), else `question_<position>`.
fn question_keys(names: &[String]) -> Vec<String> {
    let ok = |n: &str| {
        (1..=64).contains(&n.len())
            && n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    let mut used: HashSet<String> = names.iter().filter(|n| ok(n)).cloned().collect();
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            if ok(name) {
                return name.clone();
            }
            let base = format!("question_{}", i + 1);
            let key = std::iter::once(base.clone())
                .chain((2..).map(|n| format!("{base}_{n}")))
                .find(|k| !used.contains(k))
                .expect("an unused key exists");
            used.insert(key.clone());
            key
        })
        .collect()
}

pub fn to_gemini_request(req: &DecisionRequest) -> Result<Value, OgrError> {
    if req.questions.is_empty() {
        return Err(bad("decision request requires at least one question"));
    }
    let names = decision::question_names(&req.questions).map_err(bad)?;
    let input = input_of(&req.input)?;
    let mut questions = Map::new();
    for ((q, name), key) in req.questions.iter().zip(&names).zip(question_keys(&names)) {
        questions.insert(key, question(name, q)?);
    }
    let model = req.model.strip_prefix("models/").unwrap_or(&req.model);
    let mut body = json!({"model": model, "input": input, "questions": questions});
    for (k, v) in &req.extra_params {
        body[k] = v.clone();
    }
    Ok(body)
}

// ------------------------------------------------------------------- input

fn input_of(input: &DecisionInput) -> Result<Value, OgrError> {
    let v = match input {
        DecisionInput::Text(t) if !t.trim().is_empty() => Some(json!(t)),
        DecisionInput::Structured(v) => Some(json!(v.to_string())),
        DecisionInput::Messages(ms) => messages(ms)?,
        _ => None,
    };
    v.ok_or_else(|| {
        bad("gemini decisions require an input, and this request's input carries no content")
    })
}

/// Collects content blocks, merging adjacent text.
#[derive(Default)]
struct Builder {
    blocks: Vec<Value>,
    text: String,
    /// Some message contributed content, not only labels and separators.
    has_content: bool,
}

impl Builder {
    fn text(&mut self, t: &str) {
        self.has_content |= !t.trim().is_empty();
        self.text.push_str(t);
    }

    fn media(&mut self, block: Value) {
        self.has_content = true;
        self.flush();
        self.blocks.push(block);
    }

    fn flush(&mut self) {
        if !self.text.is_empty() {
            let text = std::mem::take(&mut self.text);
            self.blocks.push(json!({"type": "text", "text": text}));
        }
    }

    fn part(&mut self, p: &DecisionInputPart) -> Result<(), OgrError> {
        match p.kind.as_str() {
            part_type::TEXT | part_type::OUTPUT_TEXT => {
                if let Some(t) = &p.text {
                    self.text(&t.to_text());
                }
            }
            part_type::REFUSAL => self.text(p.refusal.as_deref().unwrap_or_default()),
            part_type::JSON => match &p.data {
                DecisionData::Structured(v) => self.text(&v.to_string()),
                _ => {
                    return Err(bad(
                        "decision input carries an input_json part without data",
                    ));
                }
            },
            part_type::IMAGE => self.media(image(p)?),
            part_type::FILE => self.media(file(p)?),
            "" => return Err(bad("decision input carries a part without a type")),
            other => {
                return Err(bad(format!(
                    "decision input carries an {other:?} part, which gemini cannot read; route the request to a provider that accepts it"
                )));
            }
        }
        Ok(())
    }
}

/// Gemini's input has no messages: their content in order, one per line, each
/// with its role when more than one speaks. `None`: no content.
fn messages(ms: &[DecisionInputMessage]) -> Result<Option<Value>, OgrError> {
    let role = |m: &DecisionInputMessage| match m.role.as_str() {
        "" => "user".to_string(),
        r => r.to_string(),
    };
    let labelled = ms
        .iter()
        .any(|m| !m.is_message() || role(m) != role(&ms[0]));
    let mut b = Builder::default();
    for (i, m) in ms.iter().enumerate() {
        if i > 0 {
            b.text.push('\n');
        }
        if !m.is_message() {
            let parts = m.output.as_ref().map(|o| o.parts()).unwrap_or_default();
            if let Some(p) = parts.iter().find(|p| !p.is_textual()) {
                return Err(bad(format!(
                    "decision input carries a {:?} part in a tool output, which gemini cannot read; send media in a message",
                    p.kind
                )));
            }
            // As JSON text, which keeps the call id an output answers.
            b.text(&serde_json::to_string(m).unwrap_or_default());
            continue;
        }
        if labelled {
            b.text.push_str(&format!("{}: ", role(m)));
        }
        match &m.content {
            DecisionInputContent::None => {}
            DecisionInputContent::Text(t) => b.text(t),
            DecisionInputContent::Parts(ps) => {
                for p in ps {
                    b.part(p)?;
                }
            }
        }
    }
    if !b.has_content {
        return Ok(None);
    }
    if b.blocks.is_empty() {
        return Ok(Some(json!(b.text)));
    }
    b.flush();
    Ok(Some(Value::Array(b.blocks)))
}

/// A media block: base64 `data`, or a `uri`.
fn block(kind: &str, mime: &str, source: (&str, &str), detail: Option<&str>) -> Value {
    let mut v = json!({"type": kind, "mime_type": mime, source.0: source.1});
    let detail = detail.unwrap_or("").trim().to_ascii_lowercase();
    let resolution = match detail.as_str() {
        "" | "auto" => return v,
        // The highest the block takes.
        "original" if kind == "image" => "ultra_high",
        "original" => "high",
        d => d,
    };
    v["resolution"] = json!(resolution);
    v
}

/// Media type and payload of a base64 data URL.
fn data_url(url: &str) -> Option<(String, &str)> {
    let (header, payload) = url.strip_prefix("data:")?.split_once(',')?;
    let mut segs = header.split(';').map(str::trim);
    let mime = segs.next()?.to_ascii_lowercase();
    (segs.any(|s| s.eq_ignore_ascii_case("base64")) && !mime.is_empty() && !payload.is_empty())
        .then_some((mime, payload))
}

/// Image type a URL's extension names (Gemini requires one).
fn image_type_of(url: &str) -> Option<&'static str> {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let ext = path.rsplit('/').next()?.rsplit_once('.')?.1;
    Some(match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "bmp" => "image/bmp",
        _ => return None,
    })
}

fn image(p: &DecisionInputPart) -> Result<Value, OgrError> {
    if p.is_asset() {
        return Err(bad(
            "decision input carries an image sent by reference, which gemini cannot read; send it in image_url",
        ));
    }
    let url = p
        .image_url
        .as_deref()
        .filter(|u| !u.is_empty())
        .ok_or_else(|| bad("decision input carries an input_image part without an image_url"))?;
    let detail = p.detail.as_deref();
    if url.starts_with("data:") {
        let (mime, payload) = data_url(url).ok_or_else(|| {
            bad("input_image data URL must be base64 and state its media type, such as data:image/png;base64,...")
        })?;
        if !mime.starts_with("image/") {
            return Err(bad(format!(
                "input_image data URL has media type {mime:?}, not an image type; send other media as input_file"
            )));
        }
        return Ok(block("image", &mime, ("data", payload), detail));
    }
    // The URL is not named: a signed one is a credential, and this is logged.
    let mime = image_type_of(url).ok_or_else(|| {
        bad("the media type of an input_image URL cannot be told from its extension; send the image as a base64 data URL")
    })?;
    Ok(block("image", mime, ("uri", url), detail))
}

fn file(p: &DecisionInputPart) -> Result<Value, OgrError> {
    let mime = p.mime_type.as_deref().unwrap_or("").trim();
    if mime.is_empty() {
        return Err(bad("input_file part requires a mime_type"));
    }
    let url = p.url.as_deref().filter(|u| !u.is_empty());
    let data = p.data.file().filter(|d| !d.is_empty());
    let lower = mime.to_ascii_lowercase();
    let kind = match () {
        _ if lower.starts_with("audio/") => "audio",
        _ if lower.starts_with("video/") => "video",
        _ => "document",
    };
    let detail = p.detail.as_deref();
    match (data, url) {
        (Some(d), None) => {
            let d = base64::engine::general_purpose::STANDARD.encode(d);
            Ok(block(kind, mime, ("data", &d), detail))
        }
        (None, Some(u)) => Ok(block(kind, mime, ("uri", u), detail)),
        _ => Err(bad("input_file part requires exactly one of data and url")),
    }
}

// --------------------------------------------------------------- questions

fn question(name: &str, q: &DecisionQuestion) -> Result<Value, OgrError> {
    let kind = native_type(q.kind).ok_or_else(|| {
        bad(format!(
            "question {name:?} is a {} question, which gemini does not serve; it serves predicate, choice, and score questions",
            q.kind.as_str()
        ))
    })?;
    let mut out = json!({"type": kind});
    let instructions = instructions(name, q.instructions.as_ref())?;
    if !instructions.is_empty() {
        out["instructions"] = json!(instructions);
    }
    match q.kind {
        DecisionType::Predicate => {
            let mut criteria = Map::new();
            if let Some(c) = &q.criteria {
                for (k, side) in [("true", &c.true_), ("false", &c.false_)] {
                    let text = decision::text_of(side);
                    if !text.is_empty() {
                        criteria.insert(k.into(), json!(text));
                    }
                }
            }
            if !criteria.is_empty() {
                out["criteria"] = Value::Object(criteria);
            }
        }
        DecisionType::Choice => {
            let mut options = Map::new();
            for (i, c) in q.choices().iter().enumerate() {
                let key = c
                    .key()
                    .map_err(|e| bad(format!("question {name:?} choice {i}: {e}")))?;
                if options.contains_key(&key) {
                    return Err(bad(format!(
                        "question {name:?} has more than one choice {key:?}"
                    )));
                }
                options.insert(key, json!(decision::text_of(&c.description)));
            }
            if options.is_empty() {
                return Err(bad(format!(
                    "question {name:?} has type choice and requires choices"
                )));
            }
            out["criteria"] = Value::Object(options);
        }
        _ => {
            if q.levels().is_empty() {
                return Err(bad(format!(
                    "question {name:?} has type score and requires levels"
                )));
            }
            let levels: Vec<String> = q
                .levels()
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let text = match decision::level_description(i, l) {
                        Value::Null => String::new(),
                        Value::String(s) => s,
                        v => v.to_string(),
                    };
                    // Gemini rejects an empty level.
                    match (text.trim().is_empty(), l.label.is_empty()) {
                        (false, _) => text,
                        (true, false) => l.label.clone(),
                        (true, true) => i.to_string(),
                    }
                })
                .collect();
            out["criteria"] = json!(levels);
        }
    }
    Ok(out)
}

/// Instructions as text: a list of text and JSON parts is joined by line,
/// media is refused (it would be read as JSON text), anything else structured
/// is sent as JSON text.
fn instructions(name: &str, t: Option<&DecisionText>) -> Result<String, OgrError> {
    let Some(t) = t else {
        return Ok(String::new());
    };
    let v = t.value();
    let list: Vec<&Value> = match &v {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![&v],
        _ => return Ok(t.to_text()),
    };
    let kind = |p: &Value| p.get("type").and_then(Value::as_str).map(String::from);
    if let Some(media) = list.iter().filter_map(|p| kind(p)).find(|k| {
        matches!(
            k.as_str(),
            part_type::IMAGE | part_type::FILE | "input_audio"
        )
    }) {
        return Err(bad(format!(
            "question {name:?} instructions carry an {media:?} part; gemini's question instructions are text only"
        )));
    }
    let parts = v.is_array()
        && !list.is_empty()
        && list
            .iter()
            .all(|p| matches!(kind(p).as_deref(), Some(part_type::TEXT | part_type::JSON)));
    if !parts {
        return Ok(t.to_text());
    }
    let text = |v: Option<&Value>| match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    };
    Ok(list
        .iter()
        .map(|p| match kind(p).as_deref() {
            Some(part_type::TEXT) => text(p.get("text")),
            _ => text(p.get("data")),
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

// ---------------------------------------------------------------- response

/// Answers in question order under the questions' own names. Gemini speaks
/// TypeSafe's answer shape, keyed as the questions were sent.
pub fn from_gemini_response(
    v: &Value,
    req: &DecisionRequest,
) -> Result<DecisionResponse, OgrError> {
    let fail = |m: String| OgrError::upstream(502, m, Some(v.clone()));
    let names = decision::question_names(&req.questions).map_err(fail)?;
    let mut answers = Map::new();
    for (name, key) in names.iter().zip(question_keys(&names)) {
        if let Some(a) = v.get("answers").and_then(|a| a.get(&key)) {
            answers.insert(name.clone(), a.clone());
        }
    }
    let native = serde_json::from_value(json!({"model": req.model, "answers": answers}))
        .map_err(|e| fail(format!("gemini decision response: {e}")))?;
    let mut resp = typesafe::to_decision_response(&native, req, "gemini")?;
    for (a, q) in resp.answers.iter_mut().zip(&req.questions) {
        if q.kind == DecisionType::Score && a.legend.is_empty() {
            a.legend = decision::score_legend(q);
        }
    }
    resp.usage = v.get("usage").filter(|u| u.is_object()).map(usage);
    Ok(resp)
}

fn usage(u: &Value) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let (input, output) = (n("input_tokens"), n("output_tokens"));
    let mut details = Map::new();
    for m in u
        .get("input_tokens_by_modality")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let modality = m.get("modality").and_then(Value::as_str).unwrap_or("");
        let field = match modality.to_ascii_lowercase().as_str() {
            "text" => "text_tokens",
            "image" => "image_tokens",
            "audio" => "audio_tokens",
            _ => continue,
        };
        let sum = details.get(field).and_then(Value::as_u64).unwrap_or(0)
            + m.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        details.insert(field.into(), json!(sum));
    }
    let mut extra = Map::new();
    if !details.is_empty() {
        extra.insert("prompt_tokens_details".into(), Value::Object(details));
    }
    Usage {
        prompt_tokens: input,
        completion_tokens: output,
        total_tokens: match n("total_tokens") {
            0 => input + output,
            t => t,
        },
        extra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(input: Value, questions: Value) -> DecisionRequest {
        serde_json::from_value(
            json!({"model": "gemini-decision-1", "input": input, "questions": questions}),
        )
        .unwrap()
    }

    fn predicate() -> Value {
        json!([{"type": "predicate", "name": "q", "instructions": "?"}])
    }

    fn sent(input: Value) -> Result<Value, OgrError> {
        to_gemini_request(&req(input, predicate())).map(|b| b["input"].clone())
    }

    #[test]
    fn recognizes_decision_models() {
        assert!(is_decision_model("gemini-decision-1"));
        assert!(is_decision_model("models/Gemini-Decision-2"));
        assert!(!is_decision_model("gemini-3-pro"));
    }

    #[test]
    fn questions_round_trip() {
        let r = req(
            json!("state"),
            json!([
                {"type": "predicate", "name": "Is it blue?", "instructions": [
                    {"type": "input_text", "text": "a"}, {"type": "input_json", "data": {"b": 1}}],
                 "criteria": {"true": "yes", "false": null}},
                {"type": "choice", "name": "pick", "choices": [{"value": "x", "description": "X"}, {"value": true}]},
                {"type": "score", "name": "question_1", "levels": [{"label": "low"}, {"label": "", "description": ""}]}
            ]),
        );
        let b = to_gemini_request(&r).unwrap();
        assert_eq!(b["input"], "state");
        let q = &b["questions"];
        // A name Gemini does not take gets a key no other question holds.
        assert_eq!(q["question_1_2"]["type"], "noul");
        assert_eq!(q["question_1_2"]["instructions"], "a\n{\"b\":1}");
        assert_eq!(q["question_1_2"]["criteria"], json!({"true": "yes"}));
        assert_eq!(q["pick"]["criteria"], json!({"x": "X", "true": ""}));
        assert_eq!(q["question_1"]["criteria"].as_array().unwrap().len(), 2);
        assert!(
            q["question_1"]["criteria"]
                .as_array()
                .unwrap()
                .iter()
                .all(|l| l != "")
        );

        let resp = from_gemini_response(
            &json!({"answers": {
                "question_1_2": {"type": "noul", "noul": 0.75, "confidence": 0.5},
                "pick": {"type": "choice", "choice": "true", "probabilities": {"true": 0.9, "x": 0.1}},
                "question_1": {"type": "score", "score": 0.5}},
                "usage": {"input_tokens": 10, "input_tokens_by_modality": [
                    {"modality": "TEXT", "tokens": 4}, {"modality": "image", "tokens": 6}]}}),
            &r,
        )
        .unwrap();
        assert_eq!(resp.model, "gemini-decision-1");
        assert_eq!(resp.answer("Is it blue?").unwrap().probability, Some(0.75));
        assert_eq!(
            serde_json::to_value(&resp.answer("pick").unwrap().choice).unwrap(),
            json!(true)
        );
        assert!(!resp.answer("question_1").unwrap().legend.is_empty());
        let u = resp.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.total_tokens), (10, 10));
        assert_eq!(u.extra["prompt_tokens_details"]["image_tokens"], 6);

        for answers in [
            json!({}),
            json!({"q": {"type": "choice", "choice": "x"}}),
            json!({"q": {"type": "noul", "noul": 1.5}}),
            json!({"q": {"type": "noul"}}),
        ] {
            let r = req(json!("s"), predicate());
            assert!(from_gemini_response(&json!({"answers": answers}), &r).is_err());
        }
    }

    #[test]
    fn messages_become_text_or_blocks() {
        assert_eq!(
            sent(json!([{"role": "user", "content": "a"}, {"role": "user", "content": "b"}]))
                .unwrap(),
            "a\nb"
        );
        assert_eq!(
            sent(json!([{"role": "user", "content": "a"}, {"role": "assistant", "content": "b"}]))
                .unwrap(),
            "user: a\nassistant: b"
        );
        let v = sent(json!([{"role": "user", "content": [
            {"type": "input_text", "text": "see "},
            {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "original"},
            {"type": "input_file", "mime_type": "application/pdf", "data": "AAAA"},
            {"type": "input_file", "mime_type": "audio/wav", "url": "https://x/a.wav"},
            {"type": "input_image", "image_url": "https://x/a.jpg?sig=1"}]}]))
        .unwrap();
        assert_eq!(
            v,
            json!([
                {"type": "text", "text": "see "},
                {"type": "image", "mime_type": "image/png", "data": "AAAA", "resolution": "ultra_high"},
                {"type": "document", "mime_type": "application/pdf", "data": "AAAA"},
                {"type": "audio", "mime_type": "audio/wav", "uri": "https://x/a.wav"},
                {"type": "image", "mime_type": "image/jpeg", "uri": "https://x/a.jpg?sig=1"}
            ])
        );
        assert_eq!(sent(json!({"b": 1})).unwrap(), "{\"b\":1}");
    }

    #[test]
    fn refuses_what_gemini_cannot_read() {
        for input in [
            json!("  "),
            json!([]),
            json!([{"role": "user", "content": ""}, {"role": "assistant", "content": " "}]),
            json!([{"role": "user", "content": [{"type": "input_image", "image_url": "https://x/secret"}]}]),
            json!([{"role": "user", "content": [{"type": "input_image", "image_url": "data:text/plain;base64,AA"}]}]),
            json!([{"role": "user", "content": [{"type": "input_file", "data": "AAAA"}]}]),
            json!([{"role": "user", "content": [{"type": "input_file", "mime_type": "a/b"}]}]),
            json!([{"role": "user", "content": [{"type": "nope"}]}]),
        ] {
            let e = sent(input.clone()).unwrap_err();
            assert_eq!(e.status(), 400, "{input}");
            assert!(!e.error.message.contains("secret"));
        }
        for q in [
            json!([{"type": "box", "name": "q"}]),
            json!([{"type": "choice", "name": "q"}]),
            json!([{"type": "score", "name": "q"}]),
            json!([{"type": "choice", "name": "q", "choices": [{"value": "true"}, {"value": true}]}]),
            json!([{"type": "predicate", "name": "q", "instructions": [{"type": "input_image"}]}]),
            json!([]),
        ] {
            assert!(
                to_gemini_request(&req(json!("s"), q.clone())).is_err(),
                "{q}"
            );
        }
    }
}
