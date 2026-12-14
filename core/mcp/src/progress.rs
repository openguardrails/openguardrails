//! Progress of a tool call, relayed from the upstream server to the caller
//! (Bifrost `core/mcp/progress.go`). The upstream only ever sees a token made
//! for that one call, so a server cannot report on another's.

use std::sync::Arc;

use ogr_core::Context;
use serde_json::Value;
use tokio::sync::mpsc;

/// Where a request's progress goes: the `params` of each upstream
/// `notifications/progress`, without the token.
pub type ProgressSink = mpsc::UnboundedSender<Value>;

struct Reporter(ProgressSink);

/// Ask for the progress of the tool calls of this request.
pub fn report_to(ctx: &mut Context, sink: ProgressSink) {
    ctx.guards.push(Arc::new(Reporter(sink)));
}

pub(crate) fn sink(ctx: &Context) -> Option<ProgressSink> {
    ctx.guards
        .iter()
        .find_map(|g| g.downcast_ref::<Reporter>())
        .map(|r| r.0.clone())
}
