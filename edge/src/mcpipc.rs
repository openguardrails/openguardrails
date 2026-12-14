//! The local socket between MCP shims (running as users) and the daemon. The
//! daemon holds the policy and the device credential; a shim only asks.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use ogr_edge_proto::{McpInspect, McpVerdict};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

#[cfg(target_os = "linux")]
pub const SOCKET: &str = "/run/ogr-edge/mcp.sock";
#[cfg(not(target_os = "linux"))]
pub const SOCKET: &str = "/var/run/ogr-edge.sock";

/// The socket, or a test's (`OGR_EDGE_MCP_SOCKET`).
pub fn socket() -> String {
    std::env::var("OGR_EDGE_MCP_SOCKET").unwrap_or_else(|_| SOCKET.into())
}

/// Tool results can be large.
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// May this server start? `command` is what the shim would run.
    Start {
        app: String,
        name: String,
        command: Vec<String>,
    },
    /// What the server answered to `tools/list`.
    Tools {
        command: Vec<String>,
        tools: Vec<String>,
    },
    Inspect {
        command: Vec<String>,
        call: McpInspect,
    },
    /// The Diagnostics report.
    Status,
    /// The tray's summary: connection, budget, top spend.
    Summary,
    /// Recent log lines.
    Logs,
    /// Check the certificate's trust again (after installing it).
    RefreshTrust,
    /// Fetch the allowed model list now (tray "Refresh model list").
    RefreshModels,
    /// Sign in: enroll this device (only while it is not enrolled).
    Enroll { gateway: String, token: String },
    /// Use another of the signed-in user's virtual keys.
    SelectKey { id: String },
}

/// One request, one answer, one connection.
pub async fn ask<T: serde::de::DeserializeOwned>(req: &Request) -> anyhow::Result<T> {
    let work = async {
        let s = tokio::net::UnixStream::connect(socket())
            .await
            .context("Edge is not running")?;
        let (r, mut w) = s.into_split();
        let mut line = serde_json::to_vec(req)?;
        line.push(b'\n');
        w.write_all(&line).await?;
        let mut answer = String::new();
        BufReader::new(r)
            .take(MAX_MESSAGE as u64)
            .read_line(&mut answer)
            .await?;
        Ok(serde_json::from_str(&answer)?)
    };
    tokio::time::timeout(Duration::from_secs(60), work)
        .await
        .context("Edge did not answer")?
}

pub trait Handler: Send + Sync + 'static {
    fn handle(&self, req: Request) -> impl std::future::Future<Output = serde_json::Value> + Send;
}

/// Serve the socket until the process ends. Anyone on the machine may ask:
/// the answers are what the configuration already says.
pub async fn serve<H: Handler>(handler: Arc<H>) -> anyhow::Result<()> {
    let socket = socket();
    let path = std::path::Path::new(&socket);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    }
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path)?;
    crate::health::update(|h| h.mcp_socket = true);
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o666))?;
    loop {
        let (s, _) = listener.accept().await?;
        let h = handler.clone();
        tokio::spawn(async move {
            let (r, mut w) = s.into_split();
            let mut line = String::new();
            let read = BufReader::new(r)
                .take(MAX_MESSAGE as u64)
                .read_line(&mut line)
                .await;
            let answer = match read
                .ok()
                .and_then(|_| serde_json::from_str::<Request>(&line).ok())
            {
                Some(req) => h.handle(req).await,
                None => serde_json::to_value(McpVerdict {
                    allow: false,
                    reason: "malformed request".into(),
                    replace: None,
                })
                .unwrap_or_default(),
            };
            if let Ok(mut out) = serde_json::to_vec(&answer) {
                out.push(b'\n');
                let _ = w.write_all(&out).await;
            }
        });
    }
}
