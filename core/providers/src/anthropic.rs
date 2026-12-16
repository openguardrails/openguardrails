//! Anthropic Messages API: provider plus converters in both directions
//! (canonical chat ⇄ Anthropic), used by the provider and by the
//! `/anthropic` drop-in integration.

use std::collections::HashMap;

use async_trait::async_trait;
use futures::StreamExt;
use ogr_core::provider::ChunkStream;
use ogr_core::{CallerCredential, Context, Key, Provider, ProviderConfig};
use ogr_schemas::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, Choice, ChunkChoice, ContentPart, Delta,
    FunctionCall, FunctionDef, MessageContent, ModelList, OgrError, Role, Tool, ToolCall, Usage,
};
use serde_json::{Map, Value, json};

use crate::common::{HttpClient, budget_from_effort, gen_id, join_url, now_secs, parse_args};

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const API_VERSION: &str = "2023-06-01";
pub const DEFAULT_MAX_TOKENS: u64 = 4096;
pub const MIN_THINKING_BUDGET: u64 = 1024;

// ====================================================================== provider

pub struct AnthropicProvider {
    name: String,
    base_url: String,
    http: HttpClient,
    keyless: bool,
}

impl AnthropicProvider {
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

    fn headers(
        &self,
        rb: reqwest::RequestBuilder,
        key: Option<&Key>,
        ctx: &Context,
    ) -> reqwest::RequestBuilder {
        if let Some(c) = self.caller(ctx) {
            let mut rb = rb;
            if !c.headers.iter().any(|(k, _)| k == "anthropic-version") {
                rb = rb.header("anthropic-version", API_VERSION);
            }
            for (k, v) in &c.headers {
                rb = rb.header(k, v);
            }
            return rb;
        }
        let mut rb = rb.header("anthropic-version", API_VERSION);
        if let Some(k) = key.filter(|k| !k.value.is_empty()) {
            rb = rb.header("x-api-key", &k.value);
        }
        // Forward the caller's beta flags (Claude Code relies on them).
        if let Some(beta) = ctx.header("anthropic-beta") {
            rb = rb.header("anthropic-beta", beta);
        }
        rb
    }

    fn caller<'a>(&self, ctx: &'a Context) -> Option<&'a CallerCredential> {
        ctx.caller_credential
            .as_deref()
            .filter(|c| c.provider == self.name)
    }

    /// The caller's own body if it brought its credential and no plugin edited
    /// the request, otherwise the request converted from canonical form (so a
    /// redaction is never undone by the raw body).
    fn body(&self, ctx: &Context, req: &ChatRequest, stream: bool) -> Result<Value, OgrError> {
        if let Some(c) = self.caller(ctx) {
            let mut seen = req.clone();
            seen.model.clone_from(&c.request.model);
            seen.stream = c.request.stream;
            seen.fallbacks.clone_from(&c.request.fallbacks);
            if seen == c.request {
                let mut raw = c.raw_body.clone();
                raw["model"] = json!(req.model);
                raw["stream"] = json!(stream);
                if let Some(o) = raw.as_object_mut() {
                    o.remove("fallbacks");
                }
                return Ok(raw);
            }
        }
        to_anthropic_request(req, stream)
    }

    fn messages_url(&self, ctx: &Context) -> String {
        let url = join_url(&self.base_url, "/v1/messages");
        match self.caller(ctx) {
            Some(c) if c.beta_query => format!("{url}?beta=true"),
            _ => url,
        }
    }

    fn require_key(&self, ctx: &Context, key: Option<&Key>) -> Result<(), OgrError> {
        if self.caller(ctx).is_some() {
            return Ok(());
        }
        if self.keyless || key.is_some_and(|k| !k.value.is_empty()) {
            Ok(())
        } else {
            Err(OgrError::unauthorized(format!(
                "no API key configured for provider {}",
                self.name
            )))
        }
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn requires_key(&self) -> bool {
        !self.keyless
    }

    async fn chat(
        &self,
        ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        self.require_key(ctx, key)?;
        let body = self.body(ctx, req, false)?;
        let url = self.messages_url(ctx);
        let v = self
            .http
            .send_json(|c| self.headers(c.post(&url), key, ctx).json(&body))
            .await?;
        Ok(from_anthropic_response(&v))
    }

    async fn chat_stream(
        &self,
        ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChunkStream, OgrError> {
        self.require_key(ctx, key)?;
        let body = self.body(ctx, req, true)?;
        let url = self.messages_url(ctx);
        let mut events = self
            .http
            .send_sse(|c| {
                self.headers(c.post(&url), key, ctx)
                    .header("accept", "text/event-stream")
                    .json(&body)
            })
            .await?;
        Ok(async_stream::stream! {
            let mut dec = AnthropicStreamDecoder::default();
            while let Some(ev) = events.next().await {
                let ev = match ev {
                    Ok(ev) => ev,
                    Err(e) => { yield Err(e); return; }
                };
                let v: Value = match serde_json::from_str(&ev.data) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match dec.decode(&v) {
                    Ok(chunks) => {
                        for c in chunks {
                            yield Ok(c);
                        }
                    }
                    Err(e) => { yield Err(e); return; }
                }
                if dec.done {
                    return;
                }
            }
            // An EOF after message_delta can already carry partial usage.
            yield Err(OgrError::upstream(502, "Anthropic stream ended before message_stop", None));
        }
        .boxed())
    }

    async fn list_models(&self, ctx: &Context, key: Option<&Key>) -> Result<ModelList, OgrError> {
        if !self.keyless && key.is_none_or(|k| k.value.is_empty()) {
            return Ok(ModelList::default());
        }
        let url = join_url(&self.base_url, "/v1/models?limit=1000");
        let v = self
            .http
            .send_json(|c| self.headers(c.get(&url), key, ctx))
            .await?;
        let data = v
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| {
                let id = m.get("id")?.as_str()?.to_string();
                let mut extra = Map::new();
                if let Some(d) = m.get("display_name") {
                    extra.insert("display_name".into(), d.clone());
                }
                Some(ogr_schemas::Model {
                    id,
                    object: "model".into(),
                    created: m
                        .get("created_at")
                        .and_then(Value::as_str)
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d.timestamp() as u64)
                        .unwrap_or(0),
                    owned_by: "anthropic".into(),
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

// ============================================================ shared helpers

/// Parse a `data:` URL into `(media_type, base64)`.
pub fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let media = meta.strip_suffix(";base64")?;
    Some((media.to_string(), data.to_string()))
}

fn image_part_to_anthropic(part: &ContentPart) -> Option<Value> {
    let url = part
        .extra
        .get("image_url")
        .and_then(|u| u.get("url").or(Some(u)))
        .and_then(Value::as_str)?;
    let source = match parse_data_url(url) {
        Some((media, data)) => json!({"type":"base64","media_type":media,"data":data}),
        None => json!({"type":"url","url":url}),
    };
    let mut block = json!({"type":"image","source":source});
    copy_cache_control(&part.extra, &mut block);
    Some(block)
}

fn copy_cache_control(from: &Map<String, Value>, to: &mut Value) {
    if let (Some(cc), Some(o)) = (from.get("cache_control"), to.as_object_mut()) {
        o.insert("cache_control".into(), cc.clone());
    }
}

fn text_block(text: &str, extra: Option<&Map<String, Value>>) -> Value {
    let mut b = json!({"type":"text","text":text});
    if let Some(e) = extra {
        copy_cache_control(e, &mut b);
    }
    b
}

/// Message content → Anthropic content blocks.
fn content_to_blocks(content: Option<&MessageContent>) -> Vec<Value> {
    match content {
        None => vec![],
        Some(MessageContent::Text(s)) if s.is_empty() => vec![],
        Some(MessageContent::Text(s)) => vec![text_block(s, None)],
        Some(MessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|p| match p.kind.as_str() {
                "text" | "input_text" | "output_text" => p
                    .text
                    .as_deref()
                    .filter(|t| !t.is_empty())
                    .map(|t| text_block(t, Some(&p.extra))),
                "image_url" => image_part_to_anthropic(p),
                _ => None,
            })
            .collect(),
    }
}

/// Reasoning stored on a canonical message as Anthropic thinking blocks.
fn reasoning_to_thinking_blocks(msg_extra: &Map<String, Value>) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(details) = msg_extra.get("reasoning_details").and_then(Value::as_array) {
        for d in details {
            let kind = d.get("type").and_then(Value::as_str).unwrap_or_default();
            match kind {
                "reasoning.text" => {
                    let sig = d.get("signature").and_then(Value::as_str);
                    let text = d.get("text").and_then(Value::as_str).unwrap_or_default();
                    // Anthropic rejects unsigned thinking blocks.
                    if let Some(sig) = sig.filter(|s| !s.is_empty()) {
                        out.push(json!({"type":"thinking","thinking":text,"signature":sig}));
                    }
                }
                "reasoning.encrypted" => {
                    if let Some(data) = d.get("data").and_then(Value::as_str) {
                        out.push(json!({"type":"redacted_thinking","data":data}));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

fn tool_result_content(msg: &ChatMessage) -> Value {
    match &msg.content {
        Some(MessageContent::Parts(parts)) => {
            let blocks = content_to_blocks(Some(&MessageContent::Parts(parts.clone())));
            if blocks.is_empty() {
                Value::String(String::new())
            } else {
                Value::Array(blocks)
            }
        }
        Some(MessageContent::Text(s)) => Value::String(s.clone()),
        None => Value::String(String::new()),
    }
}

fn get_u64(m: &Map<String, Value>, k: &str) -> Option<u64> {
    m.get(k).and_then(Value::as_u64)
}

/// Anthropic stop_reason → OpenAI finish_reason.
pub fn finish_reason_from_anthropic(stop: &str) -> &'static str {
    match stop {
        "max_tokens" | "model_context_window_exceeded" => "length",
        "tool_use" => "tool_calls",
        "refusal" => "content_filter",
        _ => "stop",
    }
}

/// OpenAI finish_reason → Anthropic stop_reason.
pub fn stop_reason_to_anthropic(finish: &str) -> &'static str {
    match finish {
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        "content_filter" => "refusal",
        _ => "end_turn",
    }
}

fn usage_from_anthropic(u: &Value) -> Usage {
    let input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = u
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = u
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let prompt = input + cache_read + cache_write;
    let mut extra = Map::new();
    extra.insert(
        "prompt_tokens_details".into(),
        json!({"cached_tokens": cache_read, "cache_creation_tokens": cache_write}),
    );
    Usage {
        prompt_tokens: prompt,
        completion_tokens: output,
        total_tokens: prompt + output,
        extra,
    }
}

fn cached_tokens(u: &Usage) -> u64 {
    u.extra
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Canonical usage → Anthropic usage object.
pub fn usage_to_anthropic(u: &Usage) -> Value {
    let cached = cached_tokens(u);
    let created = u
        .extra
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cache_creation_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "input_tokens": u.prompt_tokens.saturating_sub(cached + created),
        "output_tokens": u.completion_tokens,
        "cache_read_input_tokens": cached,
        "cache_creation_input_tokens": created,
    })
}

// ================================================== canonical → Anthropic request

/// Parameters copied verbatim when present (Anthropic-native callers).
const PASSTHROUGH_PARAMS: &[&str] = &[
    "top_k",
    "service_tier",
    "context_management",
    "container",
    "mcp_servers",
    "output_format",
    "inference_geo",
];

pub fn to_anthropic_request(req: &ChatRequest, stream: bool) -> Result<Value, OgrError> {
    let mut system_blocks: Vec<Value> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();

    let push = |messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = messages.last_mut()
            && last["role"] == role
            && let Some(arr) = last["content"].as_array_mut()
        {
            // Tool results must precede other content in a user turn.
            arr.extend(blocks);
            return;
        }
        messages.push(json!({"role": role, "content": blocks}));
    };

    for m in &req.messages {
        match m.role {
            Role::System | Role::Developer => {
                system_blocks.extend(content_to_blocks(m.content.as_ref()));
            }
            Role::User => push(&mut messages, "user", content_to_blocks(m.content.as_ref())),
            Role::Assistant => {
                let mut blocks = reasoning_to_thinking_blocks(&m.extra);
                blocks.extend(content_to_blocks(m.content.as_ref()));
                for tc in m.tool_calls.iter().flatten() {
                    let mut input = parse_args(tc.function.arguments.as_deref());
                    if !input.is_object() {
                        input = json!({"input": input});
                    }
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tc.id.clone().unwrap_or_else(|| gen_id("toolu_")),
                        "name": tc.function.name.clone().unwrap_or_default(),
                        "input": input,
                    }));
                }
                push(&mut messages, "assistant", blocks);
            }
            Role::Tool | Role::Function => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.clone().or_else(|| m.name.clone()).unwrap_or_default(),
                    "content": tool_result_content(m),
                });
                push(&mut messages, "user", vec![block]);
            }
        }
    }

    let x = &req.extra;
    let mut max_tokens = get_u64(x, "max_completion_tokens")
        .or_else(|| get_u64(x, "max_tokens"))
        .unwrap_or(DEFAULT_MAX_TOKENS);

    let mut body = Map::new();
    body.insert("model".into(), Value::String(req.model.clone()));
    body.insert("messages".into(), Value::Array(messages));
    if !system_blocks.is_empty() {
        let has_cc = system_blocks
            .iter()
            .any(|b| b.get("cache_control").is_some());
        let sys = if has_cc {
            Value::Array(system_blocks)
        } else {
            Value::String(
                system_blocks
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            )
        };
        body.insert("system".into(), sys);
    }

    // Thinking: native `thinking` wins, else reasoning_effort / reasoning_max_tokens.
    let mut thinking_on = false;
    if let Some(t) = x.get("thinking").filter(|t| t.is_object()) {
        thinking_on = t.get("type").and_then(Value::as_str) != Some("disabled");
        if let Some(b) = t.get("budget_tokens").and_then(Value::as_u64)
            && max_tokens <= b
        {
            max_tokens = b + DEFAULT_MAX_TOKENS;
        }
        body.insert("thinking".into(), t.clone());
    } else {
        let effort = x
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .or_else(|| {
                x.get("reasoning")
                    .and_then(|r| r.get("effort"))
                    .and_then(Value::as_str)
            });
        let budget = get_u64(x, "reasoning_max_tokens").or_else(|| {
            x.get("reasoning")
                .and_then(|r| r.get("max_tokens"))
                .and_then(Value::as_u64)
        });
        let budget = match (budget, effort) {
            (Some(b), _) => Some(b.max(MIN_THINKING_BUDGET)),
            (None, Some(e)) => budget_from_effort(e, MIN_THINKING_BUDGET, max_tokens),
            (None, None) => None,
        };
        if let Some(b) = budget {
            if max_tokens <= b {
                max_tokens = b + DEFAULT_MAX_TOKENS;
            }
            thinking_on = true;
            body.insert(
                "thinking".into(),
                json!({"type":"enabled","budget_tokens": b}),
            );
        }
    }
    if thinking_on
        && let Some(binding) = x
            .get("reasoning_block_binding")
            .or_else(|| x.get("reasoning").and_then(|r| r.get("block_binding")))
            .filter(|b| b.is_object())
    {
        body.get_mut("thinking").unwrap()["block_binding"] = binding.clone();
    }
    body.insert("max_tokens".into(), json!(max_tokens));

    if !thinking_on {
        if let Some(t) = x.get("temperature").filter(|v| !v.is_null()) {
            body.insert("temperature".into(), t.clone());
        } else if let Some(t) = x.get("top_p").filter(|v| !v.is_null()) {
            body.insert("top_p".into(), t.clone());
        }
    }
    match x.get("stop") {
        Some(Value::String(s)) => {
            body.insert("stop_sequences".into(), json!([s]));
        }
        Some(Value::Array(a)) if !a.is_empty() => {
            body.insert("stop_sequences".into(), Value::Array(a.clone()));
        }
        _ => {}
    }
    if let Some(m) = x.get("metadata").filter(|m| m.get("user_id").is_some()) {
        body.insert("metadata".into(), m.clone());
    } else if let Some(u) = x.get("user").and_then(Value::as_str) {
        body.insert("metadata".into(), json!({"user_id": u}));
    }
    for k in PASSTHROUGH_PARAMS {
        if let Some(v) = x.get(*k).filter(|v| !v.is_null()) {
            if *k == "top_k" && thinking_on {
                continue;
            }
            // Anthropic's name for the standard tier.
            if *k == "service_tier" && v == "default" {
                body.insert((*k).into(), json!("standard_only"));
                continue;
            }
            body.insert((*k).into(), v.clone());
        }
    }

    // Tools.
    if let Some(tools) = &req.tools {
        let mut out = Vec::new();
        for t in tools {
            if t.kind == "function" {
                let Some(f) = &t.function else { continue };
                let mut schema = f
                    .parameters
                    .clone()
                    .unwrap_or_else(|| json!({"type":"object","properties":{}}));
                ogr_schemas::toolschema::flatten_root_composition(&mut schema);
                let mut tool = json!({"name": f.name, "input_schema": schema});
                if let Some(d) = &f.description {
                    tool["description"] = Value::String(d.clone());
                }
                copy_cache_control(&t.extra, &mut tool);
                copy_cache_control(&f.extra, &mut tool);
                out.push(tool);
            } else if t.kind != "custom" {
                // Anthropic server tools (web_search_20250305, bash_…) pass through.
                let mut tool = Value::Object(t.extra.clone());
                tool["type"] = Value::String(t.kind.clone());
                out.push(tool);
            }
        }
        if !out.is_empty() {
            body.insert("tools".into(), Value::Array(out));
        }
    }
    let parallel = x.get("parallel_tool_calls").and_then(Value::as_bool);
    let mut choice = match x.get("tool_choice") {
        Some(Value::String(s)) => match s.as_str() {
            "none" => Some(json!({"type":"none"})),
            "required" | "any" => Some(json!({"type":"any"})),
            "auto" => Some(json!({"type":"auto"})),
            _ => None,
        },
        Some(Value::Object(o)) => match o.get("type").and_then(Value::as_str) {
            Some("function") => o
                .get("function")
                .and_then(|f| f.get("name"))
                .map(|n| json!({"type":"tool","name":n})),
            Some("tool") | Some("any") | Some("auto") | Some("none") => {
                Some(Value::Object(o.clone()))
            }
            _ => None,
        },
        _ => None,
    };
    if parallel == Some(false) && body.contains_key("tools") {
        let c = choice.get_or_insert_with(|| json!({"type":"auto"}));
        if c["type"] != "none" {
            c["disable_parallel_tool_use"] = Value::Bool(true);
        }
    }
    if let Some(c) = choice
        && body.contains_key("tools")
    {
        body.insert("tool_choice".into(), c);
    }
    if stream {
        body.insert("stream".into(), Value::Bool(true));
    }
    Ok(Value::Object(body))
}

// ================================================= Anthropic response → canonical

pub fn from_anthropic_response(v: &Value) -> ChatResponse {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut details: Vec<Value> = Vec::new();
    let mut tool_calls = Vec::new();
    for b in v
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match b.get("type").and_then(Value::as_str).unwrap_or_default() {
            "text" => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or_default()),
            "thinking" => {
                let t = b
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                reasoning.push_str(t);
                details.push(json!({
                    "index": details.len(),
                    "type": "reasoning.text",
                    "text": t,
                    "signature": b.get("signature").cloned().unwrap_or(Value::Null),
                }));
            }
            "redacted_thinking" => details.push(json!({
                "index": details.len(),
                "type": "reasoning.encrypted",
                "data": b.get("data").cloned().unwrap_or(Value::Null),
            })),
            "tool_use" | "server_tool_use" => {
                let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(ToolCall {
                    index: None,
                    id: b.get("id").and_then(Value::as_str).map(String::from),
                    kind: Some("function".into()),
                    function: FunctionCall {
                        name: b.get("name").and_then(Value::as_str).map(String::from),
                        arguments: Some(input.to_string()),
                    },
                });
            }
            _ => {}
        }
    }
    let mut message = ChatMessage {
        role: Role::Assistant,
        content: Some(MessageContent::Text(text)),
        tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
        ..Default::default()
    };
    if !reasoning.is_empty() || !details.is_empty() {
        message
            .extra
            .insert("reasoning".into(), Value::String(reasoning));
        message
            .extra
            .insert("reasoning_details".into(), Value::Array(details));
    }
    let finish = v
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(|s| finish_reason_from_anthropic(s).to_string());
    ChatResponse {
        id: v
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        object: "chat.completion".into(),
        created: now_secs(),
        model: v
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        choices: vec![Choice {
            index: 0,
            message,
            finish_reason: finish,
            extra: Map::new(),
        }],
        usage: v.get("usage").map(usage_from_anthropic),
        extra: Map::new(),
    }
}

/// Translates Anthropic stream events into canonical chunks.
#[derive(Debug, Default)]
pub struct AnthropicStreamDecoder {
    id: String,
    model: String,
    created: u64,
    usage: Option<Value>,
    /// content block index → tool-call index
    tool_index: HashMap<u64, u32>,
    next_tool: u32,
    pub done: bool,
}

impl AnthropicStreamDecoder {
    fn chunk(&self, delta: Delta, finish: Option<String>) -> ChatChunk {
        ChatChunk {
            id: self.id.clone(),
            object: "chat.completion.chunk".into(),
            created: self.created,
            model: self.model.clone(),
            choices: vec![ChunkChoice {
                index: 0,
                delta,
                finish_reason: finish,
                extra: Map::new(),
            }],
            usage: None,
            extra: Map::new(),
            raw: None,
        }
    }

    pub fn decode(&mut self, ev: &Value) -> Result<Vec<ChatChunk>, OgrError> {
        let ty = ev.get("type").and_then(Value::as_str).unwrap_or_default();
        let mut out = Vec::new();
        match ty {
            "message_start" => {
                let m = &ev["message"];
                self.id = m["id"].as_str().unwrap_or_default().into();
                self.model = m["model"].as_str().unwrap_or_default().into();
                self.created = now_secs();
                self.usage = m.get("usage").cloned();
                out.push(self.chunk(
                    Delta {
                        role: Some(Role::Assistant),
                        content: Some(String::new()),
                        ..Default::default()
                    },
                    None,
                ));
            }
            "content_block_start" => {
                let idx = ev["index"].as_u64().unwrap_or(0);
                let b = &ev["content_block"];
                match b["type"].as_str().unwrap_or_default() {
                    "tool_use" | "server_tool_use" => {
                        let ti = self.next_tool;
                        self.next_tool += 1;
                        self.tool_index.insert(idx, ti);
                        out.push(self.chunk(
                            Delta {
                                tool_calls: Some(vec![ToolCall {
                                    index: Some(ti),
                                    id: b["id"].as_str().map(String::from),
                                    kind: Some("function".into()),
                                    function: FunctionCall {
                                        name: b["name"].as_str().map(String::from),
                                        arguments: Some(String::new()),
                                    },
                                }]),
                                ..Default::default()
                            },
                            None,
                        ));
                    }
                    "text" => {
                        if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push(self.chunk(
                                Delta {
                                    content: Some(t.into()),
                                    ..Default::default()
                                },
                                None,
                            ));
                        }
                    }
                    "redacted_thinking" => {
                        let mut d = Delta::default();
                        d.extra.insert(
                            "reasoning_details".into(),
                            json!([{"index": idx, "type":"reasoning.encrypted","data": b["data"]}]),
                        );
                        out.push(self.chunk(d, None));
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let idx = ev["index"].as_u64().unwrap_or(0);
                let d = &ev["delta"];
                match d["type"].as_str().unwrap_or_default() {
                    "text_delta" => out.push(self.chunk(
                        Delta {
                            content: d["text"].as_str().map(String::from),
                            ..Default::default()
                        },
                        None,
                    )),
                    "thinking_delta" => {
                        let t = d["thinking"].as_str().unwrap_or_default();
                        let mut delta = Delta::default();
                        delta
                            .extra
                            .insert("reasoning".into(), Value::String(t.into()));
                        delta.extra.insert(
                            "reasoning_details".into(),
                            json!([{"index": idx, "type":"reasoning.text","text": t}]),
                        );
                        out.push(self.chunk(delta, None));
                    }
                    "signature_delta" => {
                        let mut delta = Delta::default();
                        delta.extra.insert(
                            "reasoning_details".into(),
                            json!([{"index": idx, "type":"reasoning.text","signature": d["signature"]}]),
                        );
                        out.push(self.chunk(delta, None));
                    }
                    "input_json_delta" => {
                        let ti = self.tool_index.get(&idx).copied().unwrap_or(0);
                        out.push(self.chunk(
                            Delta {
                                tool_calls: Some(vec![ToolCall {
                                    index: Some(ti),
                                    function: FunctionCall {
                                        name: None,
                                        arguments: d["partial_json"].as_str().map(String::from),
                                    },
                                    ..Default::default()
                                }]),
                                ..Default::default()
                            },
                            None,
                        ));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                let finish = ev
                    .pointer("/delta/stop_reason")
                    .and_then(Value::as_str)
                    .map(|s| finish_reason_from_anthropic(s).to_string());
                let mut merged = self.usage.clone().unwrap_or_else(|| json!({}));
                if let (Some(m), Some(u)) = (
                    merged.as_object_mut(),
                    ev.get("usage").and_then(Value::as_object),
                ) {
                    for (k, v) in u {
                        if !v.is_null() {
                            m.insert(k.clone(), v.clone());
                        }
                    }
                }
                let mut c = self.chunk(Delta::default(), finish);
                c.usage = Some(usage_from_anthropic(&merged));
                out.push(c);
            }
            "message_stop" => self.done = true,
            "error" => {
                let msg = ev
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error");
                let kind = ev
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("api_error");
                let status = match kind {
                    "overloaded_error" => 529,
                    "rate_limit_error" => 429,
                    "invalid_request_error" => 400,
                    _ => 500,
                };
                let mut e = OgrError::upstream(status, msg, Some(ev.clone()));
                e.error.kind = Some(kind.into());
                return Err(e);
            }
            _ => {}
        }
        Ok(out)
    }
}

// ================================================= Anthropic request → canonical

fn anthropic_block_to_part(b: &Value) -> Option<ContentPart> {
    let ty = b.get("type").and_then(Value::as_str)?;
    let mut extra = Map::new();
    if let Some(cc) = b.get("cache_control") {
        extra.insert("cache_control".into(), cc.clone());
    }
    match ty {
        "text" => Some(ContentPart {
            kind: "text".into(),
            text: b.get("text").and_then(Value::as_str).map(String::from),
            extra,
        }),
        "image" => {
            let src = b.get("source")?;
            let url = match src.get("type").and_then(Value::as_str) {
                Some("base64") => format!(
                    "data:{};base64,{}",
                    src.get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png"),
                    src.get("data").and_then(Value::as_str).unwrap_or_default()
                ),
                Some("url") => src.get("url").and_then(Value::as_str)?.to_string(),
                _ => return None,
            };
            extra.insert("image_url".into(), json!({"url": url}));
            Some(ContentPart {
                kind: "image_url".into(),
                text: None,
                extra,
            })
        }
        "document" => {
            // Plain-text documents become text; other documents are dropped
            // (no portable chat representation).
            let src = b.get("source")?;
            let data = src.get("data").and_then(Value::as_str)?;
            (src.get("type").and_then(Value::as_str) == Some("text")).then(|| ContentPart {
                kind: "text".into(),
                text: Some(data.to_string()),
                extra,
            })
        }
        _ => None,
    }
}

fn parts_content(parts: Vec<ContentPart>) -> Option<MessageContent> {
    if parts.is_empty() {
        return None;
    }
    let simple = parts.iter().all(|p| p.kind == "text" && p.extra.is_empty());
    if simple {
        Some(MessageContent::Text(
            parts
                .iter()
                .filter_map(|p| p.text.as_deref())
                .collect::<Vec<_>>()
                .join(""),
        ))
    } else {
        Some(MessageContent::Parts(parts))
    }
}

fn tool_result_to_text(content: Option<&Value>) -> MessageContent {
    match content {
        Some(Value::String(s)) => MessageContent::Text(s.clone()),
        Some(Value::Array(blocks)) => {
            let parts: Vec<ContentPart> =
                blocks.iter().filter_map(anthropic_block_to_part).collect();
            parts_content(parts).unwrap_or(MessageContent::Text(String::new()))
        }
        _ => MessageContent::Text(String::new()),
    }
}

/// Map a thinking budget onto an OpenAI-style effort (Bifrost
/// `GetReasoningEffortFromBudgetTokens`).
pub fn effort_from_budget(budget: u64, max_tokens: u64) -> &'static str {
    if budget == 0 {
        return "none";
    }
    if max_tokens <= MIN_THINKING_BUDGET {
        return "high";
    }
    let b = budget.clamp(MIN_THINKING_BUDGET, max_tokens);
    let ratio = (b - MIN_THINKING_BUDGET) as f64 / (max_tokens - MIN_THINKING_BUDGET) as f64;
    if ratio <= 0.25 {
        "low"
    } else if ratio <= 0.6 {
        "medium"
    } else {
        "high"
    }
}

/// Anthropic Messages request (drop-in) → canonical chat request.
pub fn from_anthropic_request(v: &Value) -> Result<ChatRequest, OgrError> {
    let obj = v
        .as_object()
        .ok_or_else(|| OgrError::bad_request("request body must be a JSON object"))?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| OgrError::bad_request("model is required"))?
        .to_string();
    let mut messages = Vec::new();

    match obj.get("system") {
        Some(Value::String(s)) if !s.is_empty() => {
            messages.push(ChatMessage::text(Role::System, s.clone()))
        }
        Some(Value::Array(blocks)) => {
            let parts: Vec<ContentPart> =
                blocks.iter().filter_map(anthropic_block_to_part).collect();
            if let Some(c) = parts_content(parts) {
                messages.push(ChatMessage {
                    role: Role::System,
                    content: Some(c),
                    ..Default::default()
                });
            }
        }
        _ => {}
    }

    for m in obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| OgrError::bad_request("messages is required"))?
    {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let blocks: Vec<Value> = match m.get("content") {
            Some(Value::String(s)) => vec![json!({"type":"text","text":s})],
            Some(Value::Array(a)) => a.clone(),
            _ => vec![],
        };
        if role == "assistant" {
            let mut msg = ChatMessage {
                role: Role::Assistant,
                ..Default::default()
            };
            let mut text = String::new();
            let mut reasoning = String::new();
            let mut details = Vec::new();
            let mut calls = Vec::new();
            for b in &blocks {
                match b.get("type").and_then(Value::as_str).unwrap_or_default() {
                    "text" => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or_default()),
                    "thinking" => {
                        let t = b.get("thinking").and_then(Value::as_str).unwrap_or_default();
                        reasoning.push_str(t);
                        details.push(json!({"index": details.len(), "type":"reasoning.text","text": t, "signature": b.get("signature")}));
                    }
                    "redacted_thinking" => details.push(json!({"index": details.len(), "type":"reasoning.encrypted","data": b.get("data")})),
                    "tool_use" | "server_tool_use" => calls.push(ToolCall {
                        index: None,
                        id: b.get("id").and_then(Value::as_str).map(String::from),
                        kind: Some("function".into()),
                        function: FunctionCall {
                            name: b.get("name").and_then(Value::as_str).map(String::from),
                            arguments: Some(b.get("input").cloned().unwrap_or_else(|| json!({})).to_string()),
                        },
                    }),
                    _ => {}
                }
            }
            if !text.is_empty() {
                msg.content = Some(MessageContent::Text(text));
            }
            if !calls.is_empty() {
                msg.tool_calls = Some(calls);
            }
            if !reasoning.is_empty() || !details.is_empty() {
                msg.extra
                    .insert("reasoning".into(), Value::String(reasoning));
                msg.extra
                    .insert("reasoning_details".into(), Value::Array(details));
            }
            if msg.content.is_none() && msg.tool_calls.is_none() {
                msg.content = Some(MessageContent::Text(String::new()));
            }
            messages.push(msg);
        } else {
            // Tool results become `tool` messages (emitted first, as the API requires),
            // other blocks the user message.
            let mut parts = Vec::new();
            for b in &blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    let mut content = tool_result_to_text(b.get("content"));
                    if b.get("is_error").and_then(Value::as_bool) == Some(true)
                        && let MessageContent::Text(t) = &mut content
                        && !t.starts_with("Error")
                    {
                        *t = format!("Error: {t}");
                    }
                    messages.push(ChatMessage {
                        role: Role::Tool,
                        content: Some(content),
                        tool_call_id: b
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .map(String::from),
                        ..Default::default()
                    });
                } else if let Some(p) = anthropic_block_to_part(b) {
                    parts.push(p);
                }
            }
            if let Some(c) = parts_content(parts) {
                messages.push(ChatMessage {
                    role: Role::User,
                    content: Some(c),
                    ..Default::default()
                });
            }
        }
    }

    let mut extra = Map::new();
    let max_tokens = obj.get("max_tokens").and_then(Value::as_u64);
    if let Some(mt) = max_tokens {
        extra.insert("max_tokens".into(), json!(mt));
    }
    for k in ["temperature", "top_p", "top_k"] {
        if let Some(v) = obj.get(k).filter(|v| !v.is_null()) {
            extra.insert(k.into(), v.clone());
        }
    }
    if let Some(s) = obj
        .get("stop_sequences")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        extra.insert("stop".into(), Value::Array(s.clone()));
    }
    if let Some(u) = obj
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(Value::as_str)
    {
        extra.insert("user".into(), Value::String(u.into()));
    }
    if let Some(t) = obj.get("thinking").filter(|t| t.is_object()) {
        match t.get("type").and_then(Value::as_str) {
            Some("enabled") => {
                let b = t
                    .get("budget_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(MIN_THINKING_BUDGET);
                extra.insert(
                    "reasoning_effort".into(),
                    Value::String(
                        effort_from_budget(b, max_tokens.unwrap_or(DEFAULT_MAX_TOKENS)).into(),
                    ),
                );
                extra.insert("reasoning_max_tokens".into(), json!(b));
            }
            Some("adaptive") => {
                extra.insert("reasoning_effort".into(), Value::String("medium".into()));
            }
            _ => {}
        }
        // Native form kept for Anthropic upstreams (stripped for others).
        extra.insert("thinking".into(), t.clone());
    }
    for k in [
        "service_tier",
        "context_management",
        "container",
        "mcp_servers",
        "output_format",
    ] {
        if let Some(v) = obj.get(k).filter(|v| !v.is_null()) {
            extra.insert(k.into(), v.clone());
        }
    }

    let mut tools = Vec::new();
    for t in obj
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let ty = t.get("type").and_then(Value::as_str).unwrap_or("custom");
        if ty == "custom" || t.get("input_schema").is_some() {
            let mut fextra = Map::new();
            if let Some(cc) = t.get("cache_control") {
                fextra.insert("cache_control".into(), cc.clone());
            }
            tools.push(Tool {
                kind: "function".into(),
                function: Some(FunctionDef {
                    name: t
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .into(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .map(String::from),
                    parameters: t.get("input_schema").cloned(),
                    extra: fextra,
                }),
                extra: Map::new(),
            });
        } else {
            let mut e = t.as_object().cloned().unwrap_or_default();
            e.remove("type");
            tools.push(Tool {
                kind: ty.into(),
                function: None,
                extra: e,
            });
        }
    }
    if let Some(tc) = obj.get("tool_choice").and_then(Value::as_object) {
        let choice = match tc.get("type").and_then(Value::as_str) {
            Some("any") => Some(json!("required")),
            Some("none") => Some(json!("none")),
            Some("tool") => tc
                .get("name")
                .map(|n| json!({"type":"function","function":{"name": n}})),
            Some("auto") => Some(json!("auto")),
            _ => None,
        };
        if let Some(c) = choice {
            extra.insert("tool_choice".into(), c);
        }
        if tc.get("disable_parallel_tool_use").and_then(Value::as_bool) == Some(true) {
            extra.insert("parallel_tool_calls".into(), Value::Bool(false));
        }
    }

    Ok(ChatRequest {
        model,
        messages,
        tools: (!tools.is_empty()).then_some(tools),
        stream: obj.get("stream").and_then(Value::as_bool),
        fallbacks: obj
            .get("fallbacks")
            .and_then(|f| serde_json::from_value(f.clone()).ok()),
        extra,
    })
}

// ================================================ canonical → Anthropic response

fn anthropic_msg_id(id: &str) -> String {
    if id.starts_with("msg_") {
        id.to_string()
    } else if id.is_empty() {
        gen_id("msg_")
    } else {
        format!("msg_{id}")
    }
}

pub fn to_anthropic_response(resp: &ChatResponse, model: &str) -> Value {
    let mut content = Vec::new();
    let choice = resp.choices.first();
    let mut stop = "end_turn";
    if let Some(c) = choice {
        let m = &c.message;
        let thinking = reasoning_to_thinking_blocks(&m.extra);
        if thinking.is_empty() {
            if let Some(r) = m
                .extra
                .get("reasoning")
                .or_else(|| m.extra.get("reasoning_content"))
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
            {
                content.push(json!({"type":"thinking","thinking": r, "signature": ""}));
            }
        } else {
            content.extend(thinking);
        }
        let text = m.text_content();
        if !text.is_empty() {
            content.push(json!({"type":"text","text": text}));
        }
        for tc in m.tool_calls.iter().flatten() {
            let mut input = parse_args(tc.function.arguments.as_deref());
            if !input.is_object() {
                input = json!({"input": input});
            }
            content.push(json!({
                "type": "tool_use",
                "id": tc.id.clone().unwrap_or_else(|| gen_id("toolu_")),
                "name": tc.function.name.clone().unwrap_or_default(),
                "input": input,
            }));
        }
        if let Some(f) = &c.finish_reason {
            stop = stop_reason_to_anthropic(f);
        }
        if m.tool_calls.as_ref().is_some_and(|t| !t.is_empty()) {
            stop = "tool_use";
        }
    }
    json!({
        "id": anthropic_msg_id(&resp.id),
        "type": "message",
        "role": "assistant",
        "model": if resp.model.is_empty() { model } else { &resp.model },
        "content": content,
        "stop_reason": stop,
        "stop_sequence": null,
        "usage": resp.usage.as_ref().map(usage_to_anthropic).unwrap_or_else(|| json!({"input_tokens":0,"output_tokens":0})),
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum OpenBlock {
    Thinking,
    Text,
    Tool(u32),
}

/// Converts canonical chunks into Anthropic SSE events `(event, data)`.
#[derive(Debug)]
pub struct AnthropicStreamEncoder {
    model: String,
    started: bool,
    open: Option<OpenBlock>,
    next_block: u64,
    finish: Option<String>,
    usage: Option<Usage>,
    has_tool: bool,
    closed_tools: Vec<u32>,
}

impl AnthropicStreamEncoder {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            started: false,
            open: None,
            next_block: 0,
            finish: None,
            usage: None,
            has_tool: false,
            closed_tools: Vec::new(),
        }
    }

    fn start(&mut self, chunk: &ChatChunk, out: &mut Vec<(String, Value)>) {
        if self.started {
            return;
        }
        self.started = true;
        if !chunk.model.is_empty() {
            self.model = chunk.model.clone();
        }
        let input = chunk.usage.as_ref().map(|u| u.prompt_tokens).unwrap_or(0);
        out.push((
            "message_start".into(),
            json!({"type":"message_start","message":{
                "id": anthropic_msg_id(&chunk.id),
                "type":"message","role":"assistant","model": self.model,
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": input, "output_tokens": 0}
            }}),
        ));
    }

    fn close(&mut self, out: &mut Vec<(String, Value)>) {
        if let Some(b) = self.open.take() {
            if let OpenBlock::Tool(i) = b {
                self.closed_tools.push(i);
            }
            out.push((
                "content_block_stop".into(),
                json!({"type":"content_block_stop","index": self.next_block - 1}),
            ));
        }
    }

    fn open(&mut self, kind: OpenBlock, block: Value, out: &mut Vec<(String, Value)>) {
        self.close(out);
        out.push((
            "content_block_start".into(),
            json!({"type":"content_block_start","index": self.next_block, "content_block": block}),
        ));
        self.next_block += 1;
        self.open = Some(kind);
    }

    fn delta(&self, delta: Value) -> (String, Value) {
        (
            "content_block_delta".into(),
            json!({"type":"content_block_delta","index": self.next_block - 1, "delta": delta}),
        )
    }

    pub fn push(&mut self, chunk: &ChatChunk) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        self.start(chunk, &mut out);
        if let Some(u) = &chunk.usage {
            self.usage = Some(u.clone());
        }
        for c in chunk.choices.iter().filter(|c| c.index == 0) {
            let d = &c.delta;
            let reasoning = d
                .extra
                .get("reasoning")
                .or_else(|| d.extra.get("reasoning_content"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let signature = d
                .extra
                .get("reasoning_details")
                .and_then(Value::as_array)
                .and_then(|a| {
                    a.iter()
                        .find_map(|x| x.get("signature")?.as_str().map(String::from))
                });
            if let Some(r) = reasoning {
                if self.open != Some(OpenBlock::Thinking) {
                    self.open(
                        OpenBlock::Thinking,
                        json!({"type":"thinking","thinking":"","signature":""}),
                        &mut out,
                    );
                }
                out.push(self.delta(json!({"type":"thinking_delta","thinking": r})));
            }
            if let Some(sig) = signature.filter(|s| !s.is_empty()) {
                // A signed block may have no text (`thinking.display: "omitted"`).
                if self.open != Some(OpenBlock::Thinking) {
                    self.open(
                        OpenBlock::Thinking,
                        json!({"type":"thinking","thinking":"","signature":""}),
                        &mut out,
                    );
                }
                out.push(self.delta(json!({"type":"signature_delta","signature": sig})));
            }
            if let Some(t) = d.content.as_deref().filter(|t| !t.is_empty()) {
                if self.open != Some(OpenBlock::Text) {
                    self.open(OpenBlock::Text, json!({"type":"text","text":""}), &mut out);
                }
                out.push(self.delta(json!({"type":"text_delta","text": t})));
            }
            for tc in d.tool_calls.iter().flatten() {
                let ti = tc.index.unwrap_or(0);
                if self.closed_tools.contains(&ti) {
                    continue;
                }
                if self.open != Some(OpenBlock::Tool(ti)) {
                    self.has_tool = true;
                    self.open(
                        OpenBlock::Tool(ti),
                        json!({"type":"tool_use",
                               "id": tc.id.clone().unwrap_or_else(|| gen_id("toolu_")),
                               "name": tc.function.name.clone().unwrap_or_default(),
                               "input": {}}),
                        &mut out,
                    );
                }
                if let Some(a) = tc.function.arguments.as_deref().filter(|a| !a.is_empty()) {
                    out.push(self.delta(json!({"type":"input_json_delta","partial_json": a})));
                }
            }
            if let Some(f) = &c.finish_reason {
                self.finish = Some(f.clone());
            }
        }
        out
    }

    /// Close the message (call once after the last chunk).
    pub fn finish(&mut self) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        if !self.started {
            self.start(&ChatChunk::default(), &mut out);
        }
        self.close(&mut out);
        let mut stop = self
            .finish
            .as_deref()
            .map(stop_reason_to_anthropic)
            .unwrap_or("end_turn");
        if self.has_tool && stop == "end_turn" {
            stop = "tool_use";
        }
        let usage = self
            .usage
            .as_ref()
            .map(usage_to_anthropic)
            .unwrap_or_else(|| json!({"output_tokens": 0}));
        out.push((
            "message_delta".into(),
            json!({"type":"message_delta","delta":{"stop_reason": stop,"stop_sequence": null},"usage": usage}),
        ));
        out.push(("message_stop".into(), json!({"type":"message_stop"})));
        out
    }
}

/// Anthropic error type for an HTTP status.
pub fn error_type_for_status(status: u16) -> &'static str {
    match status {
        400 | 422 => "invalid_request_error",
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        504 => "timeout_error",
        529 | 503 => "overloaded_error",
        _ => "api_error",
    }
}

/// Error body in Anthropic's native shape.
pub fn to_anthropic_error(e: &OgrError) -> Value {
    json!({"type":"error","error":{"type": error_type_for_status(e.status()), "message": e.error.message}})
}

/// Rough token estimate for `count_tokens` (≈4 chars/token over the request JSON text).
pub fn approx_count_tokens(v: &Value) -> u64 {
    let mut chars = 0usize;
    fn walk(v: &Value, chars: &mut usize) {
        match v {
            Value::String(s) => *chars += s.chars().count(),
            Value::Array(a) => a.iter().for_each(|x| walk(x, chars)),
            Value::Object(o) => o.iter().for_each(|(k, x)| {
                if k != "model" && k != "type" {
                    walk(x, chars)
                }
            }),
            _ => {}
        }
    }
    for k in ["system", "messages", "tools"] {
        if let Some(x) = v.get(k) {
            walk(x, &mut chars);
        }
    }
    (chars as u64).div_ceil(4).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::ChunkAccumulator;

    fn native_req() -> Value {
        json!({
            "model": "claude-x",
            "max_tokens": 1000,
            "system": [{"type":"text","text":"be nice","cache_control":{"type":"ephemeral"}}],
            "messages": [
                {"role":"user","content":"weather?"},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"hmm","signature":"sig1"},
                    {"type":"text","text":"checking"},
                    {"type":"tool_use","id":"toolu_1","name":"get_weather","input":{"city":"LA"}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"toolu_1","content":"sunny"},
                    {"type":"text","text":"thanks"}
                ]}
            ],
            "tools": [{"name":"get_weather","description":"w","input_schema":{"type":"object","properties":{"city":{"type":"string"}}}}],
            "tool_choice": {"type":"any","disable_parallel_tool_use":true},
            "thinking": {"type":"enabled","budget_tokens":2000},
            "stop_sequences": ["END"],
            "stream": true
        })
    }

    #[test]
    fn anthropic_request_to_chat() {
        let r = from_anthropic_request(&native_req()).unwrap();
        assert_eq!(r.model, "claude-x");
        assert!(r.is_stream());
        assert_eq!(r.messages[0].role, Role::System);
        assert!(matches!(
            r.messages[0].content,
            Some(MessageContent::Parts(_))
        ));
        assert_eq!(r.messages[2].role, Role::Assistant);
        let tc = &r.messages[2].tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.id.as_deref(), Some("toolu_1"));
        assert_eq!(tc.function.arguments.as_deref(), Some(r#"{"city":"LA"}"#));
        assert_eq!(r.messages[2].extra["reasoning"], "hmm");
        assert_eq!(r.messages[3].role, Role::Tool);
        assert_eq!(r.messages[3].tool_call_id.as_deref(), Some("toolu_1"));
        assert_eq!(r.messages[4].text_content(), "thanks");
        assert_eq!(r.extra["tool_choice"], "required");
        assert_eq!(r.extra["parallel_tool_calls"], false);
        assert_eq!(r.extra["stop"], json!(["END"]));
        assert_eq!(r.extra["reasoning_max_tokens"], 2000);
        assert_eq!(
            r.tools.as_ref().unwrap()[0].function.as_ref().unwrap().name,
            "get_weather"
        );
    }

    #[test]
    fn chat_to_anthropic_roundtrip() {
        let chat = from_anthropic_request(&native_req()).unwrap();
        let back = to_anthropic_request(&chat, true).unwrap();
        assert_eq!(back["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(back["thinking"]["budget_tokens"], 2000);
        assert!(back.get("temperature").is_none());
        assert_eq!(back["tool_choice"]["type"], "any");
        assert_eq!(back["tool_choice"]["disable_parallel_tool_use"], true);
        let msgs = back["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["content"][0]["type"], "thinking");
        assert_eq!(msgs[1]["content"][0]["signature"], "sig1");
        assert_eq!(msgs[1]["content"][2]["input"]["city"], "LA");
        // tool_result and the following text merge into one user turn.
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][1]["text"], "thanks");
        assert_eq!(back["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(back["stop_sequences"], json!(["END"]));
        assert_eq!(back["stream"], true);
    }

    #[test]
    fn openai_params_to_anthropic() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model":"m","messages":[{"role":"system","content":"s"},{"role":"user","content":[{"type":"text","text":"hi"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AAA"}}]}],
            "max_completion_tokens": 3000, "reasoning_effort":"high", "temperature":0.3,
            "tool_choice":{"type":"function","function":{"name":"f"}},
            "tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object"}}}]
        })).unwrap();
        let a = to_anthropic_request(&req, false).unwrap();
        assert_eq!(a["system"], "s");
        assert_eq!(a["messages"][0]["content"][1]["source"]["data"], "AAA");
        assert_eq!(a["thinking"]["type"], "enabled");
        assert!(
            a["max_tokens"].as_u64().unwrap() > a["thinking"]["budget_tokens"].as_u64().unwrap()
        );
        assert!(a.get("temperature").is_none());
        assert_eq!(a["tool_choice"], json!({"type":"tool","name":"f"}));
    }

    #[test]
    fn anthropic_response_to_chat() {
        let v = json!({"id":"msg_1","model":"claude","content":[
            {"type":"thinking","thinking":"t","signature":"s"},
            {"type":"text","text":"hello"},
            {"type":"tool_use","id":"toolu_9","name":"f","input":{"a":1}}],
            "stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":3}});
        let r = from_anthropic_response(&v);
        let m = &r.choices[0].message;
        assert_eq!(m.text_content(), "hello");
        assert_eq!(m.extra["reasoning"], "t");
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(
            m.tool_calls.as_ref().unwrap()[0]
                .function
                .arguments
                .as_deref(),
            Some(r#"{"a":1}"#)
        );
        let u = r.usage.as_ref().unwrap();
        assert_eq!(u.prompt_tokens, 13);
        assert_eq!(u.total_tokens, 18);
        // and back
        let back = to_anthropic_response(&r, "claude");
        assert_eq!(back["content"][0]["signature"], "s");
        assert_eq!(back["content"][2]["type"], "tool_use");
        assert_eq!(back["stop_reason"], "tool_use");
        assert_eq!(back["usage"]["input_tokens"], 10);
        assert_eq!(back["usage"]["cache_read_input_tokens"], 3);
    }

    #[test]
    fn stream_decoder_translates_events() {
        let events = [
            json!({"type":"message_start","message":{"id":"msg_1","model":"claude","usage":{"input_tokens":7,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hi"}}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"f","input":{}}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"a\":"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"1}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ];
        let mut dec = AnthropicStreamDecoder::default();
        let mut acc = ChunkAccumulator::default();
        for e in &events {
            for c in dec.decode(e).unwrap() {
                acc.push(&c);
            }
        }
        assert!(dec.done);
        let r = acc.finish();
        let m = &r.choices[0].message;
        assert_eq!(m.text_content(), "Hi");
        assert_eq!(m.extra["reasoning"], "plan");
        let tc = &m.tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.id.as_deref(), Some("toolu_1"));
        assert_eq!(tc.function.arguments.as_deref(), Some("{\"a\":1}"));
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(r.usage.as_ref().unwrap().prompt_tokens, 7);
        assert_eq!(r.usage.as_ref().unwrap().completion_tokens, 9);
        let err = dec
            .decode(&json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}}))
            .unwrap_err();
        assert_eq!(err.status(), 529);
    }

    #[test]
    fn stream_encoder_emits_anthropic_events() {
        let chunks: Vec<ChatChunk> = [
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"role":"assistant","reasoning":"think"}}]}),
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"content":"Hel"}}]}),
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"content":"lo"}}]}),
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"f","arguments":""}}]}}]}),
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"x\":2}"}}]}}]}),
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"id":"c1","model":"m","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":7,"total_tokens":12}}),
        ]
        .into_iter()
        .map(|v| serde_json::from_value(v).unwrap())
        .collect();
        let mut enc = AnthropicStreamEncoder::new("m");
        let mut evs = Vec::new();
        for c in &chunks {
            evs.extend(enc.push(c));
        }
        evs.extend(enc.finish());
        let names: Vec<&str> = evs.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert_eq!(evs[1].1["content_block"]["type"], "thinking");
        assert_eq!(evs[8].1["content_block"]["id"], "call_1");
        assert_eq!(evs[8].1["index"], 2);
        assert_eq!(evs[9].1["delta"]["partial_json"], "{\"x\":2}");
        assert_eq!(evs[11].1["delta"]["stop_reason"], "tool_use");
        assert_eq!(evs[11].1["usage"]["output_tokens"], 7);
    }

    #[test]
    fn errors_and_token_count() {
        let e = OgrError::upstream(429, "slow down", None);
        assert_eq!(to_anthropic_error(&e)["error"]["type"], "rate_limit_error");
        assert!(
            approx_count_tokens(
                &json!({"messages":[{"role":"user","content":"hello world, this is a test"}]})
            ) >= 5
        );
    }

    // Bifrost #10259: a signed thinking block with no text
    // (`thinking.display: "omitted"`) keeps its signature on a stream.
    #[test]
    fn stream_keeps_signature_of_omitted_thinking() {
        let mut enc = AnthropicStreamEncoder::new("claude");
        let chunk = |delta: Value| -> ChatChunk {
            serde_json::from_value(
                json!({"id":"c","model":"claude","choices":[{"index":0,"delta":delta}]}),
            )
            .unwrap()
        };
        let mut evs = enc.push(&chunk(json!({"reasoning_details":[
            {"index":0,"type":"reasoning.text","signature":"sig1"}]})));
        evs.extend(enc.push(&chunk(json!({"content":"hi"}))));
        let blocks: Vec<&Value> = evs
            .iter()
            .filter(|(e, _)| e == "content_block_start")
            .map(|(_, d)| &d["content_block"]["type"])
            .collect();
        assert_eq!(blocks, ["thinking", "text"]);
        assert!(evs.iter().any(|(_, d)| d["delta"]["signature"] == "sig1"));
        // A redacted block has no signature and opens nothing.
        let mut enc = AnthropicStreamEncoder::new("claude");
        let evs = enc.push(&chunk(json!({"reasoning_details":[
            {"index":0,"type":"reasoning.text","signature":""}]})));
        assert!(!evs.iter().any(|(e, _)| e == "content_block_start"));
    }

    // Bifrost #10234: Anthropic rejects a root-level union schema.
    #[test]
    fn root_union_tool_schema_is_flattened() {
        let req: ChatRequest = serde_json::from_value(json!({"model":"m","messages":[{"role":"user","content":"x"}],
            "tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","oneOf":[
                {"properties":{"a":{"type":"string"}},"required":["a"]},
                {"properties":{"b":{"type":"string"}},"required":["b"]}]}}}]}))
        .unwrap();
        let schema = &to_anthropic_request(&req, false).unwrap()["tools"][0]["input_schema"];
        assert!(schema.get("oneOf").is_none());
        assert_eq!(schema["properties"]["a"]["type"], "string");
        assert_eq!(schema["properties"]["b"]["type"], "string");
    }
}

// Bifrost #11067: preserve the caller's prefix mismatch policy.
#[test]
fn bifrost_reasoning_binding() {
    let req = crate::responses::responses_to_chat(&serde_json::json!({
        "model":"anthropic/claude","input":"hi",
        "reasoning":{"effort":"high","block_binding":{"prefix_mismatch_behavior":"drop_block"}}
    }))
    .unwrap();
    let body = to_anthropic_request(&req, false).unwrap();
    assert_eq!(
        body["thinking"]["block_binding"]["prefix_mismatch_behavior"],
        "drop_block"
    );
    assert!(
        crate::openai::chat_body(&req, "m", false)
            .get("reasoning")
            .is_none()
    );
}
