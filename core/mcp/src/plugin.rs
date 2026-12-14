//! Chat-pipeline integration (Bifrost "auto-injected tools" + agent mode).
//!
//! * `pre_hook`: adds the MCP tools visible to the request (`tools_to_execute`,
//!   include headers, governance) to `ChatRequest.tools`, skipping names the
//!   caller already defined.
//! * `post_hook` / `on_stream_end` (agent mode): when every tool call in the
//!   model's answer is an MCP tool listed in `tools_to_auto_execute`, executes
//!   them, appends the results, and calls the model again — up to
//!   `max_agent_depth` rounds. A mix of auto and non-auto calls executes the
//!   auto ones and returns their results plus the pending calls. Streaming
//!   requests offering auto-executable tools are buffered for this.

use std::collections::HashSet;
use std::sync::Weak;

use async_trait::async_trait;
use ogr_core::{Context, Plugin, PreHookOutcome, StreamDecision};
use ogr_schemas::{
    ChatMessage, ChatRequest, ChatResponse, MessageContent, OgrError, Role, ToolCall,
};
use serde_json::Value;

use crate::manager::{
    CTX_INCLUDE_CLIENTS, CTX_INCLUDE_TOOLS, HEADER_INCLUDE_CLIENTS, HEADER_INCLUDE_TOOLS,
    McpManager,
};

const CTX_AGENT_DEPTH: &str = "mcp-agent-depth";

pub struct McpToolsPlugin {
    manager: Weak<McpManager>,
}

impl McpToolsPlugin {
    pub fn new(manager: Weak<McpManager>) -> Self {
        Self { manager }
    }
}

fn has_explicit_filter(ctx: &Context) -> bool {
    ctx.values.contains_key(CTX_INCLUDE_CLIENTS)
        || ctx.values.contains_key(CTX_INCLUDE_TOOLS)
        || ctx.header(HEADER_INCLUDE_CLIENTS).is_some()
        || ctx.header(HEADER_INCLUDE_TOOLS).is_some()
}

#[async_trait]
impl Plugin for McpToolsPlugin {
    fn name(&self) -> &str {
        "mcp"
    }

    fn stream_use(&self, ctx: &Context, req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        // Agent mode holds the stream back and reads the whole answer.
        if self.buffers_stream(ctx, req) {
            ogr_core::StreamUse::Full
        } else {
            ogr_core::StreamUse::None
        }
    }

    async fn pre_hook(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
    ) -> anyhow::Result<PreHookOutcome> {
        let Some(m) = self.manager.upgrade() else {
            return Ok(PreHookOutcome::Continue);
        };
        if m.settings().disable_auto_tool_inject && !has_explicit_filter(ctx) {
            return Ok(PreHookOutcome::Continue);
        }
        let mcp_tools = m.chat_tools(ctx);
        if mcp_tools.is_empty() {
            return Ok(PreHookOutcome::Continue);
        }
        let tools = req.tools.get_or_insert_with(Vec::new);
        let mut seen: HashSet<String> = tools
            .iter()
            .filter_map(|t| t.function.as_ref().map(|f| f.name.clone()))
            .collect();
        let mut added = Vec::new();
        for t in mcp_tools {
            let name = t
                .function
                .as_ref()
                .map(|f| f.name.clone())
                .unwrap_or_default();
            if seen.insert(name.clone()) {
                tools.push(t);
                added.push(Value::String(name));
            }
        }
        if !added.is_empty() {
            ctx.values
                .insert("mcp-added-tools".into(), Value::Array(added));
        }
        Ok(PreHookOutcome::Continue)
    }

    async fn post_hook(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        let Some(m) = self.manager.upgrade() else {
            return Ok(());
        };
        if let Ok(resp) = result.as_ref()
            && let Some(next) = agent_step(&m, ctx, req, resp).await
        {
            *result = next;
        }
        Ok(())
    }

    /// Streaming agent mode: when the request offers auto-executable MCP
    /// tools, the stream is held back so tool calls can be executed; the
    /// final answer is then streamed to the caller.
    fn buffers_stream(&self, ctx: &Context, req: &ChatRequest) -> bool {
        let Some(m) = self.manager.upgrade() else {
            return false;
        };
        if ctx
            .values
            .get(CTX_AGENT_DEPTH)
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize
            >= m.settings().max_agent_depth
        {
            return false;
        }
        req.tools.iter().flatten().any(|t| {
            t.function
                .as_ref()
                .is_some_and(|f| m.auto_executable(ctx, &f.name))
        })
    }

    async fn on_stream_end(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<StreamDecision> {
        let Some(m) = self.manager.upgrade() else {
            return Ok(StreamDecision::Pass);
        };
        let Ok(resp) = result.as_ref() else {
            return Ok(StreamDecision::Pass);
        };
        if !self.buffers_stream(ctx, req) {
            return Ok(StreamDecision::Pass);
        }
        let mut follow = req.clone();
        follow.stream = None;
        Ok(match agent_step(&m, ctx, &follow, resp).await {
            Some(Ok(r)) => StreamDecision::Replace(r),
            Some(Err(e)) => StreamDecision::Deny(e),
            None => StreamDecision::Pass,
        })
    }
}

fn depth_of(ctx: &Context) -> usize {
    ctx.values
        .get(CTX_AGENT_DEPTH)
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

async fn run_tool(m: &McpManager, ctx: &mut Context, tc: &ToolCall) -> ChatMessage {
    match m.execute_chat_tool(ctx, tc).await {
        Ok(v) => tool_message_from_value(v),
        Err(e) => ChatMessage {
            role: Role::Tool,
            content: Some(MessageContent::Text(format!(
                "Error executing tool: {}",
                e.error.message
            ))),
            tool_call_id: tc.id.clone(),
            ..Default::default()
        },
    }
}

/// One agent-mode step on a model answer (Bifrost agent mode):
/// * every tool call auto-executable → execute them all and call the model
///   again (the engine re-enters this hook, up to `max_agent_depth`);
/// * a mix → execute the auto-executable ones and answer with their results
///   as JSON text plus the pending calls, `finish_reason: "stop"`;
/// * none → `None` (the answer goes back untouched).
async fn agent_step(
    m: &McpManager,
    ctx: &mut Context,
    req: &ChatRequest,
    resp: &ChatResponse,
) -> Option<Result<ChatResponse, OgrError>> {
    let depth = depth_of(ctx);
    if depth >= m.settings().max_agent_depth {
        return None;
    }
    let choice = resp.choices.first()?;
    let calls = choice
        .message
        .tool_calls
        .clone()
        .filter(|c| !c.is_empty())?;
    let (auto, pending): (Vec<ToolCall>, Vec<ToolCall>) = calls.into_iter().partition(|tc| {
        tc.function
            .name
            .as_deref()
            .is_some_and(|n| m.auto_executable(ctx, n))
    });
    if auto.is_empty() {
        return None;
    }
    if !pending.is_empty() {
        let mut outputs = serde_json::Map::new();
        for tc in &auto {
            let msg = run_tool(m, ctx, tc).await;
            outputs.insert(
                tc.function.name.clone().unwrap_or_default(),
                Value::String(msg.text_content()),
            );
        }
        let mut out = resp.clone();
        let c = &mut out.choices[0];
        c.message.content = Some(MessageContent::Text(format!(
            "The Output from allowed tools calls is - {}\n\nNow I shall call these tools next...",
            Value::Object(outputs)
        )));
        c.message.tool_calls = Some(pending);
        c.finish_reason = Some("stop".into());
        tracing::debug!(
            executed = auto.len(),
            "mcp agent mode: executed auto tools, returning pending calls"
        );
        return Some(Ok(out));
    }
    let mut next = req.clone();
    next.messages.push(choice.message.clone());
    for tc in &auto {
        next.messages.push(run_tool(m, ctx, tc).await);
    }
    let mut nctx = ctx.clone();
    nctx.values
        .insert(CTX_AGENT_DEPTH.into(), Value::from(depth as u64 + 1));
    tracing::debug!(
        depth = depth + 1,
        calls = auto.len(),
        "mcp agent mode: auto-executed tools, calling model again"
    );
    Some(m.engine().chat(&mut nctx, next).await)
}

/// Tool message for the provider: drop the gateway-only `is_error` marker.
fn tool_message_from_value(mut v: Value) -> ChatMessage {
    if let Some(o) = v.as_object_mut() {
        o.remove("is_error");
    }
    serde_json::from_value(v).unwrap_or_default()
}
