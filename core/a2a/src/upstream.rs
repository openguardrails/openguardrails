//! Calls to the upstream agent over its selected binding (JSON-RPC or
//! HTTP+JSON), unary or as a server-sent-event stream, with failures
//! classified for transport failover (Bifrost `forwardUpstream`,
//! `retryableEndpointFailure`, `interfaceFailure`).

use std::pin::Pin;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap};
use serde_json::{Value, json};

use crate::card::Interface;
use crate::protocol::{A2aError, Binding, Method, Operation, jsonrpc_request, rest_request};

/// Unary operations time out after this long.
pub const UNARY_TIMEOUT: Duration = Duration::from_secs(300);
/// Raw capture keeps at most this many bytes per direction.
pub const MAX_CAPTURE: usize = 1 << 20;
/// Largest unary response body accepted from an agent.
const MAX_RESPONSE: usize = 32 << 20;

/// Why an upstream call failed, for failover decisions.
#[derive(Debug, Clone)]
pub enum CallError {
    /// The request provably never reached the agent (connect/DNS failure).
    NotDelivered(String),
    /// HTTP 404/405/410/426 without an A2A error body: stale interface.
    Stale(u16, String),
    /// The agent does not implement this method on this interface.
    MethodNotFound(A2aError),
    /// A protocol-level error from the agent: returned to the caller as is.
    Protocol(A2aError),
    /// 5xx, timeout or broken response: the agent may have started work, so
    /// the operation is not replayed.
    Ambiguous(String),
}

impl CallError {
    /// Try the next candidate within the same unary operation.
    pub fn retry_next(&self) -> bool {
        matches!(
            self,
            CallError::NotDelivered(_) | CallError::Stale(..) | CallError::MethodNotFound(_)
        )
    }

    /// Move later operations to the next candidate.
    pub fn advance(&self) -> bool {
        !matches!(self, CallError::Protocol(_))
    }

    pub fn into_a2a(self) -> A2aError {
        match self {
            CallError::Protocol(e) | CallError::MethodNotFound(e) => e,
            CallError::NotDelivered(m) => A2aError::bad_gateway(format!("agent unreachable: {m}")),
            CallError::Stale(s, m) => {
                A2aError::bad_gateway(format!("agent endpoint returned HTTP {s}: {m}"))
            }
            CallError::Ambiguous(m) => A2aError::bad_gateway(m),
        }
    }
}

/// Raw bytes exchanged with the agent (raw capture).
#[derive(Debug, Clone, Default)]
pub struct Exchange {
    pub request: Option<Bytes>,
    pub response: Option<Bytes>,
}

fn classify_send(e: reqwest::Error) -> CallError {
    if e.is_connect() {
        CallError::NotDelivered(e.to_string())
    } else if e.is_timeout() {
        CallError::Ambiguous(format!("agent request timed out: {e}"))
    } else if e.is_builder() {
        CallError::NotDelivered(e.to_string())
    } else {
        CallError::Ambiguous(e.to_string())
    }
}

/// Build the outbound request for `op` on `iface`.
fn build(
    client: &reqwest::Client,
    iface: &Interface,
    headers: &HeaderMap,
    op: &Operation,
    stream: bool,
    rest_method_override: Option<&'static str>,
) -> (reqwest::RequestBuilder, Option<Bytes>) {
    let accept = if stream {
        "text/event-stream"
    } else {
        "application/json"
    };
    match iface.binding {
        Binding::JsonRpc => {
            let id = Value::String(uuid::Uuid::new_v4().to_string());
            let body = Bytes::from(jsonrpc_request(op, &id).to_string());
            let rb = client
                .post(&iface.url)
                .headers(headers.clone())
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, accept)
                .body(body.clone());
            (rb, Some(body))
        }
        Binding::Rest => {
            let (m, path, body) = rest_request(op);
            let m = rest_method_override.unwrap_or(m);
            let mut base = iface.url.trim_end_matches('/').to_string();
            if !iface.tenant.is_empty() {
                base.push('/');
                base.push_str(&iface.tenant);
            }
            let url = format!("{base}{path}");
            let method = reqwest::Method::from_bytes(m.as_bytes()).unwrap_or(reqwest::Method::GET);
            let mut rb = client
                .request(method, url)
                .headers(headers.clone())
                .header(ACCEPT, accept);
            let mut raw = None;
            if let Some(b) = body {
                let bytes = Bytes::from(b.to_string());
                raw = Some(bytes.clone());
                rb = rb.header(CONTENT_TYPE, "application/json").body(bytes);
            }
            (rb, raw)
        }
    }
}

fn is_a2a_error_body(v: &Value) -> bool {
    v.get("error").is_some_and(Value::is_object) || v.get("jsonrpc").is_some()
}

/// Map a non-2xx HTTP response to a call error.
fn http_failure(binding: Binding, status: u16, body: &[u8]) -> CallError {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    if let Some(v) = parsed.as_ref().filter(|v| is_a2a_error_body(v)) {
        let e = match binding {
            Binding::JsonRpc if v.get("error").is_some_and(|e| e.get("code").is_some()) => {
                A2aError::from_jsonrpc(&v["error"]).with_status(status)
            }
            _ => A2aError::from_rest(status, v),
        };
        if e.code == -32601 {
            return CallError::MethodNotFound(e);
        }
        return CallError::Protocol(e);
    }
    let snippet = String::from_utf8_lossy(&body[..body.len().min(256)]).to_string();
    match status {
        404 | 405 | 410 | 426 => CallError::Stale(status, snippet),
        401 => CallError::Protocol(
            A2aError::unauthenticated(format!("agent rejected the request (HTTP 401): {snippet}"))
                .with_status(401),
        ),
        403 => CallError::Protocol(
            A2aError::permission_denied(format!("agent refused the request (HTTP 403): {snippet}"))
                .with_status(403),
        ),
        s if s >= 500 => CallError::Ambiguous(format!("agent returned HTTP {s}: {snippet}")),
        s => CallError::Protocol(
            A2aError::invalid_params(format!("agent returned HTTP {s}: {snippet}")).with_status(s),
        ),
    }
}

/// Decode a successful unary body for `binding`.
fn decode_result(binding: Binding, op: &Operation, body: &[u8]) -> Result<Value, CallError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return match binding {
            // DELETE and similar return an empty body on success.
            Binding::Rest => Ok(json!({})),
            Binding::JsonRpc => Err(CallError::Ambiguous("agent returned an empty body".into())),
        };
    }
    let v: Value = serde_json::from_slice(body).map_err(|e| {
        CallError::Protocol(
            A2aError::new(-32006, format!("agent returned invalid JSON: {e}")).with_status(502),
        )
    })?;
    match binding {
        Binding::JsonRpc => {
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                let e = A2aError::from_jsonrpc(err);
                return Err(if e.code == -32601 {
                    CallError::MethodNotFound(e)
                } else {
                    CallError::Protocol(e)
                });
            }
            match v.get("result") {
                Some(r) => Ok(r.clone()),
                None => Err(CallError::Protocol(
                    A2aError::new(
                        -32006,
                        "agent JSON-RPC response has neither result nor error",
                    )
                    .with_status(502),
                )),
            }
        }
        Binding::Rest => {
            let _ = op;
            Ok(v)
        }
    }
}

async fn read_limited(resp: reqwest::Response, limit: usize) -> Result<Bytes, CallError> {
    let mut buf = BytesMut::new();
    let mut s = resp.bytes_stream();
    while let Some(chunk) = s.next().await {
        let chunk =
            chunk.map_err(|e| CallError::Ambiguous(format!("reading agent response: {e}")))?;
        if buf.len() + chunk.len() > limit {
            return Err(CallError::Ambiguous("agent response too large".into()));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

/// One unary call. Returns the protocol result and the raw exchange.
pub async fn unary(
    client: &reqwest::Client,
    iface: &Interface,
    headers: &HeaderMap,
    op: &Operation,
) -> (Result<Value, CallError>, Exchange) {
    let (rb, raw_req) = build(client, iface, headers, op, false, None);
    let mut ex = Exchange {
        request: raw_req,
        response: None,
    };
    let resp = match rb.timeout(UNARY_TIMEOUT).send().await {
        Ok(r) => r,
        Err(e) => return (Err(classify_send(e)), ex),
    };
    let status = resp.status().as_u16();
    let body = match read_limited(resp, MAX_RESPONSE).await {
        Ok(b) => b,
        Err(e) => return (Err(e), ex),
    };
    ex.response = Some(body.clone());
    if !(200..300).contains(&status) {
        return (Err(http_failure(iface.binding, status, &body)), ex);
    }
    (decode_result(iface.binding, op, &body), ex)
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<Value, A2aError>> + Send>>;

/// Split an SSE byte stream into `data:` payloads.
pub fn sse_data<S>(bytes: S) -> impl Stream<Item = Result<String, String>> + Send
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    async_stream::stream! {
        let mut buf: Vec<u8> = Vec::new();
        futures::pin_mut!(bytes);
        loop {
            match bytes.next().await {
                Some(Ok(chunk)) => {
                    buf.extend(chunk.iter().copied().filter(|b| *b != b'\r'));
                    while let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
                        let block: Vec<u8> = buf.drain(..pos + 2).collect();
                        if let Some(d) = sse_block_data(&block) {
                            yield Ok(d);
                        }
                    }
                }
                Some(Err(e)) => {
                    yield Err(format!("agent stream broke: {e}"));
                    return;
                }
                None => {
                    if let Some(d) = sse_block_data(&buf) {
                        yield Ok(d);
                    }
                    return;
                }
            }
        }
    }
}

fn sse_block_data(block: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(block);
    let mut data: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data.is_empty() {
        None
    } else {
        Some(data.join("\n"))
    }
}

/// Decode one SSE payload into a stream event (`StreamResponse` object).
pub fn decode_event(binding: Binding, data: &str) -> Result<Value, A2aError> {
    let v: Value = serde_json::from_str(data)
        .map_err(|e| A2aError::new(-32006, format!("agent sent an invalid stream event: {e}")))?;
    match binding {
        Binding::JsonRpc => {
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                return Err(A2aError::from_jsonrpc(err));
            }
            v.get("result").cloned().ok_or_else(|| {
                A2aError::new(-32006, "agent stream event has neither result nor error")
            })
        }
        Binding::Rest => {
            if crate::protocol::event_type(&v).is_none() && v.get("error").is_some() {
                let status = v
                    .pointer("/error/code")
                    .and_then(Value::as_u64)
                    .unwrap_or(500) as u16;
                return Err(A2aError::from_rest(status, &v));
            }
            Ok(v)
        }
    }
}

/// Open a streaming call. Errors before the first byte are returned as
/// [`CallError`] (streams are never replayed on another interface).
pub async fn stream(
    client: &reqwest::Client,
    iface: &Interface,
    headers: &HeaderMap,
    op: &Operation,
) -> (Result<(EventStream, Option<Bytes>), CallError>, Exchange) {
    let mut override_method = None;
    let mut ex = Exchange::default();
    for attempt in 0..2 {
        let (rb, raw_req) = build(client, iface, headers, op, true, override_method);
        ex.request = raw_req;
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(e) => return (Err(classify_send(e)), ex),
        };
        let status = resp.status().as_u16();
        // SubscribeToTask is GET in the a2a SDKs; retry as POST when refused.
        if status == 405
            && attempt == 0
            && iface.binding == Binding::Rest
            && op.method == Method::SubscribeToTask
        {
            override_method = Some("POST");
            continue;
        }
        let is_sse = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        if !(200..300).contains(&status) || !is_sse {
            let body = match read_limited(resp, MAX_RESPONSE).await {
                Ok(b) => b,
                Err(e) => return (Err(e), ex),
            };
            ex.response = Some(body.clone());
            if !(200..300).contains(&status) {
                return (Err(http_failure(iface.binding, status, &body)), ex);
            }
            // A JSON answer to a streaming request: a single result or an error.
            let one = decode_result(iface.binding, op, &body);
            return match one {
                Ok(v) => {
                    let s: EventStream = Box::pin(futures::stream::once(async move { Ok(v) }));
                    (Ok((s, Some(body))), ex)
                }
                Err(e) => (Err(e), ex),
            };
        }
        let binding = iface.binding;
        let events = sse_data(resp.bytes_stream()).map(move |d| match d {
            Ok(data) => decode_event(binding, &data),
            Err(m) => Err(A2aError::bad_gateway(m)),
        });
        return (Ok((Box::pin(events), None)), ex);
    }
    (Err(CallError::Stale(405, "subscribe refused".into())), ex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sse_split_and_decode() {
        let chunks: Vec<Result<Bytes, reqwest::Error>> = vec![
            Ok(Bytes::from_static(b": keepalive\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,")),
            Ok(Bytes::from_static(b"\"result\":{\"task\":{\"id\":\"t\"}}}\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"statusUpdate\":{}}}\n\n")),
        ];
        let out: Vec<_> = sse_data(futures::stream::iter(chunks)).collect().await;
        assert_eq!(out.len(), 2);
        let e0 = decode_event(Binding::JsonRpc, out[0].as_ref().unwrap()).unwrap();
        assert_eq!(e0["task"]["id"], "t");
        let err = decode_event(
            Binding::JsonRpc,
            r#"{"error":{"code":-32001,"message":"x"}}"#,
        )
        .unwrap_err();
        assert_eq!(err.code, -32001);
        let rest = decode_event(Binding::Rest, r#"{"artifactUpdate":{"taskId":"t"}}"#).unwrap();
        assert!(rest.get("artifactUpdate").is_some());
    }

    #[test]
    fn failure_classes() {
        assert!(matches!(
            http_failure(Binding::Rest, 404, b"not found"),
            CallError::Stale(404, _)
        ));
        let tnf = A2aError::task_not_found("gone").rest_body().to_string();
        assert!(matches!(
            http_failure(Binding::Rest, 404, tnf.as_bytes()),
            CallError::Protocol(e) if e.code == -32001
        ));
        assert!(matches!(
            http_failure(Binding::JsonRpc, 502, b"x"),
            CallError::Ambiguous(_)
        ));
        assert!(CallError::NotDelivered("x".into()).retry_next());
        assert!(!CallError::Ambiguous("x".into()).retry_next());
        assert!(CallError::Ambiguous("x".into()).advance());
    }
}
