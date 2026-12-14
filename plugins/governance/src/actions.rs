//! Rule actions: what a matched routing rule does to the request besides
//! choosing its target. Ported from vLLM Semantic Router's route plugins
//! `system_prompt` (`pkg/llmprotocol/request_instructions.go` `SetSystemInstruction`),
//! `header_mutation` (`pkg/pluginruntime/headers.go`), `request_params`
//! (`pkg/pluginruntime/request_params.go`, `pkg/llmprotocol/request_mutations.go`),
//! `fast_response` (`pkg/config/plugin_config.go`) and the `tools` policy
//! (`pkg/extproc/req_filter_tools.go`, `pkg/config/tools_plugin.go`) (Apache-2.0) at
//! 42578dd5b; re-implemented in Rust, changes: actions sit on the routing rule (one
//! mechanism), act on OGR's chat request, headers go to the upstream provider call;
//! model-picked tool selection is not ported.
//!
//! Copyright 2025 vLLM Semantic Router.
//!
//! | `type` | Fields | Effect |
//! | --- | --- | --- |
//! | `system_prompt` | `system_prompt`, `mode` (`insert` default, `replace`) | insert: before the first system message's text (a new one when none); replace: one system message instead of every system and developer message |
//! | `header_mutation` | `add`, `update` (`[{name, value}]`), `delete` (`[name]`) | headers on the upstream provider request (`add` appends, `update` sets, `delete` removes) |
//! | `request_params` | `blocked_params`, `default_max_tokens`, `max_tokens_limit`, `max_n`, `set` | strip parameters, default or cap `max_tokens`/`max_completion_tokens`, cap `n`, set parameters (e.g. `reasoning_effort`) |
//! | `fast_response` | `message`, `block` | answer with `message` without calling a model; `block` refuses with HTTP 400 and `message` instead |
//! | `tools` | `mode` (`passthrough`, `filtered`, `none`), `allow_tools`, `block_tools` | keep only allowed tools (block wins), or remove all tools |
//!
//! Actions compile with the rule set; a rule without actions pays nothing.

use ogr_core::Context;
use ogr_schemas::{
    ChatMessage, ChatRequest, ChatResponse, Choice, ContentPart, MessageContent, OgrError, Role,
};
use serde_json::{Map, Value, json};

/// `Context::values` key: headers the upstream provider request carries
/// (`{"set": {name: value}, "append": [[name, value]], "remove": [name]}`).
pub const OUTBOUND_HEADERS: &str = ogr_core::OUTBOUND_HEADERS_KEY;
/// `Context::values` key: the action types applied to the request.
pub const CTX_KEY: &str = "routing_actions";

pub const TYPES: [&str; 5] = [
    "system_prompt",
    "header_mutation",
    "request_params",
    "fast_response",
    "tools",
];
const MAX_ACTIONS: usize = 16;
const MAX_TEXT: usize = 32 * 1024;
/// Headers an action may not touch: the gateway or the provider owns them.
const RESERVED_HEADERS: [&str; 6] = [
    "authorization",
    "x-api-key",
    "api-key",
    "content-length",
    "host",
    "content-type",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolsMode {
    Passthrough,
    Filtered,
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    SystemPrompt {
        prompt: String,
        replace: bool,
    },
    Headers {
        add: Vec<(String, String)>,
        update: Vec<(String, String)>,
        delete: Vec<String>,
    },
    RequestParams {
        blocked: Vec<String>,
        default_max_tokens: Option<u64>,
        max_tokens_limit: Option<u64>,
        max_n: Option<u64>,
        set: Map<String, Value>,
    },
    FastResponse {
        message: String,
        block: bool,
    },
    Tools {
        mode: ToolsMode,
        allow: Vec<String>,
        block: Vec<String>,
    },
}

impl Action {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SystemPrompt { .. } => "system_prompt",
            Self::Headers { .. } => "header_mutation",
            Self::RequestParams { .. } => "request_params",
            Self::FastResponse { .. } => "fast_response",
            Self::Tools { .. } => "tools",
        }
    }

    /// Whether the action answers the request itself.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::FastResponse { .. })
    }
}

fn known(o: &Map<String, Value>, fields: &[&str], what: &str) -> Result<(), String> {
    match o.keys().find(|k| !fields.contains(&k.as_str())) {
        Some(k) => Err(format!("{what}: unknown field {k:?}")),
        None => Ok(()),
    }
}

fn text(o: &Map<String, Value>, k: &str, what: &str) -> Result<String, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) if s.len() <= MAX_TEXT => Ok(s.clone()),
        Some(Value::String(_)) => Err(format!("{what}.{k} must be at most {MAX_TEXT} bytes")),
        Some(_) => Err(format!("{what}.{k} must be a string")),
    }
}

fn names(o: &Map<String, Value>, k: &str, what: &str) -> Result<Vec<String>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("{what}.{k} must be an array of non-empty strings"))
            })
            .collect(),
        Some(_) => Err(format!("{what}.{k} must be an array of strings")),
    }
}

fn positive(o: &Map<String, Value>, k: &str, what: &str) -> Result<Option<u64>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| format!("{what}.{k} must be a positive integer")),
    }
}

fn header_name(name: &str, what: &str) -> Result<String, String> {
    let n = name.trim().to_ascii_lowercase();
    let valid = !n.is_empty()
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    if !valid {
        return Err(format!("{what}: {name:?} is not a valid header name"));
    }
    if RESERVED_HEADERS.contains(&n.as_str()) {
        return Err(format!(
            "{what}: header {name:?} is set by the gateway and cannot be changed"
        ));
    }
    Ok(n)
}

fn pairs(o: &Map<String, Value>, k: &str, what: &str) -> Result<Vec<(String, String)>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => a
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let w = format!("{what}.{k}[{i}]");
                let p = v
                    .as_object()
                    .ok_or_else(|| format!("{w} must be {{name, value}}"))?;
                known(p, &["name", "value"], &w)?;
                let name = header_name(p.get("name").and_then(Value::as_str).unwrap_or(""), &w)?;
                let value = p
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("{w}.value must be a string"))?;
                if value.contains(['\r', '\n']) {
                    return Err(format!("{w}.value must be one line"));
                }
                Ok((name, value.to_string()))
            })
            .collect(),
        Some(_) => Err(format!("{what}.{k} must be an array of {{name, value}}")),
    }
}

/// Parse one action document.
pub fn parse(v: &Value, what: &str) -> Result<Action, String> {
    let o = v
        .as_object()
        .ok_or_else(|| format!("{what} must be an object with a type"))?;
    let kind = o.get("type").and_then(Value::as_str).unwrap_or("");
    let a = match kind {
        "system_prompt" => {
            known(o, &["type", "system_prompt", "mode"], what)?;
            let prompt = text(o, "system_prompt", what)?;
            if prompt.trim().is_empty() {
                return Err(format!("{what}.system_prompt is required"));
            }
            let replace = match o.get("mode").and_then(Value::as_str).unwrap_or("insert") {
                "insert" | "" => false,
                "replace" => true,
                m => return Err(format!("{what}.mode must be insert or replace, not {m:?}")),
            };
            Action::SystemPrompt { prompt, replace }
        }
        "header_mutation" => {
            known(o, &["type", "add", "update", "delete"], what)?;
            let delete = names(o, "delete", what)?
                .iter()
                .map(|n| header_name(n, what))
                .collect::<Result<Vec<_>, _>>()?;
            let a = Action::Headers {
                add: pairs(o, "add", what)?,
                update: pairs(o, "update", what)?,
                delete,
            };
            if let Action::Headers {
                add,
                update,
                delete,
            } = &a
                && add.is_empty()
                && update.is_empty()
                && delete.is_empty()
            {
                return Err(format!("{what}: add, update or delete a header"));
            }
            a
        }
        "request_params" => {
            known(
                o,
                &[
                    "type",
                    "blocked_params",
                    "default_max_tokens",
                    "max_tokens_limit",
                    "max_n",
                    "set",
                ],
                what,
            )?;
            let blocked = names(o, "blocked_params", what)?;
            if let Some(b) = blocked
                .iter()
                .find(|b| matches!(b.as_str(), "model" | "messages"))
            {
                return Err(format!("{what}: {b:?} cannot be blocked"));
            }
            let set = match o.get("set") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(m)) => m.clone(),
                Some(_) => return Err(format!("{what}.set must be an object of parameters")),
            };
            if let Some(k) = set.keys().find(|k| {
                matches!(
                    k.as_str(),
                    "model" | "messages" | "stream" | "tools" | "fallbacks"
                )
            }) {
                return Err(format!("{what}.set cannot set {k:?}"));
            }
            Action::RequestParams {
                blocked,
                default_max_tokens: positive(o, "default_max_tokens", what)?,
                max_tokens_limit: positive(o, "max_tokens_limit", what)?,
                max_n: positive(o, "max_n", what)?,
                set,
            }
        }
        "fast_response" => {
            known(o, &["type", "message", "block"], what)?;
            let message = text(o, "message", what)?;
            if message.trim().is_empty() {
                return Err(format!("{what}.message is required"));
            }
            let block = match o.get("block") {
                None | Some(Value::Null) => false,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| format!("{what}.block must be a boolean"))?,
            };
            Action::FastResponse { message, block }
        }
        "tools" => {
            known(o, &["type", "mode", "allow_tools", "block_tools"], what)?;
            let mode = match o.get("mode").and_then(Value::as_str).unwrap_or("filtered") {
                "passthrough" => ToolsMode::Passthrough,
                "filtered" | "" => ToolsMode::Filtered,
                "none" => ToolsMode::None,
                m => {
                    return Err(format!(
                        "{what}.mode must be passthrough, filtered or none, not {m:?}"
                    ));
                }
            };
            Action::Tools {
                mode,
                allow: names(o, "allow_tools", what)?,
                block: names(o, "block_tools", what)?,
            }
        }
        "" => return Err(format!("{what}.type is required ({})", TYPES.join(", "))),
        other => {
            return Err(format!(
                "{what}.type {other:?} is not an action ({})",
                TYPES.join(", ")
            ));
        }
    };
    Ok(a)
}

/// Validate a rule's `actions` (API bodies): `null` or an array of actions,
/// at most one of each type and one `fast_response`.
pub fn validate(v: Option<&Value>) -> Result<(), String> {
    compile(v).map(|_| ())
}

/// Compile a rule's `actions`.
pub fn compile(v: Option<&Value>) -> Result<Vec<Action>, String> {
    let list = match v {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("actions must be an array of {type, …}".into()),
    };
    if list.len() > MAX_ACTIONS {
        return Err(format!("at most {MAX_ACTIONS} actions"));
    }
    let mut out: Vec<Action> = Vec::with_capacity(list.len());
    for (i, v) in list.iter().enumerate() {
        let a = parse(v, &format!("actions[{i}]"))?;
        if out.iter().any(|x| x.kind() == a.kind()) {
            return Err(format!("actions[{i}]: one {} action per rule", a.kind()));
        }
        out.push(a);
    }
    Ok(out)
}

/// What applying a rule's actions decided.
#[derive(Debug)]
pub enum Applied {
    Continue,
    /// Answer with this response; no model is called.
    Respond(Box<ChatResponse>),
    Refuse(OgrError),
}

/// Apply actions in order. Effects on headers are recorded in the context
/// for the provider call; the applied action types go to `routing_actions`.
pub fn apply(actions: &[&Action], ctx: &mut Context, req: &mut ChatRequest) -> Applied {
    let mut applied: Vec<Value> = Vec::new();
    let mut outcome = Applied::Continue;
    for a in actions {
        match a {
            Action::SystemPrompt { prompt, replace } => system_prompt(req, prompt, *replace),
            Action::Headers {
                add,
                update,
                delete,
            } => headers(ctx, add, update, delete),
            Action::RequestParams {
                blocked,
                default_max_tokens,
                max_tokens_limit,
                max_n,
                set,
            } => {
                request_params(
                    req,
                    blocked,
                    *default_max_tokens,
                    *max_tokens_limit,
                    *max_n,
                    set,
                );
            }
            Action::Tools { mode, allow, block } => tools(req, *mode, allow, block),
            Action::FastResponse { message, block } => {
                if matches!(outcome, Applied::Continue) {
                    outcome = if *block {
                        Applied::Refuse(
                            OgrError::gateway(400, "fast_response", message.clone())
                                .with_code("routing_fast_response"),
                        )
                    } else {
                        Applied::Respond(Box::new(fast_response(req, message)))
                    };
                }
            }
        }
        applied.push(json!(a.kind()));
    }
    if !applied.is_empty() {
        ctx.values.insert(CTX_KEY.into(), Value::Array(applied));
    }
    outcome
}

fn content_text(c: &MessageContent) -> String {
    c.to_text()
}

/// vllm-sr `SetSystemInstruction`: insert prepends the prompt to the first
/// system message (a new first message when there is none); replace leaves
/// one system message with the prompt and drops the caller's system and
/// developer messages.
pub fn system_prompt(req: &mut ChatRequest, prompt: &str, replace: bool) {
    if replace {
        req.messages
            .retain(|m| !matches!(m.role, Role::System | Role::Developer));
        req.messages
            .insert(0, ChatMessage::text(Role::System, prompt));
        return;
    }
    if let Some(m) = req.messages.iter_mut().find(|m| m.role == Role::System) {
        match &mut m.content {
            Some(MessageContent::Parts(parts)) => {
                parts.insert(
                    0,
                    ContentPart {
                        kind: "text".into(),
                        text: Some(prompt.to_string()),
                        ..Default::default()
                    },
                );
            }
            Some(c) => {
                let old = content_text(c);
                *c = MessageContent::Text(if old.is_empty() {
                    prompt.to_string()
                } else {
                    format!("{prompt}\n\n{old}")
                });
            }
            None => m.content = Some(MessageContent::Text(prompt.to_string())),
        }
        return;
    }
    req.messages
        .insert(0, ChatMessage::text(Role::System, prompt));
}

fn headers(
    ctx: &mut Context,
    add: &[(String, String)],
    update: &[(String, String)],
    delete: &[String],
) {
    let slot = ctx
        .values
        .entry(OUTBOUND_HEADERS.to_string())
        .or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    let o = slot.as_object_mut().expect("an object");
    let mut set = o
        .get("set")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut append = o
        .get("append")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut remove = o
        .get("remove")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (k, v) in add {
        append.push(json!([k, v]));
    }
    for (k, v) in update {
        set.insert(k.clone(), json!(v));
    }
    for k in delete {
        set.remove(k);
        append.retain(|p| p[0] != json!(k));
        remove.push(json!(k));
    }
    o.insert("set".into(), Value::Object(set));
    o.insert("append".into(), Value::Array(append));
    o.insert("remove".into(), Value::Array(remove));
}

/// vllm-sr `ApplyRequestParams`: block, default, cap. `set` is OGR's.
pub fn request_params(
    req: &mut ChatRequest,
    blocked: &[String],
    default_max_tokens: Option<u64>,
    max_tokens_limit: Option<u64>,
    max_n: Option<u64>,
    set: &Map<String, Value>,
) {
    for b in blocked {
        match b.as_str() {
            "max_tokens" | "max_completion_tokens" | "max_output_tokens" => {
                req.extra.remove("max_tokens");
                req.extra.remove("max_completion_tokens");
            }
            "tools" => req.tools = None,
            "stream" => req.stream = None,
            other => {
                req.extra.remove(other);
            }
        }
    }
    for (k, v) in set {
        req.extra.insert(k.clone(), v.clone());
    }
    let has_limit =
        req.extra.contains_key("max_tokens") || req.extra.contains_key("max_completion_tokens");
    if let Some(d) = default_max_tokens
        && !has_limit
    {
        req.extra.insert("max_tokens".into(), json!(d));
    }
    if let Some(cap) = max_tokens_limit {
        for k in ["max_tokens", "max_completion_tokens"] {
            if req
                .extra
                .get(k)
                .and_then(Value::as_u64)
                .is_some_and(|v| v > cap)
            {
                req.extra.insert(k.into(), json!(cap));
            }
        }
    }
    if let Some(cap) = max_n
        && req
            .extra
            .get("n")
            .and_then(Value::as_u64)
            .is_some_and(|v| v > cap)
    {
        req.extra.insert("n".into(), json!(cap));
    }
}

fn tool_name(t: &ogr_schemas::Tool) -> Option<&str> {
    t.function.as_ref().map(|f| f.name.as_str())
}

/// vllm-sr `ToolsPolicyConfig.Allows`.
pub fn tool_allowed(mode: ToolsMode, allow: &[String], block: &[String], name: &str) -> bool {
    match mode {
        ToolsMode::None => false,
        ToolsMode::Passthrough => true,
        ToolsMode::Filtered => {
            !block.iter().any(|b| b == name)
                && (allow.is_empty() || allow.iter().any(|a| a == name))
        }
    }
}

/// vllm-sr `applyToolsPolicy`: `none` removes every tool and the tool
/// choice; `filtered` keeps the allowed tools, and drops a `tool_choice`
/// naming a removed one.
pub fn tools(req: &mut ChatRequest, mode: ToolsMode, allow: &[String], block: &[String]) {
    match mode {
        ToolsMode::Passthrough => {}
        ToolsMode::None => {
            req.tools = None;
            req.extra.remove("tool_choice");
            req.extra.remove("parallel_tool_calls");
        }
        ToolsMode::Filtered => {
            if let Some(ts) = &mut req.tools {
                ts.retain(|t| tool_name(t).is_none_or(|n| tool_allowed(mode, allow, block, n)));
                if ts.is_empty() {
                    req.tools = None;
                    req.extra.remove("parallel_tool_calls");
                }
            }
            let named = req
                .extra
                .get("tool_choice")
                .and_then(|c| c.pointer("/function/name"))
                .and_then(Value::as_str)
                .map(String::from);
            if let Some(n) = named
                && (!tool_allowed(mode, allow, block, &n) || req.tools.is_none())
            {
                req.extra.remove("tool_choice");
            }
            if req.tools.is_none()
                && req
                    .extra
                    .get("tool_choice")
                    .is_some_and(|c| c == "required")
            {
                req.extra.remove("tool_choice");
            }
        }
    }
}

/// The answer of a `fast_response` action.
pub fn fast_response(req: &ChatRequest, message: &str) -> ChatResponse {
    ChatResponse {
        id: format!("ogr-fast-{:016x}", rand::random::<u64>()),
        object: "chat.completion".into(),
        created: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        model: req.model.clone(),
        choices: vec![Choice {
            index: 0,
            message: ChatMessage::text(Role::Assistant, message),
            finish_reason: Some("stop".into()),
            ..Default::default()
        }],
        usage: Some(ogr_schemas::Usage::default()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::{FunctionDef, Tool};

    fn req(msgs: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: "openai/gpt-4o".into(),
            messages: msgs,
            ..Default::default()
        }
    }

    fn tool(name: &str) -> Tool {
        Tool {
            kind: "function".into(),
            function: Some(FunctionDef {
                name: name.into(),
                ..Default::default()
            }),
            extra: Map::new(),
        }
    }

    // Upstream `TestSetSystemInstruction*` (llmprotocol/request_instructions_test.go)
    // and `TestAddSystemPromptToRequestBody` (extproc/req_filter_sys_prompt_test.go) @ 42578dd5b.
    #[test]
    fn system_prompt_insert_and_replace() {
        type Case<'a> = (&'a str, bool, Vec<ChatMessage>, Vec<(Role, &'a str)>);
        let cases: &[Case] = &[
            (
                "insert without a system message adds one first",
                false,
                vec![ChatMessage::text(Role::User, "hi")],
                vec![(Role::System, "P"), (Role::User, "hi")],
            ),
            (
                "insert goes before the first system message's text",
                false,
                vec![
                    ChatMessage::text(Role::System, "S"),
                    ChatMessage::text(Role::User, "hi"),
                ],
                vec![(Role::System, "P\n\nS"), (Role::User, "hi")],
            ),
            (
                "replace drops system and developer messages",
                true,
                vec![
                    ChatMessage::text(Role::System, "S"),
                    ChatMessage::text(Role::User, "hi"),
                    ChatMessage::text(Role::Developer, "D"),
                ],
                vec![(Role::System, "P"), (Role::User, "hi")],
            ),
        ];
        for (name, replace, msgs, want) in cases {
            let mut r = req(msgs.clone());
            system_prompt(&mut r, "P", *replace);
            let got: Vec<(Role, String)> = r
                .messages
                .iter()
                .map(|m| (m.role, m.text_content()))
                .collect();
            let want: Vec<(Role, String)> = want.iter().map(|(r, t)| (*r, t.to_string())).collect();
            assert_eq!(got, want, "{name}");
        }
    }

    // Upstream `TestApplyRequestParams*` (pluginruntime/request_params_test.go) and
    // `TestCapOutputTokens` / `TestDefaultOutputTokens` (llmprotocol/request_mutations_test.go).
    #[test]
    fn request_params_block_default_cap() {
        let mut r = req(vec![]);
        r.extra.insert("logprobs".into(), json!(true));
        r.extra.insert("max_tokens".into(), json!(9000));
        r.extra.insert("n".into(), json!(5));
        request_params(
            &mut r,
            &["logprobs".into()],
            Some(100),
            Some(4096),
            Some(2),
            &Map::from_iter([("reasoning_effort".to_string(), json!("high"))]),
        );
        assert!(!r.extra.contains_key("logprobs"));
        assert_eq!(
            r.extra["max_tokens"],
            json!(4096),
            "an explicit value is capped, not defaulted"
        );
        assert_eq!(r.extra["n"], json!(2));
        assert_eq!(r.extra["reasoning_effort"], json!("high"));
        let mut r = req(vec![]);
        request_params(&mut r, &[], Some(100), Some(50), None, &Map::new());
        assert_eq!(
            r.extra["max_tokens"],
            json!(50),
            "default only when absent, then capped"
        );
        let mut r = req(vec![]);
        r.extra.insert("max_completion_tokens".into(), json!(10));
        request_params(&mut r, &[], Some(100), None, None, &Map::new());
        assert!(!r.extra.contains_key("max_tokens"));
    }

    // Upstream `TestToolsPolicyAllows`, `TestApplyToolsPolicy*` (config/tools_plugin_test.go,
    // extproc/req_filter_tools_test.go).
    #[test]
    fn tools_policy() {
        let allow = vec!["read".to_string(), "write".to_string()];
        let block = vec!["write".to_string()];
        assert!(tool_allowed(ToolsMode::Filtered, &allow, &block, "read"));
        assert!(!tool_allowed(ToolsMode::Filtered, &allow, &block, "write"));
        assert!(!tool_allowed(ToolsMode::Filtered, &allow, &block, "exec"));
        assert!(tool_allowed(ToolsMode::Filtered, &[], &block, "exec"));
        assert!(!tool_allowed(ToolsMode::None, &[], &[], "read"));
        assert!(tool_allowed(ToolsMode::Passthrough, &[], &block, "write"));

        let mut r = req(vec![]);
        r.tools = Some(vec![tool("read"), tool("write")]);
        r.extra.insert(
            "tool_choice".into(),
            json!({"type": "function", "function": {"name": "write"}}),
        );
        tools(&mut r, ToolsMode::Filtered, &allow, &block);
        assert_eq!(r.tools.as_ref().unwrap().len(), 1);
        assert!(
            !r.extra.contains_key("tool_choice"),
            "a choice naming a removed tool goes"
        );
        tools(&mut r, ToolsMode::None, &[], &[]);
        assert!(r.tools.is_none());
    }

    #[test]
    fn validation() {
        let bad = |v: Value| compile(Some(&v)).unwrap_err();
        assert!(bad(json!([{"type": "nope"}])).contains("not an action"));
        assert!(bad(json!([{"type": "system_prompt"}])).contains("required"));
        assert!(
            bad(json!([{"type": "system_prompt", "system_prompt": "x", "mode": "append"}]))
                .contains("insert or replace")
        );
        assert!(bad(json!([{"type": "header_mutation", "add": [{"name": "Authorization", "value": "x"}]}])).contains("set by the gateway"));
        assert!(
            bad(json!([{"type": "header_mutation", "add": [{"name": "x-a", "value": "a\nb"}]}]))
                .contains("one line")
        );
        assert!(
            bad(json!([{"type": "request_params", "blocked_params": ["messages"]}]))
                .contains("cannot be blocked")
        );
        assert!(
            bad(json!([{"type": "request_params", "set": {"model": "x"}}])).contains("cannot set")
        );
        assert!(bad(json!([{"type": "fast_response"}])).contains("message"));
        assert!(bad(json!([{"type": "tools", "mode": "some"}])).contains("passthrough"));
        assert!(bad(json!([{"type": "tools"}, {"type": "tools"}])).contains("one tools"));
        assert!(compile(Some(&json!(null))).unwrap().is_empty());
        let ok = compile(Some(&json!([
            {"type": "header_mutation", "add": [{"name": "X-Lane", "value": "a"}], "update": [{"name": "x-src", "value": "b"}], "delete": ["x-old"]},
            {"type": "fast_response", "message": "no", "block": true}
        ])))
        .unwrap();
        assert!(ok[1].is_terminal());
    }

    #[test]
    fn apply_records_headers_and_answers() {
        let mut ctx = Context::new(ogr_schemas::RequestType::ChatCompletion);
        let mut r = req(vec![ChatMessage::text(Role::User, "hi")]);
        let acts = compile(Some(&json!([
            {"type": "header_mutation", "add": [{"name": "X-Lane", "value": "a"}], "update": [{"name": "x-src", "value": "b"}]},
            {"type": "fast_response", "message": "canned"}
        ])))
        .unwrap();
        let refs: Vec<&Action> = acts.iter().collect();
        match apply(&refs, &mut ctx, &mut r) {
            Applied::Respond(resp) => assert_eq!(resp.choices[0].message.text_content(), "canned"),
            other => panic!("{other:?}"),
        }
        assert_eq!(ctx.values[OUTBOUND_HEADERS]["set"]["x-src"], json!("b"));
        assert_eq!(
            ctx.values[OUTBOUND_HEADERS]["append"][0],
            json!(["x-lane", "a"])
        );
        assert_eq!(
            ctx.values[CTX_KEY],
            json!(["header_mutation", "fast_response"])
        );
        let block = compile(Some(
            &json!([{"type": "fast_response", "message": "no", "block": true}]),
        ))
        .unwrap();
        let refs: Vec<&Action> = block.iter().collect();
        match apply(&refs, &mut ctx, &mut r) {
            Applied::Refuse(e) => assert_eq!(e.status(), 400),
            other => panic!("{other:?}"),
        }
    }
}
