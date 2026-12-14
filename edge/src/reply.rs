//! The answer in a chat app's response from its vendor (ChatGPT, claude.ai),
//! for the gateway's output rules. Prompts are checked on the way out
//! (`inspect`); this reads what comes back.
//!
//! - ChatGPT streams server-sent events. With the `v1` delta encoding the
//!   first event adds the message and later ones patch it: `{"p": path,
//!   "o": "append", "v": text}`, `{"v": text}` (the same operation on the same
//!   path as before), or `{"o": "patch", "v": [ops]}`. Without it, each event
//!   carries the whole message so far. Only the assistant's text parts count;
//!   tool and system messages do not.
//! - claude.ai streams Anthropic message events (`content_block_delta` with
//!   `text_delta`) or the older `completion` events.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::Response;
use hyper::body::Frame;
use hyper::header::{self, HeaderValue};
use ogr_edge_proto::{Inspect, ResponseCheck};
use serde_json::Value;

use crate::engine::Engine;
use crate::net::Body;
use crate::proxy::Conn;

/// Largest answer held or read; a longer one cannot be checked.
const MAX_ANSWER: usize = 16 << 20;

/// Whether answers in `format` are read at all under `check`.
pub fn reads(format: Inspect, check: ResponseCheck) -> bool {
    check != ResponseCheck::Off && matches!(format, Inspect::Chatgpt | Inspect::Claude)
}

/// The vendor's response to a checked request, after the output rules: held
/// and checked before the app sees it (`Hold`), or passed on at once and
/// checked when it ends (`Monitor`).
pub async fn answer(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    format: Inspect,
    resp: Response<Body>,
) -> Response<Body> {
    let check = engine.policy().config.responses;
    if !reads(format, check) || !resp.status().is_success() {
        return resp;
    }
    let encoded = resp
        .headers()
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| v.as_bytes() != b"identity");
    if encoded {
        tracing::debug!(app = %conn.app, "answer is compressed; not checked");
        return if check == ResponseCheck::Hold {
            crate::proxy::refused(
                format,
                "this answer cannot be checked by your organization's AI policy",
            )
        } else {
            resp
        };
    }
    let (mut parts, body) = resp.into_parts();
    if check == ResponseCheck::Monitor {
        return Response::from_parts(parts, tapped(body, engine, conn, format));
    }
    let bytes = match collect(body).await {
        Ok(b) => b,
        Err(Unread::TooLarge) => {
            return crate::proxy::refused(
                format,
                "this answer is too large to be checked by your organization's AI policy",
            );
        }
        Err(Unread::Broken(e)) => {
            tracing::info!(app = %conn.app, error = %e, "answer not readable");
            return crate::proxy::refused(format, "the answer could not be read; try again");
        }
    };
    if let Err(why) = verdict(&engine, &conn, format, &bytes).await {
        return crate::proxy::refused(format, &why);
    }
    parts.headers.remove(header::TRANSFER_ENCODING);
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
    Response::from_parts(parts, full(bytes))
}

// Plain functions: inline in an `async fn`, these keep its future from being
// provably `Send` (as `proxy::boxed_body`).
fn full(b: Bytes) -> Body {
    Full::new(b).map_err(|e| match e {}).boxed()
}

enum Unread {
    TooLarge,
    Broken(String),
}

type Collected = Pin<Box<dyn std::future::Future<Output = Result<Bytes, Unread>> + Send>>;

fn collect(mut body: Body) -> Collected {
    Box::pin(async move {
        let mut out = Vec::new();
        while let Some(f) = body.frame().await {
            let f = f.map_err(|e| Unread::Broken(e.to_string()))?;
            if let Some(d) = f.data_ref() {
                if out.len() + d.len() > MAX_ANSWER {
                    return Err(Unread::TooLarge);
                }
                out.extend_from_slice(d);
            }
        }
        Ok(Bytes::from(out))
    })
}

fn tapped(body: Body, engine: Arc<Engine>, conn: Arc<Conn>, format: Inspect) -> Body {
    Tap {
        inner: body,
        buf: Vec::new(),
        on_end: Some(Box::new(move |buf: Vec<u8>| {
            tokio::spawn(async move {
                let _ = verdict(&engine, &conn, format, &buf).await;
            });
        })),
    }
    .boxed()
}

/// The output rules on an answer: Err with the reason to show when it must
/// not reach the app. A redaction cannot be put into the vendor's stream, so
/// the answer is withheld instead.
async fn verdict(engine: &Engine, conn: &Conn, format: Inspect, body: &[u8]) -> Result<(), String> {
    let content = text(format, body);
    if content.is_empty() {
        return Ok(());
    }
    let ask = ogr_edge_proto::PromptInspect {
        app: conn.app.clone(),
        host: conn.host.clone(),
        format,
        content,
        output: true,
    };
    let v = match engine.control.inspect_prompt(&ask).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "cannot check an answer");
            let open = engine.policy().config.settings.fail_mode == ogr_edge_proto::FailMode::Open;
            return if open {
                Ok(())
            } else {
                Err("the OpenGuardrails gateway is unreachable".into())
            };
        }
    };
    let blocked = !v.allow || v.replace.is_some();
    tracing::info!(app = %conn.app, host = %conn.host, allow = !blocked, "answer checked");
    if !blocked {
        return Ok(());
    }
    Err(if v.reason.is_empty() {
        "this answer was withheld by your organization's AI policy".into()
    } else {
        format!(
            "this answer was withheld by your organization's AI policy: {}",
            v.reason
        )
    })
}

/// A body passed on as it comes, with a copy kept for a check at its end.
struct Tap {
    inner: Body,
    buf: Vec<u8>,
    on_end: Option<Box<dyn FnOnce(Vec<u8>) + Send + Sync>>,
}

impl hyper::body::Body for Tap {
    type Data = Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let me = &mut *self;
        let r = Pin::new(&mut me.inner).poll_frame(cx);
        match &r {
            Poll::Ready(Some(Ok(f))) => {
                if let Some(d) = f.data_ref()
                    && me.buf.len() + d.len() <= MAX_ANSWER
                {
                    me.buf.extend_from_slice(d);
                }
            }
            Poll::Ready(None) => {
                if let Some(f) = me.on_end.take() {
                    f(std::mem::take(&mut me.buf));
                }
            }
            _ => {}
        }
        r
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
}

/// The answer's text from a whole response body.
pub fn text(format: Inspect, body: &[u8]) -> String {
    let mut r = Reader::new(format);
    for data in events(body) {
        r.event(data);
    }
    r.finish()
}

/// The `data:` payloads of an event stream, or the whole body when it is
/// not one (a plain JSON answer).
fn events(body: &[u8]) -> Vec<&str> {
    let s = std::str::from_utf8(body).unwrap_or("");
    let mut out = Vec::new();
    let mut sse = false;
    for line in s.lines() {
        if let Some(d) = line.strip_prefix("data:") {
            sse = true;
            out.push(d.trim_start());
        } else if line.starts_with("event:") {
            sse = true;
        }
    }
    if !sse && !s.trim().is_empty() {
        out.push(s.trim());
    }
    out
}

struct Reader {
    format: Inspect,
    /// ChatGPT: the current message is the assistant's.
    assistant: bool,
    /// ChatGPT delta encoding: the path and operation a bare `{"v": …}` uses.
    path: String,
    op: String,
    /// Text parts of the current assistant message, by index.
    parts: Vec<String>,
    /// Earlier assistant messages of this response.
    done: Vec<String>,
    /// Without the delta encoding: the id of the message being sent.
    whole_id: Option<String>,
}

impl Reader {
    fn new(format: Inspect) -> Self {
        Self {
            format,
            assistant: false,
            path: String::new(),
            op: String::new(),
            parts: Vec::new(),
            done: Vec::new(),
            whole_id: None,
        }
    }

    fn event(&mut self, data: &str) {
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            return;
        };
        match self.format {
            Inspect::Chatgpt => self.chatgpt(&v),
            Inspect::Claude => self.claude(&v),
            _ => {}
        }
    }

    fn claude(&mut self, v: &Value) {
        let t = match v["type"].as_str() {
            Some("content_block_delta") if v["delta"]["type"] == "text_delta" => {
                v["delta"]["text"].as_str()
            }
            Some("completion") => v["completion"].as_str(),
            _ => None,
        };
        if let Some(t) = t {
            // Every text in a claude.ai answer is the assistant's.
            self.assistant = true;
            match self.parts.first_mut() {
                Some(p) => p.push_str(t),
                None => self.parts.push(t.to_string()),
            }
        }
    }

    /// A new message: the text so far belongs to the previous one.
    fn start(&mut self, message: &Value) {
        self.close();
        self.assistant = message["author"]["role"] == "assistant";
        if self.assistant {
            self.parts = message["content"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| p.as_str().unwrap_or("").to_string())
                .collect();
        }
    }

    fn close(&mut self) {
        let t = std::mem::take(&mut self.parts).concat();
        if self.assistant && !t.is_empty() {
            self.done.push(t);
        }
        self.assistant = false;
    }

    fn chatgpt(&mut self, v: &Value) {
        if !v.is_object() {
            return;
        }
        let op = v["o"].as_str();
        let path = v["p"].as_str();
        match (op, path) {
            // The message itself, added whole.
            (Some("add"), Some("") | None) => {
                (self.op, self.path) = ("add".into(), String::new());
                if v["v"]["message"].is_object() {
                    self.start(&v["v"]["message"]);
                }
            }
            (Some("patch"), _) => {
                for p in v["v"].as_array().into_iter().flatten() {
                    self.op_at(
                        p["o"].as_str().unwrap_or(""),
                        p["p"].as_str().unwrap_or(""),
                        &p["v"],
                    );
                }
            }
            (Some(o), Some(p)) => self.op_at(o, p, &v["v"]),
            // The operation and path of the event before.
            (None, None) if v.as_object().is_some_and(|m| m.len() <= 2) && v.get("v").is_some() => {
                let (o, p) = (self.op.clone(), self.path.clone());
                self.apply(&o, &p, &v["v"]);
            }
            (None, p) => {
                // Without the delta encoding: the whole message so far.
                if v["message"].is_object() {
                    self.whole(&v["message"]);
                } else if let Some(p) = p {
                    // A path with the previous operation.
                    let o = self.op.clone();
                    self.op_at(&o, p, &v["v"]);
                }
            }
            _ => {}
        }
    }

    fn op_at(&mut self, op: &str, path: &str, v: &Value) {
        self.op = op.to_string();
        self.path = path.to_string();
        self.apply(op, path, v);
    }

    fn apply(&mut self, op: &str, path: &str, v: &Value) {
        if path.is_empty() && op == "add" && v["message"].is_object() {
            self.start(&v["message"]);
            return;
        }
        if !self.assistant {
            return;
        }
        let Some(i) = path
            .strip_prefix("/message/content/parts/")
            .and_then(|i| i.parse::<usize>().ok())
            .filter(|i| *i < 64)
        else {
            return;
        };
        let Some(t) = v.as_str() else { return };
        if self.parts.len() <= i {
            self.parts.resize(i + 1, String::new());
        }
        match op {
            "append" => self.parts[i].push_str(t),
            "replace" | "add" => self.parts[i] = t.to_string(),
            _ => {}
        }
    }

    /// An event with the whole message so far (no delta encoding).
    fn whole(&mut self, m: &Value) {
        let id = m["id"].as_str().map(String::from);
        if id.is_none() || id != self.whole_id {
            self.close();
            self.whole_id = id;
        }
        self.assistant = m["author"]["role"] == "assistant";
        if self.assistant {
            self.parts = m["content"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p.as_str().map(String::from))
                .collect();
        }
    }

    fn finish(mut self) -> String {
        self.close();
        self.done.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chatgpt_delta_encoding() {
        let body = concat!(
            "event: delta_encoding\ndata: \"v1\"\n\n",
            // The user's message and a tool's are not the answer.
            "event: delta\ndata: {\"p\": \"\", \"o\": \"add\", \"v\": {\"message\": {\"author\": {\"role\": \"tool\"}, \"content\": {\"content_type\": \"text\", \"parts\": [\"search results\"]}}}, \"c\": 0}\n\n",
            "event: delta\ndata: {\"p\": \"\", \"o\": \"add\", \"v\": {\"message\": {\"id\": \"m1\", \"author\": {\"role\": \"assistant\"}, \"content\": {\"content_type\": \"text\", \"parts\": [\"\"]}, \"status\": \"in_progress\"}, \"conversation_id\": \"c\"}, \"c\": 1}\n\n",
            "event: delta\ndata: {\"p\": \"/message/content/parts/0\", \"o\": \"append\", \"v\": \"Hel\"}\n\n",
            "event: delta\ndata: {\"v\": \"lo, \"}\n\n",
            "event: delta\ndata: {\"v\": \"mail me at \"}\n\n",
            "event: delta\ndata: {\"p\": \"\", \"o\": \"patch\", \"v\": [{\"p\": \"/message/content/parts/0\", \"o\": \"append\", \"v\": \"a@b.co\"}, {\"p\": \"/message/status\", \"o\": \"replace\", \"v\": \"finished_successfully\"}]}\n\n",
            "data: {\"type\": \"message_stream_complete\", \"conversation_id\": \"c\"}\n\n",
            "data: [DONE]\n\n",
        );
        assert_eq!(
            text(Inspect::Chatgpt, body.as_bytes()),
            "Hello, mail me at a@b.co"
        );
    }

    #[test]
    fn chatgpt_whole_messages() {
        let ev = |t: &str| {
            format!(
                "data: {}\n\n",
                serde_json::json!({"message": {"id": "m1", "author": {"role": "assistant"}, "content": {"parts": [t]}}})
            )
        };
        let body = [
            ev("Hel"),
            ev("Hello"),
            ev("Hello there"),
            "data: [DONE]\n\n".into(),
        ]
        .concat();
        assert_eq!(text(Inspect::Chatgpt, body.as_bytes()), "Hello there");
    }

    #[test]
    fn claude_events() {
        let body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
        );
        assert_eq!(text(Inspect::Claude, body.as_bytes()), "Hello");
        let old = "event: completion\ndata: {\"type\":\"completion\",\"completion\":\"Hi\"}\n\nevent: completion\ndata: {\"type\":\"completion\",\"completion\":\" you\"}\n\n";
        assert_eq!(text(Inspect::Claude, old.as_bytes()), "Hi you");
    }
}
