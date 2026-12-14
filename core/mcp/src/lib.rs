//! MCP client manager and gateway (mirrors Bifrost `core/mcp`).
//!
//! * [`McpManager`] connects to upstream MCP servers (`stdio`, streamable
//!   `http`, legacy `sse`), discovers and periodically re-syncs their tools,
//!   filters them per request, and executes tool calls wrapped in the engine's
//!   MCP hook chain ([`ogr_core::McpPlugin`]).
//! * Per-virtual-key access: governance stamps the key's `mcp_configs` on the
//!   context ([`manager::CTX_VK_MCP_ACCESS`]); the manager enforces it on tool
//!   listing, injection and execution.
//! * [`virtual_mcp`]: Virtual MCPs (curated tool bundles served at
//!   `/mcp/{slug}`, attachable to virtual keys).
//! * [`McpManager::handle_gateway_message`] is the gateway's own MCP server
//!   (served at `/mcp`), aggregating every client's tools as `<client>-<tool>`,
//!   prompts as `<client>-<prompt>`, and resources by URI.
//! * [`McpToolsPlugin`] injects MCP tools into chat requests and runs agent mode.
//! * Client configs persist in the shared config DB ([`store::McpStore`]).

pub mod client_credentials;
pub mod config;
pub mod gateway;
pub mod manager;
pub mod oauth;
mod oauth_manage;
pub mod openapi;
pub mod plugin;
pub mod progress;
pub mod secret;
pub mod session;
pub mod store;
#[doc(hidden)]
pub mod testing;
pub mod tools;
pub mod transport;
pub mod virtual_mcp;
mod vmcp_manage;

pub use config::{ConnectionType, McpClientConfig, McpConfigSection, McpSettings, StdioConfig};
pub use manager::{
    Catalog, ClientSnapshot, ConnectionFailure, ConnectionState, GatewayScope, ManageError,
    McpAccessPolicy, McpManager, config_from_create_request,
};
pub use oauth::{OAuthService, OAuthSettings};
pub use oauth_manage::{is_oauth, is_per_user, per_user_header_keys};
pub use plugin::McpToolsPlugin;
pub use secret::SecretVar;
pub use transport::McpError;
pub use virtual_mcp::{McpToolSpec, VirtualMcp, VirtualMcpRequest};
