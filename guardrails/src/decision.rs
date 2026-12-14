//! Decisions, provider verdicts and evaluation results.

use serde::{Deserialize, Serialize};

use crate::config::{Phase, Target};
use crate::redact::Finding;

/// Guardrail decision. Ordered by severity: the most severe one wins when
/// several providers or rules match (`hard_block > soft_block > ask > redact > allow`).
#[derive(
    Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    #[default]
    Allow,
    Redact,
    /// A local detector's "the model decides": answered within the rule
    /// by the Ngila model, never the final decision.
    Ask,
    /// Refuse and say why, so the agent can adapt: the tool does not run; on
    /// LLM traffic (policies with `action: soft_block`) a refusal answer.
    /// `soft_deny` is its former name.
    #[serde(alias = "soft_deny")]
    SoftBlock,
    /// Stop the request (= Bifrost "block"). `hard_deny` is its former name.
    #[serde(alias = "hard_deny")]
    HardBlock,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Redact => "redact",
            Self::Ask => "ask",
            Self::SoftBlock => "soft_block",
            Self::HardBlock => "hard_block",
        }
    }

    pub fn is_deny(self) -> bool {
        matches!(self, Self::SoftBlock | Self::HardBlock)
    }

    /// Soft block only exists for tool phases; elsewhere it is a hard block.
    pub fn for_target(self, target: Target) -> Self {
        if self == Self::SoftBlock && !target.is_tool() {
            Self::HardBlock
        } else {
            self
        }
    }
}

/// What a single detection did (`guardrail_debug.detections[].action`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DetectAction {
    Detect,
    Block,
    Redact,
    Ask,
    Allow,
}

/// One thing a provider found.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Detection {
    pub action: DetectAction,
    /// Entity type / rule id / category, never the matched text.
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One internal judge call (`guardrail_debug.judge_calls[]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct JudgeCall {
    pub judge_provider: String,
    pub judge_model: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

/// A provider's answer for one evaluation.
#[derive(Debug, Clone, Default)]
pub struct Verdict {
    pub decision: Decision,
    pub reason: Option<String>,
    /// Spans to redact (applied according to their mode).
    pub findings: Vec<Finding>,
    pub detections: Vec<Detection>,
    pub judge_calls: Vec<JudgeCall>,
}

impl Verdict {
    pub fn allow() -> Self {
        Self::default()
    }

    pub fn with(decision: Decision, reason: impl Into<String>) -> Self {
        Self {
            decision,
            reason: Some(reason.into()),
            ..Default::default()
        }
    }

    /// Fold another verdict into this one (most severe decision wins; the
    /// reason follows the decision).
    pub fn merge(&mut self, other: Verdict) {
        if other.decision > self.decision {
            self.decision = other.decision;
            self.reason = other.reason;
        } else if other.decision == self.decision && self.reason.is_none() {
            self.reason = other.reason;
        }
        self.findings.extend(other.findings);
        self.detections.extend(other.detections);
        self.judge_calls.extend(other.judge_calls);
    }
}

/// Permission checks fail closed on errors and timeouts.
#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum ProviderError {
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    #[error("provider timed out")]
    Timeout,
    /// No model to ask: no key for it, or the policy does not ask one.
    #[error("not set up: {0}")]
    NotConfigured(String),
    #[error("{0}")]
    Failed(String),
}

/// Result of one profile within a rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileResult {
    pub profile_id: i64,
    pub profile_name: String,
    pub provider: String,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detections: Vec<Detection>,
    pub latency_ms: u64,
}

/// Result of one matched rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuleResult {
    pub rule_id: i64,
    pub rule_name: String,
    pub target: Target,
    pub phase: Phase,
    /// Decision after ask resolution (what this rule contributes).
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `true` unless the rule runs in output monitor mode.
    pub enforced: bool,
    /// Classifier outcome before any human review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_resolution: Option<String>,
    /// A human fallback is separate from the classifier's original verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_resolution: Option<String>,
    pub profiles: Vec<ProfileResult>,
    pub latency_ms: u64,
}
