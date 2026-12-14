//! Turning a finished request into a log row (Bifrost `plugins/logging`
//! `operations.go` / `utils.go`).
//!
//! Identity fields come from [`Context`]; values other plugins attach for the
//! log live in `Context::values` under these keys (all optional):
//! `virtual_key_name`, `team_name`, `customer_name`, `user_name`,
//! `business_unit_id`, `business_unit_name`, `project_id`, `project_name`,
//! `selected_key_id`, `selected_key_name`, `routing_rule_id`,
//! `routing_rule_name`, `routing_engines_used` (array), `alias`, `session_id`,
//! `parent_request_id`, `llm_request_id`, `number_of_retries`, `cost` (USD),
//! `guardrail_debug`, `cache_debug`, `log_metadata` (object).

use chrono::{DateTime, Duration, Utc};
use ogr_core::Context;
use ogr_framework::logstore::{Log, McpToolLog, STATUS_ERROR, STATUS_SUCCESS};
use ogr_schemas::{
    ChatRequest, ChatResponse, McpToolCall, McpToolResult, OgrError, RequestType, split_model,
};
use serde_json::{Map, Value, json};

/// Cap on the searchable content summary.
const SUMMARY_LIMIT: usize = 64 * 1024;

/// Header prefix for ad-hoc log metadata (`x-ogr-lh-<key>: <value>`; Bifrost `x-bf-lh-*`).
pub const LOG_HEADER_PREFIX: &str = "x-ogr-lh-";

pub fn ctx_str(ctx: &Context, key: &str) -> Option<String> {
    match ctx.values.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A finished LLM request, shared by the log, metrics and trace sinks.
pub struct Completion<'a> {
    pub ctx: &'a Context,
    pub req: &'a ChatRequest,
    pub result: &'a Result<ChatResponse, OgrError>,
    pub stream: bool,
    pub start: DateTime<Utc>,
    pub latency_ms: f64,
}

impl<'a> Completion<'a> {
    pub fn new(
        ctx: &'a Context,
        req: &'a ChatRequest,
        result: &'a Result<ChatResponse, OgrError>,
        stream: bool,
    ) -> Self {
        let elapsed = ctx.started_at.elapsed();
        let start = Utc::now() - Duration::from_std(elapsed).unwrap_or_default();
        Self {
            ctx,
            req,
            result,
            stream,
            start,
            latency_ms: elapsed.as_secs_f64() * 1000.0,
        }
    }

    pub fn provider(&self) -> String {
        self.ctx
            .provider
            .clone()
            .or_else(|| split_model(&self.req.model).0.map(String::from))
            .unwrap_or_default()
    }

    pub fn model(&self) -> String {
        self.ctx
            .model
            .clone()
            .unwrap_or_else(|| split_model(&self.req.model).1.to_string())
    }

    /// Bifrost request type string (`chat_completion`, `chat_completion_stream`, …).
    pub fn object(&self) -> String {
        let rt = match (self.ctx.request_type, self.stream) {
            (RequestType::ChatCompletion, true) => RequestType::ChatCompletionStream,
            (RequestType::Responses, true) => RequestType::ResponsesStream,
            (rt, _) => rt,
        };
        serde_json::to_value(rt)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_else(|| "chat_completion".into())
    }

    pub fn is_success(&self) -> bool {
        self.result.is_ok()
    }

    pub fn usage(&self) -> Option<Value> {
        let u = self.result.as_ref().ok()?.usage.as_ref()?;
        serde_json::to_value(u).ok()
    }

    pub fn tool_call_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        if let Ok(r) = self.result {
            for c in &r.choices {
                for tc in c.message.tool_calls.iter().flatten() {
                    if let Some(n) = &tc.function.name
                        && !names.contains(n)
                    {
                        names.push(n.clone());
                    }
                }
            }
        }
        names
    }

    pub fn finish_reason(&self) -> Option<String> {
        self.result
            .as_ref()
            .ok()?
            .choices
            .first()?
            .finish_reason
            .clone()
    }

    pub fn cost(&self) -> Option<f64> {
        self.ctx.values.get("cost").and_then(Value::as_f64)
    }

    /// Text of the request messages and the response, for search.
    pub fn content_summary(&self) -> String {
        let mut s = String::new();
        for m in &self.req.messages {
            let t = m.text_content();
            if !t.is_empty() {
                s.push_str(&t);
                s.push('\n');
            }
        }
        if let Ok(r) = self.result {
            for c in &r.choices {
                s.push_str(&c.message.text_content());
            }
        }
        truncate(s, SUMMARY_LIMIT)
    }
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    s
}

pub fn client_ip(ctx: &Context) -> Option<String> {
    ctx.header("x-forwarded-for")
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| ctx.header("x-real-ip"))
        .map(String::from)
}

/// Log metadata: `x-ogr-lh-*` headers, configured `logging_headers`, and
/// `Context::values["log_metadata"]`.
pub fn metadata(ctx: &Context, logging_headers: &[String]) -> Option<Value> {
    let mut m = Map::new();
    for (k, v) in &ctx.headers {
        if let Some(key) = k.strip_prefix(LOG_HEADER_PREFIX)
            && !key.is_empty()
        {
            m.insert(key.to_string(), json!(v));
        } else if logging_headers.iter().any(|h| h == k) {
            m.insert(k.clone(), json!(v));
        }
    }
    if let Some(Value::Object(extra)) = ctx.values.get("log_metadata") {
        for (k, v) in extra {
            m.insert(k.clone(), v.clone());
        }
    }
    (!m.is_empty()).then_some(Value::Object(m))
}

/// The routing decisions, one per line, as the console parses them.
fn routing_trail(ctx: &Context) -> Option<String> {
    let lines = ctx.values.get("routing_engine_logs")?.as_array()?;
    let out: String = lines
        .iter()
        .map(|l| {
            let s = |k: &str, d: &'static str| {
                l.get(k).and_then(Value::as_str).unwrap_or(d).to_string()
            };
            format!(
                "[{}] [{}] [{}] - {}\n",
                l.get("timestamp").and_then(Value::as_i64).unwrap_or(0),
                s("engine", ""),
                s("level", "info"),
                // One line per decision.
                s("message", "").replace(['\n', '\r'], " "),
            )
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

/// Build the log row for a finished request.
pub fn build_log(c: &Completion<'_>, content: bool, logging_headers: &[String]) -> Log {
    let ctx = c.ctx;
    let now = Utc::now();
    let names = c.tool_call_names();
    let mut log = Log {
        id: ctx.request_id.clone(),
        parent_request_id: ctx_str(ctx, "parent_request_id"),
        timestamp: c.start,
        object: c.object(),
        provider: c.provider(),
        model: c.model(),
        alias: ctx_str(ctx, "alias"),
        number_of_retries: ctx
            .values
            .get("number_of_retries")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        fallback_index: ctx.fallback_index as i64,
        selected_key_id: ctx_str(ctx, "selected_key_id").unwrap_or_default(),
        selected_key_name: ctx_str(ctx, "selected_key_name").unwrap_or_default(),
        virtual_key_id: ctx.virtual_key_id.clone(),
        virtual_key_name: ctx_str(ctx, "virtual_key_name"),
        routing_rule_id: ctx_str(ctx, "routing_rule_id"),
        routing_rule_name: ctx_str(ctx, "routing_rule_name"),
        model_router_id: ctx_str(ctx, "model_router_id"),
        model_router_name: ctx_str(ctx, "model_router_name"),
        complexity_tier: ctx_str(ctx, "complexity_tier"),
        complexity_mechanism: ctx_str(ctx, "complexity_mechanism"),
        complexity_score: ctx.values.get("complexity_score").and_then(Value::as_f64),
        routing_engine_logs: routing_trail(ctx),
        routing_engines_used: ctx
            .values
            .get("routing_engines_used")
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        session_id: ctx_str(ctx, "session_id").or_else(|| {
            ctx.header("x-ogr-session-id")
                .filter(|s| !s.is_empty())
                .map(String::from)
        }),
        user_id: ctx.user.clone(),
        user_name: ctx_str(ctx, "user_name"),
        team_id: ctx.team.clone(),
        team_name: ctx_str(ctx, "team_name"),
        customer_id: ctx.customer.clone(),
        customer_name: ctx_str(ctx, "customer_name"),
        business_unit_id: ctx_str(ctx, "business_unit_id"),
        business_unit_name: ctx_str(ctx, "business_unit_name"),
        project_id: ctx_str(ctx, "project_id"),
        project_name: ctx_str(ctx, "project_name"),
        user_agent: ctx.header("user-agent").map(String::from),
        client_ip: client_ip(ctx),
        tool_call_names: (!names.is_empty()).then_some(names),
        latency: Some(c.latency_ms),
        token_usage: c.usage(),
        cost: c.cost(),
        cache_debug: ctx.values.get("cache_debug").cloned(),
        guardrail_debug: ctx.values.get("guardrail_debug").cloned(),
        status: if c.is_success() {
            STATUS_SUCCESS
        } else {
            STATUS_ERROR
        }
        .into(),
        stop_reason: c.finish_reason(),
        error_details: c
            .result
            .as_ref()
            .err()
            .and_then(|e| serde_json::to_value(e).ok()),
        stream: c.stream,
        metadata: metadata(ctx, logging_headers),
        content_hidden: !content,
        created_at: now,
        ..Default::default()
    };
    if content {
        log.input_history = serde_json::to_value(&c.req.messages).ok();
        log.tools = c
            .req
            .tools
            .as_ref()
            .and_then(|t| serde_json::to_value(t).ok());
        if !c.req.extra.is_empty() {
            log.params = Some(Value::Object(c.req.extra.clone()));
        }
        if let Ok(r) = c.result
            && let Some(choice) = r.choices.first()
        {
            log.output_message = serde_json::to_value(&choice.message).ok();
            log.tool_calls = choice
                .message
                .tool_calls
                .as_ref()
                .and_then(|t| serde_json::to_value(t).ok());
        }
        log.content_summary = c.content_summary();
    }
    log
}

/// Build the log row for a finished MCP tool call.
pub fn build_mcp_log(
    ctx: &Context,
    call: &McpToolCall,
    result: &Result<McpToolResult, OgrError>,
    start: DateTime<Utc>,
    latency_ms: f64,
    content: bool,
) -> McpToolLog {
    let ok = matches!(result, Ok(r) if !r.is_error);
    McpToolLog {
        id: uuid::Uuid::new_v4().to_string(),
        request_id: ctx.request_id.clone(),
        llm_request_id: ctx_str(ctx, "llm_request_id"),
        session_id: ctx_str(ctx, "session_id"),
        timestamp: start,
        tool_name: call.tool.clone(),
        server_label: call.client.clone(),
        virtual_key_id: ctx.virtual_key_id.clone(),
        virtual_key_name: ctx_str(ctx, "virtual_key_name"),
        user_id: ctx.user.clone(),
        user_name: ctx_str(ctx, "user_name"),
        team_id: ctx.team.clone(),
        team_name: ctx_str(ctx, "team_name"),
        customer_id: ctx.customer.clone(),
        customer_name: ctx_str(ctx, "customer_name"),
        business_unit_id: ctx_str(ctx, "business_unit_id"),
        project_id: ctx_str(ctx, "project_id"),
        project_name: ctx_str(ctx, "project_name"),
        user_agent: ctx.header("user-agent").map(String::from),
        app: None,
        client_ip: client_ip(ctx),
        arguments: content.then(|| Value::Object(call.arguments.clone())),
        result: if content {
            result
                .as_ref()
                .ok()
                .and_then(|r| serde_json::to_value(r).ok())
        } else {
            None
        },
        error_details: match result {
            Err(e) => serde_json::to_value(e).ok(),
            Ok(r) if r.is_error => Some(json!({
                "is_ogr_error": false,
                "error": {"message": if content { r.text_content() } else { "tool returned an error".into() }}
            })),
            Ok(_) => None,
        },
        latency: Some(latency_ms),
        cost: ctx.values.get("mcp_cost").and_then(Value::as_f64),
        status: if ok { STATUS_SUCCESS } else { STATUS_ERROR }.into(),
        metadata: None,
        created_at: Utc::now(),
    }
}
