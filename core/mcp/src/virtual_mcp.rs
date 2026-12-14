//! Virtual MCPs (Bifrost `TableVirtualMCP`, formerly "MCP tool groups"): named
//! bundles of tools drawn from one or more MCP clients, served at
//! `/mcp/{endpoint_slug}` and reachable through the virtual keys they are
//! attached to. Attached keys also get the bundle's tools on the LLM path.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::whitelist_allows;

/// One tool selection from a source MCP client. `tool_names`: `["*"]` = every
/// current and future tool, `[]` = none, otherwise the named (unprefixed) tools.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpToolSpec {
    /// The client's `client_id` (not its name).
    pub mcp_client_id: String,
    #[serde(default)]
    pub tool_names: Vec<String>,
}

impl McpToolSpec {
    pub fn allows(&self, tool: &str) -> bool {
        whitelist_allows(Some(&self.tool_names), tool)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VirtualMcp {
    pub id: i64,
    pub name: String,
    pub endpoint_slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Model-facing guidance added to the `/mcp/{slug}` initialize response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// `append` (default) or `replace` (drop the source servers' instructions).
    #[serde(default = "default_mode")]
    pub instructions_mode: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub tools: Vec<McpToolSpec>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_mode() -> String {
    "append".into()
}

fn default_true() -> bool {
    true
}

impl VirtualMcp {
    /// Whether this bundle includes `tool` (unprefixed) of the client with `client_id`.
    pub fn includes(&self, client_id: &str, tool: &str) -> bool {
        self.tools
            .iter()
            .any(|s| s.mcp_client_id == client_id && s.allows(tool))
    }

    /// Whether this bundle names the client at all with a non-empty selection.
    pub fn includes_client(&self, client_id: &str) -> bool {
        self.tools
            .iter()
            .any(|s| s.mcp_client_id == client_id && !s.tool_names.is_empty())
    }
}

/// `^[a-z0-9]+(-[a-z0-9]+)*$`
pub fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Create/update body (Bifrost `VirtualMCPRequest`); `None` = not provided.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VirtualMcpRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub endpoint_slug: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub instructions_mode: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub tools: Option<Vec<McpToolSpec>>,
    /// Only on `config.json` seeds and the deprecated tool-group alias.
    #[serde(default)]
    pub virtual_key_ids: Option<Vec<String>>,
}

impl VirtualMcpRequest {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        if !v.is_object() {
            return Err("invalid request body".into());
        }
        serde_json::from_value(v.clone()).map_err(|_| "invalid request body".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_specs() {
        assert!(valid_slug("support-tools"));
        assert!(valid_slug("a1"));
        assert!(!valid_slug("Support"));
        assert!(!valid_slug("a--b"));
        assert!(!valid_slug("-a"));
        let v = VirtualMcp {
            tools: vec![
                McpToolSpec {
                    mcp_client_id: "c1".into(),
                    tool_names: vec!["*".into()],
                },
                McpToolSpec {
                    mcp_client_id: "c2".into(),
                    tool_names: vec!["echo".into()],
                },
                McpToolSpec {
                    mcp_client_id: "c3".into(),
                    tool_names: vec![],
                },
            ],
            ..Default::default()
        };
        assert!(v.includes("c1", "anything"));
        assert!(v.includes("c2", "echo"));
        assert!(!v.includes("c2", "add"));
        assert!(!v.includes("c3", "echo"));
        assert!(!v.includes_client("c3"));
    }
}
