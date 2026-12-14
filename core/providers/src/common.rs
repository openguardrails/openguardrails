//! Shared plumbing for providers: HTTP client with retries/backoff, upstream
//! error parsing, SSE decoding and small helpers (Bifrost `core/providers/utils`).

use std::collections::HashMap;
use std::time::Duration;

use std::future::Future as _;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::StreamExt;
use futures::stream::{BoxStream, Stream};
use ogr_core::{Key, ProviderConfig};
use ogr_schemas::OgrError;
use rand::RngExt;
use serde_json::Value;

/// Bifrost defaults (`core/schemas/provider.go`).
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_BACKOFF_INITIAL_MS: u64 = 500;
pub const DEFAULT_BACKOFF_MAX_MS: u64 = 5_000;
/// How long an idle upstream connection stays pooled. 90 s, as hyper's and
/// Go's defaults. With 30 s, a lull of half a minute emptied the pool and the
/// next burst reconnected every request (c=1024 after 45 s idle: 1,048
/// new upstream connections vs 32) — against a TLS provider that is a
/// handshake added to time-to-first-token. Override per provider with
/// `network_config.extra.pool_idle_timeout_in_seconds`.
pub const DEFAULT_POOL_IDLE_TIMEOUT_SECS: u64 = 90;

/// Separator used to embed Gemini thought signatures into tool-call ids
/// (Bifrost `ThoughtSignatureSeparator`).
pub const THOUGHT_SIGNATURE_SEPARATOR: &str = "_ts_";

/// HTTP client configured from a provider's `network_config`.
#[derive(Clone)]
pub struct HttpClient {
    pub client: reqwest::Client,
    pub extra_headers: HashMap<String, String>,
    pub timeout: Duration,
    pub stream_idle_timeout: Duration,
    pub max_retries: u32,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
}

impl HttpClient {
    pub fn new(config: &ProviderConfig) -> Result<Self, String> {
        let nc = &config.network_config;
        let timeout = Duration::from_secs(
            nc.default_request_timeout_in_seconds
                .filter(|t| *t > 0)
                .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS),
        );
        let idle = nc
            .extra
            .get("stream_idle_timeout_in_seconds")
            .and_then(Value::as_u64)
            .filter(|t| *t > 0)
            .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_SECS);
        let pool_idle = nc
            .extra
            .get("pool_idle_timeout_in_seconds")
            .and_then(Value::as_u64)
            .filter(|t| *t > 0)
            .unwrap_or(DEFAULT_POOL_IDLE_TIMEOUT_SECS);
        let insecure = nc
            .extra
            .get("insecure_skip_verify")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .tls_danger_accept_invalid_certs(insecure)
            .pool_idle_timeout(Duration::from_secs(pool_idle))
            .build()
            .map_err(|e| format!("building http client: {e}"))?;
        Ok(Self {
            client,
            extra_headers: nc.extra_headers.clone(),
            timeout,
            stream_idle_timeout: Duration::from_secs(idle),
            max_retries: nc.max_retries.unwrap_or(0),
            backoff_initial: duration_ms(nc.extra.get("retry_backoff_initial"))
                .unwrap_or(Duration::from_millis(DEFAULT_BACKOFF_INITIAL_MS)),
            backoff_max: duration_ms(nc.extra.get("retry_backoff_max"))
                .unwrap_or(Duration::from_millis(DEFAULT_BACKOFF_MAX_MS)),
        })
    }

    /// Send a request built by `build` (called once per attempt), retrying on
    /// network errors, 408/429/5xx with exponential backoff and jitter.
    /// Non-2xx responses are turned into [`OgrError`] via `parse_error`.
    pub async fn send(
        &self,
        stream: bool,
        build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, OgrError> {
        self.send_parsed(stream, build, parse_error).await
    }

    /// [`HttpClient::send`] with a provider-specific error-body parser.
    pub async fn send_parsed(
        &self,
        stream: bool,
        build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
        parse: fn(u16, &[u8]) -> OgrError,
    ) -> Result<reqwest::Response, OgrError> {
        let mut attempt = 0u32;
        loop {
            let mut rb = build(&self.client);
            for (k, v) in &self.extra_headers {
                rb = rb.header(k, v);
            }
            if !stream {
                rb = rb.timeout(self.timeout);
            }
            let result = match ogr_core::OutboundHeaders::current() {
                None => rb.send().await,
                Some(h) => match rb.build() {
                    Ok(mut r) => {
                        apply_outbound(r.headers_mut(), &h);
                        self.client.execute(r).await
                    }
                    Err(e) => Err(e),
                },
            };
            let err = match result {
                Ok(resp) if resp.status().is_success() => return Ok(resp),
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let wait = retry_after_ms(resp.headers());
                    let body = resp.bytes().await.unwrap_or_default();
                    with_retry_after(parse(status, &body), wait)
                }
                Err(e) => network_error(e),
            };
            if attempt >= self.max_retries || !err.is_retryable() {
                return Err(err);
            }
            let backoff = self.backoff(attempt);
            tracing::debug!(
                attempt,
                status = err.status(),
                ?backoff,
                "retrying upstream request"
            );
            tokio::time::sleep(backoff).await;
            attempt += 1;
        }
    }

    fn backoff(&self, attempt: u32) -> Duration {
        let base = self
            .backoff_initial
            .saturating_mul(2u32.saturating_pow(attempt.min(16)));
        let capped = base.min(self.backoff_max);
        // ±20% jitter
        let jitter = rand::rng().random_range(0.8..1.2);
        capped.mul_f64(jitter)
    }

    /// Send and decode a JSON body.
    pub async fn send_json(
        &self,
        build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<Value, OgrError> {
        let resp = self.send(false, build).await?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(network_error)?;
        serde_json::from_slice(&bytes).map_err(|e| {
            OgrError::upstream(
                status,
                format!("failed to decode provider response: {e}"),
                Some(Value::String(String::from_utf8_lossy(&bytes).into_owned())),
            )
        })
    }

    /// Send and return the response body as a stream of SSE events.
    pub async fn send_sse(
        &self,
        build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<BoxStream<'static, Result<SseEvent, OgrError>>, OgrError> {
        let resp = self.send(true, build).await?;
        Ok(sse_events(resp, self.stream_idle_timeout))
    }
}

fn duration_ms(v: Option<&Value>) -> Option<Duration> {
    match v? {
        Value::Number(n) => n.as_u64().map(Duration::from_millis),
        Value::String(s) => parse_go_duration(s),
        _ => None,
    }
}

/// Parse a Go-style duration string (`500ms`, `5s`, `1m`).
fn parse_go_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let secs = match unit {
        "ns" => n / 1e9,
        "us" | "µs" => n / 1e6,
        "ms" => n / 1e3,
        "s" => n,
        "m" => n * 60.0,
        "h" => n * 3600.0,
        _ => return None,
    };
    Some(Duration::from_secs_f64(secs))
}

/// Apply a request's outbound headers (routing rule `header_mutation`):
/// remove, then set (replacing), then append. Invalid names or values are skipped.
pub fn apply_outbound(h: &mut reqwest::header::HeaderMap, o: &ogr_core::OutboundHeaders) {
    use reqwest::header::{HeaderName, HeaderValue};
    let pair = |k: &str, v: &str| {
        Some((
            HeaderName::from_bytes(k.as_bytes()).ok()?,
            HeaderValue::from_str(v).ok()?,
        ))
    };
    for k in &o.remove {
        if let Ok(n) = HeaderName::from_bytes(k.as_bytes()) {
            h.remove(n);
        }
    }
    for (k, v) in &o.set {
        if let Some((n, v)) = pair(k, v) {
            h.insert(n, v);
        }
    }
    for (k, v) in &o.append {
        if let Some((n, v)) = pair(k, v) {
            h.append(n, v);
        }
    }
}

/// The wait a provider asked for: `retry-after-ms`, else `retry-after` in
/// seconds (an HTTP date is not read).
pub fn retry_after_ms(h: &reqwest::header::HeaderMap) -> Option<u64> {
    let get = |n: &str| h.get(n)?.to_str().ok().map(str::trim);
    if let Some(ms) = get("retry-after-ms").and_then(|v| v.parse::<f64>().ok()) {
        return (ms >= 0.0).then_some(ms as u64);
    }
    let secs = get("retry-after")?.parse::<f64>().ok()?;
    (secs >= 0.0).then_some((secs * 1000.0) as u64)
}

/// Record a provider's retry hint on its error (`extra_fields.retry_after_ms`),
/// where routing reads it (`ogr_core::routing::retry_after`).
pub fn with_retry_after(mut err: OgrError, wait_ms: Option<u64>) -> OgrError {
    if let Some(ms) = wait_ms {
        match &mut err.extra_fields {
            Some(Value::Object(o)) => {
                o.insert("retry_after_ms".into(), Value::from(ms));
            }
            _ => err.extra_fields = Some(serde_json::json!({ "retry_after_ms": ms })),
        }
    }
    err
}

pub fn network_error(e: reqwest::Error) -> OgrError {
    let status = if e.is_timeout() { 504 } else { 502 };
    // Include the source chain (connect refused, DNS, TLS, …): reqwest's
    // top-level message alone is rarely actionable.
    let mut msg = format!("provider request failed: {e}");
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        msg.push_str(&format!(": {s}"));
        src = s.source();
    }
    let mut err = OgrError::upstream(status, msg, None);
    err.error.kind = Some(if e.is_timeout() {
        "timeout".into()
    } else {
        "network_error".into()
    });
    err
}

/// Turn an upstream error body into an [`OgrError`], extracting the message
/// from the common shapes (OpenAI/Anthropic `{"error":{"message"}}`, Gemini
/// `{"error":{"message","status"}}`, `{"message"}`, `{"detail"}`, `[{...}]`).
pub fn parse_error(status: u16, body: &[u8]) -> OgrError {
    let raw: Option<Value> = serde_json::from_slice(body).ok();
    let root = match &raw {
        Some(Value::Array(a)) => a.first().cloned(),
        other => other.clone(),
    };
    let mut message = None;
    let mut kind = None;
    let mut code = None;
    if let Some(v) = &root {
        let e = v.get("error").unwrap_or(v);
        match e {
            Value::String(s) => message = Some(s.clone()),
            Value::Object(_) => {
                message = e
                    .get("message")
                    .or_else(|| e.get("detail"))
                    .or_else(|| e.get("msg"))
                    .and_then(|m| match m {
                        Value::String(s) => Some(s.clone()),
                        Value::Null => None,
                        other => Some(other.to_string()),
                    });
                kind = e
                    .get("type")
                    .or_else(|| e.get("status"))
                    .and_then(Value::as_str)
                    .map(String::from);
                code = e.get("code").and_then(|c| match c {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                });
            }
            _ => {}
        }
        if message.is_none() {
            message = v.get("message").and_then(Value::as_str).map(String::from);
        }
    }
    let message = message.unwrap_or_else(|| {
        let text = String::from_utf8_lossy(body).trim().to_string();
        if text.is_empty() {
            format!("provider returned HTTP {status}")
        } else {
            truncate(&text, 2000)
        }
    });
    let mut err = OgrError::upstream(status, message, raw);
    if let Some(k) = kind {
        err.error.kind = Some(k);
    }
    err.error.code = code;
    err
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

// ------------------------------------------------------------------ SSE

/// One server-sent event.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental SSE decoder (handles `\n`/`\r\n`, multi-line `data:`, comments).
/// Runs once per streamed token: lines are read in place (no per-line
/// allocation; invalid UTF-8 is replaced lossily per line) and `data:` values
/// are appended straight into the event's data string.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    /// Start of the first unread line in `buf`.
    pos: usize,
    event: Option<String>,
    data: String,
    /// At least one `data:` line seen for the pending event (it may be empty).
    has_data: bool,
}

impl SseDecoder {
    /// Feed bytes and take every event they complete.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.extend(bytes);
        std::iter::from_fn(|| self.next_event()).collect()
    }

    /// Feed bytes; read events with [`SseDecoder::next_event`].
    pub fn extend(&mut self, bytes: &[u8]) {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete event in the buffered bytes, if any.
    pub fn next_event(&mut self) -> Option<SseEvent> {
        while let Some(i) = self.buf[self.pos..].iter().position(|b| *b == b'\n') {
            let start = self.pos;
            let end = start + i;
            self.pos = end + 1;
            let line = self.buf[start..end]
                .strip_suffix(b"\r")
                .unwrap_or(&self.buf[start..end]);
            let line = String::from_utf8_lossy(line);
            if let Some(ev) = Self::line(&mut self.event, &mut self.data, &mut self.has_data, &line)
            {
                return Some(ev);
            }
        }
        None
    }

    /// Flush any trailing event not terminated by a blank line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        let rest = self.buf.split_off(self.pos);
        self.buf.clear();
        self.pos = 0;
        if !rest.is_empty() {
            let line = String::from_utf8_lossy(&rest);
            let line = line.trim_end_matches('\r');
            if let Some(ev) = Self::line(&mut self.event, &mut self.data, &mut self.has_data, line)
            {
                return Some(ev);
            }
        }
        Self::dispatch(&mut self.event, &mut self.data, &mut self.has_data)
    }

    fn line(
        event: &mut Option<String>,
        data: &mut String,
        has_data: &mut bool,
        line: &str,
    ) -> Option<SseEvent> {
        if line.is_empty() {
            return Self::dispatch(event, data, has_data);
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "data" => {
                if *has_data {
                    data.push('\n');
                }
                data.push_str(value);
                *has_data = true;
            }
            "event" => *event = Some(value.to_string()),
            _ => {}
        }
        None
    }

    fn dispatch(
        event: &mut Option<String>,
        data: &mut String,
        has_data: &mut bool,
    ) -> Option<SseEvent> {
        if !std::mem::take(has_data) {
            *event = None;
            return None;
        }
        Some(SseEvent {
            event: event.take(),
            data: std::mem::take(data),
        })
    }
}

/// Decode a response body into SSE events, enforcing an idle timeout between chunks.
pub fn sse_events(
    resp: reqwest::Response,
    idle: Duration,
) -> BoxStream<'static, Result<SseEvent, OgrError>> {
    SseEvents {
        body: resp.bytes_stream(),
        dec: SseDecoder::default(),
        sleep: Box::pin(tokio::time::sleep(idle)),
        last: tokio::time::Instant::now(),
        idle,
        state: SseState::Reading,
    }
    .boxed()
}

#[derive(PartialEq)]
enum SseState {
    Reading,
    /// Body ended: flush the decoder once.
    Flushing,
    Done,
}

/// Body → SSE events as a plain state machine (no generator). The idle timeout
/// is one timer per stream rather than a `timeout()` per read: each chunk only
/// records when it arrived; when the timer fires it checks the real idle time
/// and re-arms to `last chunk + idle` if the stream was active meanwhile.
struct SseEvents<B> {
    body: B,
    dec: SseDecoder,
    sleep: Pin<Box<tokio::time::Sleep>>,
    last: tokio::time::Instant,
    idle: Duration,
    state: SseState,
}

impl<B> Stream for SseEvents<B>
where
    B: Stream<Item = reqwest::Result<bytes::Bytes>> + Unpin,
{
    type Item = Result<SseEvent, OgrError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        loop {
            match this.state {
                SseState::Done => return Poll::Ready(None),
                SseState::Flushing => {
                    this.state = SseState::Done;
                    return Poll::Ready(this.dec.finish().map(Ok));
                }
                SseState::Reading => {}
            }
            if let Some(ev) = this.dec.next_event() {
                return Poll::Ready(Some(Ok(ev)));
            }
            match this.body.poll_next_unpin(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    this.last = tokio::time::Instant::now();
                    this.dec.extend(&bytes);
                }
                Poll::Ready(Some(Err(e))) => {
                    this.state = SseState::Done;
                    return Poll::Ready(Some(Err(network_error(e))));
                }
                Poll::Ready(None) => this.state = SseState::Flushing,
                Poll::Pending => {
                    while this.sleep.as_mut().poll(cx).is_ready() {
                        let deadline = this.last + this.idle;
                        if tokio::time::Instant::now() >= deadline {
                            this.state = SseState::Done;
                            return Poll::Ready(Some(Err(OgrError::upstream(
                                504,
                                "provider stream idle timeout",
                                None,
                            ))));
                        }
                        this.sleep.as_mut().reset(deadline);
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}

// -------------------------------------------------------------- helpers

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn gen_id(prefix: &str) -> String {
    format!("{prefix}{}", uuid::Uuid::new_v4().simple())
}

/// Read a string from a key's provider-specific config (e.g. `vllm_key_config.url`).
pub fn key_config_str<'a>(key: Option<&'a Key>, section: &str, field: &str) -> Option<&'a str> {
    key?.extra
        .get(section)?
        .get(field)?
        .as_str()
        .filter(|s| !s.is_empty())
}

/// Join a base URL and a path, avoiding a doubled `/v1` when the base already
/// ends with it (users often paste `http://host:8000/v1`).
pub fn join_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.to_string();
    }
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    if let Some(rest) = path.strip_prefix("/v1/")
        && base.ends_with("/v1")
    {
        return format!("{base}/{rest}");
    }
    format!("{base}{path}")
}

/// Map an OpenAI-style `reasoning_effort` to a thinking budget (Bifrost
/// `GetBudgetTokensFromReasoningEffort`).
pub fn budget_from_effort(effort: &str, min_budget: u64, max_tokens: u64) -> Option<u64> {
    let ratio = match effort {
        "none" => return None,
        "minimal" => 0.025,
        "low" => 0.15,
        "medium" => 0.425,
        "high" => 0.80,
        "xhigh" | "max" => 0.92,
        _ => 0.425,
    };
    if max_tokens <= min_budget {
        return Some(min_budget);
    }
    let b = (ratio * (max_tokens - min_budget) as f64) as u64 + min_budget;
    Some(b.clamp(min_budget, max_tokens.saturating_sub(1).max(min_budget)))
}

/// Parse tool-call arguments leniently: empty → `{}`; invalid JSON is kept
/// as a string value so nothing is lost.
pub fn parse_args(s: Option<&str>) -> Value {
    match s.map(str::trim) {
        None | Some("") => Value::Object(Default::default()),
        Some(s) => serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_headers_remove_set_append() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("x-src", "client".parse().unwrap());
        h.insert("x-old", "1".parse().unwrap());
        let o = ogr_core::OutboundHeaders {
            set: vec![("x-src".into(), "rule".into())],
            append: vec![
                ("x-lane".into(), "a".into()),
                ("bad name".into(), "x".into()),
            ],
            remove: vec!["x-old".into()],
        };
        apply_outbound(&mut h, &o);
        assert_eq!(h["x-src"], "rule");
        assert_eq!(h["x-lane"], "a");
        assert!(!h.contains_key("x-old"));
        assert_eq!(h.len(), 2);
    }

    #[test]
    fn retry_hints_are_recorded_on_errors() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let mut h = HeaderMap::new();
        assert_eq!(retry_after_ms(&h), None);
        h.insert("retry-after", HeaderValue::from_static("2"));
        assert_eq!(retry_after_ms(&h), Some(2000));
        h.insert("retry-after-ms", HeaderValue::from_static("750"));
        assert_eq!(retry_after_ms(&h), Some(750));
        let e = with_retry_after(
            parse_error(429, br#"{"error":{"message":"slow"}}"#),
            Some(750),
        );
        assert_eq!(e.extra_fields.as_ref().unwrap()["retry_after_ms"], 750);
        assert!(e.extra_fields.as_ref().unwrap()["raw_response"].is_object());
        assert_eq!(
            ogr_core::routing::retry_after(&e),
            Some(Duration::from_millis(750))
        );
        assert!(
            with_retry_after(parse_error(500, b"x"), None)
                .extra_fields
                .is_none()
        );
    }

    #[test]
    fn sse_decoder_handles_fragments_and_crlf() {
        let mut d = SseDecoder::default();
        let mut evs = d.push(b"event: message_start\r\ndata: {\"a\":");
        assert!(evs.is_empty());
        evs.extend(d.push(b"1}\r\n\r\n: comment\n\ndata: x\ndata: y\n\ndata: [DONE]"));
        evs.extend(d.finish());
        assert_eq!(
            evs,
            vec![
                SseEvent {
                    event: Some("message_start".into()),
                    data: "{\"a\":1}".into()
                },
                SseEvent {
                    event: None,
                    data: "x\ny".into()
                },
                SseEvent {
                    event: None,
                    data: "[DONE]".into()
                },
            ]
        );
    }

    /// Serve one chunked SSE response: an event every `gap` (`n` of them),
    /// then hold the connection open without sending anything.
    async fn sse_server(n: usize, gap: Duration) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut req = [0u8; 4096];
            let _ = s.read(&mut req).await;
            s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            for i in 0..n {
                let ev = format!("data: {i}\n\n");
                s.write_all(format!("{:x}\r\n{ev}\r\n", ev.len()).as_bytes())
                    .await
                    .unwrap();
                tokio::time::sleep(gap).await;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        format!("http://{addr}/")
    }

    async fn collect(url: &str, idle: Duration) -> Vec<Result<String, u16>> {
        let resp = reqwest::get(url).await.unwrap();
        sse_events(resp, idle)
            .map(|r| r.map(|e| e.data).map_err(|e| e.status()))
            .collect()
            .await
    }

    #[tokio::test]
    async fn sse_idle_timeout_fires_after_a_stall() {
        let url = sse_server(1, Duration::ZERO).await;
        let t = std::time::Instant::now();
        let got = collect(&url, Duration::from_millis(150)).await;
        assert_eq!(got, vec![Ok("0".to_string()), Err(504)]);
        assert!(t.elapsed() >= Duration::from_millis(150));
    }

    #[tokio::test]
    async fn sse_idle_timeout_counts_from_the_last_chunk() {
        // 6 events 60 ms apart: 300+ ms in total, but no gap reaches 150 ms.
        let url = sse_server(6, Duration::from_millis(60)).await;
        let got = collect(&url, Duration::from_millis(150)).await;
        let data: Vec<_> = got.iter().take(6).cloned().collect();
        let want: Vec<_> = (0..6).map(|i| Ok(i.to_string())).collect();
        assert_eq!(data, want);
        assert_eq!(
            got.get(6),
            Some(&Err(504)),
            "times out only after the stall"
        );
    }

    #[test]
    fn parses_error_shapes() {
        let e = parse_error(
            400,
            br#"{"error":{"message":"bad model","type":"invalid_request_error","code":"model_not_found"}}"#,
        );
        assert_eq!(e.error.message, "bad model");
        assert_eq!(e.error.kind.as_deref(), Some("invalid_request_error"));
        assert_eq!(e.error.code.as_deref(), Some("model_not_found"));
        assert_eq!(e.status(), 400);
        assert!(!e.is_ogr_error);
        let e = parse_error(
            404,
            br#"[{"error":{"code":404,"message":"nope","status":"NOT_FOUND"}}]"#,
        );
        assert_eq!(e.error.message, "nope");
        assert_eq!(e.error.kind.as_deref(), Some("NOT_FOUND"));
        let e = parse_error(500, b"Internal Server Error");
        assert_eq!(e.error.message, "Internal Server Error");
        let e = parse_error(
            400,
            br#"{"object":"error","message":"vllm says no","code":400}"#,
        );
        assert_eq!(e.error.message, "vllm says no");
    }

    #[test]
    fn join_url_dedups_v1() {
        assert_eq!(
            join_url("http://h:1/v1", "/v1/chat/completions"),
            "http://h:1/v1/chat/completions"
        );
        assert_eq!(
            join_url("https://api.openai.com/", "/v1/models"),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            join_url("https://api.perplexity.ai", "/chat/completions"),
            "https://api.perplexity.ai/chat/completions"
        );
    }

    #[test]
    fn effort_budget() {
        assert_eq!(budget_from_effort("none", 1024, 8000), None);
        let b = budget_from_effort("high", 1024, 8000).unwrap();
        assert!(b > 1024 && b < 8000);
        assert_eq!(budget_from_effort("low", 1024, 500), Some(1024));
    }

    #[test]
    fn go_durations() {
        assert_eq!(parse_go_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_go_duration("2s"), Some(Duration::from_secs(2)));
        assert_eq!(
            duration_ms(Some(&serde_json::json!(250))),
            Some(Duration::from_millis(250))
        );
    }
}
