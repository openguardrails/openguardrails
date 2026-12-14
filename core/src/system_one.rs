//! Sharing one System-1 (decision) call between the plugins that ask about
//! the same request (design note `docs/design/signals.md` §3).
//!
//! The governance plugin's signals stage runs first. Before it calls the
//! System-1 model it asks a [`QuestionPlanner`] (the guardrails plugin) which
//! input-phase questions the guardrails will ask about the request, and adds
//! those whose model and state match one of its own calls. Their answers are
//! published in `ctx.values[ANSWERS_KEY]` as `{question name: {"model", "fp",
//! "answer"}}`; a guardrail uses an answer only when the fingerprint of what
//! it would ask ([`fingerprint`]: model, state texts, question) is the same,
//! and asks the model only for what is missing.

use ogr_schemas::ChatRequest;

use crate::Context;

pub use ogr_schemas::system_one::*;

/// Tells the signals stage which System-1 questions other plugins will ask
/// about a chat request's input. Called only when the stage runs.
pub trait QuestionPlanner: Send + Sync {
    fn plan(&self, ctx: &Context, req: &ChatRequest) -> Vec<PlannedCall>;

    /// The questions other plugins will ask about a request's answer (the
    /// output phase), so the response stage can ask them on its call.
    fn plan_output(
        &self,
        _ctx: &Context,
        _req: &ChatRequest,
        _answer: &AnswerContext,
    ) -> Vec<PlannedCall> {
        Vec::new()
    }

    /// Signals other plugins' conditions read (guardrail rules reading
    /// `signals.<name>`): the signals stage asks them with the rest.
    fn signals(&self) -> Vec<String> {
        Vec::new()
    }
}
