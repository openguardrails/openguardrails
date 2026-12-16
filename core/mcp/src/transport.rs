//! Minimal MCP JSON-RPC client transports: stdio (newline-delimited JSON over a
//! subprocess), streamable HTTP (MCP 2025-03-26+), and legacy HTTP+SSE
//! (MCP 2024-11-05).
//!
//! All transports feed inbound messages to a shared [`Router`], which resolves
//! pending requests by id, forwards notifications, and answers the few
//! server→client requests a gateway client must handle (`ping`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::config::{ConnectionType, McpClientConfig};
use crate::progress::ProgressSink;

#[derive(Debug, Clone, thiserror::Error)]
pub enum McpError {
    #[error("{0}")]
    Transport(String),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("MCP error {code}: {message}")]
    Rpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    #[error("connection closed")]
    Closed,
}

impl McpError {
    pub fn transport(e: impl std::fmt::Display) -> Self {
        Self::Transport(e.to_string())
    }
}

/// Routes inbound JSON-RPC messages.
pub struct Router {
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    notifications: Option<mpsc::UnboundedSender<Value>>,
    replies: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    /// Progress of calls in flight, by the token sent upstream.
    progress: Mutex<HashMap<String, ProgressSink>>,
    alive: AtomicBool,
}

/// A call's progress route; dropping it stops the progress.
struct ProgressRoute {
    router: Arc<Router>,
    token: String,
}

impl Drop for ProgressRoute {
    fn drop(&mut self) {
        self.router.progress.lock().unwrap().remove(&self.token);
    }
}

impl Router {
    pub fn new(notifications: Option<mpsc::UnboundedSender<Value>>) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(HashMap::new()),
            notifications,
            replies: Mutex::new(None),
            progress: Mutex::new(HashMap::new()),
            alive: AtomicBool::new(true),
        })
    }

    fn register(&self, id: &Value) -> oneshot::Receiver<Value> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.to_string(), tx);
        rx
    }

    fn forget(&self, id: &Value) {
        self.pending.lock().unwrap().remove(&id.to_string());
    }

    fn set_reply_sink(&self, tx: mpsc::UnboundedSender<Value>) {
        *self.replies.lock().unwrap() = Some(tx);
    }

    /// Handle one inbound message (or batch).
    pub fn dispatch(&self, msg: Value) {
        if let Value::Array(items) = msg {
            for m in items {
                self.dispatch(m);
            }
            return;
        }
        let has_method = msg.get("method").is_some();
        let id = msg.get("id").cloned().filter(|v| !v.is_null());
        match (has_method, id) {
            (true, Some(id)) => {
                // Server → client request.
                let method = msg["method"].as_str().unwrap_or_default();
                let reply = if method == "ping" {
                    json!({"jsonrpc": "2.0", "id": id, "result": {}})
                } else if method == "roots/list" {
                    json!({"jsonrpc": "2.0", "id": id, "result": {"roots": []}})
                } else {
                    json!({"jsonrpc": "2.0", "id": id,
                           "error": {"code": -32601, "message": format!("method not supported by gateway client: {method}")}})
                };
                if let Some(tx) = self.replies.lock().unwrap().as_ref() {
                    let _ = tx.send(reply);
                }
            }
            (true, None) if msg["method"] == "notifications/progress" => self.on_progress(msg),
            (true, None) => {
                if let Some(tx) = &self.notifications {
                    let _ = tx.send(msg);
                }
            }
            (false, Some(id)) => {
                if let Some(tx) = self.pending.lock().unwrap().remove(&id.to_string()) {
                    let _ = tx.send(msg);
                }
            }
            (false, None) => {
                tracing::debug!(%msg, "ignoring MCP message without id or method");
            }
        }
    }

    /// Hand progress to the call it belongs to. An unknown token, or one
    /// without a number, is dropped.
    fn on_progress(&self, msg: Value) {
        let params = &msg["params"];
        let Some(token) = params["progressToken"].as_str() else {
            return;
        };
        if !params["progress"].is_number() {
            return;
        }
        let mut out = json!({"progress": params["progress"]});
        for (k, ok) in [
            ("total", params["total"].is_number()),
            ("message", params["message"].is_string()),
        ] {
            if ok {
                out[k] = params[k].clone();
            }
        }
        if let Some(sink) = self.progress.lock().unwrap().get(token) {
            let _ = sink.send(out);
        }
    }

    /// Mark the connection dead and fail every pending request.
    pub fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

#[async_trait]
pub trait Transport: Send + Sync {
    /// Send one message. Responses arrive through the [`Router`].
    async fn send(&self, msg: Value) -> Result<(), McpError>;
    async fn send_with_headers(
        &self,
        msg: Value,
        _headers: &[(String, String)],
    ) -> Result<(), McpError> {
        self.send(msg).await
    }
    /// Called after a successful `initialize` with the negotiated protocol version.
    fn set_protocol_version(&self, _version: &str) {}
    async fn close(&self);
}

/// JSON-RPC client over a transport.
pub struct RpcClient {
    transport: Box<dyn Transport>,
    router: Arc<Router>,
    next_id: AtomicU64,
}

impl RpcClient {
    /// Open a transport for `cfg`. Server notifications are forwarded to `notifications`.
    pub async fn connect(
        cfg: &McpClientConfig,
        notifications: Option<mpsc::UnboundedSender<Value>>,
    ) -> Result<Self, McpError> {
        let router = Router::new(notifications);
        let transport: Box<dyn Transport> = match cfg.connection_type {
            ConnectionType::Stdio => Box::new(StdioTransport::spawn(cfg, router.clone())?),
            ConnectionType::Http => Box::new(HttpTransport::new(cfg, router.clone())?),
            ConnectionType::Sse => Box::new(SseTransport::connect(cfg, router.clone()).await?),
            other => {
                return Err(McpError::Transport(format!(
                    "connection type '{}' is not supported",
                    other.as_str()
                )));
            }
        };
        Ok(Self {
            transport,
            router,
            next_id: AtomicU64::new(1),
        })
    }

    pub fn is_alive(&self) -> bool {
        self.router.is_alive()
    }

    pub fn set_protocol_version(&self, v: &str) {
        self.transport.set_protocol_version(v);
    }

    /// [`Self::request`], asking the server for progress.
    pub async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        sink: ProgressSink,
    ) -> Result<Value, McpError> {
        self.request_with_headers(method, params, timeout, Some(sink), &[])
            .await
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        self.request_with_headers(method, params, timeout, None, &[])
            .await
    }

    pub(crate) async fn request_with_headers(
        &self,
        method: &str,
        mut params: Value,
        timeout: Duration,
        sink: Option<ProgressSink>,
        headers: &[(String, String)],
    ) -> Result<Value, McpError> {
        let _route = sink.map(|sink| {
            let route = ProgressRoute {
                router: self.router.clone(),
                token: uuid::Uuid::new_v4().to_string(),
            };
            self.router
                .progress
                .lock()
                .unwrap()
                .insert(route.token.clone(), sink);
            params["_meta"]["progressToken"] = json!(route.token);
            route
        });
        if !self.router.is_alive() {
            return Err(McpError::Closed);
        }
        let id = json!(self.next_id.fetch_add(1, Ordering::SeqCst));
        let rx = self.router.register(&id);
        let mut msg = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if !params.is_null() {
            msg["params"] = params;
        }
        let fut = async {
            self.transport.send_with_headers(msg, headers).await?;
            rx.await.map_err(|_| McpError::Closed)
        };
        let resp = match tokio::time::timeout(timeout, fut).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                self.router.forget(&id);
                return Err(e);
            }
            Err(_) => {
                self.router.forget(&id);
                // Best effort: tell the server to stop working on it.
                let _ = self
                    .notify(
                        "notifications/cancelled",
                        json!({"requestId": id, "reason": "timeout"}),
                    )
                    .await;
                return Err(McpError::Timeout(timeout));
            }
        };
        if let Some(err) = resp.get("error") {
            return Err(McpError::Rpc {
                code: err.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                message: err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_string(),
                data: err.get("data").cloned(),
            });
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let mut msg = json!({"jsonrpc": "2.0", "method": method});
        if !params.is_null() {
            msg["params"] = params;
        }
        self.transport.send(msg).await
    }

    pub async fn close(&self) {
        self.transport.close().await;
        self.router.close();
    }
}

// ------------------------------------------------------------------ stdio

struct StdioTransport {
    tx: mpsc::UnboundedSender<Value>,
    child: Mutex<Option<tokio::process::Child>>,
}

impl StdioTransport {
    fn spawn(cfg: &McpClientConfig, router: Arc<Router>) -> Result<Self, McpError> {
        let stdio = cfg
            .stdio_config
            .as_ref()
            .ok_or_else(|| McpError::Transport("stdio_config is required".into()))?;
        let mut cmd = tokio::process::Command::new(&stdio.command);
        cmd.args(&stdio.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        for e in &stdio.envs {
            match e.split_once('=') {
                Some((k, v)) => {
                    cmd.env(k, v);
                }
                None => {
                    if std::env::var_os(e).is_none() {
                        tracing::warn!(client = %cfg.name, var = %e, "required environment variable for MCP stdio server is not set");
                    }
                }
            }
        }
        let mut child = cmd.spawn().map_err(|e| {
            McpError::Transport(format!("failed to start '{}': {e}", stdio.command))
        })?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        router.set_reply_sink(tx.clone());
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let mut line = msg.to_string();
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        let r = router.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(line) {
                    Ok(v) => r.dispatch(v),
                    Err(_) => tracing::debug!(line, "non-JSON line on MCP stdio stdout"),
                }
            }
            r.close();
        });
        let name = cfg.name.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(client = %name, "mcp stderr: {line}");
            }
        });
        Ok(Self {
            tx,
            child: Mutex::new(Some(child)),
        })
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn send(&self, msg: Value) -> Result<(), McpError> {
        self.tx.send(msg).map_err(|_| McpError::Closed)
    }

    async fn close(&self) {
        let child = self.child.lock().unwrap().take();
        if let Some(mut c) = child {
            let _ = c.start_kill();
            let _ = c.wait().await;
        }
    }
}

// ------------------------------------------------------- streamable HTTP

fn http_client() -> Result<reqwest::Client, McpError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(McpError::transport)
}

fn header_pairs(cfg: &McpClientConfig) -> Vec<(String, String)> {
    cfg.resolved_headers()
        .into_iter()
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect()
}

struct HttpInner {
    client: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    router: Arc<Router>,
}

struct HttpTransport {
    inner: Arc<HttpInner>,
}

impl HttpTransport {
    fn new(cfg: &McpClientConfig, router: Arc<Router>) -> Result<Self, McpError> {
        let url = cfg
            .connection_string
            .as_ref()
            .map(|c| c.resolve())
            .unwrap_or_default();
        url::Url::parse(&url).map_err(|e| McpError::Transport(format!("invalid URL: {e}")))?;
        let inner = Arc::new(HttpInner {
            client: http_client()?,
            url,
            headers: header_pairs(cfg),
            session_id: Mutex::new(None),
            protocol_version: Mutex::new(None),
            router: router.clone(),
        });
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        router.set_reply_sink(tx);
        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let Some(inner) = weak.upgrade() else { break };
                if let Err(e) = inner.post(msg, &[]).await {
                    tracing::debug!(error = %e, "failed to answer MCP server request");
                }
            }
        });
        Ok(Self { inner })
    }
}

impl HttpInner {
    async fn post(&self, msg: Value, extra: &[(String, String)]) -> Result<(), McpError> {
        let mut req = self
            .client
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        for (k, v) in self.headers.iter().chain(
            extra
                .iter()
                .filter(|(k, _)| !self.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(k))),
        ) {
            req = req.header(k, v);
        }
        if let Some(s) = self.session_id.lock().unwrap().clone() {
            req = req.header("mcp-session-id", s);
        }
        if let Some(v) = self.protocol_version.lock().unwrap().clone() {
            req = req.header("mcp-protocol-version", v);
        }
        let resp = req
            .body(msg.to_string())
            .send()
            .await
            .map_err(McpError::transport)?;
        let status = resp.status();
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock().unwrap() = Some(sid.to_string());
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            if status.as_u16() == 404 && self.session_id.lock().unwrap().is_some() {
                self.router.close();
                return Err(McpError::Transport(format!(
                    "MCP session expired (HTTP 404): {body}"
                )));
            }
            return Err(McpError::Transport(format!(
                "HTTP {}: {}",
                status.as_u16(),
                truncate(&body, 500)
            )));
        }
        if status.as_u16() == 202 || status.as_u16() == 204 {
            return Ok(());
        }
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ctype.starts_with("text/event-stream") {
            let router = self.router.clone();
            tokio::spawn(async move {
                let mut parser = SseParser::default();
                let mut stream = resp.bytes_stream();
                while let Some(Ok(chunk)) = stream.next().await {
                    for ev in parser.push(&chunk) {
                        if (ev.event.is_empty() || ev.event == "message")
                            && let Ok(v) = serde_json::from_str::<Value>(&ev.data)
                        {
                            router.dispatch(v);
                        }
                    }
                }
            });
            return Ok(());
        }
        let body = resp.bytes().await.map_err(McpError::transport)?;
        if body.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let v: Value = serde_json::from_slice(&body)
            .map_err(|e| McpError::Transport(format!("invalid JSON from MCP server: {e}")))?;
        self.router.dispatch(v);
        Ok(())
    }
}

#[async_trait]
impl Transport for HttpTransport {
    async fn send(&self, msg: Value) -> Result<(), McpError> {
        self.inner.post(msg, &[]).await
    }
    async fn send_with_headers(
        &self,
        msg: Value,
        headers: &[(String, String)],
    ) -> Result<(), McpError> {
        self.inner.post(msg, headers).await
    }

    fn set_protocol_version(&self, version: &str) {
        *self.inner.protocol_version.lock().unwrap() = Some(version.to_string());
    }

    async fn close(&self) {
        let sid = self.inner.session_id.lock().unwrap().clone();
        if let Some(sid) = sid {
            let mut req = self
                .inner
                .client
                .delete(&self.inner.url)
                .header("mcp-session-id", sid)
                .timeout(Duration::from_secs(5));
            for (k, v) in &self.inner.headers {
                req = req.header(k, v);
            }
            let _ = req.send().await;
        }
    }
}

// --------------------------------------------------------- legacy SSE

struct SseTransport {
    client: reqwest::Client,
    endpoint: String,
    headers: Vec<(String, String)>,
    reader: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SseTransport {
    async fn connect(cfg: &McpClientConfig, router: Arc<Router>) -> Result<Self, McpError> {
        let url = cfg
            .connection_string
            .as_ref()
            .map(|c| c.resolve())
            .unwrap_or_default();
        let base =
            url::Url::parse(&url).map_err(|e| McpError::Transport(format!("invalid URL: {e}")))?;
        let client = http_client()?;
        let headers = header_pairs(cfg);
        let mut req = client.get(&url).header("accept", "text/event-stream");
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(McpError::transport)?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(McpError::Transport(format!(
                "HTTP {status}: {}",
                truncate(&body, 500)
            )));
        }
        let (ep_tx, ep_rx) = oneshot::channel::<String>();
        let r = router.clone();
        let reader = tokio::spawn(async move {
            let mut ep_tx = Some(ep_tx);
            let mut parser = SseParser::default();
            let mut stream = resp.bytes_stream();
            while let Some(Ok(chunk)) = stream.next().await {
                for ev in parser.push(&chunk) {
                    if ev.event == "endpoint" {
                        if let Some(tx) = ep_tx.take() {
                            let _ = tx.send(ev.data.trim().to_string());
                        }
                    } else if (ev.event.is_empty() || ev.event == "message")
                        && let Ok(v) = serde_json::from_str::<Value>(&ev.data)
                    {
                        r.dispatch(v);
                    }
                }
            }
            r.close();
        });
        let endpoint = match tokio::time::timeout(Duration::from_secs(15), ep_rx).await {
            Ok(Ok(ep)) => base
                .join(&ep)
                .map_err(|e| McpError::Transport(format!("invalid SSE endpoint '{ep}': {e}")))?
                .to_string(),
            _ => {
                reader.abort();
                return Err(McpError::Transport(
                    "SSE server did not announce a message endpoint".into(),
                ));
            }
        };
        let t = Self {
            client,
            endpoint,
            headers,
            reader: Mutex::new(Some(reader)),
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        router.set_reply_sink(tx);
        let (client, endpoint, headers) = (t.client.clone(), t.endpoint.clone(), t.headers.clone());
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let _ = sse_post(&client, &endpoint, &headers, msg).await;
            }
        });
        Ok(t)
    }
}

async fn sse_post(
    client: &reqwest::Client,
    endpoint: &str,
    headers: &[(String, String)],
    msg: Value,
) -> Result<(), McpError> {
    let mut req = client
        .post(endpoint)
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req
        .body(msg.to_string())
        .send()
        .await
        .map_err(McpError::transport)?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        return Err(McpError::Transport(format!(
            "HTTP {status}: {}",
            truncate(&body, 500)
        )));
    }
    Ok(())
}

#[async_trait]
impl Transport for SseTransport {
    async fn send(&self, msg: Value) -> Result<(), McpError> {
        sse_post(&self.client, &self.endpoint, &self.headers, msg).await
    }
    async fn send_with_headers(
        &self,
        msg: Value,
        extra: &[(String, String)],
    ) -> Result<(), McpError> {
        let mut headers = self.headers.clone();
        headers.extend(
            extra
                .iter()
                .filter(|(k, _)| !self.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(k)))
                .cloned(),
        );
        sse_post(&self.client, &self.endpoint, &headers, msg).await
    }

    async fn close(&self) {
        if let Some(h) = self.reader.lock().unwrap().take() {
            h.abort();
        }
    }
}

// ------------------------------------------------------------- SSE parsing

#[derive(Debug, Default, PartialEq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Incremental `text/event-stream` parser.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
}

impl SseParser {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            if line.is_empty() {
                if !self.data.is_empty() || !self.event.is_empty() {
                    out.push(SseEvent {
                        event: std::mem::take(&mut self.event),
                        data: std::mem::take(&mut self.data).join("\n"),
                    });
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f.to_string(), v.strip_prefix(' ').unwrap_or(v).to_string()),
                None => (line.clone(), String::new()),
            };
            match field.as_str() {
                "event" => self.event = value,
                "data" => self.data.push(value),
                _ => {}
            }
        }
        out
    }
}

fn truncate(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_split_chunks() {
        let mut p = SseParser::default();
        assert!(p.push(b"event: endpoint\r\ndata: /mes").is_empty());
        let evs = p.push(b"sage?s=1\r\n\r\n: comment\ndata: {\"a\":1}\n\n");
        assert_eq!(
            evs,
            vec![
                SseEvent {
                    event: "endpoint".into(),
                    data: "/message?s=1".into()
                },
                SseEvent {
                    event: String::new(),
                    data: "{\"a\":1}".into()
                },
            ]
        );
    }
}
