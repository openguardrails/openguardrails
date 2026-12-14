//! Guardrail providers ("how to check"). Each profile builds one provider
//! instance from its `config`.

pub mod agent_action;
pub mod catalog;
pub mod command_guard;
pub mod my_data;
pub mod privacy;
pub mod prompt_guardrail;
pub mod regex;
pub mod secrets;
mod secrets_rules;
pub mod system_one;

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::{Phase, ProfileConfig, Target};
use crate::content::TextView;
use crate::decision::{Decision, ProviderError, Verdict};
use crate::redact::{RedactionMode, RedactionStrategy};

pub use prompt_guardrail::{Judge, JudgeReply};
pub use system_one::Decider;

/// A tool call under evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallRef {
    /// Tool name as the agent reports it (`Bash`, `Read`, `mcp__github__create_issue`).
    pub name: String,
    /// `(client, tool)` for MCP tools.
    pub mcp: Option<(String, String)>,
    /// Server tool annotations from tools/list, never from tool arguments.
    pub annotations: Value,
    pub agent_type: crate::risk::AgentType,
    pub definition: Option<Value>,
    pub profiled_as: Option<&'static str>,
    pub input: Value,
}

impl ToolCallRef {
    /// Build from an agent tool name; recognises Claude-Code-style
    /// `mcp__<server>__<tool>` names as MCP tools.
    pub fn agent(name: &str, input: Value) -> Self {
        let mcp = name.strip_prefix("mcp__").and_then(|rest| {
            rest.split_once("__")
                .map(|(c, t)| (c.to_string(), t.to_string()))
        });
        Self {
            name: name.to_string(),
            mcp,
            input,
            annotations: Value::Null,
            agent_type: Default::default(),
            definition: None,
            profiled_as: None,
        }
    }

    pub fn mcp(client: &str, tool: &str, input: Value) -> Self {
        Self {
            name: format!("mcp__{client}__{tool}"),
            mcp: Some((client.to_string(), tool.to_string())),
            input,
            annotations: Value::Null,
            agent_type: Default::default(),
            definition: None,
            profiled_as: None,
        }
    }
}

/// Everything a provider sees for one evaluation.
#[derive(Debug, Clone)]
pub struct EvalInput<'a> {
    pub target: Target,
    pub phase: Phase,
    pub view: TextView<'a>,
    /// Tool calls being judged: the agent tool / MCP call (input phase) or the
    /// calls a model response proposes (LLM output phase).
    pub tool_calls: &'a [ToolCallRef],
    pub cwd: Option<&'a str>,
    /// Set when a local `ask` is escalated to the profile's System-1 model.
    pub escalation: bool,
    /// Why the local detectors flagged it (escalation only).
    pub escalation_reason: Option<&'a str>,
    /// System-1 answers another plugin already obtained for this request
    /// (`ogr_schemas::system_one::ANSWERS_KEY`).
    pub shared: Option<&'a Map<String, Value>>,
    /// LLM output: the request and the answer, for answer-side detectors
    /// (hallucination, refusal). Set only when such a detector runs.
    pub answer: Option<&'a ogr_schemas::system_one::AnswerContext>,
}

#[async_trait]
pub trait GuardrailProvider: Send + Sync {
    fn provider_name(&self) -> &str;

    /// Whether this profile can deny / ask (streams must then be buffered).
    fn can_block(&self) -> bool;

    /// Whether this profile can rewrite live content.
    fn runtime_redacts(&self) -> bool {
        false
    }

    async fn evaluate(&self, input: &EvalInput<'_>) -> Result<Verdict, ProviderError>;

    /// Whether this profile asks questions about the answer (LLM output):
    /// the answer context is then built for it.
    fn answer_side(&self) -> bool {
        false
    }

    /// Signals this profile reads (a `fact_check` signal gates the
    /// hallucination detector), asked on the request's signals call.
    fn signals_read(&self) -> Vec<String> {
        Vec::new()
    }

    /// The System-1 decision request this provider would make for `input`,
    /// so another plugin can ask its questions on a call of its own.
    fn plan(&self, _input: &EvalInput<'_>) -> Option<ogr_schemas::system_one::PlannedCall> {
        None
    }
}

/// The gateway's System-1 model, read at evaluation time.
pub type ModelSource = Arc<dyn Fn() -> String + Send + Sync>;

/// Shared dependencies for building providers.
#[derive(Clone, Default)]
pub struct ProviderDeps {
    pub judge: Option<Arc<dyn Judge>>,
    /// Runs `system-one` decision requests through the gateway.
    pub decider: Option<Arc<dyn Decider>>,
    /// The model of `system-one` profiles that set none.
    pub system_one_model: Option<ModelSource>,
    pub risks: Arc<crate::risk::RiskDb>,
    pub profiler: Option<Arc<dyn crate::permissions::Profiler>>,
}

pub fn build(
    profile: &ProfileConfig,
    deps: &ProviderDeps,
) -> Result<Arc<dyn GuardrailProvider>, String> {
    let cfg = &profile.config;
    Ok(match profile.provider_name.as_str() {
        "regex" => Arc::new(regex::RegexProvider::from_config(cfg)?),
        "secrets" => Arc::new(secrets::SecretsProvider::from_config(cfg)?),
        "privacy" => Arc::new(privacy::PrivacyProvider::from_config(cfg)?),
        "my-data" => Arc::new(my_data::MyDataProvider::from_config(cfg)?),
        "prompt-guardrail" => Arc::new(prompt_guardrail::PromptGuardrail::from_config(
            cfg,
            deps.judge.clone(),
        )?),
        "agent-action" => {
            Arc::new(agent_action::AgentActionProvider::from_config(cfg)?.with_deps(deps))
        }
        // `openguardrails` (the former hosted-API stub) loads as `system-one`.
        system_one::PROVIDER_NAME | system_one::LEGACY_NAME => Arc::new(
            system_one::SystemOne::from_config(cfg, deps.decider.clone())?
                .with_default_model(deps.system_one_model.clone()),
        ),
        other => return Err(format!("unsupported guardrail provider '{other}'")),
    })
}

/// `action` for providers with Bifrost action controls.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchAction {
    DetectOnly,
    #[default]
    Block,
    Redact,
}

/// How a block is enforced. `soft_block` only exists on tool phases
/// (elsewhere it is a hard block).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlockAs {
    #[default]
    HardBlock,
    SoftBlock,
}

impl BlockAs {
    pub fn decision(self, target: Target) -> Decision {
        match self {
            Self::SoftBlock if target.is_tool() => Decision::SoftBlock,
            _ => Decision::HardBlock,
        }
    }
}

/// Common action settings (`action`, `redaction_strategy`, `redaction_mode`, `block_as`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct ActionSettings {
    #[serde(default)]
    pub action: MatchAction,
    #[serde(default)]
    pub redaction_strategy: RedactionStrategy,
    #[serde(default)]
    pub redaction_mode: RedactionMode,
    #[serde(default)]
    pub block_as: BlockAs,
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(
    cfg: &Map<String, Value>,
    what: &str,
) -> Result<T, String> {
    serde_json::from_value(Value::Object(cfg.clone()))
        .map_err(|e| format!("invalid {what} config: {e}"))
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use crate::content::Segment;

    pub fn segs(texts: &[&str]) -> Vec<Segment> {
        texts.iter().map(|t| Segment::plain(*t)).collect()
    }

    pub fn input<'a>(
        target: Target,
        segs: &'a [Segment],
        calls: &'a [ToolCallRef],
    ) -> EvalInput<'a> {
        EvalInput {
            target,
            phase: Phase::Input,
            view: TextView::all(segs),
            tool_calls: calls,
            cwd: Some("/repo"),
            escalation: false,
            escalation_reason: None,
            shared: None,
            answer: None,
        }
    }
}
