//! OpenAI Responses API ⇄ canonical chat conversion (request, response and
//! streaming events). Every provider is reached through chat completions, so
//! `/v1/responses` works for any upstream (Codex CLI uses this API).

use std::collections::HashMap;

use ogr_schemas::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, ContentPart, FunctionCall, FunctionDef,
    MessageContent, OgrError, Role, Tool, ToolCall, Usage,
};
use serde_json::{Map, Value, json};

use crate::common::{gen_id, now_secs};

/// How a tool name maps back onto a Responses output item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Function,
    /// Freeform `custom` tool (e.g. Codex `apply_patch`): exposed to chat models
    /// as a function with a single string `input` parameter.
    Custom,
    /// Codex `local_shell` built-in.
    LocalShell,
}

/// Request-derived data needed to build Responses output.
#[derive(Debug, Clone)]
pub struct ResponsesMeta {
    pub id: String,
    pub created_at: u64,
    pub model: String,
    pub tool_kinds: HashMap<String, ToolKind>,
    namespaces: HashMap<String, (String, String)>,
    plaintext_args: bool,
    /// Request fields echoed on the response object.
    pub echo: Map<String, Value>,
}

impl ResponsesMeta {
    /// Use the routed provider, including fallbacks, for the Codex plaintext marker.
    pub fn set_wire(&mut self, base: &str, model: &str) {
        self.plaintext_args = matches!(base, "anthropic" | "gemini")
            || (base == "bedrock" && !model.contains("openai."));
    }

    fn kind(&self, name: &str) -> ToolKind {
        self.tool_kinds
            .get(name)
            .copied()
            .unwrap_or(ToolKind::Function)
    }
}

const LOCAL_SHELL_SCHEMA: &str = r#"{"type":"object","properties":{"command":{"type":"array","items":{"type":"string"},"description":"The command and its arguments to execute"},"workdir":{"type":"string","description":"Working directory"},"timeout_ms":{"type":"integer","description":"Timeout in milliseconds"}},"required":["command"]}"#;

fn custom_tool_schema() -> Value {
    json!({"type":"object","properties":{"input":{"type":"string","description":"The raw tool input"}},"required":["input"]})
}

// ====================================================== request → canonical

fn content_part(p: &Value) -> Option<ContentPart> {
    let ty = p
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("input_text");
    match ty {
        "input_text" | "output_text" | "text" | "summary_text" | "reasoning_text" => {
            Some(ContentPart {
                kind: "text".into(),
                text: p.get("text").and_then(Value::as_str).map(String::from),
                extra: Map::new(),
            })
        }
        "refusal" => Some(ContentPart {
            kind: "text".into(),
            text: p.get("refusal").and_then(Value::as_str).map(String::from),
            extra: Map::new(),
        }),
        "input_image" => {
            let url = p
                .get("image_url")
                .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))?;
            let mut img = json!({"url": url});
            if let Some(d) = p.get("detail") {
                img["detail"] = d.clone();
            }
            let mut extra = Map::new();
            extra.insert("image_url".into(), img);
            Some(ContentPart {
                kind: "image_url".into(),
                text: None,
                extra,
            })
        }
        "input_file" => {
            let mut file = Map::new();
            for k in ["file_data", "file_id", "filename"] {
                if let Some(v) = p.get(k) {
                    file.insert(k.into(), v.clone());
                }
            }
            let mut extra = Map::new();
            extra.insert("file".into(), Value::Object(file));
            Some(ContentPart {
                kind: "file".into(),
                text: None,
                extra,
            })
        }
        _ => None,
    }
}

fn message_content(c: Option<&Value>) -> Option<MessageContent> {
    match c? {
        Value::String(s) => Some(MessageContent::Text(s.clone())),
        Value::Array(parts) => {
            let parts: Vec<ContentPart> = parts.iter().filter_map(content_part).collect();
            if parts.iter().all(|p| p.kind == "text") {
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
        _ => None,
    }
}

fn output_to_text(o: Option<&Value>) -> String {
    match o {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        Some(Value::Object(o)) => o
            .get("content")
            .or_else(|| o.get("output"))
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| Value::Object(o.clone()).to_string()),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

// Chat tools share one name space. Use the same stable name in declarations,
// forced choices and replay, even when history refers to a retired tool.
fn flat_name(namespace: &str, name: &str) -> String {
    use sha2::{Digest, Sha256};
    let full = format!("{namespace}__{name}");
    if full.len() <= 64
        && full
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        full
    } else {
        format!(
            "ns_{:.48}",
            format!("{:x}", Sha256::digest(full.as_bytes()))
        )
    }
}

fn namespaced_tools(v: &Value) -> impl Iterator<Item = (&str, &str, &Value)> {
    v["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "namespace")
        .flat_map(|t| {
            t["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |f| {
                    (f["type"] == "function").then_some((
                        t["name"].as_str()?,
                        f["name"].as_str()?,
                        f,
                    ))
                })
        })
}

/// Collects the tool kinds declared by a Responses request.
pub fn tool_kinds(v: &Value) -> HashMap<String, ToolKind> {
    let mut out = HashMap::new();
    for t in v
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match t.get("type").and_then(Value::as_str) {
            Some("custom") => {
                if let Some(n) = t.get("name").and_then(Value::as_str) {
                    out.insert(n.to_string(), ToolKind::Custom);
                }
            }
            Some("local_shell") => {
                out.insert("local_shell".into(), ToolKind::LocalShell);
            }
            Some("function") => {
                if let Some(n) = t.get("name").and_then(Value::as_str) {
                    out.insert(n.to_string(), ToolKind::Function);
                }
            }
            _ => {}
        }
    }
    out
}

/// Build the echo/meta block for a request.
pub fn meta_for(v: &Value, model: &str) -> ResponsesMeta {
    let mut echo = Map::new();
    for k in [
        "instructions",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "temperature",
        "top_p",
        "max_output_tokens",
        "reasoning",
        "text",
        "metadata",
        "store",
        "user",
        "previous_response_id",
        "truncation",
        "prompt_cache_key",
    ] {
        echo.insert(k.into(), v.get(k).cloned().unwrap_or(Value::Null));
    }
    if echo["tools"].is_null() {
        echo.insert("tools".into(), json!([]));
    }
    if echo["tool_choice"].is_null() {
        echo.insert("tool_choice".into(), json!("auto"));
    }
    if echo["parallel_tool_calls"].is_null() {
        echo.insert("parallel_tool_calls".into(), json!(true));
    }
    if echo["text"].is_null() {
        echo.insert("text".into(), json!({"format":{"type":"text"}}));
    }
    if echo["metadata"].is_null() {
        echo.insert("metadata".into(), json!({}));
    }
    let mut meta = ResponsesMeta {
        namespaces: namespaced_tools(v)
            .map(|(ns, name, _)| (flat_name(ns, name), (ns.to_owned(), name.to_owned())))
            .collect(),
        plaintext_args: false,
        id: gen_id("resp_"),
        created_at: now_secs(),
        model: model.to_string(),
        tool_kinds: tool_kinds(v),
        echo,
    };
    if let Some((base, model)) = model.split_once('/') {
        meta.set_wire(base, model);
    }
    meta
}

/// OpenAI Responses request → canonical chat request.
///
/// System/developer content (`instructions` and developer/system input
/// messages) is merged into one leading system message, since many
/// open-weight chat templates reject system messages after the first turn.
pub fn responses_to_chat(v: &Value) -> Result<ChatRequest, OgrError> {
    let obj = v
        .as_object()
        .ok_or_else(|| OgrError::bad_request("request body must be a JSON object"))?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| OgrError::bad_request("model is required"))?
        .to_string();
    if obj
        .get("previous_response_id")
        .is_some_and(|p| p.as_str().is_some_and(|s| !s.is_empty()))
    {
        return Err(OgrError::bad_request(
            "previous_response_id is not supported: send the full conversation in `input` (store=false)",
        )
        .with_code("unsupported_parameter"));
    }

    let mut system: Vec<String> = Vec::new();
    if let Some(i) = obj
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        system.push(i.to_string());
    }
    let mut messages: Vec<ChatMessage> = Vec::new();
    let mut pending_reasoning: Option<(String, Vec<Value>)> = None;

    fn assistant_slot<'a>(
        messages: &'a mut Vec<ChatMessage>,
        pending: &mut Option<(String, Vec<Value>)>,
        allow_merge: bool,
    ) -> &'a mut ChatMessage {
        let reuse = allow_merge && messages.last().is_some_and(|m| m.role == Role::Assistant);
        if !reuse {
            messages.push(ChatMessage {
                role: Role::Assistant,
                ..Default::default()
            });
        }
        let m = messages.last_mut().expect("just pushed");
        if let Some((text, details)) = pending.take() {
            m.extra.insert("reasoning".into(), Value::String(text));
            if !details.is_empty() {
                m.extra
                    .insert("reasoning_details".into(), Value::Array(details));
            }
        }
        m
    }

    let items: Vec<Value> = match obj.get("input") {
        Some(Value::String(s)) => vec![json!({"type":"message","role":"user","content": s})],
        Some(Value::Array(a)) => a.clone(),
        None | Some(Value::Null) => vec![],
        _ => return Err(OgrError::bad_request("input must be a string or an array")),
    };

    for item in &items {
        let ty =
            item.get("type")
                .and_then(Value::as_str)
                .unwrap_or(if item.get("role").is_some() {
                    "message"
                } else {
                    ""
                });
        match ty {
            "message" => {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                let content = message_content(item.get("content"));
                match role {
                    "system" | "developer" => {
                        let t = content.map(|c| c.to_text()).unwrap_or_default();
                        if !t.is_empty() {
                            system.push(t);
                        }
                    }
                    "assistant" => {
                        let text = content.map(|c| c.to_text()).unwrap_or_default();
                        let m = assistant_slot(&mut messages, &mut pending_reasoning, false);
                        m.content = Some(MessageContent::Text(text));
                    }
                    _ => messages.push(ChatMessage {
                        role: Role::User,
                        content,
                        ..Default::default()
                    }),
                }
            }
            "function_call" | "custom_tool_call" | "local_shell_call" => {
                let call_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let (name, args) = match ty {
                    "function_call" => (
                        {
                            let name = item["name"].as_str().unwrap_or_default();
                            item["namespace"].as_str().map_or_else(|| name.to_owned(), |ns| flat_name(ns, name))
                        },
                        item.get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}")
                            .to_string(),
                    ),
                    "custom_tool_call" => (
                        item.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                        json!({"input": item.get("input").and_then(Value::as_str).unwrap_or_default()})
                            .to_string(),
                    ),
                    _ => {
                        let a = item.get("action").cloned().unwrap_or(Value::Null);
                        let args = json!({
                            "command": a.get("command").cloned().unwrap_or(json!([])),
                            "workdir": a.get("working_directory").cloned().unwrap_or(Value::Null),
                            "timeout_ms": a.get("timeout_ms").cloned().unwrap_or(Value::Null),
                        });
                        ("local_shell".to_string(), args.to_string())
                    }
                };
                let m = assistant_slot(&mut messages, &mut pending_reasoning, true);
                m.tool_calls.get_or_insert_with(Vec::new).push(ToolCall {
                    index: None,
                    id: Some(call_id),
                    kind: Some("function".into()),
                    function: FunctionCall {
                        name: Some(name),
                        arguments: Some(args),
                    },
                });
            }
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output" => {
                messages.push(ChatMessage {
                    role: Role::Tool,
                    content: Some(MessageContent::Text(output_to_text(item.get("output")))),
                    tool_call_id: item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .map(String::from),
                    ..Default::default()
                });
            }
            "reasoning" => {
                let mut text = String::new();
                for k in ["content", "summary"] {
                    if text.is_empty() {
                        text = item
                            .get(k)
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n");
                    }
                }
                let mut details = Vec::new();
                if let Some(enc) = item.get("encrypted_content").and_then(Value::as_str) {
                    details.push(json!({"type":"reasoning.text","text": text, "signature": enc}));
                }
                let p = pending_reasoning.get_or_insert_with(|| (String::new(), Vec::new()));
                p.0.push_str(&text);
                p.1.extend(details);
            }
            // Hosted-tool calls and references have no chat equivalent.
            _ => {}
        }
    }

    // Assistant messages that carried only reasoning need some content.
    for m in &mut messages {
        if m.role == Role::Assistant && m.content.is_none() && m.tool_calls.is_none() {
            m.content = Some(MessageContent::Text(String::new()));
        }
    }
    if !system.is_empty() {
        messages.insert(0, ChatMessage::text(Role::System, system.join("\n\n")));
    }

    // Tools.
    let mut tools = Vec::new();
    let mut names = tool_kinds(v);
    let mut flattened = Vec::new();
    for (ns, name, f) in namespaced_tools(v) {
        let flat = flat_name(ns, name);
        if names.insert(flat.clone(), ToolKind::Function).is_some() {
            return Err(OgrError::bad_request("ambiguous namespaced function name"));
        }
        let mut def = f.clone();
        def["name"] = json!(flat);
        flattened.push(def);
    }
    for t in v["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(&flattened)
    {
        let ty = t.get("type").and_then(Value::as_str).unwrap_or("function");
        let def = match ty {
            "function" => {
                let mut extra = Map::new();
                if let Some(s) = t.get("strict").filter(|s| s.as_bool() == Some(true)) {
                    extra.insert("strict".into(), s.clone());
                }
                Some(FunctionDef {
                    name: t
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .into(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .map(String::from),
                    parameters: t.get("parameters").cloned().filter(|p| !p.is_null()),
                    extra,
                })
            }
            "custom" => {
                let mut desc = t
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(def) = t.pointer("/format/definition").and_then(Value::as_str) {
                    desc.push_str("\n\nThe `input` must follow this grammar:\n");
                    desc.push_str(def);
                }
                Some(FunctionDef {
                    name: t
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .into(),
                    description: Some(desc),
                    parameters: Some(custom_tool_schema()),
                    extra: Map::new(),
                })
            }
            "local_shell" => Some(FunctionDef {
                name: "local_shell".into(),
                description: Some("Runs a shell command and returns its output.".into()),
                parameters: serde_json::from_str(LOCAL_SHELL_SCHEMA).ok(),
                extra: Map::new(),
            }),
            // Hosted tools (web_search, file_search, …) are not portable.
            _ => None,
        };
        if let Some(f) = def {
            tools.push(Tool {
                kind: "function".into(),
                function: Some(f),
                extra: Map::new(),
            });
        }
    }

    let mut extra = Map::new();
    if let Some(m) = obj.get("max_output_tokens").filter(|v| !v.is_null()) {
        extra.insert("max_tokens".into(), m.clone());
    }
    for k in [
        "temperature",
        "top_p",
        "parallel_tool_calls",
        "user",
        "top_logprobs",
    ] {
        if let Some(x) = obj.get(k).filter(|v| !v.is_null()) {
            extra.insert(k.into(), x.clone());
        }
    }
    // Chat Completions returns logprobs, and takes top_logprobs, only with logprobs on.
    let include_logprobs = obj
        .get("include")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|i| i == "message.output_text.logprobs"));
    if include_logprobs || extra.contains_key("top_logprobs") {
        extra.insert("logprobs".into(), Value::Bool(true));
    }
    if tools.is_empty() {
        extra.remove("parallel_tool_calls");
    }
    match obj.get("tool_choice") {
        Some(Value::String(s)) if !tools.is_empty() => {
            extra.insert("tool_choice".into(), Value::String(s.clone()));
        }
        Some(Value::Object(o)) if !tools.is_empty() => {
            let name = o
                .get("name")
                .or_else(|| o.get("function").and_then(|f| f.get("name")))
                .and_then(Value::as_str);
            match (o.get("type").and_then(Value::as_str), name) {
                (Some("function" | "custom"), Some(n)) => {
                    extra.insert(
                        "tool_choice".into(),
                        json!({"type":"function","function":{"name": o.get("namespace").and_then(Value::as_str).map_or_else(|| n.to_owned(), |ns| flat_name(ns,n))}}),
                    );
                }
                (Some("local_shell"), _) => {
                    extra.insert(
                        "tool_choice".into(),
                        json!({"type":"function","function":{"name":"local_shell"}}),
                    );
                }
                _ => {}
            }
        }
        _ => {}
    }
    if let Some(e) = obj
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
    {
        extra.insert("reasoning_effort".into(), Value::String(e.into()));
    }
    if let Some(binding) = v
        .pointer("/reasoning/block_binding")
        .filter(|b| b.is_object())
    {
        extra.insert("reasoning_block_binding".into(), binding.clone());
    }
    if let Some(f) = obj.get("text").and_then(|t| t.get("format")) {
        match f.get("type").and_then(Value::as_str) {
            Some("json_schema") => {
                let mut js = json!({
                    "name": f.get("name").cloned().unwrap_or(json!("response")),
                    "schema": f.get("schema").cloned().unwrap_or(json!({})),
                });
                if let Some(s) = f.get("strict") {
                    js["strict"] = s.clone();
                }
                extra.insert(
                    "response_format".into(),
                    json!({"type":"json_schema","json_schema": js}),
                );
            }
            Some("json_object") => {
                extra.insert("response_format".into(), json!({"type":"json_object"}));
            }
            _ => {}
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

// ====================================================== canonical → response

pub fn usage_to_responses(u: &Usage) -> Value {
    let cached = u
        .extra
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = u
        .extra
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "input_tokens": u.prompt_tokens,
        "input_tokens_details": {"cached_tokens": cached},
        "output_tokens": u.completion_tokens,
        "output_tokens_details": {"reasoning_tokens": reasoning},
        "total_tokens": if u.total_tokens > 0 { u.total_tokens } else { u.prompt_tokens + u.completion_tokens },
    })
}

fn reasoning_item(id: &str, text: &str, signature: Option<&str>) -> Value {
    let mut item = json!({
        "id": id,
        "type": "reasoning",
        "summary": [{"type":"summary_text","text": text}],
    });
    if let Some(s) = signature {
        item["encrypted_content"] = Value::String(s.into());
    }
    item
}

/// The token logprobs of a chat choice (`logprobs.content`).
fn choice_logprobs(choice: &Map<String, Value>) -> Vec<Value> {
    choice
        .get("logprobs")
        .and_then(|l| l.get("content"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn message_item(id: &str, text: &str, status: &str, logprobs: &[Value]) -> Value {
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "status": status,
        "content": [{"type":"output_text","text": text,"annotations": [],"logprobs": logprobs}],
    })
}

fn call_item(meta: &ResponsesMeta, id: &str, call_id: &str, name: &str, args: &str) -> Value {
    match meta.kind(name) {
        ToolKind::Custom => {
            let parsed: Value = serde_json::from_str(args).unwrap_or(Value::Null);
            let input = parsed
                .get("input")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| args.to_string());
            json!({"id": id, "type":"custom_tool_call","status":"completed","call_id": call_id,"name": name,"input": input})
        }
        ToolKind::LocalShell => {
            let a: Value = serde_json::from_str(args).unwrap_or(json!({}));
            let command = match a.get("command") {
                Some(Value::String(s)) => json!(["bash", "-lc", s]),
                Some(c) => c.clone(),
                None => json!([]),
            };
            json!({"id": id, "type":"local_shell_call","status":"completed","call_id": call_id,
                   "action": {"type":"exec","command": command,
                              "working_directory": a.get("workdir").cloned().unwrap_or(Value::Null),
                              "timeout_ms": a.get("timeout_ms").cloned().unwrap_or(Value::Null),
                              "env": {}}})
        }
        ToolKind::Function => {
            let mut item = json!({
                "id": id, "type":"function_call","status":"completed",
                "call_id": call_id, "name": name, "arguments": args,
            });
            if let Some((ns, original)) = meta.namespaces.get(name) {
                item["namespace"] = json!(ns);
                item["name"] = json!(original);
                if meta.plaintext_args {
                    item["encrypted_function_args"] = json!([]);
                }
            }
            item
        }
    }
}

fn first_signature(extra: &Map<String, Value>) -> Option<String> {
    extra
        .get("reasoning_details")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|d| d.get("signature")?.as_str().map(String::from))
}

fn response_object(
    meta: &ResponsesMeta,
    status: &str,
    output: Vec<Value>,
    usage: Option<&Usage>,
) -> Value {
    let mut v = json!({
        "id": meta.id,
        "object": "response",
        "created_at": meta.created_at,
        "status": status,
        "model": meta.model,
        "output": output,
        "usage": usage.map(usage_to_responses).unwrap_or(Value::Null),
        "error": null,
        "incomplete_details": if status == "incomplete" { json!({"reason":"max_output_tokens"}) } else { Value::Null },
    });
    if let Some(o) = v.as_object_mut() {
        for (k, x) in &meta.echo {
            o.entry(k.clone()).or_insert_with(|| x.clone());
        }
    }
    v
}

/// Non-streaming chat response → Responses API response object.
pub fn chat_to_responses_response(resp: &ChatResponse, meta: &ResponsesMeta) -> Value {
    let mut output = Vec::new();
    let mut status = "completed";
    if let Some(c) = resp.choices.first() {
        let m = &c.message;
        if let Some(r) = m
            .extra
            .get("reasoning")
            .or_else(|| m.extra.get("reasoning_content"))
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
        {
            output.push(reasoning_item(
                &gen_id("rs_"),
                r,
                first_signature(&m.extra).as_deref(),
            ));
        }
        let text = m.text_content();
        if !text.is_empty() {
            output.push(message_item(
                &gen_id("msg_"),
                &text,
                "completed",
                &choice_logprobs(&c.extra),
            ));
        }
        for tc in m.tool_calls.iter().flatten() {
            output.push(call_item(
                meta,
                &gen_id("fc_"),
                tc.id.as_deref().unwrap_or_default(),
                tc.function.name.as_deref().unwrap_or_default(),
                tc.function.arguments.as_deref().unwrap_or("{}"),
            ));
        }
        if c.finish_reason.as_deref() == Some("length") {
            status = "incomplete";
        }
    }
    let mut meta = meta.clone();
    if !resp.model.is_empty() {
        meta.model = resp.model.clone();
    }
    response_object(&meta, status, output, resp.usage.as_ref())
}

// ================================================================ streaming

#[derive(Debug)]
enum Open {
    Reasoning {
        id: String,
        text: String,
        sig: Option<String>,
    },
    Message {
        id: String,
        text: String,
        logprobs: Vec<Value>,
    },
    Call {
        tool_index: u32,
        id: String,
        call_id: String,
        name: String,
        args: String,
    },
}

/// Converts canonical chunks into Responses API stream events. Each event is
/// a JSON object with `type` (also used as the SSE `event:` name).
#[derive(Debug)]
pub struct ResponsesStreamEncoder {
    meta: ResponsesMeta,
    seq: u64,
    started: bool,
    open: Option<Open>,
    output: Vec<Value>,
    finish: Option<String>,
    usage: Option<Usage>,
    closed_tools: Vec<u32>,
}

impl ResponsesStreamEncoder {
    pub fn new(meta: ResponsesMeta) -> Self {
        Self {
            meta,
            seq: 0,
            started: false,
            open: None,
            output: Vec::new(),
            finish: None,
            usage: None,
            closed_tools: Vec::new(),
        }
    }

    fn ev(&mut self, ty: &str, mut body: Value) -> Value {
        body["type"] = Value::String(ty.into());
        body["sequence_number"] = json!(self.seq);
        self.seq += 1;
        body
    }

    fn output_index(&self) -> usize {
        self.output.len()
    }

    fn start(&mut self, out: &mut Vec<Value>) {
        if self.started {
            return;
        }
        self.started = true;
        let r = response_object(&self.meta, "in_progress", vec![], None);
        out.push(self.ev("response.created", json!({"response": r})));
        let r = response_object(&self.meta, "in_progress", vec![], None);
        out.push(self.ev("response.in_progress", json!({"response": r})));
    }

    fn close(&mut self, out: &mut Vec<Value>) {
        let Some(open) = self.open.take() else { return };
        let oi = self.output_index();
        let item = match open {
            Open::Reasoning { id, text, sig } => {
                let part = json!({"type":"summary_text","text": text});
                out.push(self.ev(
                    "response.reasoning_summary_text.done",
                    json!({"item_id": id, "output_index": oi, "summary_index": 0, "text": text}),
                ));
                out.push(self.ev(
                    "response.reasoning_summary_part.done",
                    json!({"item_id": id, "output_index": oi, "summary_index": 0, "part": part}),
                ));
                reasoning_item(&id, &text, sig.as_deref())
            }
            Open::Message { id, text, logprobs } => {
                let part = json!({"type":"output_text","text": text,"annotations": [],"logprobs": logprobs});
                out.push(self.ev(
                    "response.output_text.done",
                    json!({"item_id": id, "output_index": oi, "content_index": 0, "text": text, "logprobs": logprobs}),
                ));
                out.push(self.ev(
                    "response.content_part.done",
                    json!({"item_id": id, "output_index": oi, "content_index": 0, "part": part}),
                ));
                message_item(&id, &text, "completed", &logprobs)
            }
            Open::Call {
                tool_index,
                id,
                call_id,
                name,
                args,
            } => {
                self.closed_tools.push(tool_index);
                let args = if args.trim().is_empty() {
                    "{}".to_string()
                } else {
                    args
                };
                let item = call_item(&self.meta, &id, &call_id, &name, &args);
                match self.meta.kind(&name) {
                    ToolKind::Function => {
                        out.push(self.ev(
                            "response.function_call_arguments.done",
                            json!({"item_id": id, "output_index": oi, "arguments": args}),
                        ));
                    }
                    ToolKind::Custom => {
                        // Custom/shell items are announced only once complete.
                        let mut added = item.clone();
                        added["status"] = json!("in_progress");
                        out.push(self.ev(
                            "response.output_item.added",
                            json!({"output_index": oi, "item": added}),
                        ));
                        let input = item["input"].clone();
                        out.push(self.ev(
                            "response.custom_tool_call_input.done",
                            json!({"item_id": id, "output_index": oi, "input": input}),
                        ));
                    }
                    ToolKind::LocalShell => {
                        let mut added = item.clone();
                        added["status"] = json!("in_progress");
                        out.push(self.ev(
                            "response.output_item.added",
                            json!({"output_index": oi, "item": added}),
                        ));
                    }
                }
                item
            }
        };
        out.push(self.ev(
            "response.output_item.done",
            json!({"output_index": oi, "item": item}),
        ));
        self.output.push(item);
    }

    pub fn push(&mut self, chunk: &ChatChunk) -> Vec<Value> {
        let mut out = Vec::new();
        self.start(&mut out);
        if !chunk.model.is_empty() {
            self.meta.model = chunk.model.clone();
        }
        if let Some(u) = &chunk.usage {
            self.usage = Some(u.clone());
        }
        for c in chunk.choices.iter().filter(|c| c.index == 0) {
            let d = &c.delta;
            if let Some(r) = d
                .extra
                .get("reasoning")
                .or_else(|| d.extra.get("reasoning_content"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !matches!(self.open, Some(Open::Reasoning { .. })) {
                    self.close(&mut out);
                    let id = gen_id("rs_");
                    let oi = self.output_index();
                    out.push(self.ev(
                        "response.output_item.added",
                        json!({"output_index": oi, "item": {"id": id, "type":"reasoning","summary": []}}),
                    ));
                    out.push(self.ev(
                        "response.reasoning_summary_part.added",
                        json!({"item_id": id, "output_index": oi, "summary_index": 0, "part": {"type":"summary_text","text":""}}),
                    ));
                    self.open = Some(Open::Reasoning {
                        id,
                        text: String::new(),
                        sig: None,
                    });
                }
                let oi = self.output_index();
                let id = match &mut self.open {
                    Some(Open::Reasoning { id, text, .. }) => {
                        text.push_str(r);
                        id.clone()
                    }
                    _ => unreachable!(),
                };
                out.push(self.ev(
                    "response.reasoning_summary_text.delta",
                    json!({"item_id": id, "output_index": oi, "summary_index": 0, "delta": r}),
                ));
            }
            if let Some(Open::Reasoning { sig, .. }) = &mut self.open
                && let Some(s) = first_signature(&d.extra)
            {
                *sig = Some(s);
            }
            if let Some(t) = d.content.as_deref().filter(|t| !t.is_empty()) {
                if !matches!(self.open, Some(Open::Message { .. })) {
                    self.close(&mut out);
                    let id = gen_id("msg_");
                    let oi = self.output_index();
                    out.push(self.ev(
                        "response.output_item.added",
                        json!({"output_index": oi, "item": {"id": id, "type":"message","role":"assistant","status":"in_progress","content": []}}),
                    ));
                    out.push(self.ev(
                        "response.content_part.added",
                        json!({"item_id": id, "output_index": oi, "content_index": 0, "part": {"type":"output_text","text":"","annotations": [],"logprobs": []}}),
                    ));
                    self.open = Some(Open::Message {
                        id,
                        text: String::new(),
                        logprobs: Vec::new(),
                    });
                }
                let oi = self.output_index();
                let lp = choice_logprobs(&c.extra);
                let id = match &mut self.open {
                    Some(Open::Message { id, text, logprobs }) => {
                        text.push_str(t);
                        logprobs.extend(lp.iter().cloned());
                        id.clone()
                    }
                    _ => unreachable!(),
                };
                out.push(self.ev(
                    "response.output_text.delta",
                    json!({"item_id": id, "output_index": oi, "content_index": 0, "delta": t, "logprobs": lp}),
                ));
            }
            for tc in d.tool_calls.iter().flatten() {
                let ti = tc.index.unwrap_or(0);
                if self.closed_tools.contains(&ti) {
                    continue;
                }
                let is_current =
                    matches!(&self.open, Some(Open::Call { tool_index, .. }) if *tool_index == ti);
                if !is_current {
                    self.close(&mut out);
                    let id = gen_id("fc_");
                    let call_id = tc.id.clone().unwrap_or_else(|| gen_id("call_"));
                    let name = tc.function.name.clone().unwrap_or_default();
                    if self.meta.kind(&name) == ToolKind::Function {
                        let oi = self.output_index();
                        let mut item = call_item(&self.meta, &id, &call_id, &name, "");
                        item["status"] = json!("in_progress");
                        out.push(self.ev(
                            "response.output_item.added",
                            json!({"output_index": oi, "item": item}),
                        ));
                    }
                    self.open = Some(Open::Call {
                        tool_index: ti,
                        id,
                        call_id,
                        name,
                        args: String::new(),
                    });
                }
                if let Some(a) = tc.function.arguments.as_deref().filter(|a| !a.is_empty()) {
                    let oi = self.output_index();
                    let (id, function) = match &mut self.open {
                        Some(Open::Call { id, args, name, .. }) => {
                            args.push_str(a);
                            (
                                id.clone(),
                                self.meta
                                    .tool_kinds
                                    .get(name.as_str())
                                    .is_none_or(|k| *k == ToolKind::Function),
                            )
                        }
                        _ => unreachable!(),
                    };
                    if function {
                        out.push(self.ev(
                            "response.function_call_arguments.delta",
                            json!({"item_id": id, "output_index": oi, "delta": a}),
                        ));
                    }
                }
            }
            if let Some(f) = &c.finish_reason {
                self.finish = Some(f.clone());
            }
        }
        out
    }

    /// Terminal events after a successful stream.
    pub fn finish(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        self.start(&mut out);
        self.close(&mut out);
        let incomplete = self.finish.as_deref() == Some("length");
        let status = if incomplete {
            "incomplete"
        } else {
            "completed"
        };
        let r = response_object(&self.meta, status, self.output.clone(), self.usage.as_ref());
        let ty = if incomplete {
            "response.incomplete"
        } else {
            "response.completed"
        };
        out.push(self.ev(ty, json!({"response": r})));
        out
    }

    /// Terminal events after a failure mid-stream (or before the first chunk).
    pub fn fail(&mut self, err: &OgrError) -> Vec<Value> {
        let mut out = Vec::new();
        self.start(&mut out);
        let mut r = response_object(
            &self.meta,
            "failed",
            self.output.clone(),
            self.usage.as_ref(),
        );
        r["error"] = json!({
            "code": err.error.code.clone().or_else(|| err.error.kind.clone()).unwrap_or_else(|| "server_error".into()),
            "message": err.error.message,
        });
        out.push(self.ev("response.failed", json!({"response": r})));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codex_like_request() -> Value {
        json!({
            "model": "vllm/qwen",
            "instructions": "You are Codex.",
            "input": [
                {"type":"message","role":"developer","content":[{"type":"input_text","text":"sandbox: workspace-write"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"list files"}]},
                {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"I should run ls"}],"encrypted_content":null},
                {"type":"function_call","id":"fc_1","call_id":"call_1","name":"shell","arguments":"{\"command\":[\"ls\"]}"},
                {"type":"function_call_output","call_id":"call_1","output":"a.txt\nb.txt"},
                {"type":"custom_tool_call","call_id":"call_2","name":"apply_patch","input":"*** Begin Patch"},
                {"type":"custom_tool_call_output","call_id":"call_2","output":"ok"},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}
            ],
            "tools": [
                {"type":"function","name":"shell","description":"run","parameters":{"type":"object","properties":{"command":{"type":"array","items":{"type":"string"}}}},"strict":false},
                {"type":"custom","name":"apply_patch","description":"patch","format":{"type":"grammar","syntax":"lark","definition":"start: x"}},
                {"type":"web_search"}
            ],
            "tool_choice": "auto",
            "parallel_tool_calls": false,
            "reasoning": {"effort":"medium","summary":"auto"},
            "store": false,
            "stream": true,
            "include": ["reasoning.encrypted_content"],
            "prompt_cache_key": "abc"
        })
    }

    #[test]
    fn responses_request_to_chat() {
        let r = responses_to_chat(&codex_like_request()).unwrap();
        assert!(r.is_stream());
        assert_eq!(r.messages[0].role, Role::System);
        assert_eq!(
            r.messages[0].text_content(),
            "You are Codex.\n\nsandbox: workspace-write"
        );
        assert_eq!(r.messages[1].role, Role::User);
        let a = &r.messages[2];
        assert_eq!(a.role, Role::Assistant);
        assert_eq!(a.extra["reasoning"], "I should run ls");
        assert_eq!(
            a.tool_calls.as_ref().unwrap()[0].id.as_deref(),
            Some("call_1")
        );
        assert_eq!(r.messages[3].role, Role::Tool);
        assert_eq!(r.messages[3].text_content(), "a.txt\nb.txt");
        let c = &r.messages[4].tool_calls.as_ref().unwrap()[0];
        assert_eq!(
            c.function.arguments.as_deref(),
            Some(r#"{"input":"*** Begin Patch"}"#)
        );
        assert_eq!(r.messages[6].text_content(), "done");
        let tools = r.tools.as_ref().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(
            tools[1]
                .function
                .as_ref()
                .unwrap()
                .parameters
                .as_ref()
                .unwrap()["required"],
            json!(["input"])
        );
        assert_eq!(r.extra["reasoning_effort"], "medium");
        assert_eq!(r.extra["parallel_tool_calls"], false);
        assert!(r.extra.get("store").is_none());
    }

    #[test]
    fn rejects_previous_response_id() {
        let e =
            responses_to_chat(&json!({"model":"m","input":"hi","previous_response_id":"resp_1"}))
                .unwrap_err();
        assert_eq!(e.status(), 400);
    }

    #[test]
    fn chat_response_to_responses() {
        let req = codex_like_request();
        let meta = meta_for(&req, "vllm/qwen");
        let resp: ChatResponse = serde_json::from_value(json!({
            "id":"c","model":"qwen","choices":[{"index":0,"finish_reason":"tool_calls","message":{
                "role":"assistant","content":"Applying","reasoning":"think",
                "tool_calls":[
                    {"id":"call_9","type":"function","function":{"name":"apply_patch","arguments":"{\"input\":\"*** Begin Patch\\n\"}"}},
                    {"id":"call_8","type":"function","function":{"name":"shell","arguments":"{\"command\":[\"ls\"]}"}}
                ]}}],
            "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}
        })).unwrap();
        let v = chat_to_responses_response(&resp, &meta);
        assert_eq!(v["object"], "response");
        assert_eq!(v["status"], "completed");
        let out = v["output"].as_array().unwrap();
        assert_eq!(out[0]["type"], "reasoning");
        assert_eq!(out[0]["summary"][0]["text"], "think");
        assert_eq!(out[1]["type"], "message");
        assert_eq!(out[1]["content"][0]["text"], "Applying");
        assert_eq!(out[2]["type"], "custom_tool_call");
        assert_eq!(out[2]["input"], "*** Begin Patch\n");
        assert_eq!(out[3]["type"], "function_call");
        assert_eq!(out[3]["call_id"], "call_8");
        assert_eq!(v["usage"]["input_tokens"], 10);
        assert_eq!(v["usage"]["total_tokens"], 15);
        assert_eq!(v["parallel_tool_calls"], false);
    }

    #[test]
    fn stream_encoder_event_sequence() {
        let meta = meta_for(&codex_like_request(), "m");
        let mut enc = ResponsesStreamEncoder::new(meta);
        let chunks: Vec<ChatChunk> = [
            json!({"id":"c","model":"m","choices":[{"index":0,"delta":{"role":"assistant","reasoning":"hmm"}}]}),
            json!({"id":"c","model":"m","choices":[{"index":0,"delta":{"content":"Hi"}}]}),
            json!({"id":"c","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":"}}]}}]}),
            json!({"id":"c","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"[\"ls\"]}"}}]}}]}),
            json!({"id":"c","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_2","type":"function","function":{"name":"apply_patch","arguments":"{\"input\":\"x\"}"}}]}}]}),
            json!({"id":"c","model":"m","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"id":"c","model":"m","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}),
        ]
        .into_iter()
        .map(|v| serde_json::from_value(v).unwrap())
        .collect();
        let mut evs = Vec::new();
        for c in &chunks {
            evs.extend(enc.push(c));
        }
        evs.extend(enc.finish());
        let types: Vec<&str> = evs.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            [
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_text.done",
                "response.reasoning_summary_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.custom_tool_call_input.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        for (i, e) in evs.iter().enumerate() {
            assert_eq!(e["sequence_number"], i as u64);
        }
        let done = evs.last().unwrap();
        let out = done["response"]["output"].as_array().unwrap();
        assert_eq!(out.len(), 4);
        assert_eq!(out[2]["arguments"], "{\"command\":[\"ls\"]}");
        assert_eq!(out[2]["output_index"], Value::Null);
        assert_eq!(out[3]["type"], "custom_tool_call");
        assert_eq!(out[3]["input"], "x");
        assert_eq!(done["response"]["usage"]["output_tokens"], 4);
        assert_eq!(evs[18]["output_index"], 2);
    }

    #[test]
    fn stream_failure_event() {
        let mut enc = ResponsesStreamEncoder::new(meta_for(&json!({"model":"m"}), "m"));
        let evs = enc.fail(&OgrError::upstream(500, "boom", None));
        assert_eq!(evs.last().unwrap()["type"], "response.failed");
        assert_eq!(evs.last().unwrap()["response"]["error"]["message"], "boom");
    }

    // Bifrost #9905: logprobs survive Responses <-> chat.
    #[test]
    fn logprobs_survive_conversion() {
        let body = json!({"model":"m","input":"x","top_logprobs":2,"include":["message.output_text.logprobs"]});
        let req = responses_to_chat(&body).unwrap();
        let meta = meta_for(&body, "m");
        assert_eq!(req.extra["logprobs"], true);
        assert_eq!(req.extra["top_logprobs"], 2);
        let lp = json!([{"token":"hi","logprob":-0.1,"bytes":[104,105],"top_logprobs":[]}]);
        let resp: ChatResponse = serde_json::from_value(json!({"id":"c","model":"m","choices":[{"index":0,
            "message":{"role":"assistant","content":"hi"},"logprobs":{"content":lp},"finish_reason":"stop"}]}))
        .unwrap();
        let out = chat_to_responses_response(&resp, &meta);
        assert_eq!(out["output"][0]["content"][0]["logprobs"], lp);

        let mut enc = ResponsesStreamEncoder::new(meta);
        let chunk: ChatChunk =
            serde_json::from_value(json!({"id":"c","model":"m","choices":[{"index":0,
            "delta":{"content":"hi"},"logprobs":{"content":lp}}]}))
            .unwrap();
        let mut evs = enc.push(&chunk);
        evs.extend(enc.finish());
        let find = |ty: &str| evs.iter().find(|e| e["type"] == ty).unwrap().clone();
        assert_eq!(find("response.output_text.delta")["logprobs"], lp);
        assert_eq!(find("response.output_text.done")["logprobs"], lp);
        assert_eq!(
            find("response.output_item.done")["item"]["content"][0]["logprobs"],
            lp
        );
        // Without the include nothing is asked of the model.
        let req = responses_to_chat(&json!({"model":"m","input":"x"})).unwrap();
        assert!(!req.extra.contains_key("logprobs"));
    }
}

// Bifrost #10925, #11001: translated collaboration calls contain plaintext.
#[test]
fn bifrost_codex_namespaces() {
    let v = json!({"model":"gemini/m","input":[{"type":"function_call","name":"spawn_agent","namespace":"collaboration",
        "call_id":"a","arguments":"{}","encrypted_function_args":["sealed"]}],
        "tools":[{"type":"namespace","name":"collaboration","tools":[{"type":"function","name":"spawn_agent","parameters":{"type":"object"}}]}]});
    let req = responses_to_chat(&v).unwrap();
    let body = serde_json::to_value(&req).unwrap();
    let flat = body["tools"][0]["function"]["name"].as_str().unwrap();
    assert_eq!(
        body["messages"][0]["tool_calls"][0]["function"]["name"],
        flat
    );
    assert!(!body.to_string().contains("sealed"));
    let meta = meta_for(&v, "gemini/m");
    let item = call_item(&meta, "fc_a", "a", flat, "{}");
    assert_eq!(item["name"], "spawn_agent");
    assert_eq!(item["namespace"], "collaboration");
    assert_eq!(item["encrypted_function_args"], json!([]));
    let mut encoder = ResponsesStreamEncoder::new(meta);
    let chunk = serde_json::from_value(json!({"id":"c","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"id":"a","index":0,"type":"function","function":{"name":flat,"arguments":"{}"}}]}}]})).unwrap();
    let mut events = encoder.push(&chunk);
    events.extend(encoder.finish());
    for ty in ["response.output_item.added", "response.output_item.done"] {
        let event = events.iter().find(|e| e["type"] == ty).unwrap();
        assert_eq!(event["item"]["namespace"], "collaboration");
        assert_eq!(event["item"]["encrypted_function_args"], json!([]));
    }
    assert!(
        call_item(&meta_for(&v, "deepseek/m"), "fc_a", "a", flat, "{}")
            .get("encrypted_function_args")
            .is_none()
    );
}
