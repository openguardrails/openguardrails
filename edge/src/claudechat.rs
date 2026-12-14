//! Claude Desktop Chat through the gateway (Bifrost Edge v0.9.3). The Chat
//! tab is claude.ai's web app: a turn is `POST …/chat_conversations/{id}/
//! completion` (or `retry_completion`) carrying only the new prompt and its
//! parent message, and Anthropic keeps the conversation. When the chosen
//! model is one the gateway allows, Edge answers the turn itself from the
//! gateway's Anthropic route, so Anthropic never sees the prompt, and keeps
//! the conversation in memory (1 hour idle, 16 MiB, 64 conversations) to send
//! the history with each follow-up. The conversation view, its title and the
//! sidebar name are patched from that memory; renaming and deleting still go
//! to Anthropic. After Edge restarts the history is gone, so a follow-up asks
//! for a new chat.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Uri, Version};
use ogr_edge_proto::{AllowedModels, Inspect};
use serde_json::{Value, json};

use crate::engine::Engine;
use crate::net::Body;
use crate::proxy::{self, Conn};

pub const APP: &str = "claude-desktop";
const IDLE: Duration = Duration::from_secs(3600);
const MAX_BYTES: usize = 16 << 20;
const MAX_SESSIONS: usize = 64;
/// Largest uploaded file read for a turn.
const MAX_FILE: usize = 10 << 20;
const MAX_TOKENS: u32 = 8192;
/// claude.ai's parent for a conversation's first message.
const ROOT: &str = "00000000-0000-4000-8000-000000000000";

pub const RESTARTED: &str = "OpenGuardrails Edge no longer has this chat's history (it restarted or the chat was idle for over an hour). Start a new chat.";
const TOO_LONG: &str = "This chat is too long for OpenGuardrails Edge to keep. Start a new chat.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Completion,
    Retry,
    Title,
    Conversation,
    List,
}

/// `(org, conversation, kind)` for the claude.ai paths Edge takes part in.
pub fn route(path: &str) -> Option<(String, String, Kind)> {
    let s: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match s.as_slice() {
        ["", "api", "organizations", org, list] if list.starts_with("chat_conversations") => {
            Some(((*org).into(), String::new(), Kind::List))
        }
        ["", "api", "organizations", org, "chat_conversations", c] => {
            Some(((*org).into(), (*c).into(), Kind::Conversation))
        }
        [
            "",
            "api",
            "organizations",
            org,
            "chat_conversations",
            c,
            last,
        ] => {
            let k = match *last {
                "completion" => Kind::Completion,
                "retry_completion" => Kind::Retry,
                "title" => Kind::Title,
                _ => return None,
            };
            Some(((*org).into(), (*c).into(), k))
        }
        _ => None,
    }
}

/// The gateway model for claude.ai's model name: an allowed Anthropic model
/// with that name, with or without the date suffix.
pub fn gateway_model(list: &AllowedModels, model: &str) -> Option<String> {
    let dated = |long: &str, short: &str| {
        long.strip_prefix(short)
            .and_then(|r| r.strip_prefix('-'))
            .is_some_and(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
    };
    let hit = |name: &str| name == model || dated(model, name) || dated(name, model);
    let m = list
        .models
        .iter()
        .filter(|m| m.provider == "anthropic")
        .find(|m| m.name() == model)
        .or_else(|| {
            list.models
                .iter()
                .filter(|m| m.provider == "anthropic")
                .find(|m| hit(m.name()))
        })?;
    Some(m.name().to_string())
}

#[derive(Debug, Clone)]
pub struct Msg {
    pub uuid: String,
    pub parent: String,
    pub human: bool,
    /// What the conversation view shows.
    pub text: String,
    /// The turn as the model gets it (Anthropic content blocks).
    pub blocks: Vec<Value>,
    pub attachments: Vec<Value>,
    pub created: String,
    pub stop_reason: Option<String>,
}

impl Msg {
    fn size(&self) -> usize {
        self.text.len()
            + self
                .blocks
                .iter()
                .map(|b| b.to_string().len())
                .sum::<usize>()
            + self
                .attachments
                .iter()
                .map(|a| a.to_string().len())
                .sum::<usize>()
            + 200
    }

    fn view(&self, index: usize) -> Value {
        let mut v = json!({
            "uuid": self.uuid,
            "text": self.text,
            "content": [{
                "type": "text",
                "text": self.text,
                "start_timestamp": self.created,
                "stop_timestamp": self.created,
                "citations": [],
            }],
            "sender": if self.human { "human" } else { "assistant" },
            "index": index,
            "created_at": self.created,
            "updated_at": self.created,
            "truncated": false,
            "attachments": self.attachments,
            "files": [],
            "files_v2": [],
            "sync_sources": [],
            "parent_message_uuid": self.parent,
        });
        if !self.human {
            v["stop_reason"] = json!(self.stop_reason);
        }
        v
    }
}

#[derive(Debug)]
pub struct Session {
    pub msgs: Vec<Msg>,
    pub leaf: String,
    pub name: Option<String>,
    pub model: String,
    bytes: usize,
    touched: Instant,
}

impl Session {
    fn new(model: String) -> Self {
        Self {
            msgs: Vec::new(),
            leaf: ROOT.into(),
            name: None,
            model,
            bytes: 0,
            touched: Instant::now(),
        }
    }

    fn get(&self, uuid: &str) -> Option<&Msg> {
        self.msgs.iter().find(|m| m.uuid == uuid)
    }

    /// The messages from the first to `uuid`, in order.
    pub fn chain(&self, uuid: &str) -> Vec<&Msg> {
        let mut out = Vec::new();
        let mut at = uuid;
        while let Some(m) = self.get(at) {
            if out.len() > self.msgs.len() {
                break;
            }
            out.push(m);
            at = &m.parent;
        }
        out.reverse();
        out
    }

    fn push(&mut self, m: Msg) {
        self.bytes += m.size();
        self.leaf = m.uuid.clone();
        self.msgs.push(m);
    }

    /// The finished reply to a human message, if there is one.
    fn reply_to(&self, human: &str) -> Option<&Msg> {
        self.msgs
            .iter()
            .rev()
            .find(|m| !m.human && m.parent == human && m.stop_reason.is_some())
    }

    /// The conversation as claude.ai returns it, with this session's turns.
    pub fn patch_view(&self, v: &mut Value) {
        let Some(o) = v.as_object_mut() else { return };
        let msgs: Vec<Value> = self
            .msgs
            .iter()
            .enumerate()
            .map(|(i, m)| m.view(i))
            .collect();
        o.insert("chat_messages".into(), Value::Array(msgs));
        o.insert("current_leaf_message_uuid".into(), json!(self.leaf));
        self.patch_name(o);
    }

    fn patch_name(&self, o: &mut serde_json::Map<String, Value>) {
        let empty = o
            .get("name")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
        if empty && let Some(n) = &self.name {
            o.insert("name".into(), json!(n));
        }
    }
}

/// The conversations Edge answers for, in memory only.
#[derive(Default)]
pub struct Chats(Mutex<HashMap<String, Session>>);

impl Chats {
    pub fn with<R>(&self, conv: &str, f: impl FnOnce(&mut Session) -> R) -> Option<R> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let s = g.get_mut(conv)?;
        if s.touched.elapsed() > IDLE {
            g.remove(conv);
            return None;
        }
        s.touched = Instant::now();
        Some(f(s))
    }

    pub fn has(&self, conv: &str) -> bool {
        self.with(conv, |_| ()).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    fn start(&self, conv: &str, model: String) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|_, s| s.touched.elapsed() <= IDLE);
        while g.len() >= MAX_SESSIONS {
            let Some(old) = g
                .iter()
                .min_by_key(|(_, s)| s.touched)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            g.remove(&old);
        }
        g.insert(conv.into(), Session::new(model));
    }

    pub fn forget(&self, conv: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(conv);
    }

    /// Names for the sidebar: rows Anthropic has no name for.
    pub fn patch_list(&self, v: &mut Value) {
        let rows = match v {
            Value::Array(a) => a,
            Value::Object(o) => match o.get_mut("data") {
                Some(Value::Array(a)) => a,
                _ => return,
            },
            _ => return,
        };
        for r in rows {
            let Some(o) = r.as_object_mut() else { continue };
            let Some(id) = o.get("uuid").and_then(Value::as_str).map(String::from) else {
                continue;
            };
            self.with(&id, |s| s.patch_name(o));
        }
    }
}

fn now() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let base = crate::models::rfc3339(d.as_secs());
    format!("{}.{:06}Z", base.trim_end_matches('Z'), d.subsec_micros())
}

fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A short title from the first prompt, without asking any model.
pub fn title_of(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out = String::new();
    for w in line.split_whitespace() {
        if out.chars().count() + w.chars().count() + 1 > 48 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    if out.is_empty() {
        out = line.chars().take(48).collect();
    }
    if out.is_empty() {
        "New chat".into()
    } else {
        out
    }
}

/// The human turn's content blocks: pasted text and documents first, then
/// uploaded files, then the prompt.
pub fn human_blocks(body: &Value, files: Vec<Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for a in body["attachments"].as_array().into_iter().flatten() {
        let Some(text) = a["extracted_content"].as_str() else {
            continue;
        };
        let name = a["file_name"].as_str().unwrap_or("");
        out.push(json!({"type": "text", "text": if name.is_empty() {
            format!("<document>\n{text}\n</document>")
        } else {
            format!("<document>\n<source>{name}</source>\n<document_content>\n{text}\n</document_content>\n</document>")
        }}));
    }
    out.extend(files);
    let prompt = body["prompt"].as_str().unwrap_or("");
    if !prompt.is_empty() || out.is_empty() {
        out.push(json!({"type": "text", "text": prompt}));
    }
    out
}

/// The chosen style's instructions, unless it is the default one.
fn style(body: &Value) -> Option<String> {
    let s = body["personalized_styles"].as_array()?.first()?;
    if s["isDefault"] == true || s["type"] == "default" {
        return None;
    }
    s["prompt"]
        .as_str()
        .filter(|p| !p.is_empty())
        .map(String::from)
}

/// The Anthropic request for a turn: the history, then the new human turn.
pub fn anthropic_request(model: &str, history: &[&Msg], body: &Value) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for m in history {
        let role = if m.human { "user" } else { "assistant" };
        if m.blocks.is_empty() {
            continue;
        }
        // Two turns in a row from one side (a reply that was cut off before
        // any text) are merged: the API wants them alternating.
        match messages.last_mut() {
            Some(last) if last["role"] == role => {
                if let Some(c) = last["content"].as_array_mut() {
                    c.extend(m.blocks.iter().cloned());
                }
            }
            _ => messages.push(json!({"role": role, "content": m.blocks})),
        }
    }
    let mut req = json!({
        "model": model,
        "max_tokens": MAX_TOKENS,
        "stream": true,
        "messages": messages,
    });
    if let Some(s) = style(body) {
        req["system"] = json!(s);
    }
    req
}

/// The rendering the app asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Render {
    /// Anthropic's message events (`rendering_mode: messages`).
    Messages,
    /// The older `completion` events.
    Legacy,
}

/// Turns the gateway's Anthropic stream into claude.ai's, and keeps the text.
pub struct Relay {
    buf: Vec<u8>,
    render: Render,
    human: String,
    assistant: String,
    model: String,
    pub text: String,
    pub stop_reason: Option<String>,
    pub done: bool,
}

impl Relay {
    pub fn new(render: Render, human: String, assistant: String, model: String) -> Self {
        Self {
            buf: Vec::new(),
            render,
            human,
            assistant,
            model,
            text: String::new(),
            stop_reason: None,
            done: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((end, sep)) = event_end(&self.buf) {
            let ev: Vec<u8> = self.buf.drain(..end + sep).collect();
            self.event(&String::from_utf8_lossy(&ev[..end]), &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let rest = std::mem::take(&mut self.buf);
        let mut out = Vec::new();
        if !rest.iter().all(u8::is_ascii_whitespace) {
            self.event(&String::from_utf8_lossy(&rest), &mut out);
        }
        out
    }

    fn emit(out: &mut Vec<u8>, name: &str, data: &Value) {
        out.extend_from_slice(format!("event: {name}\ndata: {data}\n\n").as_bytes());
    }

    fn event(&mut self, raw: &str, out: &mut Vec<u8>) {
        let data: String = raw
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        let Ok(mut v) = serde_json::from_str::<Value>(&data) else {
            return;
        };
        let kind = v["type"].as_str().unwrap_or("").to_string();
        match kind.as_str() {
            "content_block_delta" if v["delta"]["type"] == "text_delta" => {
                if let Some(t) = v["delta"]["text"].as_str() {
                    self.text.push_str(t);
                    if self.render == Render::Legacy {
                        let c = self.completion(t, None);
                        Self::emit(out, "completion", &c);
                    }
                }
            }
            "message_delta" => {
                self.stop_reason = v["delta"]["stop_reason"].as_str().map(String::from);
                if self.render == Render::Legacy {
                    let c = self.completion("", self.stop_reason.clone());
                    Self::emit(out, "completion", &c);
                }
            }
            "message_stop" => self.done = true,
            _ => {}
        }
        if self.render == Render::Legacy {
            if kind == "error" {
                Self::emit(out, "error", &v);
            }
            return;
        }
        match kind.as_str() {
            "message_start" => {
                v = json!({"type": "message_start", "message": {
                    "id": format!("chatcompl_{}", uuid::Uuid::new_v4().simple()),
                    "type": "message",
                    "role": "assistant",
                    "model": "",
                    "parent_uuid": self.human,
                    "uuid": self.assistant,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                }});
            }
            "content_block_start" => {
                if let Some(b) = v["content_block"].as_object_mut() {
                    b.insert("start_timestamp".into(), json!(now()));
                    b.insert("stop_timestamp".into(), Value::Null);
                    if b.get("type").and_then(Value::as_str) == Some("text") {
                        b.entry("citations").or_insert(json!([]));
                    }
                }
            }
            "content_block_stop" => {
                v["stop_timestamp"] = json!(now());
            }
            "message_delta" => {
                v = json!({"type": "message_delta", "delta": {
                    "stop_reason": v["delta"]["stop_reason"],
                    "stop_sequence": v["delta"]["stop_sequence"],
                }});
            }
            "message_stop" => {
                Self::emit(
                    out,
                    "message_limit",
                    &json!({"type": "message_limit", "message_limit": {"type": "within_limit"}}),
                );
            }
            _ => {}
        }
        Self::emit(out, &kind, &v);
    }

    fn completion(&self, text: &str, stop: Option<String>) -> Value {
        json!({
            "type": "completion",
            "id": format!("chatcompl_{}", self.assistant.replace('-', "")),
            "completion": text,
            "stop_reason": stop,
            "model": self.model,
            "stop": null,
            "log_id": self.assistant,
            "messageLimit": {"type": "within_limit"},
        })
    }
}

fn event_end(b: &[u8]) -> Option<(usize, usize)> {
    let lf = b.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2));
    let crlf = b.windows(4).position(|w| w == b"\r\n\r\n").map(|i| (i, 4));
    match (lf, crlf) {
        (Some(a), Some(c)) => Some(if a.0 < c.0 { a } else { c }),
        (a, c) => a.or(c),
    }
}

/// A stored reply, sent again as a stream (a resend of the same turn).
pub fn replay(render: Render, human: &str, reply: &Msg) -> Vec<u8> {
    let mut r = Relay::new(render, human.to_string(), reply.uuid.clone(), String::new());
    let ev = |n: &str, d: Value| format!("event: {n}\ndata: {d}\n\n");
    let mut s = String::new();
    s.push_str(&ev(
        "message_start",
        json!({"type": "message_start", "message": {}}),
    ));
    s.push_str(&ev(
        "content_block_start",
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ));
    s.push_str(&ev(
        "content_block_delta",
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": reply.text}}),
    ));
    s.push_str(&ev(
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 0}),
    ));
    s.push_str(&ev(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": reply.stop_reason}}),
    ));
    s.push_str(&ev("message_stop", json!({"type": "message_stop"})));
    r.push(s.as_bytes())
}

/// A body fed from a channel.
struct Channel(tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>);

impl hyper::body::Body for Channel {
    type Data = Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|o| o.map(|r| r.map(Frame::data).map_err(Into::into)))
    }
}

fn full(b: Bytes) -> Body {
    Full::new(b).map_err(|e| match e {}).boxed()
}

fn refuse(msg: &str) -> Response<Body> {
    proxy::refused(Inspect::Claude, msg)
}

/// A claude.ai request from Claude Desktop, in gateway mode.
pub fn handle(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    req: Request<Incoming>,
) -> Pin<Box<dyn std::future::Future<Output = Response<Body>> + Send>> {
    Box::pin(serve(engine, conn, req))
}

async fn serve(engine: Arc<Engine>, conn: Arc<Conn>, req: Request<Incoming>) -> Response<Body> {
    let Some((org, conv, kind)) = route(req.uri().path()) else {
        return pass(engine, conn, req).await;
    };
    let post = req.method() == Method::POST;
    match kind {
        Kind::Completion | Kind::Retry if post => turn(engine, conn, req, org, conv, kind).await,
        Kind::Title if post && engine.chats.has(&conv) => {
            let (_, body) = req.into_parts();
            let bytes = body
                .collect()
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let v: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let first = engine
                .chats
                .with(&conv, |s| {
                    s.msgs.iter().find(|m| m.human).map(|m| m.text.clone())
                })
                .flatten();
            let t = title_of(
                first
                    .as_deref()
                    .or_else(|| v["message_content"].as_str())
                    .unwrap_or(""),
            );
            engine.chats.with(&conv, |s| s.name = Some(t.clone()));
            proxy::json_response(StatusCode::OK, Bytes::from(json!({"title": t}).to_string()))
        }
        Kind::Conversation if engine.chats.has(&conv) => {
            match *req.method() {
                Method::DELETE => {
                    engine.chats.forget(&conv);
                    pass(engine, conn, req).await
                }
                Method::GET => {
                    patched(engine, conn, req, move |e, v| {
                        e.chats.with(&conv, |s| s.patch_view(v));
                    })
                    .await
                }
                Method::PUT | Method::PATCH | Method::POST => {
                    // A rename: Anthropic keeps the name; the view uses it too.
                    let (parts, body) = req.into_parts();
                    let bytes = body
                        .collect()
                        .await
                        .map(|c| c.to_bytes())
                        .unwrap_or_default();
                    if let Some(n) = serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|v| v["name"].as_str().map(String::from))
                    {
                        engine.chats.with(&conv, |s| s.name = Some(n));
                    }
                    proxy::vendor(engine, conn, Request::from_parts(parts, full(bytes)), false)
                        .await
                }
                _ => pass(engine, conn, req).await,
            }
        }
        Kind::List if req.method() == Method::GET && !engine.chats.is_empty() => {
            let _ = org;
            patched(engine, conn, req, |e, v| e.chats.patch_list(v)).await
        }
        // The prompt in any other claude.ai request (a turn on Anthropic's
        // own models) is checked as before.
        Kind::Completion | Kind::Retry | Kind::Title if post => {
            let (parts, body) = req.into_parts();
            match proxy::read_body(&conn, body, Inspect::Claude).await {
                Ok(b) => proxy::checked_bytes(engine, conn, parts, b, Inspect::Claude).await,
                Err(r) => *r,
            }
        }
        _ => pass(engine, conn, req).await,
    }
}

async fn pass(engine: Arc<Engine>, conn: Arc<Conn>, req: Request<Incoming>) -> Response<Body> {
    proxy::vendor(engine, conn, proxy::boxed(req), false).await
}

/// Anthropic's JSON answer, changed by `f`.
async fn patched(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    mut req: Request<Incoming>,
    f: impl FnOnce(&Engine, &mut Value) + Send,
) -> Response<Body> {
    req.headers_mut().remove(header::ACCEPT_ENCODING);
    let resp = proxy::vendor(engine.clone(), conn, proxy::boxed(req), false).await;
    let (mut parts, body) = resp.into_parts();
    let Ok(c) = body.collect().await else {
        return proxy::answer(StatusCode::BAD_GATEWAY, "upstream answer was cut off");
    };
    let bytes = c.to_bytes();
    let plain = parts
        .headers
        .get(header::CONTENT_ENCODING)
        .is_none_or(|v| v.as_bytes() == b"identity");
    let out = match serde_json::from_slice::<Value>(&bytes) {
        Ok(mut v) if parts.status.is_success() && plain => {
            f(&engine, &mut v);
            Bytes::from(v.to_string())
        }
        _ => bytes,
    };
    parts.headers.remove(header::TRANSFER_ENCODING);
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
    Response::from_parts(parts, full(out))
}

/// The uploaded files of a turn as content blocks, read from claude.ai with
/// the user's own session.
async fn files(
    engine: &Arc<Engine>,
    conn: &Arc<Conn>,
    parts: &hyper::http::request::Parts,
    org: &str,
    body: &Value,
) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for f in body["files"].as_array().into_iter().flatten() {
        let Some(id) = f.as_str().or_else(|| f["file_uuid"].as_str()) else {
            continue;
        };
        let path = format!("/api/organizations/{org}/files/{id}/contents");
        let Ok(uri) = path.parse::<Uri>() else {
            return Err("an attached file could not be read".into());
        };
        let mut req = Request::new(full(Bytes::new()));
        *req.uri_mut() = uri;
        *req.headers_mut() = parts.headers.clone();
        for h in [
            header::CONTENT_TYPE,
            header::CONTENT_LENGTH,
            header::ACCEPT_ENCODING,
            header::CONTENT_ENCODING,
        ] {
            req.headers_mut().remove(h);
        }
        let resp = proxy::vendor(engine.clone(), conn.clone(), req, false).await;
        let ok = resp.status().is_success();
        let mime = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        // Read whole (`Limited` here would keep this future from being
        // provably `Send`); claude.ai caps uploads well below this.
        let data = match resp.into_body().collect().await {
            Ok(c) if ok => c.to_bytes(),
            _ => return Err("an attached file could not be read".into()),
        };
        if data.len() > MAX_FILE {
            return Err("an attached file is too large for your organization's gateway".into());
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
        out.push(match mime.as_str() {
            "image/png" | "image/jpeg" | "image/gif" | "image/webp" => json!({
                "type": "image", "source": {"type": "base64", "media_type": mime, "data": b64},
            }),
            "application/pdf" => json!({
                "type": "document", "source": {"type": "base64", "media_type": mime, "data": b64},
            }),
            m if m.starts_with("text/") || m == "application/json" => json!({
                "type": "text", "text": String::from_utf8_lossy(&data),
            }),
            _ => {
                return Err(
                    "this kind of file cannot be sent through your organization's gateway".into(),
                );
            }
        });
    }
    Ok(out)
}

async fn turn(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    req: Request<Incoming>,
    org: String,
    conv: String,
    kind: Kind,
) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let bytes = match proxy::read_body(&conn, body, Inspect::Claude).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return proxy::checked_bytes(engine, conn, parts, bytes, Inspect::Claude).await;
    };
    let known = engine.chats.with(&conv, |s| s.model.clone());
    let named = v["model"].as_str().map(String::from);
    let model = engine.models.get().and_then(|list| {
        named
            .as_deref()
            .and_then(|n| gateway_model(&list, n))
            .or_else(|| named.is_none().then(|| known.clone()).flatten())
    });
    let Some(model) = model else {
        if known.is_some() {
            // History lives here; Anthropic has none of it.
            return refuse(
                "This chat runs through your organization's gateway; pick one of its models, or start a new chat.",
            );
        }
        return proxy::checked_bytes(engine, conn, parts, bytes, Inspect::Claude).await;
    };
    let parent = v["parent_message_uuid"].as_str().map(String::from);
    let first = parent.as_deref().is_none_or(|p| p == ROOT);
    if known.is_none() {
        if !first || kind == Kind::Retry {
            return refuse(RESTARTED);
        }
        engine.chats.start(&conv, model.clone());
    }
    let render = if v["rendering_mode"] == "messages" {
        Render::Messages
    } else {
        Render::Legacy
    };
    let ids = &v["turn_message_uuids"];
    let assistant = ids["assistant_message_uuid"]
        .as_str()
        .map_or_else(new_uuid, String::from);

    // The human message the reply answers, and the history before it.
    let plan = engine.chats.with(&conv, |s| {
        s.model = model.clone();
        if kind == Kind::Retry {
            let at = parent.clone().unwrap_or_else(|| s.leaf.clone());
            let human = match s.get(&at) {
                Some(m) if m.human => m.uuid.clone(),
                Some(m) => m.parent.clone(),
                None => return Err(RESTARTED),
            };
            return Ok((human, None));
        }
        let human = ids["human_message_uuid"]
            .as_str()
            .map_or_else(new_uuid, String::from);
        if let Some(r) = s.reply_to(&human) {
            return Ok((human, Some(r.clone())));
        }
        if s.bytes > MAX_BYTES {
            return Err(TOO_LONG);
        }
        let parent = match parent.as_deref() {
            Some(p) if p == ROOT || s.get(p).is_some() => p.to_string(),
            Some(_) => return Err(RESTARTED),
            // A follow-up without its parent continues the current turn.
            None => s.leaf.clone(),
        };
        if s.get(&human).is_none() {
            // Placeholder; the content is filled in below.
            s.push(Msg {
                uuid: human.clone(),
                parent,
                human: true,
                text: String::new(),
                blocks: Vec::new(),
                attachments: Vec::new(),
                created: now(),
                stop_reason: None,
            });
        }
        Ok((human, None))
    });
    let (human, replayed) = match plan {
        Some(Ok(p)) => p,
        Some(Err(m)) => return refuse(m),
        None => return refuse(RESTARTED),
    };
    if let Some(reply) = replayed {
        tracing::info!(app = %conn.app, %conv, "resent turn answered from memory");
        return stream_response(Bytes::from(replay(render, &human, &reply)));
    }
    if kind == Kind::Completion {
        let file_blocks = match files(&engine, &conn, &parts, &org, &v).await {
            Ok(b) => b,
            Err(m) => {
                engine.chats.with(&conv, |s| drop_msg(s, &human));
                return refuse(&m);
            }
        };
        let blocks = human_blocks(&v, file_blocks);
        let text = v["prompt"].as_str().unwrap_or("").to_string();
        let attachments = v["attachments"].as_array().cloned().unwrap_or_default();
        engine.chats.with(&conv, |s| {
            if let Some(m) = s.msgs.iter_mut().find(|m| m.uuid == human) {
                s.bytes += text.len() + blocks.iter().map(|b| b.to_string().len()).sum::<usize>();
                m.text = text;
                m.blocks = blocks;
                m.attachments = attachments;
            }
        });
    }
    let Some(request) = engine.chats.with(&conv, |s| {
        let history = s.chain(&human);
        anthropic_request(&model, &history, &v)
    }) else {
        return refuse(RESTARTED);
    };
    let ua = parts.headers.get(header::USER_AGENT).cloned();
    let request = Bytes::from(request.to_string());
    let resp = match send(engine.clone(), conn.clone(), ua, request).await {
        Ok(r) => r,
        Err(r) => {
            if kind == Kind::Completion {
                engine.chats.with(&conv, |s| drop_msg(s, &human));
            }
            return *r;
        }
    };
    tracing::info!(app = %conn.app, %conv, %model, "chat turn served by the gateway");
    let (mut rp, mut upstream) = resp.into_parts();
    rp.version = Version::HTTP_11;
    rp.extensions.clear();
    proxy::strip_hop(&mut rp.headers);
    rp.headers.remove(header::CONTENT_LENGTH);
    rp.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let created = now();
    tokio::spawn(async move {
        let mut relay = Relay::new(render, human.clone(), assistant.clone(), model);
        let mut gone = false;
        loop {
            match upstream.frame().await {
                Some(Ok(f)) => {
                    if let Ok(d) = f.into_data() {
                        let out = relay.push(&d);
                        if !out.is_empty() && tx.send(Ok(Bytes::from(out))).await.is_err() {
                            // Stopped by the user: keep what was said so far.
                            gone = true;
                            break;
                        }
                    }
                }
                Some(Err(e)) => {
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    gone = true;
                    break;
                }
                None => break,
            }
        }
        if !gone {
            let out = relay.finish();
            if !out.is_empty() {
                let _ = tx.send(Ok(Bytes::from(out))).await;
            }
        }
        let stop = relay
            .stop_reason
            .clone()
            .or_else(|| gone.then(|| "user_canceled".to_string()));
        engine.chats.with(&conv, |s| {
            s.push(Msg {
                uuid: assistant,
                parent: human,
                human: false,
                blocks: if relay.text.is_empty() {
                    Vec::new()
                } else {
                    vec![json!({"type": "text", "text": relay.text})]
                },
                text: relay.text,
                attachments: Vec::new(),
                created,
                stop_reason: stop,
            });
        });
    });
    Response::from_parts(rp, Channel(rx).boxed())
}

fn drop_msg(s: &mut Session, uuid: &str) {
    if let Some(i) = s.msgs.iter().position(|m| m.uuid == uuid) {
        let m = s.msgs.remove(i);
        s.bytes = s.bytes.saturating_sub(m.size());
        if s.leaf == uuid {
            s.leaf = m.parent;
        }
    }
}

fn stream_response(b: Bytes) -> Response<Body> {
    let mut r = Response::new(full(b));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    r
}

/// The turn on the gateway's Anthropic route; a refusal in claude.ai's shape
/// when the gateway says no.
async fn send(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    ua: Option<HeaderValue>,
    request: Bytes,
) -> Result<Response<Incoming>, Box<Response<Body>>> {
    let url = format!("{}/anthropic/v1/messages", engine.control.gateway);
    let Ok(uri) = url.parse::<Uri>() else {
        return Err(Box::new(refuse(
            "the OpenGuardrails gateway address is invalid",
        )));
    };
    let mut headers = hyper::HeaderMap::new();
    if let Some(ua) = ua {
        headers.insert(header::USER_AGENT, ua);
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    let policy = engine.policy();
    proxy::gateway_headers(
        &mut headers,
        false,
        policy.config.virtual_key.as_deref(),
        &engine.device_id,
        &conn,
    );
    let mut req = Request::new(full(request));
    *req.method_mut() = Method::POST;
    *req.uri_mut() = uri;
    *req.version_mut() = Version::HTTP_11;
    *req.headers_mut() = headers;
    let resp = match engine.control.http.request(req).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "gateway unreachable");
            return Err(Box::new(refuse(
                "the OpenGuardrails gateway is unreachable",
            )));
        }
    };
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    let msg = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or_else(|| v["message"].as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| format!("the gateway answered {status}"));
    tracing::info!(app = %conn.app, %status, "gateway refused a chat turn");
    Err(Box::new(refuse(&msg)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_edge_proto::AllowedModel;

    fn list() -> AllowedModels {
        AllowedModels {
            models: [
                "anthropic/claude-sonnet-4-5",
                "openai/gpt-5",
                "anthropic/claude-x",
            ]
            .iter()
            .map(|id| AllowedModel {
                id: (*id).into(),
                provider: id.split('/').next().unwrap().into(),
                ..Default::default()
            })
            .collect(),
        }
    }

    #[test]
    fn paths() {
        let p = "/api/organizations/o1/chat_conversations/c1";
        assert_eq!(
            route(p),
            Some(("o1".into(), "c1".into(), Kind::Conversation))
        );
        assert_eq!(
            route(&format!("{p}/completion")).unwrap().2,
            Kind::Completion
        );
        assert_eq!(
            route(&format!("{p}/retry_completion")).unwrap().2,
            Kind::Retry
        );
        assert_eq!(route(&format!("{p}/title")).unwrap().2, Kind::Title);
        assert_eq!(route(&format!("{p}/stop_response")), None);
        assert_eq!(
            route("/api/organizations/o1/chat_conversations_v2")
                .unwrap()
                .2,
            Kind::List
        );
        assert_eq!(route("/api/organizations/o1/projects"), None);
    }

    #[test]
    fn claude_names_map_to_allowed_anthropic_models() {
        let l = list();
        assert_eq!(gateway_model(&l, "claude-x").as_deref(), Some("claude-x"));
        assert_eq!(
            gateway_model(&l, "claude-sonnet-4-5-20250929").as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(gateway_model(&l, "claude-opus-4-1-20250805"), None);
        assert_eq!(gateway_model(&l, "gpt-5"), None);
        assert_eq!(gateway_model(&l, "claude-sonnet-4"), None);
    }

    fn msg(uuid: &str, parent: &str, human: bool, text: &str) -> Msg {
        Msg {
            uuid: uuid.into(),
            parent: parent.into(),
            human,
            text: text.into(),
            blocks: vec![json!({"type": "text", "text": text})],
            attachments: vec![],
            created: now(),
            stop_reason: (!human).then(|| "end_turn".into()),
        }
    }

    #[test]
    fn history_follows_the_branch() {
        let mut s = Session::new("claude-x".into());
        s.push(msg("h1", ROOT, true, "one"));
        s.push(msg("a1", "h1", false, "uno"));
        s.push(msg("h2", "a1", true, "two"));
        s.push(msg("a2", "h2", false, "dos"));
        // An edit of the second prompt branches from the first answer.
        s.push(msg("h2b", "a1", true, "two again"));
        let c: Vec<&str> = s.chain("h2b").iter().map(|m| m.uuid.as_str()).collect();
        assert_eq!(c, ["h1", "a1", "h2b"]);
        let r = anthropic_request("claude-x", &s.chain("h2b"), &json!({}));
        assert_eq!(r["messages"].as_array().unwrap().len(), 3);
        assert_eq!(r["messages"][1]["role"], "assistant");
        assert_eq!(r["messages"][2]["content"][0]["text"], "two again");
        assert_eq!(r["stream"], true);
        assert_eq!(s.reply_to("h2").unwrap().uuid, "a2");
        assert!(s.reply_to("h2b").is_none());
        let mut view = json!({"uuid": "c", "name": "", "chat_messages": []});
        s.name = Some("Counting".into());
        s.patch_view(&mut view);
        assert_eq!(view["chat_messages"].as_array().unwrap().len(), 5);
        assert_eq!(view["chat_messages"][1]["sender"], "assistant");
        assert_eq!(view["chat_messages"][1]["parent_message_uuid"], "h1");
        assert_eq!(view["current_leaf_message_uuid"], "h2b");
        assert_eq!(view["name"], "Counting");
    }

    #[test]
    fn a_turn_carries_pasted_text_files_and_style() {
        let body = json!({
            "prompt": "summarize",
            "attachments": [{"file_name": "notes.txt", "extracted_content": "hello"}],
            "personalized_styles": [{"type": "custom", "prompt": "Be brief.", "isDefault": false}],
        });
        let img = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}});
        let b = human_blocks(&body, vec![img]);
        assert_eq!(b.len(), 3);
        assert!(
            b[0]["text"]
                .as_str()
                .unwrap()
                .contains("<source>notes.txt</source>")
        );
        assert_eq!(b[1]["type"], "image");
        assert_eq!(b[2]["text"], "summarize");
        let h = Msg {
            blocks: b,
            ..msg("h", ROOT, true, "summarize")
        };
        let r = anthropic_request("m", &[&h], &body);
        assert_eq!(r["system"], "Be brief.");
        let r = anthropic_request(
            "m",
            &[&h],
            &json!({"personalized_styles": [{"type": "default", "prompt": "Normal", "isDefault": true}]}),
        );
        assert!(r.get("system").is_none());
    }

    #[test]
    fn the_gateway_stream_becomes_claude_ais() {
        let up = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude-x\",\"usage\":{}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let mut r = Relay::new(
            Render::Messages,
            "h1".into(),
            "a1".into(),
            "claude-x".into(),
        );
        // Split mid-event: nothing is lost.
        let (a, b) = up.split_at(100);
        let mut out = r.push(a.as_bytes());
        out.extend(r.push(b.as_bytes()));
        out.extend(r.finish());
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("\"parent_uuid\":\"h1\""), "{s}");
        assert!(s.contains("\"uuid\":\"a1\""));
        assert!(s.contains("\"citations\":[]"));
        assert!(s.contains("\"stop_timestamp\":\""));
        assert!(s.contains("event: message_limit"));
        assert!(!s.contains("output_tokens"));
        assert!(s.find("message_limit").unwrap() < s.find("event: message_stop").unwrap());
        assert_eq!(r.text, "Hello");
        assert_eq!(r.stop_reason.as_deref(), Some("end_turn"));
        assert!(r.done);

        let mut r = Relay::new(Render::Legacy, "h1".into(), "a1".into(), "claude-x".into());
        let s = String::from_utf8(r.push(up.as_bytes())).unwrap();
        assert!(s.contains("event: completion\ndata: {"));
        assert!(s.contains("\"completion\":\"Hel\""));
        assert!(s.contains("\"stop_reason\":\"end_turn\""));
        assert!(!s.contains("content_block"));

        let again = String::from_utf8(replay(
            Render::Messages,
            "h1",
            &msg("a1", "h1", false, "Hello"),
        ))
        .unwrap();
        assert!(again.contains("\"text\":\"Hello\"") && again.contains("\"uuid\":\"a1\""));
    }

    #[test]
    fn sessions_are_bounded() {
        let c = Chats::default();
        for i in 0..MAX_SESSIONS + 5 {
            c.start(&format!("c{i}"), "m".into());
        }
        assert_eq!(c.0.lock().unwrap().len(), MAX_SESSIONS);
        assert!(c.has(&format!("c{}", MAX_SESSIONS + 4)));
        c.forget("c70");
        let mut list = json!({"data": [{"uuid": "c68", "name": ""}, {"uuid": "zz", "name": ""}]});
        c.with("c68", |s| s.name = Some("Hi".into()));
        c.patch_list(&mut list);
        assert_eq!(list["data"][0]["name"], "Hi");
        assert_eq!(list["data"][1]["name"], "");
    }

    #[test]
    fn titles() {
        assert_eq!(
            title_of("\n  how do I sort a vec in rust?\nmore"),
            "how do I sort a vec in rust?"
        );
        assert_eq!(title_of(""), "New chat");
        assert!(title_of(&"word ".repeat(40)).len() <= 48);
    }
}
