//! Ported from vLLM Semantic Router `pkg/classification/classifier_signal_conversation.go`,
//! `conversation_tool_calls.go`, `pkg/extproc/utils_neutral.go` (`consumeSemanticMessage`) and
//! `pkg/looper/workflows_tool_state.go` (`IsWorkflowToolCallID`)
//! (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes: read from OGR's chat request
//! (tool results are `tool` messages; Anthropic `is_error` arrives as an `Error: …` text).
//!
//! Request-shape facts for routing rules: tool definitions, tool calls and
//! results, tool results that failed, tool calls that miss a required
//! argument, whether a tool loop is active, whether the conversation ends in
//! the result of a workflow (Flow) tool call. No session state: the client
//! resends the history every turn, so every replica reads the same.

use std::collections::HashMap;

use ogr_schemas::{ChatRequest, MessageContent, Role};
use serde_json::Value;

/// Which client protocol the request came in, for reading tool results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Wire {
    /// Anthropic Messages (Claude Code).
    Anthropic,
    /// OpenAI Chat or Responses (Codex), and everything else.
    #[default]
    OpenAi,
}

/// The facts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_definitions: usize,
    /// Tool calls the assistant made in the conversation.
    pub tool_calls: usize,
    /// Tool results in the conversation.
    pub tool_results: usize,
    /// Failed tool results of the current user turn since the last two
    /// successes in a row (two successes clear the count).
    pub failed_tool_results: usize,
    /// Tool calls of the last assistant turn whose arguments are not a JSON
    /// object or miss a required property of the tool they name.
    pub invalid_tool_calls: usize,
    /// The last message is a tool result or an assistant tool call, or the
    /// last user message follows a tool result.
    pub active_tool_loop: bool,
    /// The last message is the result of a tool call whose id carries
    /// workflow continuation state (`flowtool_<state>__…`, upstream's
    /// `flow_tool_state` source): a managed workflow is resuming.
    pub flow_tool_result: bool,
}

/// Prefix and separator of a workflow (Flow) tool call id:
/// `flowtool_<state>__<sequence>__<original id>`.
const FLOW_TOOL_PREFIX: &str = "flowtool_";
const FLOW_TOOL_SEPARATOR: &str = "__";

/// Whether a tool call id carries workflow continuation state (upstream
/// `IsWorkflowToolCallID`): `flowtool_`, a non-empty state id, then `__`.
pub fn is_flow_tool_call_id(id: &str) -> bool {
    id.strip_prefix(FLOW_TOOL_PREFIX)
        .and_then(|rest| rest.find(FLOW_TOOL_SEPARATOR))
        .is_some_and(|i| i > 0)
}

/// What a tool result says about its call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Unknown,
    Failed,
    Succeeded,
}

/// Consecutive successes that clear the failed-tool-result count.
const RECOVERY_RUN: usize = 2;

const CODEX_SHELL_TOOLS: [&str; 4] = ["shell", "shell_command", "exec_command", "write_stdin"];
const CODEX_HEADER_KEYS: [&str; 7] = [
    "Chunk ID: ",
    "Wall time: ",
    "Exit code: ",
    "Process exited with code ",
    "Process running with session ID ",
    "Original token count: ",
    "Total output lines: ",
];

/// The header Codex writes above a command's output, ending with an
/// `Output:` line: a zero exit code succeeded, any other failed.
pub fn codex_exit_status(text: &str) -> ToolStatus {
    let Some((header, _)) = text.split_once("\nOutput:\n") else {
        return ToolStatus::Unknown;
    };
    let mut status = ToolStatus::Unknown;
    for line in header.split('\n') {
        let Some(key) = CODEX_HEADER_KEYS.iter().find(|k| line.starts_with(**k)) else {
            return ToolStatus::Unknown;
        };
        if matches!(*key, "Exit code: " | "Process exited with code ") {
            let Ok(code) = line[key.len()..].parse::<i64>() else {
                return ToolStatus::Unknown;
            };
            status = if code == 0 {
                ToolStatus::Succeeded
            } else {
                ToolStatus::Failed
            };
        }
    }
    status
}

fn runs_in_background(arguments: &str) -> bool {
    serde_json::from_str::<Value>(arguments)
        .ok()
        .and_then(|v| v.get("run_in_background").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// The status of one tool result. `call` is the call it answers: `(name,
/// arguments)`. Anthropic: a result marked as an error failed; a clear one
/// says the work succeeded only for a foreground `Bash` call. OpenAI wires
/// carry no flag: only the exit code Codex writes above a shell command's
/// output counts.
pub fn tool_status(wire: Wire, call: Option<(&str, &str)>, text: &str) -> ToolStatus {
    if wire == Wire::Anthropic
        && (text.starts_with("Error") || text.starts_with("<tool_use_error>"))
    {
        return ToolStatus::Failed;
    }
    let Some((name, args)) = call else {
        return ToolStatus::Unknown;
    };
    match wire {
        Wire::Anthropic if name == "Bash" && !runs_in_background(args) => ToolStatus::Succeeded,
        Wire::Anthropic => ToolStatus::Unknown,
        Wire::OpenAi if CODEX_SHELL_TOOLS.contains(&name) => codex_exit_status(text),
        Wire::OpenAi => ToolStatus::Unknown,
    }
}

fn text_of(c: &Option<MessageContent>) -> String {
    c.as_ref().map(|c| c.to_text()).unwrap_or_default()
}

fn has_non_text(c: &Option<MessageContent>) -> bool {
    matches!(c, Some(MessageContent::Parts(p)) if p.iter().any(|p| p.kind != "text" && p.kind != "input_text"))
}

/// Read the facts of a request.
pub fn facts(req: &ChatRequest, wire: Wire) -> Facts {
    let mut f = Facts {
        tool_definitions: req.tools.as_ref().map_or(0, Vec::len),
        ..Default::default()
    };
    let mut calls: HashMap<&str, (&str, &str)> = HashMap::new();
    let (mut failed, mut success_run) = (0usize, 0usize);
    let mut last_role: Option<Role> = None;
    let mut last_tool_result = false;
    let mut last_assistant_call = false;
    let mut user_after_tool = false;
    let mut last_flow_result = false;
    for m in &req.messages {
        if matches!(m.role, Role::System | Role::Developer) {
            continue;
        }
        let previous_was_tool = last_tool_result || last_role == Some(Role::Tool);
        last_role = Some(m.role);
        last_tool_result = false;
        last_assistant_call = false;
        user_after_tool = false;
        last_flow_result = false;
        match m.role {
            Role::User => {
                f.user_messages += 1;
                user_after_tool = previous_was_tool;
                // A new human turn starts the failure count over; a user
                // message carrying only tool results (Anthropic) does not.
                if !text_of(&m.content).trim().is_empty() || has_non_text(&m.content) {
                    failed = 0;
                    success_run = 0;
                }
            }
            Role::Assistant => {
                f.assistant_messages += 1;
                for c in m.tool_calls.iter().flatten() {
                    f.tool_calls += 1;
                    last_assistant_call = true;
                    if let Some(id) = c.id.as_deref() {
                        calls.insert(
                            id,
                            (
                                c.function.name.as_deref().unwrap_or(""),
                                c.function.arguments.as_deref().unwrap_or(""),
                            ),
                        );
                    }
                }
            }
            Role::Tool => {
                f.tool_results += 1;
                last_tool_result = true;
                last_flow_result = m.tool_call_id.as_deref().is_some_and(is_flow_tool_call_id);
                let call = m
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| calls.get(id).copied());
                match tool_status(wire, call, &text_of(&m.content)) {
                    ToolStatus::Failed => {
                        failed += 1;
                        success_run = 0;
                    }
                    ToolStatus::Succeeded => {
                        success_run += 1;
                        if success_run >= RECOVERY_RUN {
                            failed = 0;
                        }
                    }
                    ToolStatus::Unknown => {}
                }
            }
            _ => {}
        }
    }
    f.failed_tool_results = failed;
    f.active_tool_loop =
        last_tool_result || last_role == Some(Role::Tool) || user_after_tool || last_assistant_call;
    f.flow_tool_result = last_flow_result;
    f.invalid_tool_calls = invalid_recent_tool_calls(req);
    f
}

/// Tool calls of the last assistant turn that violate the schema of the
/// tool they name: arguments that are not a JSON object, or miss a required
/// property. Adjacent assistant messages are one turn.
pub fn invalid_recent_tool_calls(req: &ChatRequest) -> usize {
    let Some(tools) = req.tools.as_ref().filter(|t| !t.is_empty()) else {
        return 0;
    };
    let mut required: HashMap<&str, Vec<&str>> = HashMap::new();
    for t in tools {
        let Some(f) = &t.function else { continue };
        let props: Vec<&str> = f
            .parameters
            .as_ref()
            .and_then(|p| p.get("required"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !props.is_empty() {
            required.insert(f.name.as_str(), props);
        }
    }
    if required.is_empty() {
        return 0;
    }
    let mut invalid = 0;
    for m in req
        .messages
        .iter()
        .rev()
        .skip_while(|m| m.role != Role::Assistant)
        .take_while(|m| m.role == Role::Assistant)
    {
        for c in m.tool_calls.iter().flatten() {
            let Some(req_props) = c.function.name.as_deref().and_then(|n| required.get(n)) else {
                continue;
            };
            let args = serde_json::from_str::<Value>(c.function.arguments.as_deref().unwrap_or(""));
            let ok = match args {
                Ok(Value::Object(o)) => req_props.iter().all(|p| o.contains_key(*p)),
                _ => false,
            };
            if !ok {
                invalid += 1;
            }
        }
    }
    invalid
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::{ChatMessage, FunctionCall, FunctionDef, Tool, ToolCall};
    use serde_json::json;

    fn call(id: &str, name: &str, args: &str) -> ChatMessage {
        ChatMessage {
            role: Role::Assistant,
            tool_calls: Some(vec![ToolCall {
                id: Some(id.into()),
                function: FunctionCall {
                    name: Some(name.into()),
                    arguments: Some(args.into()),
                },
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    fn result(id: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: Role::Tool,
            content: Some(MessageContent::Text(text.into())),
            tool_call_id: Some(id.into()),
            ..Default::default()
        }
    }

    fn req(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            messages,
            ..Default::default()
        }
    }

    /// Upstream `codexExitStatus` cases (`classifier_signal_conversation_test.go`, 42578dd5b).
    #[test]
    fn codex_exit_codes() {
        use ToolStatus::*;
        for (text, want) in [
            ("Exit code: 0\nWall time: 1s\nOutput:\nok", Succeeded),
            (
                "Chunk ID: 1\nProcess exited with code 2\nOutput:\nboom",
                Failed,
            ),
            ("Process running with session ID 7\nOutput:\n...", Unknown),
            ("Exit code: x\nOutput:\n", Unknown),
            ("echo Exit code: 1\nOutput:\n", Unknown),
            ("no header", Unknown),
        ] {
            assert_eq!(codex_exit_status(text), want, "{text}");
        }
    }

    /// Upstream `TestFailedToolResult*` behaviour (42578dd5b): failures count
    /// within the current turn; two successes in a row clear them.
    #[test]
    fn failed_tool_results_count_until_two_successes() {
        let ok = "Exit code: 0\nOutput:\n";
        let bad = "Exit code: 1\nOutput:\n";
        let mut m = vec![ChatMessage::text(Role::User, "fix the build")];
        for (i, out) in [bad, bad].iter().enumerate() {
            let id = format!("c{i}");
            m.push(call(&id, "shell", "{}"));
            m.push(result(&id, out));
        }
        let f = facts(&req(m.clone()), Wire::OpenAi);
        assert_eq!(
            (f.failed_tool_results, f.tool_calls, f.tool_results),
            (2, 2, 2)
        );
        assert!(f.active_tool_loop);
        m.push(call("c2", "shell", "{}"));
        m.push(result("c2", ok));
        assert_eq!(facts(&req(m.clone()), Wire::OpenAi).failed_tool_results, 2);
        m.push(call("c3", "shell", "{}"));
        m.push(result("c3", ok));
        assert_eq!(facts(&req(m.clone()), Wire::OpenAi).failed_tool_results, 0);
        // A new human turn starts over.
        let mut m2 = vec![ChatMessage::text(Role::User, "a")];
        m2.push(call("x", "shell", "{}"));
        m2.push(result("x", bad));
        m2.push(ChatMessage::text(Role::Assistant, "it failed"));
        m2.push(ChatMessage::text(Role::User, "try again"));
        let f = facts(&req(m2), Wire::OpenAi);
        assert_eq!(f.failed_tool_results, 0);
        assert!(!f.active_tool_loop);
    }

    #[test]
    fn anthropic_errors_and_foreground_bash() {
        let m = vec![
            ChatMessage::text(Role::User, "run tests"),
            call("a", "Bash", r#"{"command":"cargo test"}"#),
            result("a", "Error: exit code 101"),
            call("b", "Read", "{}"),
            result("b", "file text"),
        ];
        let f = facts(&req(m), Wire::Anthropic);
        assert_eq!(f.failed_tool_results, 1);
        assert_eq!(
            tool_status(
                Wire::Anthropic,
                Some(("Bash", r#"{"run_in_background":true}"#)),
                "started"
            ),
            ToolStatus::Unknown
        );
        assert_eq!(
            tool_status(Wire::Anthropic, Some(("Bash", "{}")), "ok"),
            ToolStatus::Succeeded
        );
    }

    /// Upstream `conversation_tool_calls_test.go` (42578dd5b).
    #[test]
    fn invalid_tool_calls_of_the_last_assistant_turn() {
        let tool = Tool {
            function: Some(FunctionDef {
                name: "search".into(),
                parameters: Some(json!({"type": "object", "required": ["query"]})),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut r = req(vec![
            ChatMessage::text(Role::User, "find it"),
            call("1", "search", "{}"),
            result("1", "error"),
            call("2", "search", "not json"),
            call("3", "search", r#"{"query":"x"}"#),
            call("4", "other", "{}"),
        ]);
        r.tools = Some(vec![tool]);
        assert_eq!(invalid_recent_tool_calls(&r), 1);
        let f = facts(&r, Wire::OpenAi);
        assert_eq!(f.tool_definitions, 1);
        assert!(f.active_tool_loop);
        r.tools = None;
        assert_eq!(invalid_recent_tool_calls(&r), 0);
    }

    /// Upstream `TestConversation_FlowToolState`
    /// (`classifier_signal_conversation_test.go`, 42578dd5b) and
    /// `IsWorkflowToolCallID`: a trailing Flow tool result matches; ordinary
    /// history, a plain tool result or a later user turn do not.
    #[test]
    fn flow_tool_state() {
        assert!(is_flow_tool_call_id("flowtool_5db9d59b__call_1"));
        assert!(is_flow_tool_call_id("flowtool_s__0__orig"));
        for id in [
            "call_1",
            "flowtool_",
            "flowtool___x",
            "flowtool_abc",
            "xflowtool_a__b",
        ] {
            assert!(!is_flow_tool_call_id(id), "{id}");
        }
        let mut m = vec![
            ChatMessage::text(Role::User, "Investigate the failure as a managed workflow."),
            call("flowtool_5db9d59b__call_1", "flow_execute", "{}"),
            result("flowtool_5db9d59b__call_1", r#"{"status":"step_complete"}"#),
        ];
        assert!(facts(&req(m.clone()), Wire::OpenAi).flow_tool_result);
        // Instructions are not a turn.
        m.push(ChatMessage::text(Role::System, "be brief"));
        assert!(facts(&req(m.clone()), Wire::OpenAi).flow_tool_result);
        m.push(ChatMessage::text(Role::User, "and now?"));
        assert!(!facts(&req(m), Wire::OpenAi).flow_tool_result);
        let plain = vec![
            ChatMessage::text(Role::User, "hi"),
            call("c1", "search", "{}"),
            result("c1", "ok"),
        ];
        assert!(!facts(&req(plain), Wire::OpenAi).flow_tool_result);
    }
}
