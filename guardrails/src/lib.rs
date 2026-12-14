//! OpenGuardrails: the guardrails engine.
//!
//! Write a policy once ([`policy::Policy`]: what to detect, where, and what
//! to do about it) and enforce it wherever an agent meets the world. This
//! crate is the guardrails and nothing else: no gateway, no HTTP server, no
//! database. Whoever sits in the path (a gateway, an MCP proxy, an agent
//! plugin, an SDK) reports what it sees with one call, [`evaluate`], and does
//! what the answer says.
//!
//! - [`policy`]: policies, the actions (`hard_block`, `soft_block`,
//!   `redact`, `detect_only`) and where they apply (`input`, `output`,
//!   `tool_call`, `tool_result`, `mcp_tool_call`, `mcp_tool_result`).
//! - [`evaluate`]: [`Guardrails`], the evaluate call and `restore`.
//! - [`providers`]: the local detectors (`secrets`, `privacy`, `regex`,
//!   `agent_action`, `prompt`) and `ngila`, the Ngila System One model.
//! - [`redact`]: redaction strategies and modes; [`redact::restore`].
//! - [`engine`]: [`GuardrailEngine`], which runs rules × profiles (the shape
//!   Bifrost's guardrail configuration has; policies become these), has the
//!   Ngila model settle what local detectors flag, and aggregates decisions.
//! - [`findings`]: what was flagged, for a person to review.
//! - [`hooks`]: Claude Code and Codex hook payloads to and from evaluations.
//!
//! The model detectors ask their questions through a [`providers::Decider`]
//! (and the `prompt` detector through a [`providers::Judge`]) that the host
//! gives the engine: the crate makes no network call of its own.

pub mod agent;
pub mod cel;
pub mod config;
pub mod content;
pub mod decision;
pub mod engine;
pub mod evaluate;
pub mod findings;
pub mod hooks;
pub mod permissions;
pub mod policy;
pub mod providers;
pub mod redact;
pub mod review;
pub mod risk;

pub use agent::{AgentEvalRequest, AgentEvalResponse, AgentPhase, evaluate_agent};
pub use config::{GuardrailsConfig, Phase, ProfileConfig, RuleConfig, Target};
pub use decision::Decision;
pub use engine::{EvalOutcome, Evaluation, GuardrailEngine};
pub use evaluate::{EvaluateRequest, EvaluateResponse, Guardrails};
pub use policy::{Action, ApplyPoint, Enforced, Policy};
