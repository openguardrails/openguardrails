//! Live-update websocket (`GET /ws`, Bifrost `handlers/websocket.go`).
//!
//! Protocol (server → client, JSON text frames):
//! - `{"type":"store_update","tags":["Logs",…]}`: invalidate RTK Query tags
//!   (any subsystem can send via [`Hub::broadcast_store_update`]).
//! - `{"type":"<event>","data":…}`: typed events ([`Hub::broadcast_event`],
//!   e.g. `notification`).
//! - `{"type":"log","operation":"create","payload":<LogEntry>}` and
//!   `{"type":"mcp_log","operation":"create","payload":<MCPToolLogEntry>}`
//!   for each committed log row.
//!
//! Client → server: the Console sends a `"ping"` text frame every 25 s; all
//! client frames are ignored. The server sends a websocket ping every 30 s.
//! The `ticket` query parameter (from `POST /api/session/ws-ticket`) is
//! accepted; enforcing it is the auth subsystem's job.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use ogr_framework::logstore::LogEvent;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::state::SharedState;

/// Fan-out of pre-serialized messages to every connected websocket.
#[derive(Clone)]
pub struct Hub {
    tx: broadcast::Sender<Arc<str>>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            tx: broadcast::channel(256).0,
        }
    }
}

impl Hub {
    /// Send a raw JSON message to all clients.
    pub fn broadcast(&self, msg: &Value) {
        if self.tx.receiver_count() > 0 {
            let _ = self.tx.send(Arc::from(msg.to_string()));
        }
    }

    /// `{"type":"store_update","tags":[...]}`.
    pub fn broadcast_store_update(&self, tags: &[&str]) {
        self.broadcast(&json!({"type": "store_update", "tags": tags}));
    }

    /// `{"type": event, "data": data}`.
    pub fn broadcast_event(&self, event: &str, data: Value) {
        self.broadcast(&json!({"type": event, "data": data}));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<str>> {
        self.tx.subscribe()
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new().route("/ws", get(connect))
}

/// Same-origin, localhost, or `client.allowed_origins` (with `*`).
fn origin_allowed(state: &SharedState, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()) else {
        return true; // non-browser client
    };
    let origin_host = origin.split("://").nth(1).unwrap_or(origin);
    if let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok())
        && origin_host.eq_ignore_ascii_case(host)
    {
        return true;
    }
    let bare = origin_host
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(origin_host);
    if matches!(bare, "localhost" | "127.0.0.1" | "[::1]") {
        return true;
    }
    state
        .config
        .as_ref()
        .and_then(|c| c.raw.pointer("/client/allowed_origins"))
        .and_then(Value::as_array)
        .is_some_and(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .any(|o| o == "*" || o.trim_end_matches('/').eq_ignore_ascii_case(origin))
        })
}

async fn connect(
    State(s): State<SharedState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !origin_allowed(&s, &headers) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    let hub = s.observability.ws.subscribe();
    let logs = s.observability.get().and_then(|o| o.subscribe());
    ws.max_message_size(1 << 20)
        .on_upgrade(move |socket| session(socket, hub, logs))
}

fn log_message(ev: &LogEvent) -> Option<String> {
    let (kind, payload) = match ev {
        LogEvent::Log(l) => ("log", serde_json::to_value(&**l).ok()?),
        LogEvent::Mcp(m) => ("mcp_log", serde_json::to_value(&**m).ok()?),
    };
    Some(json!({"type": kind, "operation": "create", "payload": payload}).to_string())
}

async fn session(
    mut socket: WebSocket,
    mut hub: broadcast::Receiver<Arc<str>>,
    mut logs: Option<broadcast::Receiver<LogEvent>>,
) {
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.tick().await;
    loop {
        let out: Option<String> = tokio::select! {
            m = hub.recv() => match m {
                Ok(m) => Some(m.to_string()),
                Err(broadcast::error::RecvError::Lagged(_)) => None,
                Err(_) => break,
            },
            ev = async {
                match logs.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => match ev {
                Ok(ev) => log_message(&ev),
                Err(broadcast::error::RecvError::Lagged(_)) => None,
                Err(_) => { logs = None; None }
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => None, // "ping" keep-alives and anything else
            },
            _ = ping.tick() => {
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
                None
            }
        };
        if let Some(text) = out
            && tokio::time::timeout(
                Duration::from_secs(10),
                socket.send(Message::Text(text.into())),
            )
            .await
            .map_or(true, |r| r.is_err())
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_state;
    use ogr_framework::logstore::Log;

    #[test]
    fn log_event_message_shape() {
        let msg = log_message(&LogEvent::Log(Arc::new(Log {
            id: "r1".into(),
            status: "success".into(),
            ..Default::default()
        })))
        .unwrap();
        let v: Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["type"], "log");
        assert_eq!(v["operation"], "create");
        assert_eq!(v["payload"]["id"], "r1");
    }

    #[tokio::test]
    async fn hub_and_origin_checks() {
        let hub = Hub::default();
        let mut rx = hub.subscribe();
        hub.broadcast_store_update(&["Logs"]);
        let v: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
        assert_eq!(v, json!({"type": "store_update", "tags": ["Logs"]}));

        let s = test_state(None).await;
        let mut h = HeaderMap::new();
        assert!(origin_allowed(&s, &h));
        h.insert(header::HOST, "gw.example.com".parse().unwrap());
        h.insert(header::ORIGIN, "https://gw.example.com".parse().unwrap());
        assert!(origin_allowed(&s, &h));
        h.insert(header::ORIGIN, "http://localhost:3000".parse().unwrap());
        assert!(origin_allowed(&s, &h));
        h.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert!(!origin_allowed(&s, &h));
    }
}
