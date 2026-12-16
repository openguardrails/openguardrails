//! One initialized MCP client session (handshake, tools/list, tools/call, ping).

use std::time::Duration;

use ogr_schemas::McpToolResult;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::config::McpClientConfig;
use crate::progress::ProgressSink;
use crate::transport::{McpError, RpcClient};

/// Newest protocol version this client offers; servers may answer with an older one.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct McpSession {
    rpc: Backend,
    pub protocol_version: String,
    pub server_info: Value,
    pub capabilities: Value,
    pub instructions: Option<String>,
}

impl McpSession {
    /// Open the transport and run the `initialize` handshake.
    pub async fn connect(
        cfg: &McpClientConfig,
        notifications: Option<mpsc::UnboundedSender<Value>>,
    ) -> Result<Self, McpError> {
        if cfg.connection_type == crate::config::ConnectionType::Openapi {
            let server = crate::openapi::OpenApiServer::from_client(cfg)
                .await
                .map_err(McpError::Transport)?;
            return Ok(Self {
                rpc: Backend::OpenApi(std::sync::Arc::new(server)),
                protocol_version: PROTOCOL_VERSION.into(),
                server_info: json!({"name": cfg.name, "version": "openapi"}),
                capabilities: json!({"tools": {}}),
                instructions: None,
            });
        }
        let rpc = RpcClient::connect(cfg, notifications).await?;
        let init = rpc
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "openguardrails", "version": env!("CARGO_PKG_VERSION")},
                }),
                HANDSHAKE_TIMEOUT,
            )
            .await;
        let init = match init {
            Ok(v) => v,
            Err(e) => {
                rpc.close().await;
                return Err(e);
            }
        };
        let protocol_version = init
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION)
            .to_string();
        rpc.set_protocol_version(&protocol_version);
        rpc.notify("notifications/initialized", Value::Null).await?;
        Ok(Self {
            rpc: Backend::Rpc(rpc),
            protocol_version,
            server_info: init.get("serverInfo").cloned().unwrap_or(Value::Null),
            capabilities: init.get("capabilities").cloned().unwrap_or(Value::Null),
            instructions: init
                .get("instructions")
                .and_then(Value::as_str)
                .map(String::from),
        })
    }

    pub fn is_alive(&self) -> bool {
        self.rpc.is_alive()
    }

    /// All tools (follows `nextCursor` pagination). Each item is the raw MCP tool object.
    pub async fn list_tools(&self, timeout: Duration) -> Result<Vec<Value>, McpError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..100 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.rpc.request("tools/list", params, timeout).await?;
            if let Some(tools) = page.get("tools").and_then(Value::as_array) {
                out.extend(
                    tools
                        .iter()
                        .filter(|t| t.get("name").and_then(Value::as_str).is_some())
                        .cloned(),
                );
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: &serde_json::Map<String, Value>,
        timeout: Duration,
        progress: Option<ProgressSink>,
    ) -> Result<McpToolResult, McpError> {
        self.call_tool_with_headers(name, arguments, timeout, progress, &[])
            .await
    }

    pub(crate) async fn call_tool_with_headers(
        &self,
        name: &str,
        arguments: &serde_json::Map<String, Value>,
        timeout: Duration,
        progress: Option<ProgressSink>,
        headers: &[(String, String)],
    ) -> Result<McpToolResult, McpError> {
        let params = json!({"name": name, "arguments": arguments});
        let r = match (&self.rpc, progress) {
            (Backend::Rpc(rpc), sink) => {
                rpc.request_with_headers("tools/call", params, timeout, sink, headers)
                    .await?
            }
            (rpc, _) => rpc.request("tools/call", params, timeout).await?,
        };
        Ok(McpToolResult {
            content: r
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            is_error: r.get("isError").and_then(Value::as_bool).unwrap_or(false),
            structured_content: r.get("structuredContent").cloned(),
        })
    }

    /// Whether the server advertised a capability (`prompts`, `resources`, …).
    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities.get(name).is_some_and(|v| !v.is_null())
    }

    /// Raw JSON-RPC request (prompts/get, resources/read, completion/complete, …).
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        self.rpc.request(method, params, timeout).await
    }

    /// Every item of a paginated list method (`prompts/list` → `prompts`, …).
    pub async fn list_all(
        &self,
        method: &str,
        field: &str,
        timeout: Duration,
    ) -> Result<Vec<Value>, McpError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..100 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.rpc.request(method, params, timeout).await?;
            if let Some(items) = page.get(field).and_then(Value::as_array) {
                out.extend(items.iter().cloned());
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn ping(&self, timeout: Duration) -> Result<(), McpError> {
        self.rpc
            .request("ping", Value::Null, timeout)
            .await
            .map(|_| ())
    }

    pub async fn close(&self) {
        self.rpc.close().await;
    }
}

/// A real JSON-RPC connection, or an in-process server synthesized from an
/// OpenAPI document (answers `tools/list`, `tools/call` and `ping`).
enum Backend {
    Rpc(RpcClient),
    OpenApi(std::sync::Arc<crate::openapi::OpenApiServer>),
}

impl Backend {
    fn is_alive(&self) -> bool {
        match self {
            Self::Rpc(r) => r.is_alive(),
            Self::OpenApi(_) => true,
        }
    }

    async fn close(&self) {
        if let Self::Rpc(r) = self {
            r.close().await;
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let s = match self {
            Self::Rpc(r) => return r.request(method, params, timeout).await,
            Self::OpenApi(s) => s,
        };
        match method {
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": s.api().mcp_tools()})),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let args = params
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                match tokio::time::timeout(timeout, s.call(name, &args)).await {
                    Err(_) => Err(McpError::Timeout(timeout)),
                    Ok(Err(e)) => Err(McpError::Rpc {
                        code: -32602,
                        message: e,
                        data: None,
                    }),
                    Ok(Ok((text, is_error))) => Ok(json!({
                        "content": [{"type": "text", "text": text}],
                        "isError": is_error,
                    })),
                }
            }
            other => Err(McpError::Rpc {
                code: -32601,
                message: format!("method not found: {other}"),
                data: None,
            }),
        }
    }
}
