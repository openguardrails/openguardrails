//! Native agent hook adapters: take the JSON a coding agent sends to its hook
//! (Claude Code / Codex `PreToolUse`, `PostToolUse`, `UserPromptSubmit`,
//! Codex `PermissionRequest`) and return the JSON that agent expects back.
//!
//! Decision mapping. There is no `ask`: the guardrail (with the Ngila model
//! for what local detectors flag) gives the final answer.
//!
//! | decision  | Claude Code PreToolUse                   | Codex PreToolUse                     |
//! |-----------|------------------------------------------|--------------------------------------|
//! | allow     | `permissionDecision: allow` *            | no output (proceed)                  |
//! | redact    | `allow` + `updatedInput`                 | `allow` + `updatedInput`             |
//! | soft_block | `deny` + `permissionDecisionReason`      | `deny` + reason                      |
//! | hard_block | `deny` + reason + `continue: false`      | `deny` + reason                      |
//!
//! \* Only when a rule matched. With no matching rule the hook stays silent so
//! the agent's own permission settings still apply (`allow=explicit` forces
//! `allow`; `allow=passthrough` never emits it).

use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::{AgentEvalRequest, AgentEvalResponse, AgentPhase, evaluate_agent};
use crate::decision::Decision;
use crate::engine::GuardrailEngine;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookAgent {
    ClaudeCode,
    Codex,
}

impl HookAgent {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude-code" | "claude" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn surface(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
        }
    }
}

/// How to report `allow`.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AllowMode {
    /// `allow` when a rule matched, silent otherwise.
    #[default]
    Matched,
    /// Always emit `allow`.
    Explicit,
    /// Never emit `allow` (the agent's own permissions decide).
    Passthrough,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HookOptions {
    #[serde(default)]
    pub allow: AllowMode,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(String::from)
}

/// Translate a native hook payload into an evaluation request. Returns `None`
/// for events we do not handle.
pub fn to_request(
    agent: HookAgent,
    payload: &Value,
    _opts: &HookOptions,
) -> Option<AgentEvalRequest> {
    let event = s(payload, "hook_event_name").unwrap_or_default();
    let phase = match event.as_str() {
        "PreToolUse" | "PermissionRequest" => AgentPhase::ToolCall,
        "PostToolUse" => AgentPhase::ToolResult,
        "UserPromptSubmit" => AgentPhase::Input,
        _ => return None,
    };
    let model = s(payload, "model");
    Some(AgentEvalRequest {
        surface: agent.surface().into(),
        phase,
        tool_name: s(payload, "tool_name"),
        tool_input: payload.get("tool_input").cloned(),
        tool_response: payload.get("tool_response").cloned(),
        session: s(payload, "session_id"),
        cwd: s(payload, "cwd"),
        agent: s(payload, "agent_type").or_else(|| Some(agent.surface().into())),
        content: s(payload, "prompt"),
        model,
        ..Default::default()
    })
}

fn reason_text(r: &AgentEvalResponse) -> String {
    let base = r
        .reason
        .clone()
        .unwrap_or_else(|| "blocked by OpenGuardrails policy".into());
    format!("OpenGuardrails: {base}")
}

/// Build the native hook output for an evaluation result.
pub fn to_output(
    agent: HookAgent,
    payload: &Value,
    r: &AgentEvalResponse,
    opts: &HookOptions,
) -> Value {
    let event = s(payload, "hook_event_name").unwrap_or_default();
    let matched = !r.results.is_empty();
    let reason = reason_text(r);
    match event.as_str() {
        "PreToolUse" => {
            let decision = |d: &str, reason: Option<&str>, updated: Option<&Value>| {
                let mut h = json!({"hookEventName": "PreToolUse", "permissionDecision": d});
                if let Some(rs) = reason {
                    h["permissionDecisionReason"] = json!(rs);
                }
                if let Some(u) = updated {
                    h["updatedInput"] = u.clone();
                }
                json!({ "hookSpecificOutput": h })
            };
            match r.decision {
                Decision::Allow | Decision::Ask => {
                    let emit = match opts.allow {
                        AllowMode::Explicit => true,
                        AllowMode::Passthrough => false,
                        AllowMode::Matched => matched && agent == HookAgent::ClaudeCode,
                    };
                    if emit {
                        decision("allow", Some("OpenGuardrails: allowed by policy"), None)
                    } else {
                        json!({})
                    }
                }
                Decision::Redact => decision(
                    "allow",
                    Some("OpenGuardrails: sensitive values were redacted"),
                    r.updated_input.as_ref(),
                ),
                Decision::SoftBlock => decision("deny", Some(&reason), None),
                Decision::HardBlock => {
                    let mut out = decision("deny", Some(&reason), None);
                    if agent == HookAgent::ClaudeCode {
                        out["continue"] = json!(false);
                        out["stopReason"] = json!(reason);
                    }
                    out
                }
            }
        }
        "PermissionRequest" => match r.decision {
            Decision::SoftBlock | Decision::HardBlock => json!({
                "hookSpecificOutput": {"hookEventName": "PermissionRequest",
                    "decision": {"behavior": "deny", "message": reason}}
            }),
            _ => json!({}),
        },
        "PostToolUse" => match r.decision {
            Decision::Allow => json!({}),
            Decision::Redact => {
                let mut h = json!({"hookEventName": "PostToolUse",
                    "additionalContext": "OpenGuardrails redacted sensitive values from this tool result."});
                if agent == HookAgent::ClaudeCode
                    && let Some(u) = &r.updated_output
                {
                    h["updatedToolOutput"] = u.clone();
                }
                json!({ "hookSpecificOutput": h })
            }
            Decision::HardBlock => json!({
                "decision": "block", "reason": reason,
                "continue": false, "stopReason": reason,
            }),
            _ => json!({"decision": "block", "reason": reason}),
        },
        "UserPromptSubmit" => match r.decision {
            Decision::Allow => json!({}),
            Decision::Redact => json!({
                "decision": "block",
                "reason": format!(
                    "OpenGuardrails: the prompt contains sensitive values. Redacted version: {}",
                    r.updated_content.clone().unwrap_or_default()
                ),
            }),
            _ => json!({"decision": "block", "reason": reason}),
        },
        _ => json!({}),
    }
}

/// Evaluate a native hook payload and return the native output.
pub async fn handle(
    engine: &GuardrailEngine,
    agent: HookAgent,
    payload: &Value,
    opts: &HookOptions,
) -> (Value, Option<AgentEvalResponse>) {
    let Some(req) = to_request(agent, payload, opts) else {
        return (json!({}), None);
    };
    let (resp, _) = evaluate_agent(engine, req).await;
    (to_output(agent, payload, &resp, opts), Some(resp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GuardrailsConfig;

    fn engine() -> GuardrailEngine {
        let e = GuardrailEngine::new();
        let cfg: GuardrailsConfig = serde_json::from_value(json!({
            "guardrail_providers": [
                {"id": 1, "provider_name": "agent-action", "policy_name": "a", "config": {
                    "soft_block": ["Bash(rm -rf *)"], "allow": ["Bash(ls)"]}},
                {"id": 2, "provider_name": "agent-action", "policy_name": "h", "config": {
                    "catalog": false, "hard_block": ["Bash(shutdown*)"]}},
                {"id": 3, "provider_name": "regex", "policy_name": "pii", "config": {"patterns": [
                    {"pattern": "\\b\\d{3}-\\d{2}-\\d{4}\\b", "entity_type": "US_SSN", "action": "redact"}]}}
            ],
            "guardrail_rules": [
                {"id": 1, "name": "bash", "target": "agent_tool", "cel_expression": "tool_name == 'Bash'",
                 "apply_to": "both", "provider_config_ids": [2, 1, 3]},
                {"id": 2, "name": "prompts", "target": "llm", "cel_expression": "true",
                 "apply_to": "input", "provider_config_ids": [3]}
            ]
        }))
        .unwrap();
        assert!(e.load(cfg).is_empty());
        e
    }

    fn pre(cmd: &str) -> Value {
        json!({"session_id": "s", "cwd": "/repo", "hook_event_name": "PreToolUse",
               "tool_name": "Bash", "tool_input": {"command": cmd, "description": "d"}})
    }

    async fn run(agent: HookAgent, payload: Value) -> Value {
        handle(&engine(), agent, &payload, &HookOptions::default())
            .await
            .0
    }

    #[tokio::test]
    async fn claude_code_pre_tool_use() {
        let cc = HookAgent::ClaudeCode;
        let v = run(cc, pre("ls")).await;
        assert_eq!(
            v["hookSpecificOutput"]["permissionDecision"],
            json!("allow")
        );
        let v = run(cc, pre("rm -rf build")).await;
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        assert!(v.get("continue").is_none());
        let v = run(cc, pre("shutdown now")).await;
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        assert_eq!(v["continue"], json!(false));
        // Flagged by the catalog, and no Ngila to judge it: refused, with the
        // way to auto mode.
        let v = run(cc, pre("git reset --hard")).await;
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        assert!(
            v["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("auto mode")
        );
        let v = run(cc, pre("echo 123-45-6789")).await;
        assert_eq!(
            v["hookSpecificOutput"]["permissionDecision"],
            json!("allow")
        );
        assert_eq!(
            v["hookSpecificOutput"]["updatedInput"],
            json!({"command": "echo [US_SSN]", "description": "d"})
        );
        // No rule matched: stay silent so Claude Code's permissions apply.
        let mut p = pre("ls");
        p["tool_name"] = json!("Read");
        assert_eq!(run(cc, p).await, json!({}));
    }

    #[tokio::test]
    async fn codex_pre_tool_use_and_others() {
        let cx = HookAgent::Codex;
        assert_eq!(run(cx, pre("ls")).await, json!({}));
        let v = run(cx, pre("rm -rf build")).await;
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        let v = run(cx, pre("git reset --hard")).await;
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        let mut p = pre("rm -rf x");
        p["hook_event_name"] = json!("PermissionRequest");
        let v = run(cx, p).await;
        assert_eq!(
            v["hookSpecificOutput"]["decision"]["behavior"],
            json!("deny")
        );

        let post = json!({"hook_event_name": "PostToolUse", "tool_name": "Bash",
            "tool_input": {"command": "cat f"}, "tool_response": {"stdout": "ssn 123-45-6789"}});
        let v = run(HookAgent::ClaudeCode, post.clone()).await;
        assert_eq!(
            v["hookSpecificOutput"]["updatedToolOutput"],
            json!({"stdout": "ssn [US_SSN]"})
        );
        let prompt =
            json!({"hook_event_name": "UserPromptSubmit", "prompt": "my ssn is 123-45-6789"});
        let v = run(HookAgent::ClaudeCode, prompt).await;
        assert_eq!(v["decision"], json!("block"));
        assert!(v["reason"].as_str().unwrap().contains("[US_SSN]"));
        assert_eq!(run(cx, json!({"hook_event_name": "Stop"})).await, json!({}));
    }
}
