//! Local, deterministic adapters. A tool's name describes a capability, never
//! which gateway is enforcing it. Only the dispatch site chooses the latter.
use serde_json::Value;

use crate::providers::ToolCallRef;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    InBox,
    OutOfBox,
}

#[derive(Clone, Copy, Debug)]
pub struct Capability {
    pub name: &'static str,
    pub scope: Scope,
    pub read_only: bool,
    pub open_world: bool,
    pub destructive: bool,
}

// Canonical name, legacy pattern alias, spellings used by agent clients.
const ADAPTERS: &[(&str, &str, &[&str])] = &[
    (
        "fs.read",
        "Read",
        &[
            "read",
            "read_file",
            "notebookread",
            "glob",
            "grep",
            "ls",
            "list_dir",
            "list_directory",
            "file_search",
            "grep_search",
        ],
    ),
    ("fs.write", "Write", &["write", "write_file", "create_file"]),
    (
        "fs.write",
        "Edit",
        &[
            "edit",
            "multiedit",
            "notebookedit",
            "edit_file",
            "str_replace",
            "search_replace",
            "apply_patch",
        ],
    ),
    (
        "fs.delete",
        "Delete",
        &["delete", "delete_file", "remove_file"],
    ),
    (
        "exec.shell",
        "Bash",
        &[
            "bash",
            "shell",
            "local_shell",
            "exec_command",
            "terminal",
            "exec",
            "run_shell_command",
            "run_terminal_cmd",
            "execute_command",
            "run_command",
            "shell_command",
            "execute_bash",
            "bash_tool",
            "powershell",
        ],
    ),
    ("code.eval", "eval", &["eval", "execute_code", "run_python"]),
    (
        "net.egress",
        "WebFetch",
        &["webfetch", "web_fetch", "fetch", "http_request"],
    ),
    ("net.egress", "WebSearch", &["websearch", "web_search"]),
    ("git.remote", "git_push", &["git_push", "git_remote"]),
    ("db.write", "db_write", &["db_write", "execute_sql"]),
    ("msg.send", "send_email", &["send_email", "send_message"]),
    (
        "agent.delegate",
        "Task",
        &["task", "spawn_agent", "delegate"],
    ),
];

pub(crate) fn adapter(name: &str) -> (&'static str, &'static str) {
    ADAPTERS
        .iter()
        .find(|(_, _, names)| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
        .map(|(cap, alias, _)| (*cap, *alias))
        .unwrap_or(("unknown", ""))
}

pub const CAPABILITIES: &[&str] = &[
    "fs.read",
    "fs.write",
    "fs.delete",
    "exec.shell",
    "code.eval",
    "net.egress",
    "git.remote",
    "db.write",
    "msg.send",
    "agent.delegate",
    "mcp.read",
    "mcp.write",
    "mcp.destructive",
    "unknown",
];

#[async_trait::async_trait]
pub trait Profiler: Send + Sync {
    async fn profile(
        &self,
        agent: crate::risk::AgentType,
        name: &str,
        definition: &Value,
        model: &str,
    ) -> Option<&'static str>;
}

pub fn classify(call: &ToolCallRef) -> Capability {
    if call.mcp.is_some() {
        // Only server metadata supplied by the gateway, never arguments.
        let hint = |key: &str| call.annotations.get(key).and_then(Value::as_bool);
        let destructive = hint("destructiveHint") == Some(true);
        let read_only = !destructive && hint("readOnlyHint") == Some(true);
        return Capability {
            name: if destructive {
                "mcp.destructive"
            } else if read_only {
                "mcp.read"
            } else if hint("readOnlyHint") == Some(false) {
                "mcp.write"
            } else {
                call.profiled_as.unwrap_or("unknown")
            },
            scope: Scope::OutOfBox,
            read_only,
            destructive,
            open_world: hint("openWorldHint").unwrap_or(true),
        };
    }
    let name = call.profiled_as.unwrap_or_else(|| adapter(&call.name).0);
    let local = name.starts_with("fs.") || matches!(name, "exec.shell" | "code.eval");
    Capability {
        name,
        scope: if local { Scope::InBox } else { Scope::OutOfBox },
        read_only: name == "fs.read",
        destructive: name == "fs.delete",
        open_world: !local || matches!(name, "exec.shell" | "code.eval"),
    }
}
