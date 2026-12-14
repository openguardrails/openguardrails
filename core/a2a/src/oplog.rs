//! Builds the Agent Logs rows for one gateway operation and writes them when
//! the operation ends (also when a stream is dropped by a disconnecting client).

use std::time::Instant;

use base64::Engine as _;
use chrono::Utc;
use ogr_schemas::{ErrorField, OgrError};
use serde_json::Value;

use crate::logs::{
    AgentLog, AgentLogStore, KIND_EVENT, KIND_REQUEST, STATUS_ERROR, STATUS_SUCCESS,
};
use crate::protocol::{A2aError, Operation, event_type};
use crate::upstream::{Exchange, MAX_CAPTURE};

/// Identity of the caller as resolved by the transport.
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub virtual_key_id: Option<String>,
    pub virtual_key_name: Option<String>,
    pub team_id: Option<String>,
    pub team_name: Option<String>,
    pub customer_id: Option<String>,
    pub customer_name: Option<String>,
    /// The gateway credential the caller authenticated with (`(header, value)`),
    /// forwarded upstream only when the registration opts in.
    pub accepted_credential: Option<(String, String)>,
    /// Caller headers eligible for forwarding (hop-by-hop and gateway
    /// credentials already removed), lower-cased names.
    pub headers: Vec<(String, String)>,
    pub request_id: String,
    pub trace_id: Option<String>,
    /// Inbound request bytes (raw capture of card/push operations).
    pub raw_request: Option<bytes::Bytes>,
}

const MAX_EVENTS: usize = 2000;

fn s(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|x| !x.is_empty())
        .map(String::from)
}

fn b64(b: &[u8]) -> Option<String> {
    if b.is_empty() || b.len() > MAX_CAPTURE {
        None
    } else {
        Some(base64::engine::general_purpose::STANDARD.encode(b))
    }
}

/// Error details stored with a failed row (`OgrError` shape).
pub fn error_json(e: &A2aError) -> String {
    serde_json::to_string(&OgrError {
        is_ogr_error: true,
        status_code: Some(e.http_status),
        error: ErrorField {
            message: e.message.clone(),
            kind: Some("a2a_error".into()),
            code: Some(e.code.to_string()),
        },
        extra_fields: None,
    })
    .unwrap_or_default()
}

/// Task/context/state identifiers carried by a result or event object.
#[derive(Default, Debug)]
pub struct Ids {
    pub task_id: Option<String>,
    pub context_id: Option<String>,
    pub task_state: Option<String>,
    pub message_id: Option<String>,
    pub artifact_id: Option<String>,
}

/// Extract identifiers from a `StreamResponse`-like object, a bare `Task`, or
/// a bare `Message`.
pub fn ids_of(v: &Value) -> Ids {
    let mut ids = Ids::default();
    if let Some(t) = v.get("task").filter(|t| t.is_object()) {
        ids.task_id = s(t.get("id"));
        ids.context_id = s(t.get("contextId"));
        ids.task_state = s(t.pointer("/status/state"));
    } else if let Some(m) = v.get("message").filter(|m| m.is_object()) {
        ids.task_id = s(m.get("taskId"));
        ids.context_id = s(m.get("contextId"));
        ids.message_id = s(m.get("messageId"));
    } else if let Some(u) = v.get("statusUpdate") {
        ids.task_id = s(u.get("taskId"));
        ids.context_id = s(u.get("contextId"));
        ids.task_state = s(u.pointer("/status/state"));
        ids.message_id = s(u.pointer("/status/message/messageId"));
    } else if let Some(u) = v.get("artifactUpdate") {
        ids.task_id = s(u.get("taskId"));
        ids.context_id = s(u.get("contextId"));
        ids.artifact_id = s(u.pointer("/artifact/artifactId"));
    } else if v.get("status").is_some() && v.get("id").is_some() {
        // A bare Task (GetTask / CancelTask result).
        ids.task_id = s(v.get("id"));
        ids.context_id = s(v.get("contextId"));
        ids.task_state = s(v.pointer("/status/state"));
    }
    ids
}

/// Rows for one operation; flushed to the store on drop.
pub struct OpLog {
    pub row: AgentLog,
    events: Vec<AgentLog>,
    started: Instant,
    upstream_ms: f64,
    content: bool,
    raw: bool,
    raw_stream: Vec<u8>,
    store: Option<AgentLogStore>,
    flushed: bool,
}

impl OpLog {
    pub fn new(
        store: Option<AgentLogStore>,
        agent: &str,
        operation: &str,
        caller: &Caller,
        downstream: &str,
        content: bool,
        raw: bool,
    ) -> Self {
        let row = AgentLog {
            id: caller.request_id.clone(),
            request_id: caller.request_id.clone(),
            timestamp: Utc::now(),
            record_kind: KIND_REQUEST.into(),
            operation: operation.into(),
            status: STATUS_SUCCESS.into(),
            agent_name: agent.into(),
            virtual_key_id: caller.virtual_key_id.clone(),
            virtual_key_name: caller.virtual_key_name.clone(),
            team_id: caller.team_id.clone(),
            team_name: caller.team_name.clone(),
            customer_id: caller.customer_id.clone(),
            customer_name: caller.customer_name.clone(),
            trace_id: caller.trace_id.clone(),
            downstream_transport: Some(downstream.into()),
            content_type: Some("application/json".into()),
            ..Default::default()
        };
        Self {
            row,
            events: Vec::new(),
            started: Instant::now(),
            upstream_ms: 0.0,
            content,
            raw,
            raw_stream: Vec::new(),
            store,
            flushed: false,
        }
    }

    /// Record the (post-plugin) request.
    pub fn request(&mut self, op: &Operation) {
        self.row.task_id = op.task_id();
        self.row.context_id = op.context_id();
        let mid = op.message_id();
        self.row.request_message_id = mid.clone();
        self.row.message_id = mid;
        self.row.push_config_id = op.push_config_id();
        if self.content {
            self.row.request_body = Some(op.params.to_string());
        }
    }

    pub fn upstream(&mut self, transport: &str, elapsed_ms: f64) {
        self.row.upstream_transport = Some(transport.into());
        self.upstream_ms += elapsed_ms;
    }

    pub fn exchange(&mut self, ex: &Exchange) {
        if !self.raw {
            return;
        }
        if let Some(b) = &ex.request {
            self.row.raw_request = b64(b);
        }
        if let Some(b) = &ex.response {
            self.row.raw_response = b64(b);
        }
    }

    pub fn raw_request(&mut self, body: &[u8]) {
        if self.raw {
            self.row.raw_request = b64(body);
        }
    }

    /// Record a unary outcome.
    pub fn result(&mut self, r: &Result<Value, A2aError>) {
        match r {
            Ok(v) => {
                let ids = ids_of(v);
                if self.row.task_id.is_none() {
                    self.row.task_id = ids.task_id;
                }
                if self.row.context_id.is_none() {
                    self.row.context_id = ids.context_id;
                }
                if ids.task_state.is_some() {
                    self.row.task_state = ids.task_state;
                }
                if v.get("message").is_some() {
                    self.row.response_message_id = ids.message_id;
                }
                if self.content {
                    self.row.response_body = Some(v.to_string());
                }
            }
            Err(e) => self.error(e),
        }
    }

    pub fn error(&mut self, e: &A2aError) {
        self.row.status = STATUS_ERROR.into();
        self.row.error_details = Some(error_json(e));
    }

    /// Record one stream event as an `event` row.
    pub fn event(&mut self, v: &Value) {
        if self.raw && self.raw_stream.len() < MAX_CAPTURE {
            self.raw_stream
                .extend_from_slice(format!("data: {v}\n\n").as_bytes());
        }
        let ids = ids_of(v);
        if self.row.task_id.is_none() {
            self.row.task_id = ids.task_id.clone();
        }
        if self.row.context_id.is_none() {
            self.row.context_id = ids.context_id.clone();
        }
        if ids.task_state.is_some() {
            self.row.task_state = ids.task_state.clone();
        }
        if self.events.len() >= MAX_EVENTS {
            return;
        }
        let seq = self.events.len() as i64 + 1;
        self.events.push(AgentLog {
            id: format!("{}-evt-{seq}", self.row.request_id),
            request_id: self.row.request_id.clone(),
            timestamp: Utc::now(),
            record_kind: KIND_EVENT.into(),
            operation: self.row.operation.clone(),
            status: STATUS_SUCCESS.into(),
            agent_name: self.row.agent_name.clone(),
            virtual_key_id: self.row.virtual_key_id.clone(),
            virtual_key_name: self.row.virtual_key_name.clone(),
            team_id: self.row.team_id.clone(),
            team_name: self.row.team_name.clone(),
            customer_id: self.row.customer_id.clone(),
            customer_name: self.row.customer_name.clone(),
            trace_id: self.row.trace_id.clone(),
            task_id: ids.task_id.or_else(|| self.row.task_id.clone()),
            context_id: ids.context_id.or_else(|| self.row.context_id.clone()),
            message_id: ids.message_id,
            artifact_id: ids.artifact_id,
            event_sequence: Some(seq),
            event_type: event_type(v).map(String::from),
            task_state: ids.task_state,
            downstream_transport: self.row.downstream_transport.clone(),
            upstream_transport: self.row.upstream_transport.clone(),
            content_type: Some("application/json".into()),
            event_body: self.content.then(|| v.to_string()),
            ..Default::default()
        });
    }

    fn flush(&mut self) {
        if self.flushed {
            return;
        }
        self.flushed = true;
        let total = self.started.elapsed().as_secs_f64() * 1000.0;
        self.row.latency = Some(total);
        if self.row.upstream_transport.is_some() {
            self.row.upstream_latency = Some(self.upstream_ms);
            self.row.overhead_latency = Some((total - self.upstream_ms).max(0.0));
        }
        if self.raw && !self.raw_stream.is_empty() && self.row.raw_response.is_none() {
            self.row.raw_response = b64(&self.raw_stream);
            self.row.content_type = Some("text/event-stream".into());
        }
        let Some(store) = self.store.take() else {
            return;
        };
        let mut rows = Vec::with_capacity(1 + self.events.len());
        rows.push(std::mem::take(&mut self.row));
        rows.append(&mut self.events);
        let write = async move {
            if let Err(e) = store.insert(&rows).await {
                tracing::warn!(error = %e, "writing agent log failed");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn(write);
            }
            Err(_) => tracing::warn!("agent log dropped: no async runtime"),
        }
    }

    /// Write now (the handle stays usable but records nothing more).
    pub fn finish(mut self) {
        self.flush();
    }
}

impl Drop for OpLog {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids() {
        let t = ids_of(
            &json!({"task": {"id": "t", "contextId": "c", "status": {"state": "completed"}}}),
        );
        assert_eq!(
            (t.task_id.as_deref(), t.task_state.as_deref()),
            (Some("t"), Some("completed"))
        );
        let m = ids_of(&json!({"message": {"messageId": "m", "contextId": "c"}}));
        assert_eq!(m.message_id.as_deref(), Some("m"));
        let a =
            ids_of(&json!({"artifactUpdate": {"taskId": "t", "artifact": {"artifactId": "a"}}}));
        assert_eq!(a.artifact_id.as_deref(), Some("a"));
        let bare = ids_of(&json!({"id": "t", "contextId": "c", "status": {"state": "working"}}));
        assert_eq!(bare.task_state.as_deref(), Some("working"));
    }

    #[tokio::test]
    async fn flushes_on_drop() {
        let store = AgentLogStore::open_memory().await.unwrap();
        let caller = Caller {
            request_id: "r1".into(),
            ..Default::default()
        };
        {
            let mut l = OpLog::new(
                Some(store.clone()),
                "a",
                "SendStreamingMessage",
                &caller,
                "JSONRPC",
                true,
                true,
            );
            l.upstream("HTTP+JSON", 5.0);
            l.event(
                &json!({"task": {"id": "t", "contextId": "c", "status": {"state": "submitted"}}}),
            );
            l.event(&json!({"statusUpdate": {"taskId": "t", "contextId": "c", "status": {"state": "completed"}}}));
        }
        for _ in 0..50 {
            if store.get("r1").await.unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let r = store.get("r1").await.unwrap().unwrap();
        assert_eq!(r.task_state.as_deref(), Some("completed"));
        assert_eq!(r.context_id.as_deref(), Some("c"));
        assert!(r.raw_response.is_some());
        let op = store.operation("r1").await.unwrap().unwrap();
        assert_eq!(op["events"].as_array().unwrap().len(), 2);
        assert_eq!(op["events"][1]["event_type"], "status_update");
    }
}
