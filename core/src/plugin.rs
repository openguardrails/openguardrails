use async_trait::async_trait;
use ogr_schemas::{
    A2aRequest, ChatChunk, ChatRequest, ChatResponse, DecisionRequest, DecisionResponse,
    McpToolCall, McpToolResult, OgrError,
};

use crate::Context;

/// Result of a pre-hook.
pub enum PreHookOutcome {
    /// Continue to the next plugin / the provider.
    Continue,
    /// Stop and return this response (cache hit, mock, guardrail redaction-as-answer).
    ShortCircuit(ChatResponse),
    /// Stop and return this error (governance deny, guardrail block).
    Deny(OgrError),
}

/// Result of a decision pre-hook.
pub enum DecisionPreOutcome {
    Continue,
    /// Stop and return this response.
    ShortCircuit(DecisionResponse),
    /// Stop and return this error (governance deny).
    Deny(OgrError),
}

/// What a plugin wants done with a stream that has finished generating.
pub enum StreamDecision {
    /// Deliver (or keep delivering) as-is.
    Pass,
    /// Replace the whole response with this error (only possible when buffered).
    Deny(OgrError),
    /// Replace the response content (only possible when buffered).
    Replace(ChatResponse),
}

/// What a plugin reads from a streamed chat response: the chunks it sees in
/// [`Plugin::on_stream_chunk`] and the accumulated result its
/// [`Plugin::on_stream_end`] gets. Ordered from least to most.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum StreamUse {
    /// Only whether the stream succeeded.
    None,
    /// Response metadata (id, model, created), usage, finish reasons and tool
    /// call ids/names. No text, reasoning or tool-call arguments: chunks may
    /// be passed through without being parsed.
    Summary,
    /// Every chunk, fully parsed.
    #[default]
    Full,
}

/// Middleware plugin (Bifrost's `LLMPlugin`). Pre-hooks run in registration
/// order, post-hooks in reverse order. Returning `Err` from a hook is
/// non-blocking: it is logged and the pipeline continues.
#[async_trait]
pub trait Plugin: Send + Sync {
    fn name(&self) -> &str;

    /// Called before the provider. May mutate the request.
    async fn pre_hook(
        &self,
        _ctx: &mut Context,
        _req: &mut ChatRequest,
    ) -> anyhow::Result<PreHookOutcome> {
        Ok(PreHookOutcome::Continue)
    }

    /// Called after a non-streaming call (or on the final accumulated stream).
    /// May replace the result.
    async fn post_hook(
        &self,
        _ctx: &mut Context,
        _req: &ChatRequest,
        _result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// How much of a streamed response this plugin reads, decided before the
    /// upstream call (after pre-hooks). The engine parses only what the most
    /// demanding active plugin asks for. The default is [`StreamUse::Full`],
    /// so a plugin that does not say gets everything.
    ///
    /// A plugin that may hold back ([`Plugin::buffers_stream`]) or rewrite
    /// ([`Plugin::transforms_stream`]) the stream of a request must return
    /// `Full` for it: those decisions come after the upstream call is made.
    fn stream_use(&self, _ctx: &Context, _req: &ChatRequest) -> StreamUse {
        StreamUse::Full
    }

    /// Whether this plugin needs the full stream held back until
    /// [`Plugin::on_stream_end`] decides (e.g. block-capable output guardrails).
    fn buffers_stream(&self, _ctx: &Context, _req: &ChatRequest) -> bool {
        false
    }

    /// Observe each chunk as it passes (logging, metering). Must be cheap.
    fn on_stream_chunk(&self, _ctx: &Context, _chunk: &ChatChunk) {}

    /// Whether [`Plugin::transform_stream_chunk`] may change chunks of this
    /// request. A plugin that overrides `transform_stream_chunk` must return
    /// `true` here whenever it might edit a chunk: the engine then drops the
    /// upstream's raw bytes (`ChatChunk::raw`) and re-serializes the edited
    /// chunk. With `false`, edits could be lost to the raw passthrough.
    fn transforms_stream(&self, _ctx: &Context, _req: &ChatRequest) -> bool {
        false
    }

    /// Rewrite a chunk before it is delivered to the client (after logging and
    /// other observers saw the original). Return `false` to drop the chunk.
    fn transform_stream_chunk(&self, _ctx: &Context, _chunk: &mut ChatChunk) -> bool {
        true
    }

    /// Called once the stream completes, with the accumulated response.
    async fn on_stream_end(
        &self,
        _ctx: &mut Context,
        _req: &ChatRequest,
        _result: &Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<StreamDecision> {
        Ok(StreamDecision::Pass)
    }

    /// Called before a decision (System-1) request is dispatched. Bifrost
    /// plugins see decisions through the same hooks as chat; here they are
    /// separate methods because the request type differs. Default: no-op, so
    /// plugins opt in (governance, logging, compat do).
    async fn pre_decision_hook(
        &self,
        _ctx: &mut Context,
        _req: &mut DecisionRequest,
    ) -> anyhow::Result<DecisionPreOutcome> {
        Ok(DecisionPreOutcome::Continue)
    }

    /// Called after a decision request (reverse order). May replace the result.
    async fn post_decision_hook(
        &self,
        _ctx: &mut Context,
        _req: &DecisionRequest,
        _result: &mut Result<DecisionResponse, OgrError>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Outcome of an MCP pre-hook.
pub enum McpPreOutcome {
    Continue,
    /// Do not execute the tool; return this result instead (soft deny: an
    /// error result the agent can read and adapt to).
    ShortCircuit(McpToolResult),
    /// Reject the call with a gateway error (hard deny).
    Deny(OgrError),
}

/// Hook surface for MCP tool executions (Bifrost's `MCPPlugin`). Pre-hooks run
/// in registration order before the tool executes; post-hooks in reverse order
/// on the tool result.
#[async_trait]
pub trait McpPlugin: Send + Sync {
    fn name(&self) -> &str;

    async fn pre_mcp_hook(
        &self,
        _ctx: &mut Context,
        _call: &mut McpToolCall,
    ) -> anyhow::Result<McpPreOutcome> {
        Ok(McpPreOutcome::Continue)
    }

    async fn post_mcp_hook(
        &self,
        _ctx: &mut Context,
        _call: &McpToolCall,
        _result: &mut Result<McpToolResult, OgrError>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Outcome of an A2A pre-hook.
pub enum A2aPreOutcome {
    Continue,
    /// Reject the agent operation with a gateway error (the caller receives it
    /// as a protocol error in its own binding).
    Deny(OgrError),
}

/// Hook surface for Agent Gateway (A2A) operations (Bifrost's `PreA2A` /
/// `PostA2A` plugin hooks). Pre-hooks run in registration order before the
/// operation is forwarded to the upstream agent and may rewrite its params;
/// post-hooks run in reverse order on the protocol result (the JSON-RPC
/// `result`, e.g. `{"task": …}` for `SendMessage`). Streaming operations call
/// [`A2aPlugin::on_a2a_stream_event`] for every event. Returning `Err` is
/// non-blocking: it is logged and the pipeline continues.
#[async_trait]
pub trait A2aPlugin: Send + Sync {
    fn name(&self) -> &str;

    async fn pre_a2a_hook(
        &self,
        _ctx: &mut Context,
        _req: &mut A2aRequest,
    ) -> anyhow::Result<A2aPreOutcome> {
        Ok(A2aPreOutcome::Continue)
    }

    async fn post_a2a_hook(
        &self,
        _ctx: &mut Context,
        _req: &A2aRequest,
        _result: &mut Result<serde_json::Value, OgrError>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Observe one stream event (`{"task"|"message"|"statusUpdate"|"artifactUpdate": …}`).
    fn on_a2a_stream_event(&self, _ctx: &Context, _req: &A2aRequest, _event: &serde_json::Value) {}
}
