//! OpenGuardrails inside the OpenGuardrails gateway.
//!
//! The guardrails themselves are the [`ogr_guardrails`] engine, which knows
//! nothing about a gateway. This crate is one way to run it: as the gateway's
//! LLM ([`ogr_core::Plugin`]) and MCP ([`ogr_core::McpPlugin`]) plugin, with
//! the configuration kept in the gateway's database and the Bifrost-shaped
//! management API.
//!
//! - [`GuardrailPlugin`]: the LLM and MCP hooks.
//! - [`GuardrailService`]: persistence, hot reload, management operations.
//! - [`judge`]: the judge and the System One decider, run through the gateway.
//! - [`findings`]: what the guardrails flagged, stored for review.
//! - [`api`]: the management API's request and response shapes.

pub mod api;
pub mod approvals;
mod bundles;
pub mod findings;
pub mod judge;
pub mod plugin;
mod profiling;
pub mod sandbox;
pub mod service;
pub mod store;

// The engine's modules, so the gateway reaches all of it through this crate.
/// The engine's side of findings (what a finding holds).
pub use ogr_guardrails::findings as finding;
pub use ogr_guardrails::{
    AgentEvalRequest, AgentEvalResponse, AgentPhase, Decision, EvalOutcome, Evaluation,
    GuardrailEngine, GuardrailsConfig, Phase, ProfileConfig, RuleConfig, Target, evaluate_agent,
};
pub use ogr_guardrails::{
    agent, cel, config, content, decision, engine, evaluate, hooks, policy, providers, redact,
};
pub use plugin::{GuardrailPlugin, SKIP_GUARDRAILS_KEY};
pub use service::GuardrailService;

/// The identity guardrail conditions read, from a gateway request.
pub fn identity(ctx: &ogr_core::Context) -> cel::Identity {
    let name = |k: &str| {
        ctx.values
            .get(k)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    cel::Identity {
        headers: ctx.headers.clone(),
        // The resolved key id only: never the raw secret key value.
        virtual_key: ctx.virtual_key_id.clone(),
        team: ctx.team.clone(),
        customer: ctx.customer.clone(),
        user: ctx.user.clone(),
        virtual_key_name: name("virtual_key_name"),
        team_name: name("team_name"),
        customer_name: name("customer_name"),
    }
}
