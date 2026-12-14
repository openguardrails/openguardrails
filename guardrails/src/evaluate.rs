//! The interface: policies in, one call per thing seen, what to do out.
//!
//! ```no_run
//! # async fn demo() -> Result<(), String> {
//! use ogr_guardrails::{EvaluateRequest, Guardrails};
//!
//! let guardrails = Guardrails::from_json(r#"{"policies": [{
//!     "name": "no-secrets-to-the-model",
//!     "apply_to": ["input", "tool_result"],
//!     "detect": "secrets",
//!     "action": "redact",
//!     "redact": {"restore": true}
//! }]}"#)?;
//!
//! // Before the model sees the prompt.
//! let request: EvaluateRequest = serde_json::from_str(
//!     r#"{"apply_to": "input", "content": "deploy with AKIAIOSFODNN7EXAMPLE"}"#,
//! ).map_err(|e| e.to_string())?;
//! let verdict = guardrails.evaluate(request).await;
//! // verdict.action is `redact`; send verdict.updated_content instead.
//!
//! // After the model answered: put the values back.
//! let answer = "I used [AWS_ACCESS_TOKEN-1] to deploy.";
//! let answer = match &verdict.restore {
//!     Some(mapping) => Guardrails::restore(answer, mapping),
//!     None => answer.to_string(),
//! };
//! # Ok(()) }
//! ```
//!
//! Nothing is kept between calls: the mapping that puts redacted values back
//! travels with the answer of the call that redacted them, and the caller
//! holds it for as long as it needs.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::config::GuardrailsConfig;
use crate::engine::GuardrailEngine;
use crate::policy::Policy;
use crate::providers::{Decider, Judge};

/// What the caller sees: where (`apply_to`), the content (messages, a tool
/// call, a tool result) and who is asking.
pub use crate::agent::AgentEvalRequest as EvaluateRequest;
/// What to do: the `action`, the rewritten content when it is `redact`, the
/// `restore` mapping, and what each policy found.
pub use crate::agent::AgentEvalResponse as EvaluateResponse;

/// A set of policies, ready to evaluate.
#[derive(Clone, Default)]
pub struct Guardrails {
    engine: Arc<GuardrailEngine>,
}

impl Guardrails {
    /// Guardrails with these policies. Fails on the first policy that is not
    /// valid, naming it.
    pub fn new(policies: Vec<Policy>) -> Result<Self, String> {
        Self::from_config(GuardrailsConfig {
            policies,
            ..Default::default()
        })
    }

    /// From a configuration: `{"policies": [...]}` (and, for configurations
    /// that have them, `guardrail_providers` and `guardrail_rules`).
    pub fn from_json(json: &str) -> Result<Self, String> {
        let config: GuardrailsConfig =
            serde_json::from_str(json).map_err(|e| format!("invalid guardrails config: {e}"))?;
        Self::from_config(config)
    }

    pub fn from_config(config: GuardrailsConfig) -> Result<Self, String> {
        let engine = Arc::new(GuardrailEngine::new());
        match engine.load(config).into_iter().next() {
            Some(problem) => Err(problem),
            None => Ok(Self { engine }),
        }
    }

    /// Around an engine the host already runs.
    pub fn with_engine(engine: Arc<GuardrailEngine>) -> Self {
        Self { engine }
    }

    /// How the `ngila` detector reaches the Ngila System One model.
    pub fn with_decider(self, decider: Arc<dyn Decider>) -> Self {
        self.engine.set_decider(decider);
        self
    }

    /// How the `prompt` detector reaches its judge model.
    pub fn with_judge(self, judge: Arc<dyn Judge>) -> Self {
        self.engine.set_judge(judge);
        self
    }

    pub fn engine(&self) -> &Arc<GuardrailEngine> {
        &self.engine
    }

    /// Evaluate one thing seen against the policies.
    pub async fn evaluate(&self, request: EvaluateRequest) -> EvaluateResponse {
        crate::agent::evaluate_agent(&self.engine, request).await.0
    }

    /// Put redacted values back (see [`crate::redact::restore`]).
    pub fn restore(text: &str, mapping: &BTreeMap<String, String>) -> String {
        crate::redact::restore(text, mapping)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Enforced;
    use serde_json::{Value, json};

    fn guardrails(policies: Value) -> Guardrails {
        Guardrails::from_json(&json!({ "policies": policies }).to_string()).unwrap()
    }

    fn request(v: Value) -> EvaluateRequest {
        serde_json::from_value(v).unwrap()
    }

    const KEY: &str = "AKIAQ4XJ7NWL2ZK5TB3M";

    #[tokio::test]
    async fn redacts_and_restores() {
        let g = guardrails(json!([{
            "name": "no-secrets-to-the-model",
            "apply_to": ["input", "tool_result"],
            "detect": "secrets",
            "action": "redact",
            "redact": {"restore": true}
        }]));
        let v = g
            .evaluate(request(json!({
                "apply_to": "input",
                "content": format!("deploy with aws key {KEY} now")
            })))
            .await;
        assert_eq!(v.action, Enforced::Redact);
        let sent = v.updated_content.clone().unwrap();
        assert!(!sent.contains(KEY), "{sent}");
        let mapping = v.restore.expect("a mapping to restore with");
        let placeholder = mapping.keys().next().unwrap().clone();
        let answer = format!("I deployed with [{placeholder}].");
        assert_eq!(
            Guardrails::restore(&answer, &mapping),
            format!("I deployed with {KEY}.")
        );
        // The same policy on a tool result.
        let v = g
            .evaluate(request(json!({
                "apply_to": "tool_result",
                "tool_name": "Read",
                "tool_result": {"text": format!("AWS_ACCESS_KEY_ID={KEY}")}
            })))
            .await;
        assert_eq!(v.action, Enforced::Redact);
        assert!(!v.updated_output.unwrap().to_string().contains(KEY));
        // Not where it does not apply.
        let v = g
            .evaluate(request(
                json!({"apply_to": "output", "content": format!("key {KEY}")}),
            ))
            .await;
        assert_eq!(v.action, Enforced::Allow);
    }

    #[tokio::test]
    async fn the_action_is_the_policys() {
        let with = |action: &str| {
            guardrails(json!([{
                "name": "keys",
                "apply_to": ["input", "tool_call", "mcp_tool_call"],
                "detect": "secrets",
                "action": action
            }]))
        };
        let input = json!({"apply_to": "input", "content": format!("aws key {KEY}")});
        let tool = json!({"apply_to": "tool_call", "tool_name": "Bash",
            "tool_input": {"command": format!("export AWS_ACCESS_KEY_ID={KEY}")}});

        let v = with("hard_block").evaluate(request(input.clone())).await;
        assert_eq!(v.action, Enforced::HardBlock);
        assert!(v.reason.is_some());
        let v = with("soft_block").evaluate(request(tool.clone())).await;
        assert_eq!(v.action, Enforced::SoftBlock);
        // Detect only: recorded, nothing changes.
        let v = with("detect_only").evaluate(request(input)).await;
        assert_eq!(v.action, Enforced::Allow);
        assert!(v.updated_content.is_none());
        assert_eq!(v.results.len(), 1);
        assert!(!v.results[0].profiles[0].detections.is_empty());
    }

    #[tokio::test]
    async fn mcp_and_agent_phases_are_independent() {
        let g = guardrails(json!([
            {"name": "mcp-keys", "apply_to": ["mcp_tool_call"], "detect": "secrets",
             "action": "hard_block", "when": "mcp_client == 'github'"},
            {"name": "tool-keys", "apply_to": ["tool_call"], "detect": "secrets",
             "action": "detect_only"}
        ]));
        let args = json!({"body": format!("token: aws {KEY}")});
        // As an MCP proxy reports it.
        let v = g
            .evaluate(request(
                json!({"apply_to": "mcp_tool_call", "mcp_server": "github",
                "tool_name": "create_issue", "tool_input": args}),
            ))
            .await;
        assert_eq!(v.action, Enforced::HardBlock);
        assert_eq!(v.results.len(), 1);
        // As an agent hook reports the same call.
        let v = g
            .evaluate(request(json!({"apply_to": "tool_call",
                "tool_name": "mcp__github__create_issue", "tool_input": args})))
            .await;
        assert_eq!(v.action, Enforced::Allow);
        assert_eq!(v.results.len(), 1);
        // Another server: the condition does not hold.
        let v = g
            .evaluate(request(
                json!({"apply_to": "mcp_tool_call", "mcp_server": "jira",
                "tool_name": "create_issue", "tool_input": args}),
            ))
            .await;
        assert_eq!(v.action, Enforced::Allow);
    }

    /// The README's quick start, word for word.
    #[tokio::test]
    async fn the_readme_example() {
        let g = guardrails(json!([{
            "name": "no-secrets-to-the-model",
            "apply_to": ["input", "tool_result", "mcp_tool_result"],
            "detect": "secrets",
            "action": "redact",
            "redact": {"restore": true}
        }]));
        let v = g
            .evaluate(request(json!({
                "apply_to": "input",
                "content": "deploy with AKIAQ4XJ7NWL2ZK5TB3M"
            })))
            .await;
        let v = serde_json::to_value(&v).unwrap();
        assert_eq!(v["action"], json!("redact"));
        assert_eq!(
            v["updated_content"],
            json!("deploy with [AWS_ACCESS_TOKEN-1]")
        );
        assert_eq!(
            v["restore"],
            json!({"AWS_ACCESS_TOKEN-1": "AKIAQ4XJ7NWL2ZK5TB3M"})
        );
    }

    #[test]
    fn a_policy_that_is_not_valid_is_named() {
        let e = Guardrails::from_json(r#"{"policies": [{"name": "p", "detect": "nope"}]}"#)
            .err()
            .unwrap();
        assert!(e.contains("policy p") && e.contains("nope"), "{e}");
    }
}
