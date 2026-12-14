//! Configuration model (`guardrails_config`).
//!
//! `policies[]` is what users write ([`crate::policy`]). The engine runs
//! rules × profiles, the shape Bifrost's configuration has and its console
//! edits: `guardrail_providers[]` are the reusable *profiles* ("how to
//! check"), `guardrail_rules[]` select *when* and *where* to run them. A
//! policy becomes one profile and its rules when the configuration loads.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `guardrails_config` section.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GuardrailsConfig {
    /// The policies ([`crate::policy::Policy`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<crate::policy::Policy>,
    #[serde(default)]
    pub guardrail_providers: Vec<ProfileConfig>,
    #[serde(default)]
    pub guardrail_rules: Vec<RuleConfig>,
}

/// Where a rule executes.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// LLM request (input) / response (output).
    #[default]
    Llm,
    /// MCP tool arguments (input) / tool result (output) at the gateway.
    Mcp,
    /// Agent tool calls that do not go through MCP (Bash, Read, function
    /// tools), reported by agent hooks / SDKs. OpenGuardrails extension.
    AgentTool,
}

impl Target {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Mcp => "mcp",
            Self::AgentTool => "agent_tool",
        }
    }

    /// Tool phases may `soft_block`; LLM phases escalate soft blocks to hard blocks.
    pub fn is_tool(self) -> bool {
        matches!(self, Self::Mcp | Self::AgentTool)
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ApplyTo {
    #[default]
    Input,
    Output,
    Both,
}

impl ApplyTo {
    pub fn covers(self, phase: Phase) -> bool {
        matches!(
            (self, phase),
            (Self::Both, _) | (Self::Input, Phase::Input) | (Self::Output, Phase::Output)
        )
    }
}

/// Evaluation phase: before (input) or after (output) the model / tool.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Input,
    Output,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationMode {
    #[default]
    Bundled,
    PerTurn,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    #[default]
    Enforce,
    Monitor,
}

/// One guardrail rule (Bifrost `guardrail_rules[]` + `target: agent_tool`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuleConfig {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub target: Target,
    #[serde(default = "default_cel")]
    pub cel_expression: String,
    /// UI query-builder state; stored, never evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<Value>,
    #[serde(default)]
    pub apply_to: ApplyTo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_rate: Option<u32>,
    /// Seconds (default 60). Values >= 1000 are read as milliseconds, since
    /// some Bifrost examples use milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    /// The timeout in milliseconds, whatever its size (policies set it).
    /// Wins over `timeout`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_all_conversation_turns: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns_to_send: Option<u32>,
    #[serde(default)]
    pub evaluation_mode: EvaluationMode,
    #[serde(default)]
    pub output_mode: OutputMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_replay_event_interval_ms: Option<u32>,
    /// Ordered profile ids.
    #[serde(default)]
    pub provider_config_ids: Vec<i64>,
    /// A soft block stays one on LLM input and output: the caller answers with
    /// a refusal the agent reads and goes on from, instead of failing the
    /// request (policies with `action: soft_block`). Without it a soft block
    /// exists on tool phases only and is a hard block elsewhere.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub soft_block_llm: bool,
}

impl Default for RuleConfig {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            description: None,
            enabled: true,
            target: Target::Llm,
            cel_expression: default_cel(),
            query: None,
            apply_to: ApplyTo::Input,
            sampling_rate: None,
            timeout: None,
            timeout_ms: None,
            send_all_conversation_turns: None,
            max_turns_to_send: None,
            evaluation_mode: EvaluationMode::Bundled,
            output_mode: OutputMode::Enforce,
            stream_replay_event_interval_ms: None,
            provider_config_ids: vec![],
            soft_block_llm: false,
        }
    }
}

impl RuleConfig {
    pub fn timeout(&self) -> std::time::Duration {
        match self.timeout_ms {
            Some(ms) if ms > 0 => std::time::Duration::from_millis(ms),
            _ => timeout_value(self.timeout, 60),
        }
    }

    /// Whether the output phase of this rule only records (never enforces).
    pub fn monitors_output(&self) -> bool {
        self.output_mode == OutputMode::Monitor
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("rule name is required".into());
        }
        if let Some(r) = self.sampling_rate
            && r > 100
        {
            return Err("sampling_rate must be between 0 and 100".into());
        }
        if let Some(ms) = self.stream_replay_event_interval_ms
            && ms > 1000
        {
            return Err("stream_replay_event_interval_ms must be at most 1000".into());
        }
        if self.output_mode == OutputMode::Monitor && self.apply_to == ApplyTo::Input {
            return Err("output_mode monitor requires apply_to output or both".into());
        }
        let mut seen = std::collections::HashSet::new();
        for id in &self.provider_config_ids {
            if !seen.insert(id) {
                return Err(format!("duplicate profile id {id} in provider_config_ids"));
            }
        }
        Ok(())
    }
}

/// One guardrail profile (Bifrost `guardrail_providers[]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileConfig {
    #[serde(default)]
    pub id: i64,
    pub provider_name: String,
    #[serde(default)]
    pub policy_name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub config: Map<String, Value>,
}

impl ProfileConfig {
    pub fn timeout(&self) -> Option<std::time::Duration> {
        self.timeout
            .or_else(|| self.config.get("timeout").and_then(Value::as_u64))
            .map(|t| timeout_value(Some(t), 30))
    }

    /// `"<provider>:<id>"` reference used by the HTTP API.
    pub fn reference(&self) -> String {
        format!("{}:{}", self.provider_name, self.id)
    }
}

/// Provider types implemented locally.
pub const PROVIDER_NAMES: &[&str] = &[
    "regex",
    "secrets",
    "prompt-guardrail",
    "agent-action",
    "system-one",
    // Former name of `system-one`, accepted when loading old configs.
    "openguardrails",
];

fn timeout_value(v: Option<u64>, default_secs: u64) -> std::time::Duration {
    match v {
        None | Some(0) => std::time::Duration::from_secs(default_secs),
        Some(ms) if ms >= 1000 => std::time::Duration::from_millis(ms),
        Some(s) => std::time::Duration::from_secs(s),
    }
}

fn default_true() -> bool {
    true
}

fn default_cel() -> String {
    "true".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_bifrost_config_json() {
        let v = json!({
            "guardrail_providers": [
                {"id": 1, "provider_name": "secrets", "policy_name": "Block Leaked Credentials",
                 "enabled": true, "config": {"ignored_secret_keywords": ["example"]}}
            ],
            "guardrail_rules": [
                {"id": 3, "name": "Protect GitHub issue creation", "enabled": true, "target": "mcp",
                 "cel_expression": "mcp_client == 'github'", "apply_to": "input",
                 "sampling_rate": 100, "timeout": 2000, "provider_config_ids": [1]},
                {"id": 4, "name": "agent", "enabled": true, "target": "agent_tool",
                 "cel_expression": "true", "apply_to": "both",
                 "evaluation_mode": "per_turn", "output_mode": "monitor"}
            ]
        });
        let c: GuardrailsConfig = serde_json::from_value(v).unwrap();
        assert_eq!(c.guardrail_rules[0].target, Target::Mcp);
        assert_eq!(
            c.guardrail_rules[0].timeout(),
            std::time::Duration::from_millis(2000)
        );
        assert_eq!(c.guardrail_rules[1].target, Target::AgentTool);
        assert!(c.guardrail_rules[1].validate().is_ok());
    }

    #[test]
    fn validation() {
        let r = RuleConfig {
            name: "x".into(),
            output_mode: OutputMode::Monitor,
            ..Default::default()
        };
        assert!(r.validate().is_err());
        let r = RuleConfig {
            name: "x".into(),
            provider_config_ids: vec![1, 1],
            ..Default::default()
        };
        assert!(r.validate().is_err());
        assert!(ApplyTo::Both.covers(Phase::Output));
        assert!(!ApplyTo::Input.covers(Phase::Output));
    }
}
