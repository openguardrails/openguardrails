use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One MCP tool execution passing through the gateway (Bifrost `BifrostMCPRequest`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpToolCall {
    /// MCP client (server connection) name, e.g. `github`.
    pub client: String,
    /// Tool name without the client prefix, e.g. `create_issue`.
    pub tool: String,
    /// Tool arguments.
    #[serde(default)]
    pub arguments: Map<String, Value>,
    /// Tool-call id from the LLM, when the call originated from a model response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

/// Result of an MCP tool execution (Bifrost `BifrostMCPResponse`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpToolResult {
    /// MCP `content` array (text/image/resource parts).
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
}

impl McpToolResult {
    pub fn text(text: impl Into<String>, is_error: bool) -> Self {
        Self {
            content: vec![serde_json::json!({"type": "text", "text": text.into()})],
            is_error,
            structured_content: None,
        }
    }

    /// Concatenated text parts.
    pub fn text_content(&self) -> String {
        self.content
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }
}
