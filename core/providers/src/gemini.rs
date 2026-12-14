//! Google Gemini (Generative Language API): provider plus converters in both
//! directions (canonical chat ⇄ generateContent), used by the provider and by
//! the `/genai` drop-in integration.

use std::collections::{HashMap, VecDeque};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::StreamExt;
use ogr_core::provider::ChunkStream;
use ogr_core::{Context, Key, Provider, ProviderConfig};
use ogr_schemas::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, Choice, ChunkChoice, ContentPart,
    DecisionRequest, DecisionResponse, Delta, EmbeddingRequest, EmbeddingResponse, FunctionCall,
    FunctionDef, MessageContent, ModelList, OgrError, Role, Tool, ToolCall, Usage,
};
use serde_json::{Map, Value, json};

use crate::anthropic::parse_data_url;
use crate::common::{
    HttpClient, THOUGHT_SIGNATURE_SEPARATOR, budget_from_effort, gen_id, now_secs, parse_args,
};
use crate::gemini_decision;

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_MAX_OUTPUT: u64 = 8192;
const MIN_THINKING_BUDGET: u64 = 128;

// ====================================================================== provider

pub struct GeminiProvider {
    name: String,
    base_url: String,
    http: HttpClient,
    keyless: bool,
}

impl GeminiProvider {
    pub fn new(name: &str, config: &ProviderConfig) -> Result<Self, String> {
        Ok(Self {
            name: name.to_string(),
            base_url: config
                .network_config
                .base_url
                .clone()
                .filter(|b| !b.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_BASE_URL.into())
                .trim_end_matches('/')
                .to_string(),
            http: HttpClient::new(config)?,
            keyless: config
                .custom_provider_config
                .as_ref()
                .is_some_and(|c| c.is_key_less),
        })
    }

    fn auth(&self, rb: reqwest::RequestBuilder, key: Option<&Key>) -> reqwest::RequestBuilder {
        match key.filter(|k| !k.value.is_empty()) {
            Some(k) => rb.header("x-goog-api-key", &k.value),
            None => rb,
        }
    }

    fn require_key(&self, key: Option<&Key>) -> Result<(), OgrError> {
        if self.keyless || key.is_some_and(|k| !k.value.is_empty()) {
            Ok(())
        } else {
            Err(OgrError::unauthorized(format!(
                "no API key configured for provider {}",
                self.name
            )))
        }
    }

    fn model_url(&self, model: &str, method: &str) -> String {
        let m = model.strip_prefix("models/").unwrap_or(model);
        format!("{}/models/{m}:{method}", self.base_url)
    }
}

#[async_trait]
impl Provider for GeminiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn requires_key(&self) -> bool {
        !self.keyless
    }

    fn decision_native(&self, model: &str) -> bool {
        gemini_decision::is_decision_model(model)
    }

    async fn decision(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &DecisionRequest,
    ) -> Result<DecisionResponse, OgrError> {
        if !gemini_decision::is_decision_model(&req.model) {
            return Err(ogr_core::provider::unsupported_decision(&self.name));
        }
        self.require_key(key)?;
        let body = gemini_decision::to_gemini_request(req)?;
        let url = format!("{}/decisions", self.base_url);
        let v = self
            .http
            .send_json(|c| self.auth(c.post(&url), key).json(&body))
            .await?;
        gemini_decision::from_gemini_response(&v, req)
    }

    async fn chat(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        self.require_key(key)?;
        let body = to_gemini_request(req);
        let url = self.model_url(&req.model, "generateContent");
        let v = self
            .http
            .send_json(|c| self.auth(c.post(&url), key).json(&body))
            .await?;
        Ok(from_gemini_response(&v, &req.model))
    }

    async fn chat_stream(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChunkStream, OgrError> {
        self.require_key(key)?;
        let body = to_gemini_request(req);
        let url = format!(
            "{}?alt=sse",
            self.model_url(&req.model, "streamGenerateContent")
        );
        let mut events = self
            .http
            .send_sse(|c| self.auth(c.post(&url), key).json(&body))
            .await?;
        let model = req.model.clone();
        Ok(async_stream::stream! {
            let mut dec = GeminiStreamDecoder::new(&model);
            while let Some(ev) = events.next().await {
                let ev = match ev {
                    Ok(ev) => ev,
                    Err(e) => { yield Err(e); return; }
                };
                let v: Value = match serde_json::from_str(&ev.data) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if v.get("error").is_some() {
                    let status = v.pointer("/error/code").and_then(Value::as_u64).unwrap_or(500) as u16;
                    yield Err(crate::common::parse_error(status, ev.data.as_bytes()));
                    return;
                }
                for c in dec.decode(&v) {
                    yield Ok(c);
                }
            }
        }
        .boxed())
    }

    async fn embedding(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &EmbeddingRequest,
    ) -> Result<EmbeddingResponse, OgrError> {
        self.require_key(key)?;
        let model = req.model.strip_prefix("models/").unwrap_or(&req.model);
        let inputs: Vec<String> = match &req.input {
            Value::String(s) => vec![s.clone()],
            Value::Array(a) => a
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect(),
            _ => vec![],
        };
        if inputs.is_empty() {
            return Err(OgrError::bad_request(
                "gemini embeddings require string input(s)",
            ));
        }
        let mut requests = Vec::new();
        for text in &inputs {
            let mut r =
                json!({"model": format!("models/{model}"), "content": {"parts": [{"text": text}]}});
            if let Some(d) = req.extra.get("dimensions") {
                r["outputDimensionality"] = d.clone();
            }
            requests.push(r);
        }
        let url = self.model_url(model, "batchEmbedContents");
        let body = json!({ "requests": requests });
        let v = self
            .http
            .send_json(|c| self.auth(c.post(&url), key).json(&body))
            .await?;
        let data = v
            .get("embeddings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, e)| json!({"object":"embedding","index": i, "embedding": e.get("values").cloned().unwrap_or(json!([]))}))
            .collect();
        Ok(EmbeddingResponse {
            object: "list".into(),
            data,
            model: model.to_string(),
            usage: None,
            extra: Map::new(),
        })
    }

    async fn list_models(&self, _ctx: &Context, key: Option<&Key>) -> Result<ModelList, OgrError> {
        if !self.keyless && key.is_none_or(|k| k.value.is_empty()) {
            return Ok(ModelList::default());
        }
        let url = format!("{}/models?pageSize=1000", self.base_url);
        let v = self.http.send_json(|c| self.auth(c.get(&url), key)).await?;
        let data = v
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| {
                let name = m.get("name")?.as_str()?;
                let mut extra = Map::new();
                for k in ["displayName", "inputTokenLimit", "outputTokenLimit"] {
                    if let Some(x) = m.get(k) {
                        extra.insert(k.into(), x.clone());
                    }
                }
                Some(ogr_schemas::Model {
                    id: name.strip_prefix("models/").unwrap_or(name).to_string(),
                    object: "model".into(),
                    created: 0,
                    owned_by: "google".into(),
                    extra,
                })
            })
            .collect();
        Ok(ModelList {
            object: "list".into(),
            data,
        })
    }
}

// ============================================================ helpers

/// Split a tool-call id into `(base_id, thought_signature_base64)`.
pub fn split_call_id(id: &str) -> (String, Option<String>) {
    match id.split_once(THOUGHT_SIGNATURE_SEPARATOR) {
        Some((base, sig)) => {
            let std = URL_SAFE_NO_PAD
                .decode(sig)
                .map(|b| base64::engine::general_purpose::STANDARD.encode(b))
                .ok();
            (base.to_string(), std)
        }
        None => (id.to_string(), None),
    }
}

/// Embed a (standard-base64) thought signature into a tool-call id.
pub fn join_call_id(id: &str, signature: Option<&str>) -> String {
    match signature.and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok()) {
        Some(bytes) if !id.contains(THOUGHT_SIGNATURE_SEPARATOR) => {
            format!(
                "{id}{THOUGHT_SIGNATURE_SEPARATOR}{}",
                URL_SAFE_NO_PAD.encode(bytes)
            )
        }
        _ => id.to_string(),
    }
}

fn get<'a>(o: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    o.get(camel).or_else(|| o.get(snake))
}

fn part_from_content_part(p: &ContentPart) -> Option<Value> {
    match p.kind.as_str() {
        "text" | "input_text" | "output_text" => p.text.as_ref().map(|t| json!({"text": t})),
        "image_url" => {
            let url = p
                .extra
                .get("image_url")
                .and_then(|u| u.get("url").or(Some(u)))
                .and_then(Value::as_str)?;
            Some(match parse_data_url(url) {
                Some((mime, data)) => json!({"inlineData": {"mimeType": mime, "data": data}}),
                None => json!({"fileData": {"mimeType": guess_mime(url), "fileUri": url}}),
            })
        }
        _ => None,
    }
}

fn guess_mime(url: &str) -> &'static str {
    let l = url.to_ascii_lowercase();
    if l.ends_with(".png") {
        "image/png"
    } else if l.ends_with(".gif") {
        "image/gif"
    } else if l.ends_with(".webp") {
        "image/webp"
    } else if l.ends_with(".pdf") {
        "application/pdf"
    } else {
        "image/jpeg"
    }
}

fn content_parts(c: Option<&MessageContent>) -> Vec<Value> {
    match c {
        None => vec![],
        Some(MessageContent::Text(s)) if s.is_empty() => vec![],
        Some(MessageContent::Text(s)) => vec![json!({"text": s})],
        Some(MessageContent::Parts(ps)) => ps.iter().filter_map(part_from_content_part).collect(),
    }
}

/// Gemini rejects some JSON-schema keywords even in `parametersJsonSchema`;
/// strip the ones commonly emitted by SDKs.
fn clean_schema(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .filter(|(k, _)| k.as_str() != "$schema")
                .map(|(k, x)| (k.clone(), clean_schema(x)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(clean_schema).collect()),
        other => other.clone(),
    }
}

fn finish_from_gemini(r: &str) -> &'static str {
    match r {
        "MAX_TOKENS" => "length",
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY" => {
            "content_filter"
        }
        _ => "stop",
    }
}

fn finish_to_gemini(f: &str) -> &'static str {
    match f {
        "length" => "MAX_TOKENS",
        "content_filter" => "SAFETY",
        _ => "STOP",
    }
}

fn usage_from_gemini(u: &Value) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let prompt = n("promptTokenCount");
    let thoughts = n("thoughtsTokenCount");
    let completion = n("candidatesTokenCount") + thoughts;
    let total = u
        .get("totalTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(prompt + completion);
    let mut extra = Map::new();
    extra.insert(
        "prompt_tokens_details".into(),
        json!({"cached_tokens": n("cachedContentTokenCount")}),
    );
    extra.insert(
        "completion_tokens_details".into(),
        json!({"reasoning_tokens": thoughts}),
    );
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        extra,
    }
}

fn usage_to_gemini(u: &Usage) -> Value {
    let reasoning = u
        .extra
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = u
        .extra
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut v = json!({
        "promptTokenCount": u.prompt_tokens,
        "candidatesTokenCount": u.completion_tokens.saturating_sub(reasoning),
        "totalTokenCount": u.total_tokens,
    });
    if reasoning > 0 {
        v["thoughtsTokenCount"] = json!(reasoning);
    }
    if cached > 0 {
        v["cachedContentTokenCount"] = json!(cached);
    }
    v
}

// ================================================= canonical → Gemini request

pub fn to_gemini_request(req: &ChatRequest) -> Value {
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();

    let push = |contents: &mut Vec<Value>, role: &str, parts: Vec<Value>| {
        if parts.is_empty() {
            return;
        }
        if let Some(last) = contents.last_mut()
            && last["role"] == role
            && let Some(arr) = last["parts"].as_array_mut()
        {
            arr.extend(parts);
            return;
        }
        contents.push(json!({"role": role, "parts": parts}));
    };

    for m in &req.messages {
        match m.role {
            Role::System | Role::Developer => {
                system_parts.extend(content_parts(m.content.as_ref()))
            }
            Role::User => push(&mut contents, "user", content_parts(m.content.as_ref())),
            Role::Assistant => {
                let mut parts = Vec::new();
                if let Some(r) = m
                    .extra
                    .get("reasoning")
                    .and_then(Value::as_str)
                    .filter(|r| !r.is_empty())
                {
                    parts.push(json!({"text": r, "thought": true}));
                }
                parts.extend(content_parts(m.content.as_ref()));
                for tc in m.tool_calls.iter().flatten() {
                    let name = tc.function.name.clone().unwrap_or_default();
                    let raw_id = tc.id.clone().unwrap_or_else(|| name.clone());
                    let (base, sig) = split_call_id(&raw_id);
                    call_names.insert(raw_id.clone(), name.clone());
                    call_names.insert(base.clone(), name.clone());
                    let mut args = parse_args(tc.function.arguments.as_deref());
                    if !args.is_object() {
                        args = json!({"input": args});
                    }
                    let mut fc = json!({"name": name, "args": args});
                    if base != name && !base.is_empty() {
                        fc["id"] = Value::String(base);
                    }
                    let mut part = json!({"functionCall": fc});
                    if let Some(s) = sig {
                        part["thoughtSignature"] = Value::String(s);
                    }
                    parts.push(part);
                }
                push(&mut contents, "model", parts);
            }
            Role::Tool | Role::Function => {
                let id = m.tool_call_id.clone().unwrap_or_default();
                let (base, _) = split_call_id(&id);
                let name = call_names
                    .get(&id)
                    .or_else(|| call_names.get(&base))
                    .cloned()
                    .or_else(|| m.name.clone())
                    .unwrap_or_else(|| base.clone());
                let text = m.text_content();
                let response = match serde_json::from_str::<Value>(&text) {
                    Ok(Value::Object(o)) => Value::Object(o),
                    _ => json!({"content": text}),
                };
                let mut fr = json!({"name": name, "response": response});
                if !base.is_empty() && base != name {
                    fr["id"] = Value::String(base);
                }
                push(&mut contents, "user", vec![json!({"functionResponse": fr})]);
            }
        }
    }

    let x = &req.extra;
    let mut body = Map::new();
    body.insert("contents".into(), Value::Array(contents));
    if !system_parts.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts": system_parts}));
    }

    let mut gc = Map::new();
    let max_out = x
        .get("max_completion_tokens")
        .or_else(|| x.get("max_tokens"))
        .and_then(Value::as_u64);
    if let Some(m) = max_out {
        gc.insert("maxOutputTokens".into(), json!(m));
    }
    for (from, to) in [
        ("temperature", "temperature"),
        ("top_p", "topP"),
        ("top_k", "topK"),
        ("presence_penalty", "presencePenalty"),
        ("frequency_penalty", "frequencyPenalty"),
        ("seed", "seed"),
        ("n", "candidateCount"),
    ] {
        if let Some(v) = x.get(from).filter(|v| !v.is_null()) {
            gc.insert(to.into(), v.clone());
        }
    }
    match x.get("stop") {
        Some(Value::String(s)) => {
            gc.insert("stopSequences".into(), json!([s]));
        }
        Some(Value::Array(a)) if !a.is_empty() => {
            gc.insert("stopSequences".into(), Value::Array(a.clone()));
        }
        _ => {}
    }
    if let Some(rf) = x.get("response_format") {
        match rf.get("type").and_then(Value::as_str) {
            Some("json_object") => {
                gc.insert("responseMimeType".into(), json!("application/json"));
            }
            Some("json_schema") => {
                gc.insert("responseMimeType".into(), json!("application/json"));
                if let Some(s) = rf.pointer("/json_schema/schema") {
                    gc.insert("responseJsonSchema".into(), clean_schema(s));
                }
            }
            _ => {}
        }
    }
    let effort = x
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .or_else(|| {
            x.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
        });
    let budget = x
        .get("reasoning_max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            x.get("reasoning")
                .and_then(|r| r.get("max_tokens"))
                .and_then(Value::as_u64)
        });
    match (budget, effort) {
        (Some(b), _) => {
            gc.insert(
                "thinkingConfig".into(),
                json!({"thinkingBudget": b, "includeThoughts": b > 0}),
            );
        }
        (None, Some("none")) => {
            gc.insert("thinkingConfig".into(), json!({"thinkingBudget": 0}));
        }
        (None, Some(e)) => {
            let b = budget_from_effort(
                e,
                MIN_THINKING_BUDGET,
                max_out.unwrap_or(DEFAULT_MAX_OUTPUT),
            )
            .unwrap_or(0);
            gc.insert(
                "thinkingConfig".into(),
                json!({"thinkingBudget": b, "includeThoughts": true}),
            );
        }
        _ => {}
    }
    if !gc.is_empty() {
        body.insert("generationConfig".into(), Value::Object(gc));
    }

    if let Some(tools) = &req.tools {
        let decls: Vec<Value> = tools
            .iter()
            .filter(|t| t.kind == "function")
            .filter_map(|t| t.function.as_ref())
            .map(|f| {
                let mut d = json!({"name": f.name});
                if let Some(desc) = &f.description {
                    d["description"] = Value::String(desc.clone());
                }
                if let Some(p) = &f.parameters {
                    let mut p = p.clone();
                    ogr_schemas::toolschema::flatten_root_composition(&mut p);
                    d["parametersJsonSchema"] = clean_schema(&p);
                }
                d
            })
            .collect();
        let mut ts = Vec::new();
        if !decls.is_empty() {
            ts.push(json!({"functionDeclarations": decls}));
        }
        // Native Gemini tools (googleSearch, codeExecution, …) pass through.
        for t in tools.iter().filter(|t| t.kind.starts_with("gemini:")) {
            ts.push(
                json!({ t.kind.trim_start_matches("gemini:"): Value::Object(t.extra.clone()) }),
            );
        }
        if !ts.is_empty() {
            body.insert("tools".into(), Value::Array(ts));
        }
    }
    let fcc = match x.get("tool_choice") {
        Some(Value::String(s)) => match s.as_str() {
            "none" => Some(json!({"mode":"NONE"})),
            "required" => Some(json!({"mode":"ANY"})),
            "auto" => Some(json!({"mode":"AUTO"})),
            _ => None,
        },
        Some(Value::Object(o)) => o
            .get("function")
            .and_then(|f| f.get("name"))
            .map(|n| json!({"mode":"ANY","allowedFunctionNames":[n]})),
        _ => None,
    };
    if let Some(f) = fcc
        && body.contains_key("tools")
    {
        body.insert("toolConfig".into(), json!({"functionCallingConfig": f}));
    }
    for k in ["safetySettings", "cachedContent", "labels"] {
        if let Some(v) = x.get(k) {
            body.insert(k.into(), v.clone());
        }
    }
    Value::Object(body)
}

// ================================================ Gemini response → canonical

struct DecodedParts {
    text: String,
    reasoning: String,
    details: Vec<Value>,
    calls: Vec<ToolCall>,
}

fn decode_parts(parts: &[Value], next_tool: &mut u32) -> DecodedParts {
    let mut out = DecodedParts {
        text: String::new(),
        reasoning: String::new(),
        details: Vec::new(),
        calls: Vec::new(),
    };
    for p in parts {
        let sig = p.get("thoughtSignature").and_then(Value::as_str);
        if let Some(fc) = p.get("functionCall") {
            let name = fc.get("name").and_then(Value::as_str).unwrap_or_default();
            let id = fc
                .get("id")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| gen_id("call_"));
            out.calls.push(ToolCall {
                index: Some(*next_tool),
                id: Some(join_call_id(&id, sig)),
                kind: Some("function".into()),
                function: FunctionCall {
                    name: Some(name.into()),
                    arguments: Some(
                        fc.get("args")
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                            .to_string(),
                    ),
                },
            });
            *next_tool += 1;
            continue;
        }
        if let Some(t) = p.get("text").and_then(Value::as_str) {
            if p.get("thought").and_then(Value::as_bool) == Some(true) {
                out.reasoning.push_str(t);
                out.details
                    .push(json!({"type":"reasoning.text","text": t, "signature": sig}));
            } else {
                out.text.push_str(t);
                if let Some(s) = sig {
                    out.details
                        .push(json!({"type":"reasoning.encrypted","signature": s}));
                }
            }
        }
    }
    out
}

pub fn from_gemini_response(v: &Value, model: &str) -> ChatResponse {
    let mut choices = Vec::new();
    for (i, cand) in v
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let parts = cand
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut next = 0;
        let d = decode_parts(&parts, &mut next);
        let mut msg = ChatMessage {
            role: Role::Assistant,
            content: Some(MessageContent::Text(d.text)),
            ..Default::default()
        };
        if !d.calls.is_empty() {
            msg.tool_calls = Some(
                d.calls
                    .into_iter()
                    .map(|mut c| {
                        c.index = None;
                        c
                    })
                    .collect(),
            );
        }
        if !d.reasoning.is_empty() || !d.details.is_empty() {
            msg.extra
                .insert("reasoning".into(), Value::String(d.reasoning));
            msg.extra
                .insert("reasoning_details".into(), Value::Array(d.details));
        }
        let mut finish = cand
            .get("finishReason")
            .and_then(Value::as_str)
            .map(|r| finish_from_gemini(r).to_string());
        if msg.tool_calls.is_some() && finish.as_deref() == Some("stop") {
            finish = Some("tool_calls".into());
        }
        choices.push(Choice {
            index: cand
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(i as u64) as u32,
            message: msg,
            finish_reason: finish,
            extra: Map::new(),
        });
    }
    ChatResponse {
        id: v
            .get("responseId")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| gen_id("chatcmpl-")),
        object: "chat.completion".into(),
        created: now_secs(),
        model: v
            .get("modelVersion")
            .and_then(Value::as_str)
            .unwrap_or(model)
            .to_string(),
        choices,
        usage: v.get("usageMetadata").map(usage_from_gemini),
        extra: Map::new(),
    }
}

/// Translates streamed GenerateContentResponse events into canonical chunks.
pub struct GeminiStreamDecoder {
    id: String,
    model: String,
    created: u64,
    next_tool: u32,
    saw_tool: bool,
    started: bool,
}

impl GeminiStreamDecoder {
    pub fn new(model: &str) -> Self {
        Self {
            id: gen_id("chatcmpl-"),
            model: model.to_string(),
            created: now_secs(),
            next_tool: 0,
            saw_tool: false,
            started: false,
        }
    }

    pub fn decode(&mut self, v: &Value) -> Vec<ChatChunk> {
        if let Some(id) = v.get("responseId").and_then(Value::as_str) {
            self.id = id.to_string();
        }
        if let Some(m) = v.get("modelVersion").and_then(Value::as_str) {
            self.model = m.to_string();
        }
        let mut chunk = ChatChunk {
            id: self.id.clone(),
            object: "chat.completion.chunk".into(),
            created: self.created,
            model: self.model.clone(),
            ..Default::default()
        };
        let mut any_finish = false;
        for cand in v
            .get("candidates")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let parts = cand
                .pointer("/content/parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let d = decode_parts(&parts, &mut self.next_tool);
            let mut delta = Delta::default();
            if !self.started {
                delta.role = Some(Role::Assistant);
                self.started = true;
            }
            if !d.text.is_empty() {
                delta.content = Some(d.text);
            }
            if !d.reasoning.is_empty() {
                delta
                    .extra
                    .insert("reasoning".into(), Value::String(d.reasoning));
            }
            if !d.details.is_empty() {
                delta
                    .extra
                    .insert("reasoning_details".into(), Value::Array(d.details));
            }
            if !d.calls.is_empty() {
                self.saw_tool = true;
                delta.tool_calls = Some(d.calls);
            }
            let mut finish = cand
                .get("finishReason")
                .and_then(Value::as_str)
                .map(|r| finish_from_gemini(r).to_string());
            if self.saw_tool && finish.as_deref() == Some("stop") {
                finish = Some("tool_calls".into());
            }
            any_finish |= finish.is_some();
            chunk.choices.push(ChunkChoice {
                index: cand.get("index").and_then(Value::as_u64).unwrap_or(0) as u32,
                delta,
                finish_reason: finish,
                extra: Map::new(),
            });
        }
        if any_finish && let Some(u) = v.get("usageMetadata") {
            chunk.usage = Some(usage_from_gemini(u));
        }
        if chunk.choices.is_empty() && chunk.usage.is_none() {
            return vec![];
        }
        vec![chunk]
    }
}

// ================================================= Gemini request → canonical

fn lower_schema_types(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| {
                    let x = if k == "type" {
                        match x {
                            Value::String(s) => Value::String(s.to_ascii_lowercase()),
                            other => other.clone(),
                        }
                    } else {
                        lower_schema_types(x)
                    };
                    (k.clone(), x)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(lower_schema_types).collect()),
        other => other.clone(),
    }
}

fn gemini_part_to_content_part(p: &Value) -> Option<ContentPart> {
    if let Some(t) = p.get("text").and_then(Value::as_str) {
        return Some(ContentPart {
            kind: "text".into(),
            text: Some(t.into()),
            extra: Map::new(),
        });
    }
    let url = if let Some(d) = get(p, "inlineData", "inline_data") {
        format!(
            "data:{};base64,{}",
            get(d, "mimeType", "mime_type")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream"),
            d.get("data").and_then(Value::as_str).unwrap_or_default()
        )
    } else {
        let f = get(p, "fileData", "file_data")?;
        get(f, "fileUri", "file_uri")?.as_str()?.to_string()
    };
    let mut extra = Map::new();
    extra.insert("image_url".into(), json!({"url": url}));
    Some(ContentPart {
        kind: "image_url".into(),
        text: None,
        extra,
    })
}

/// Gemini generateContent body (drop-in) → canonical chat request.
pub fn from_gemini_request(model: &str, v: &Value) -> Result<ChatRequest, OgrError> {
    if !v.is_object() {
        return Err(OgrError::bad_request("request body must be a JSON object"));
    }
    let mut messages = Vec::new();
    if let Some(si) = get(v, "systemInstruction", "system_instruction") {
        let text = match si {
            Value::String(s) => s.clone(),
            other => other
                .get("parts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        };
        if !text.is_empty() {
            messages.push(ChatMessage::text(Role::System, text));
        }
    }

    // Function calls without ids get synthetic ids; responses are matched by name in order.
    let mut pending: HashMap<String, VecDeque<String>> = HashMap::new();
    let contents = match v.get("contents") {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::String(s)) => vec![json!({"role":"user","parts":[{"text": s}]})],
        Some(o @ Value::Object(_)) => vec![o.clone()],
        _ => return Err(OgrError::bad_request("contents is required")),
    };
    for c in &contents {
        let role = c.get("role").and_then(Value::as_str).unwrap_or("user");
        let parts = c
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if role == "model" {
            let mut next = 0;
            let mut d = decode_parts(&parts, &mut next);
            for call in &mut d.calls {
                call.index = None;
                let name = call.function.name.clone().unwrap_or_default();
                let id = call.id.clone().unwrap_or_default();
                pending.entry(name).or_default().push_back(id);
            }
            let mut msg = ChatMessage {
                role: Role::Assistant,
                content: (!d.text.is_empty()).then(|| MessageContent::Text(d.text.clone())),
                tool_calls: (!d.calls.is_empty()).then(|| d.calls.clone()),
                ..Default::default()
            };
            if !d.reasoning.is_empty() {
                msg.extra
                    .insert("reasoning".into(), Value::String(d.reasoning));
            }
            if msg.content.is_none() && msg.tool_calls.is_none() {
                msg.content = Some(MessageContent::Text(String::new()));
            }
            messages.push(msg);
        } else {
            let mut user_parts = Vec::new();
            for p in &parts {
                if let Some(fr) = get(p, "functionResponse", "function_response") {
                    let name = fr.get("name").and_then(Value::as_str).unwrap_or_default();
                    let id = match fr.get("id").and_then(Value::as_str) {
                        Some(id) => {
                            // Prefer the full (signature-carrying) id we issued for this call.
                            let q = pending.entry(name.to_string()).or_default();
                            match q.iter().position(|x| split_call_id(x).0 == id) {
                                Some(i) => q.remove(i).unwrap_or_else(|| id.to_string()),
                                None => id.to_string(),
                            }
                        }
                        None => pending
                            .get_mut(name)
                            .and_then(VecDeque::pop_front)
                            .unwrap_or_else(|| name.to_string()),
                    };
                    let resp = fr.get("response").cloned().unwrap_or(Value::Null);
                    let text = match &resp {
                        Value::String(s) => s.clone(),
                        Value::Object(o)
                            if o.len() == 1 && o.get("content").is_some_and(Value::is_string) =>
                        {
                            o["content"].as_str().unwrap_or_default().to_string()
                        }
                        other => other.to_string(),
                    };
                    messages.push(ChatMessage {
                        role: Role::Tool,
                        content: Some(MessageContent::Text(text)),
                        tool_call_id: Some(id),
                        name: Some(name.to_string()),
                        ..Default::default()
                    });
                } else if let Some(cp) = gemini_part_to_content_part(p) {
                    user_parts.push(cp);
                }
            }
            if !user_parts.is_empty() {
                let content = if user_parts.iter().all(|p| p.kind == "text") {
                    MessageContent::Text(
                        user_parts
                            .iter()
                            .filter_map(|p| p.text.as_deref())
                            .collect::<Vec<_>>()
                            .join(""),
                    )
                } else {
                    MessageContent::Parts(user_parts)
                };
                messages.push(ChatMessage {
                    role: Role::User,
                    content: Some(content),
                    ..Default::default()
                });
            }
        }
    }

    let mut extra = Map::new();
    if let Some(gc) = get(v, "generationConfig", "generation_config") {
        let pairs = [
            ("temperature", "temperature", "temperature"),
            ("topP", "top_p", "top_p"),
            ("topK", "top_k", "top_k"),
            ("maxOutputTokens", "max_output_tokens", "max_tokens"),
            ("presencePenalty", "presence_penalty", "presence_penalty"),
            ("frequencyPenalty", "frequency_penalty", "frequency_penalty"),
            ("seed", "seed", "seed"),
            ("candidateCount", "candidate_count", "n"),
            ("stopSequences", "stop_sequences", "stop"),
        ];
        for (camel, snake, to) in pairs {
            if let Some(x) = get(gc, camel, snake).filter(|x| !x.is_null()) {
                extra.insert(to.into(), x.clone());
            }
        }
        let mime = get(gc, "responseMimeType", "response_mime_type").and_then(Value::as_str);
        let schema = get(gc, "responseJsonSchema", "response_json_schema")
            .or_else(|| get(gc, "responseSchema", "response_schema"));
        if mime == Some("application/json") {
            let rf = match schema {
                Some(s) => {
                    json!({"type":"json_schema","json_schema":{"name":"response","schema": lower_schema_types(s)}})
                }
                None => json!({"type":"json_object"}),
            };
            extra.insert("response_format".into(), rf);
        }
        if let Some(tc) = get(gc, "thinkingConfig", "thinking_config") {
            let max = extra
                .get("max_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_MAX_OUTPUT);
            if let Some(b) = get(tc, "thinkingBudget", "thinking_budget").and_then(Value::as_i64) {
                if b > 0 {
                    extra.insert(
                        "reasoning_effort".into(),
                        json!(crate::anthropic::effort_from_budget(
                            b as u64,
                            max.max(b as u64 + 1)
                        )),
                    );
                    extra.insert("reasoning_max_tokens".into(), json!(b));
                } else if b == 0 {
                    extra.insert("reasoning_max_tokens".into(), json!(0));
                }
            } else if let Some(l) =
                get(tc, "thinkingLevel", "thinking_level").and_then(Value::as_str)
            {
                extra.insert("reasoning_effort".into(), json!(l.to_ascii_lowercase()));
            }
        }
    }
    for (camel, snake) in [
        ("safetySettings", "safety_settings"),
        ("cachedContent", "cached_content"),
    ] {
        if let Some(x) = get(v, camel, snake) {
            extra.insert(camel.into(), x.clone());
        }
    }

    let mut tools = Vec::new();
    for t in v
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(o) = t.as_object() else { continue };
        for (k, x) in o {
            if k == "functionDeclarations" || k == "function_declarations" {
                for d in x.as_array().into_iter().flatten() {
                    let params = get(d, "parametersJsonSchema", "parameters_json_schema")
                        .cloned()
                        .or_else(|| d.get("parameters").map(lower_schema_types));
                    tools.push(Tool {
                        kind: "function".into(),
                        function: Some(FunctionDef {
                            name: d
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .into(),
                            description: d
                                .get("description")
                                .and_then(Value::as_str)
                                .map(String::from),
                            parameters: params,
                            extra: Map::new(),
                        }),
                        extra: Map::new(),
                    });
                }
            } else {
                tools.push(Tool {
                    kind: format!("gemini:{k}"),
                    function: None,
                    extra: x.as_object().cloned().unwrap_or_default(),
                });
            }
        }
    }
    if let Some(fcc) = get(v, "toolConfig", "tool_config")
        .and_then(|tc| get(tc, "functionCallingConfig", "function_calling_config"))
    {
        let allowed = get(fcc, "allowedFunctionNames", "allowed_function_names")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let choice = match fcc
            .get("mode")
            .and_then(Value::as_str)
            .map(str::to_ascii_uppercase)
            .as_deref()
        {
            Some("ANY") if allowed.len() == 1 => {
                Some(json!({"type":"function","function":{"name": allowed[0]}}))
            }
            Some("ANY") => Some(json!("required")),
            Some("NONE") => Some(json!("none")),
            Some("AUTO") => Some(json!("auto")),
            _ => None,
        };
        if let Some(c) = choice {
            extra.insert("tool_choice".into(), c);
        }
    }

    Ok(ChatRequest {
        model: model.strip_prefix("models/").unwrap_or(model).to_string(),
        messages,
        tools: (!tools.is_empty()).then_some(tools),
        stream: None,
        fallbacks: None,
        extra,
    })
}

// ================================================ canonical → Gemini response

fn message_parts(m: &ChatMessage) -> Vec<Value> {
    let mut parts = Vec::new();
    if let Some(r) = m
        .extra
        .get("reasoning")
        .or_else(|| m.extra.get("reasoning_content"))
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
    {
        parts.push(json!({"text": r, "thought": true}));
    }
    let text = m.text_content();
    if !text.is_empty() {
        parts.push(json!({"text": text}));
    }
    for tc in m.tool_calls.iter().flatten() {
        parts.push(tool_call_part(tc));
    }
    parts
}

fn tool_call_part(tc: &ToolCall) -> Value {
    let (id, sig) = split_call_id(tc.id.as_deref().unwrap_or_default());
    let mut args = parse_args(tc.function.arguments.as_deref());
    if !args.is_object() {
        args = json!({"input": args});
    }
    let mut fc = json!({"name": tc.function.name.clone().unwrap_or_default(), "args": args});
    if !id.is_empty() {
        fc["id"] = Value::String(id);
    }
    let mut part = json!({"functionCall": fc});
    if let Some(s) = sig {
        part["thoughtSignature"] = Value::String(s);
    }
    part
}

pub fn to_gemini_response(resp: &ChatResponse, model: &str) -> Value {
    let candidates: Vec<Value> = resp
        .choices
        .iter()
        .map(|c| {
            json!({
                "content": {"role":"model","parts": message_parts(&c.message)},
                "finishReason": finish_to_gemini(c.finish_reason.as_deref().unwrap_or("stop")),
                "index": c.index,
            })
        })
        .collect();
    let mut v = json!({
        "candidates": candidates,
        "modelVersion": if resp.model.is_empty() { model } else { &resp.model },
        "responseId": resp.id,
    });
    if let Some(u) = &resp.usage {
        v["usageMetadata"] = usage_to_gemini(u);
    }
    v
}

/// Converts canonical chunks into streamed GenerateContentResponse objects.
/// Tool calls are buffered until complete (Gemini emits whole function calls).
pub struct GeminiStreamEncoder {
    model: String,
    id: String,
    calls: Vec<ToolCall>,
    finish: Option<String>,
    usage: Option<Usage>,
}

impl GeminiStreamEncoder {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            id: String::new(),
            calls: Vec::new(),
            finish: None,
            usage: None,
        }
    }

    fn event(&self, parts: Vec<Value>, finish: Option<&str>) -> Value {
        let mut cand = json!({"content": {"role":"model","parts": parts}, "index": 0});
        if let Some(f) = finish {
            cand["finishReason"] = Value::String(f.into());
        }
        let mut v = json!({"candidates":[cand], "modelVersion": self.model, "responseId": self.id});
        if finish.is_some()
            && let Some(u) = &self.usage
        {
            v["usageMetadata"] = usage_to_gemini(u);
        }
        v
    }

    pub fn push(&mut self, chunk: &ChatChunk) -> Vec<Value> {
        if self.id.is_empty() {
            self.id = chunk.id.clone();
        }
        if !chunk.model.is_empty() {
            self.model = chunk.model.clone();
        }
        if let Some(u) = &chunk.usage {
            self.usage = Some(u.clone());
        }
        let mut parts = Vec::new();
        for c in chunk.choices.iter().filter(|c| c.index == 0) {
            let d = &c.delta;
            if let Some(r) = d
                .extra
                .get("reasoning")
                .or_else(|| d.extra.get("reasoning_content"))
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
            {
                parts.push(json!({"text": r, "thought": true}));
            }
            if let Some(t) = d.content.as_deref().filter(|t| !t.is_empty()) {
                parts.push(json!({"text": t}));
            }
            for tc in d.tool_calls.iter().flatten() {
                let i = tc.index.unwrap_or(self.calls.len() as u32) as usize;
                while self.calls.len() <= i {
                    self.calls.push(ToolCall::default());
                }
                let slot = &mut self.calls[i];
                if tc.id.is_some() {
                    slot.id = tc.id.clone();
                }
                if let Some(n) = &tc.function.name {
                    slot.function.name = Some(n.clone());
                }
                if let Some(a) = &tc.function.arguments {
                    slot.function
                        .arguments
                        .get_or_insert_with(String::new)
                        .push_str(a);
                }
            }
            if let Some(f) = &c.finish_reason {
                self.finish = Some(f.clone());
            }
        }
        if parts.is_empty() {
            return vec![];
        }
        vec![self.event(parts, None)]
    }

    pub fn finish(&mut self) -> Vec<Value> {
        let parts: Vec<Value> = self.calls.iter().map(tool_call_part).collect();
        let f = finish_to_gemini(self.finish.as_deref().unwrap_or("stop"));
        vec![self.event(parts, Some(f))]
    }
}

pub fn status_for_code(status: u16) -> &'static str {
    match status {
        400 | 422 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        409 => "ABORTED",
        429 => "RESOURCE_EXHAUSTED",
        499 => "CANCELLED",
        501 => "UNIMPLEMENTED",
        503 => "UNAVAILABLE",
        504 => "DEADLINE_EXCEEDED",
        _ => "INTERNAL",
    }
}

/// Error body in Gemini's native shape.
pub fn to_gemini_error(e: &OgrError) -> Value {
    let s = e.status();
    json!({"error": {"code": s, "message": e.error.message, "status": status_for_code(s)}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::ChunkAccumulator;

    #[test]
    fn thought_signature_roundtrips_through_call_id() {
        let sig = base64::engine::general_purpose::STANDARD.encode(b"\x01\x02signature");
        let id = join_call_id("call_1", Some(&sig));
        assert!(id.starts_with("call_1_ts_"));
        let (base, back) = split_call_id(&id);
        assert_eq!(base, "call_1");
        assert_eq!(back.as_deref(), Some(sig.as_str()));
    }

    #[test]
    fn gemini_request_to_chat_and_back() {
        let native = json!({
            "systemInstruction": {"parts":[{"text":"sys"}]},
            "contents": [
                {"role":"user","parts":[{"text":"weather in LA?"}]},
                {"role":"model","parts":[{"functionCall":{"name":"get_weather","args":{"city":"LA"}},"thoughtSignature":"AQID"}]},
                {"role":"user","parts":[{"functionResponse":{"name":"get_weather","response":{"temp":20}}}]}
            ],
            "tools": [{"functionDeclarations":[{"name":"get_weather","parameters":{"type":"OBJECT","properties":{"city":{"type":"STRING"}}}}]}],
            "toolConfig": {"functionCallingConfig":{"mode":"ANY"}},
            "generationConfig": {"temperature":0.5,"maxOutputTokens":100,"stopSequences":["x"],"thinkingConfig":{"thinkingBudget":1024}}
        });
        let r = from_gemini_request("models/gemini-2.5-flash", &native).unwrap();
        assert_eq!(r.model, "gemini-2.5-flash");
        assert_eq!(r.messages[0].role, Role::System);
        let call = &r.messages[2].tool_calls.as_ref().unwrap()[0];
        let call_id = call.id.clone().unwrap();
        assert!(call_id.contains(THOUGHT_SIGNATURE_SEPARATOR));
        assert_eq!(r.messages[3].role, Role::Tool);
        assert_eq!(
            r.messages[3].tool_call_id.as_deref(),
            Some(call_id.as_str())
        );
        assert_eq!(r.extra["max_tokens"], 100);
        assert_eq!(r.extra["tool_choice"], "required");
        assert_eq!(r.extra["reasoning_max_tokens"], 1024);
        let params = r.tools.as_ref().unwrap()[0]
            .function
            .as_ref()
            .unwrap()
            .parameters
            .clone()
            .unwrap();
        assert_eq!(params["type"], "object");
        assert_eq!(params["properties"]["city"]["type"], "string");

        let back = to_gemini_request(&r);
        assert_eq!(back["systemInstruction"]["parts"][0]["text"], "sys");
        let model_parts = &back["contents"][1]["parts"];
        assert_eq!(model_parts[0]["functionCall"]["name"], "get_weather");
        assert_eq!(model_parts[0]["thoughtSignature"], "AQID");
        let fr = &back["contents"][2]["parts"][0]["functionResponse"];
        assert_eq!(fr["name"], "get_weather");
        assert_eq!(fr["response"]["temp"], 20);
        assert_eq!(back["generationConfig"]["maxOutputTokens"], 100);
        assert_eq!(
            back["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            1024
        );
        assert_eq!(back["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
        assert!(back["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"].is_object());
    }

    #[test]
    fn gemini_response_to_chat() {
        let v = json!({"candidates":[{"content":{"role":"model","parts":[
            {"text":"thinking...","thought":true},
            {"text":"Hello"},
            {"functionCall":{"name":"f","args":{"a":1}}}]},"finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":6,"thoughtsTokenCount":2,"totalTokenCount":12},
            "modelVersion":"gemini-x","responseId":"r1"});
        let r = from_gemini_response(&v, "gemini-x");
        let m = &r.choices[0].message;
        assert_eq!(m.text_content(), "Hello");
        assert_eq!(m.extra["reasoning"], "thinking...");
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(r.usage.as_ref().unwrap().completion_tokens, 8);
        let back = to_gemini_response(&r, "gemini-x");
        assert_eq!(
            back["candidates"][0]["content"]["parts"][1]["text"],
            "Hello"
        );
        assert_eq!(
            back["candidates"][0]["content"]["parts"][2]["functionCall"]["args"]["a"],
            1
        );
        assert_eq!(back["usageMetadata"]["thoughtsTokenCount"], 2);
        assert_eq!(back["usageMetadata"]["candidatesTokenCount"], 6);
    }

    #[test]
    fn stream_decode_and_encode() {
        let mut dec = GeminiStreamDecoder::new("g");
        let mut acc = ChunkAccumulator::default();
        for e in [
            json!({"candidates":[{"content":{"parts":[{"text":"Hel"}]}}]}),
            json!({"candidates":[{"content":{"parts":[{"text":"lo"}]}}]}),
            json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":2,"totalTokenCount":3}}),
        ] {
            for c in dec.decode(&e) {
                acc.push(&c);
            }
        }
        let r = acc.finish();
        assert_eq!(r.choices[0].message.text_content(), "Hello");
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(r.usage.as_ref().unwrap().total_tokens, 3);

        let mut enc = GeminiStreamEncoder::new("g");
        let chunks: Vec<ChatChunk> = [
            json!({"id":"c","model":"g","choices":[{"index":0,"delta":{"content":"Hi"}}]}),
            json!({"id":"c","model":"g","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"f","arguments":"{\"a\""}}]}}]}),
            json!({"id":"c","model":"g","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":":1}"}}]},"finish_reason":"tool_calls"}]}),
            json!({"id":"c","model":"g","choices":[],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}),
        ]
        .into_iter()
        .map(|v| serde_json::from_value(v).unwrap())
        .collect();
        let mut out = Vec::new();
        for c in &chunks {
            out.extend(enc.push(c));
        }
        out.extend(enc.finish());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["candidates"][0]["content"]["parts"][0]["text"], "Hi");
        let last = &out[1];
        assert_eq!(
            last["candidates"][0]["content"]["parts"][0]["functionCall"]["args"]["a"],
            1
        );
        assert_eq!(last["candidates"][0]["finishReason"], "STOP");
        assert_eq!(last["usageMetadata"]["totalTokenCount"], 3);
    }

    #[test]
    fn error_shape() {
        let e = to_gemini_error(&OgrError::upstream(404, "missing", None));
        assert_eq!(e["error"]["status"], "NOT_FOUND");
        assert_eq!(e["error"]["code"], 404);
    }
}
