//! Native decisions on the OpenAI-compatible family (Bifrost
//! `core/providers/{vllm,sgl,ollama,openrouter,perplexity,baseten,openai}/decision.go`).
//!
//! All but OpenAI speak TypeSafe's System One body on their own path:
//!
//! | host | path | adaptation |
//! |---|---|---|
//! | vllm | `/v1/systemone` | inline images → top-level `images`; undescribed score levels get their label |
//! | sgl | `/v1/systemone` | inline images → top-level `images` |
//! | ollama | `/v1/systemone` | images (raw base64) and `keep_alive` lifted from extensions |
//! | openrouter | `/alpha/decisions` | images as `image_url` state items; `user` = safety identifier; billed cost |
//! | perplexity | `/v1/decisions` | images as `image_url` state items; id from `x-request-id` |
//! | baseten | `/v1/systemone` | messages wrapped as `{"messages": [...]}` with text / image_url parts |
//! | openai | `/v1/decisions` | OpenAI's Decisions API (neutral shape with text-only questions) |

use ogr_core::Key;
use ogr_schemas::decision::{
    self, DecisionAnswer, DecisionInput, DecisionInputContent, DecisionInputMessage,
    DecisionRequest, DecisionResponse, DecisionText, DecisionType, item_type, part_type,
};
use ogr_schemas::{OgrError, Usage};
use serde_json::{Map, Value, json};

use crate::common::{HttpClient, parse_error};
use crate::typesafe::{self, handle_systemone, post_decision};

/// Which native decision endpoint an OpenAI-compatible provider serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionHost {
    None,
    Vllm,
    Sgl,
    Ollama,
    OpenRouter,
    Perplexity,
    Baseten,
    OpenAi,
}

/// System One model families in Ollama's library.
const OLLAMA_DECISION_PREFIXES: &[&str] = &["nimble", "tev1", "clef", "laya", "ngila"];

impl DecisionHost {
    /// Whether the model is served natively (Bifrost's name rules; vLLM and
    /// SGLang serve every model natively).
    pub fn native(self, model: &str) -> bool {
        let m = model.to_ascii_lowercase();
        match self {
            Self::None => false,
            Self::Vllm | Self::Sgl => true,
            Self::Ollama => OLLAMA_DECISION_PREFIXES.iter().any(|p| m.starts_with(p)),
            Self::OpenRouter => m.ends_with("-decisions"),
            Self::Perplexity => m.starts_with("pplx-decider"),
            Self::Baseten => m.starts_with("decision-models/"),
            Self::OpenAi => m.trim_start_matches("openai/").starts_with("gpt-6-luna"),
        }
    }

    pub fn path(self) -> &'static str {
        match self {
            Self::OpenRouter => "/alpha/decisions",
            Self::Perplexity | Self::OpenAi => "/v1/decisions",
            _ => "/v1/systemone",
        }
    }
}

fn bad(m: impl Into<String>) -> OgrError {
    OgrError::bad_request(m)
}

fn has_image(input: &DecisionInput) -> bool {
    input
        .messages()
        .iter()
        .flat_map(|m| m.content.parts())
        .any(|p| p.kind == part_type::IMAGE)
}

/// Remove inline image parts; return them in order (Bifrost `SplitDecisionImages`).
pub fn split_images(input: &DecisionInput) -> Result<(DecisionInput, Vec<String>), OgrError> {
    if !has_image(input) {
        return Ok((input.clone(), vec![]));
    }
    let mut images = Vec::new();
    let mut messages = Vec::new();
    for m in input.messages() {
        let DecisionInputContent::Parts(parts) = &m.content else {
            messages.push(m.clone());
            continue;
        };
        let mut kept = Vec::new();
        for p in parts {
            if p.kind != part_type::IMAGE {
                kept.push(p.clone());
                continue;
            }
            match p.image_url.as_deref().filter(|u| !u.is_empty()) {
                Some(u) => images.push(u.to_string()),
                None => {
                    return Err(bad(
                        "decision input carries an input_image part without an image_url",
                    ));
                }
            }
        }
        if !kept.is_empty() {
            let mut m = m.clone();
            m.content = DecisionInputContent::Parts(kept);
            messages.push(m);
        }
    }
    Ok((DecisionInput::Messages(messages), images))
}

/// Images as `image_url` items of a plain-string state array (Bifrost
/// `ExtractDecisionImages`). `None` state when there are no images.
pub fn extract_images(input: &DecisionInput) -> Result<(DecisionInput, Option<Value>), OgrError> {
    if !has_image(input) {
        return Ok((input.clone(), None));
    }
    let mut messages = Vec::new();
    let mut items = Vec::new();
    for m in input.messages() {
        let DecisionInputContent::Parts(parts) = &m.content else {
            match &m.content {
                DecisionInputContent::Text(t) => items.push(json!(t)),
                _ if !m.is_message() => {
                    items.push(json!(serde_json::to_string(m).unwrap_or_default()))
                }
                _ => {}
            }
            messages.push(m.clone());
            continue;
        };
        let mut kept = Vec::new();
        for p in parts {
            match p.kind.as_str() {
                part_type::IMAGE => {
                    let Some(u) = p.image_url.as_deref().filter(|u| !u.is_empty()) else {
                        return Err(bad(
                            "decision input carries an input_image part without an image_url",
                        ));
                    };
                    let mut iu = json!({"url": u});
                    if let Some(d) = &p.detail {
                        iu["detail"] = json!(d);
                    }
                    items.push(json!({"type": "image_url", "image_url": iu}));
                    continue;
                }
                part_type::TEXT | part_type::OUTPUT_TEXT => {
                    if let Some(t) = &p.text {
                        items.push(t.value());
                    }
                }
                part_type::REFUSAL => {
                    if let Some(r) = &p.refusal {
                        items.push(json!(r));
                    }
                }
                part_type::JSON => {
                    if let decision::DecisionData::Structured(v) = &p.data {
                        items.push(json!(v.to_string()));
                    }
                }
                _ => {}
            }
            kept.push(p.clone());
        }
        if !kept.is_empty() {
            let mut m = m.clone();
            m.content = DecisionInputContent::Parts(kept);
            messages.push(m);
        }
    }
    Ok((DecisionInput::Messages(messages), Some(Value::Array(items))))
}

/// vLLM rejects a score question whose level descriptions repeat: give a level
/// sent without a description its label, or its index.
fn distinct_score_levels(body: &mut Value, req: &DecisionRequest) {
    let Ok(names) = decision::question_names(&req.questions) else {
        return;
    };
    for (q, name) in req.questions.iter().zip(names) {
        if q.kind != DecisionType::Score {
            continue;
        }
        if let Some(Value::Array(levels)) = body.pointer_mut(&format!("/questions/{name}/criteria"))
        {
            for (j, l) in levels.iter_mut().enumerate() {
                if l.is_null() {
                    *l = match q.levels().get(j) {
                        Some(lv) if !lv.label.is_empty() => json!(lv.label),
                        _ => json!(j.to_string()),
                    };
                }
            }
        }
    }
}

/// Error parser for self-hosted engines: OpenAI-shaped, or a plain string
/// `error` / `detail` / `message`, or a validation `detail` array.
fn parse_engine_error(status: u16, body: &[u8]) -> OgrError {
    let mut e = parse_error(status, body);
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        let plain = ["message", "error", "detail"]
            .iter()
            .find_map(|k| v.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()));
        if let Some(m) = plain {
            e.error.message = m.to_string();
        } else if v.get("detail").is_some_and(Value::is_array) {
            let te = typesafe::parse_typesafe_error(status, body);
            e.error.message = te.error.message;
        }
        if let Some(t) = v.get("error_type").and_then(Value::as_str)
            && e.error
                .kind
                .as_deref()
                .is_none_or(|k| k == "upstream_error")
        {
            e.error.kind = Some(t.into());
        }
    }
    e
}

/// Baseten: wrap messages as `{"messages": [...]}` with text / image_url parts.
fn baseten_input(req: &DecisionRequest) -> Result<DecisionInput, OgrError> {
    if req.input.has_asset_parts() {
        return Err(bad(
            "decision input carries an image sent by reference, which baseten cannot read; send it inline as an input_image with image_url",
        ));
    }
    let DecisionInput::Messages(ms) = &req.input else {
        return Ok(req.input.clone());
    };
    let mut out = Vec::new();
    let mut images = 0;
    for (i, m) in ms.iter().enumerate() {
        if !m.is_message() {
            return Err(bad(format!(
                "decision input item {i} is a {:?}, which baseten cannot read; send only user and assistant messages",
                m.kind.as_deref().unwrap_or_default()
            )));
        }
        let role = if m.role.is_empty() {
            "user"
        } else {
            m.role.as_str()
        };
        if role != "user" && role != "assistant" {
            return Err(bad(format!(
                "decision input message {i} has role {role:?}; baseten accepts user and assistant"
            )));
        }
        let content = match &m.content {
            DecisionInputContent::Text(t) => json!(t),
            DecisionInputContent::None => json!(""),
            DecisionInputContent::Parts(parts) => {
                let mut ps = Vec::new();
                for p in parts {
                    match p.kind.as_str() {
                        part_type::IMAGE => {
                            if role != "user" {
                                return Err(bad(format!(
                                    "decision input message {i} carries an image; baseten accepts images on user messages only"
                                )));
                            }
                            images += 1;
                            ps.push(json!({"type": "image_url", "image_url": {"url": p.image_url.clone().unwrap_or_default()}}));
                        }
                        _ if p.is_textual() => {
                            let t = p
                                .text
                                .as_ref()
                                .map(DecisionText::to_text)
                                .or_else(|| p.refusal.clone())
                                .unwrap_or_default();
                            ps.push(json!({"type": "text", "text": t}));
                        }
                        other => {
                            return Err(bad(format!(
                                "decision input message {i} carries an {other:?} part, which baseten cannot read"
                            )));
                        }
                    }
                }
                Value::Array(ps)
            }
        };
        out.push(json!({"role": role, "content": content}));
    }
    if images > 16 {
        return Err(bad(format!(
            "decision input carries {images} images; baseten accepts at most 16 per request"
        )));
    }
    Ok(DecisionInput::Structured(json!({"messages": out})))
}

/// Ollama reads raw base64: a base64 data URL is sent as its payload.
fn ollama_image(u: String) -> String {
    match u.split_once(";base64,") {
        Some((head, payload)) if head.starts_with("data:") => payload.to_string(),
        _ => u,
    }
}

/// Answer a decision on a TypeSafe-wire host.
pub async fn systemone_decision(
    host: DecisionHost,
    http: &HttpClient,
    url: &str,
    key: Option<&Key>,
    req: &DecisionRequest,
    provider: &str,
) -> Result<DecisionResponse, OgrError> {
    let mut headers = Vec::new();
    if let Some(v) = key.map(|k| k.value.as_str()).filter(|v| !v.is_empty()) {
        headers.push(("authorization".to_string(), format!("Bearer {v}")));
    }
    let mut work = req.clone();
    let mut images: Vec<String> = vec![];
    let mut state_override = None;
    let mut extras = Map::new();
    match host {
        DecisionHost::Vllm | DecisionHost::Sgl => {
            if req.input.has_asset_parts() {
                return Err(bad(
                    "decision input carries an image sent by reference, which this provider cannot read; route the request to a provider that accepts it",
                ));
            }
            if req.input.is_empty() {
                return Err(bad("decision input is required"));
            }
            let (input, imgs) = split_images(&req.input)?;
            work.input = input;
            images = imgs;
        }
        DecisionHost::Ollama => {
            let (input, imgs) = split_images(&req.input)?;
            work.input = input;
            images = imgs.into_iter().map(ollama_image).collect();
            if let Some(k) = work.extra_params.remove("keep_alive") {
                extras.insert("keep_alive".into(), k);
            }
            if let Some(Value::Array(native)) = work.extra_params.remove("images") {
                images.extend(
                    native
                        .into_iter()
                        .filter_map(|v| v.as_str().map(String::from)),
                );
            }
        }
        DecisionHost::OpenRouter | DecisionHost::Perplexity => {
            let (input, state) = extract_images(&req.input)?;
            work.input = input;
            state_override = state;
            if host == DecisionHost::OpenRouter
                && let Some(u) = &req.safety_identifier
            {
                extras.insert("user".into(), json!(u));
            }
        }
        DecisionHost::Baseten => work.input = baseten_input(req)?,
        DecisionHost::None | DecisionHost::OpenAi => unreachable!("not a systemone host"),
    }
    let native = typesafe::to_typesafe_request(&work)?;
    let mut body = serde_json::to_value(&native).map_err(|e| OgrError::internal(e.to_string()))?;
    if let Some(s) = state_override {
        body["state"] = s;
    }
    if host == DecisionHost::Vllm {
        distinct_score_levels(&mut body, req);
    }
    if !images.is_empty() {
        body["images"] = json!(images);
    }
    for (k, v) in extras {
        body[k] = v;
    }
    let parse: fn(u16, &[u8]) -> OgrError = match host {
        DecisionHost::OpenRouter | DecisionHost::Perplexity => typesafe::parse_typesafe_error,
        _ => parse_engine_error,
    };
    if host == DecisionHost::Perplexity || host == DecisionHost::OpenRouter {
        // Need the reply headers / usage.cost: send and convert here.
        let reply = post_decision(http, url, &body, &work.input, &headers, parse).await?;
        let decoded: typesafe::TypesafeDecisionResponse =
            serde_json::from_value(reply.body.clone()).map_err(|e| {
                OgrError::upstream(
                    502,
                    format!("failed to decode decision response: {e}"),
                    Some(reply.body.clone()),
                )
            })?;
        let mut resp = typesafe::to_decision_response(&decoded, req, provider)?;
        if host == DecisionHost::Perplexity
            && let Some(id) = reply
                .headers
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
        {
            resp.id = id.to_string();
        }
        if let (Some(u), Some(cost)) = (
            resp.usage.as_mut(),
            reply
                .body
                .pointer("/usage/cost")
                .and_then(Value::as_f64)
                .filter(|c| *c > 0.0),
        ) {
            u.extra.insert("cost".into(), json!({"total_cost": cost}));
        }
        return Ok(resp);
    }
    handle_systemone(http, url, req, body, &headers, provider, parse, false).await
}

// ======================================================== OpenAI Decisions

/// The body of OpenAI's `POST /v1/decisions`: text where the neutral shape
/// carries structured values, predicate criteria folded into instructions.
pub fn to_openai_request(req: &DecisionRequest) -> Result<Value, OgrError> {
    if req.questions.is_empty() {
        return Err(bad("decision request requires at least one question"));
    }
    if req.input.is_empty() {
        return Err(bad(
            "OpenAI decisions require an input, and this request has none",
        ));
    }
    for m in req.input.messages() {
        for p in m.content.parts() {
            if p.kind.is_empty() {
                return Err(bad(
                    "OpenAI decisions read text, JSON, image, output text, and refusal parts, not \"untyped\"",
                ));
            }
            if !p.is_textual() && p.kind != part_type::IMAGE {
                return Err(bad(format!(
                    "OpenAI decisions read text, JSON, image, output text, and refusal parts, not {:?}",
                    p.kind
                )));
            }
        }
    }
    let input = match &req.input {
        DecisionInput::Structured(v) => json!(v.to_string()),
        DecisionInput::Messages(ms) => Value::Array(
            ms.iter()
                .map(|m| {
                    let mut m: DecisionInputMessage = m.clone();
                    if m.kind.as_deref().is_none_or(|k| k == item_type::MESSAGE) {
                        m.id = None;
                        m.status = None;
                    }
                    if let DecisionInputContent::Parts(ps) = &mut m.content {
                        for p in ps {
                            if let Some(DecisionText::Structured(v)) = &p.text {
                                p.text = Some(DecisionText::Text(v.to_string()));
                            }
                        }
                    }
                    serde_json::to_value(m).unwrap_or_default()
                })
                .collect(),
        ),
        other => other.to_value(),
    };
    let mut questions = Vec::new();
    for (i, q) in req.questions.iter().enumerate() {
        if matches!(
            q.kind,
            DecisionType::Refusal | DecisionType::Box | DecisionType::Span
        ) {
            return Err(bad(format!(
                "question {i} has unsupported type {:?}; expected predicate, choice, or score",
                q.kind.as_str()
            )));
        }
        let criteria = crate_criteria_text(q);
        let instructions = match &q.instructions {
            Some(DecisionText::Structured(Value::Array(parts)))
                if !parts.is_empty()
                    && parts.iter().all(|p| {
                        matches!(
                            p.get("type").and_then(Value::as_str),
                            Some(part_type::TEXT | part_type::IMAGE | part_type::JSON)
                        )
                    }) =>
            {
                let mut parts = parts.clone();
                if !criteria.trim().is_empty() {
                    parts.push(json!({"type": "input_text", "text": criteria.trim()}));
                }
                Value::Array(parts)
            }
            other => json!(
                format!("{}{criteria}", decision::text_of(other))
                    .trim()
                    .to_string()
            ),
        };
        let mut oq = json!({"type": q.kind.as_str(), "instructions": instructions});
        if let Some(n) = &q.name {
            oq["name"] = json!(n);
        }
        let text = |t: &Option<DecisionText>| t.as_ref().map(DecisionText::to_text);
        match q.kind {
            DecisionType::Choice => {
                if q.choices().is_empty() {
                    return Err(bad(format!("choice question {i} requires choices")));
                }
                let mut cs = Vec::new();
                for (j, c) in q.choices().iter().enumerate() {
                    c.key()
                        .map_err(|e| bad(format!("choice {j} of question {i}: {e}")))?;
                    let mut o = json!({"value": c.value});
                    if let Some(d) = text(&c.description) {
                        o["description"] = json!(d);
                    }
                    cs.push(o);
                }
                oq["choices"] = Value::Array(cs);
            }
            DecisionType::Score => {
                if q.levels().is_empty() {
                    return Err(bad(format!("score question {i} requires levels")));
                }
                oq["levels"] = Value::Array(
                    q.levels()
                        .iter()
                        .enumerate()
                        .map(|(j, l)| {
                            let label = if l.label.is_empty() {
                                j.to_string()
                            } else {
                                l.label.clone()
                            };
                            let mut o = json!({"label": label});
                            if let Some(d) = text(&l.description) {
                                o["description"] = json!(d);
                            }
                            o
                        })
                        .collect(),
                );
            }
            _ => {}
        }
        questions.push(oq);
    }
    let mut body = json!({"model": req.model, "input": input, "questions": questions});
    if let Some(s) = &req.safety_identifier {
        body["safety_identifier"] = json!(s);
    }
    if let Some(k) = &req.prompt_cache_key {
        body["prompt_cache_key"] = json!(k);
    }
    if let Some(o) = &req.prompt_cache_options {
        body["prompt_cache_options"] = o.clone();
    }
    for (k, v) in &req.extra_params {
        body[k] = v.clone();
    }
    Ok(body)
}

fn crate_criteria_text(q: &decision::DecisionQuestion) -> String {
    ogr_core::decision_emulation::criteria_text(q)
}

/// OpenAI answers the questions in order.
pub fn from_openai_response(
    v: &Value,
    req: &DecisionRequest,
) -> Result<DecisionResponse, OgrError> {
    let fail = |m: String| OgrError::upstream(502, m, Some(v.clone()));
    let raw = v
        .get("answers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if raw.len() != req.questions.len() {
        return Err(fail(format!(
            "OpenAI returned {} decision answers for {} questions",
            raw.len(),
            req.questions.len()
        )));
    }
    let mut answers = Vec::new();
    for (i, (a, q)) in raw.into_iter().zip(&req.questions).enumerate() {
        let mut a: DecisionAnswer = serde_json::from_value(a)
            .map_err(|e| fail(format!("OpenAI decision answer {i}: {e}")))?;
        if let (Some(an), Some(qn)) = (&a.name, &q.name)
            && an != qn
        {
            return Err(fail(format!(
                "OpenAI decision answer {i} is named {an:?}; expected {qn:?}"
            )));
        }
        if a.kind != DecisionType::Refusal && a.kind != q.kind {
            return Err(fail(format!(
                "OpenAI answered decision question {i} as {:?}; expected {:?}",
                a.kind.as_str(),
                q.kind.as_str()
            )));
        }
        if a.name.is_none() {
            a.name = q.name.clone();
        }
        if a.kind == DecisionType::Score && a.legend.is_empty() {
            a.legend = decision::score_legend(q);
        }
        answers.push(a);
    }
    let usage = v.get("usage").map(|u| {
        let n = |k: &str, alt: &str| {
            u.get(k)
                .or_else(|| u.get(alt))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        let p = n("input_tokens", "prompt_tokens");
        let c = n("output_tokens", "completion_tokens");
        Usage {
            prompt_tokens: p,
            completion_tokens: c,
            total_tokens: u
                .get("total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(p + c),
            extra: Map::new(),
        }
    });
    Ok(DecisionResponse {
        model: v
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&req.model)
            .to_string(),
        answers,
        usage,
        ..Default::default()
    })
}

/// Answer a decision on OpenAI's Decisions API.
pub async fn openai_decision(
    http: &HttpClient,
    url: &str,
    auth: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    req: &DecisionRequest,
) -> Result<DecisionResponse, OgrError> {
    let body = to_openai_request(req)?;
    let v = http.send_json(|c| auth(c.post(url)).json(&body)).await?;
    from_openai_response(&v, req)
}

#[cfg(test)]
#[path = "decision_hosts_tests.rs"]
mod tests;
