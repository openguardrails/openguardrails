//! Cursor's (and Grok Build's) model calls, answered by the gateway.
//!
//! Cursor runs its agent loop on the device: it builds the whole model
//! request (system prompt, tools, history with tool results) and sends it on
//! `aiserver.v1.InferenceService/RunInference`, a Connect bidi stream that
//! lasts one user turn. Each `invoke_model` is one model call; the client
//! runs the tools the model asks for and sends their results in the next
//! call. Edge answers the stream itself: every model call becomes an
//! OpenAI-style chat completion on the gateway, and the streamed answer goes
//! back as Cursor's frames.
//!
//! The first reply (`run_ready`) leaves out delta and compressed requests, so
//! every call carries its full, plain request.

use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt as _;
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Uri, Version};
use ogr_edge_proto::{AllowedModel, AllowedModels};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::connect;
use crate::engine::Engine;
use crate::net::Body;
use crate::pb::{self, Msg};
use crate::proxy::{self, Conn};

pub const RUN_INFERENCE: &str = "/aiserver.v1.InferenceService/RunInference";
/// Cursor's client gives up on a stream that is silent for 20-30 s.
const HEARTBEAT: Duration = Duration::from_secs(10);
/// What the model is told its context window is; the gateway does not say.
const CONTEXT_WINDOW: i64 = 200_000;
/// Deeper JSON in a request is refused.
const MAX_DEPTH: usize = 64;

// RunInferenceServerMessage cases.
const S_HEARTBEAT: u32 = 1;
const S_RUN_READY: u32 = 2;
const S_RESPONSE: u32 = 3;
const S_END: u32 = 4;
// InferenceStreamResponse cases.
const R_TEXT: u32 = 1;
const R_TOOL_CALL: u32 = 2;
const R_USAGE: u32 = 3;
const R_INFO: u32 = 4;
const R_EXTENDED_USAGE: u32 = 5;
const R_INVOCATION_ID: u32 = 7;
const R_THINKING: u32 = 9;
// InferenceMessageRole.
const ROLE_USER: u64 = 1;
const ROLE_ASSISTANT: u64 = 2;
const ROLE_TOOL: u64 = 3;
const ROLE_SYSTEM: u64 = 4;
/// RunInferenceDeltaRefusal NOT_ACCEPTED: the client resends in full.
const DELTA_NOT_ACCEPTED: u64 = 5;

// Connect error codes, as numbers (invocation errors) and names (stream end).
const INVALID_ARGUMENT: i32 = 3;
const PERMISSION_DENIED: i32 = 7;
const RESOURCE_EXHAUSTED: i32 = 8;
const INTERNAL: i32 = 13;
const UNAVAILABLE: i32 = 14;

// ---------------------------------------------------------------------------
// google.protobuf.Struct / Value <-> JSON

fn value_json(b: &[u8], depth: usize) -> anyhow::Result<Value> {
    anyhow::ensure!(depth < MAX_DEPTH, "nested too deeply");
    let fs = pb::fields(b)?;
    let Some((no, v)) = fs.last() else {
        return Ok(Value::Null);
    };
    Ok(match (no, v) {
        (2, pb::Value::Fixed64(bits)) => number(f64::from_bits(*bits)),
        (3, v) => Value::String(v.str().unwrap_or_default().into()),
        (4, v) => Value::Bool(v.varint().unwrap_or(0) != 0),
        (5, v) => Value::Object(struct_json(v.bytes().unwrap_or_default(), depth + 1)?),
        (6, v) => {
            let list = pb::fields(v.bytes().unwrap_or_default())?;
            Value::Array(
                pb::all(&list, 1)
                    .map(|x| value_json(x.bytes().unwrap_or_default(), depth + 1))
                    .collect::<anyhow::Result<_>>()?,
            )
        }
        _ => Value::Null,
    })
}

/// Whole numbers come back as integers (`limit: 40`, not `40.0`).
fn number(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9.0e15 {
        json!(f as i64)
    } else {
        serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
    }
}

fn struct_json(b: &[u8], depth: usize) -> anyhow::Result<serde_json::Map<String, Value>> {
    anyhow::ensure!(depth < MAX_DEPTH, "nested too deeply");
    let mut out = serde_json::Map::new();
    for e in pb::all(&pb::fields(b)?, 1) {
        let e = pb::fields(e.bytes().unwrap_or_default())?;
        let k = pb::get(&e, 1).and_then(|v| v.str()).unwrap_or_default();
        let v = match pb::get(&e, 2).and_then(|v| v.bytes()) {
            Some(v) => value_json(v, depth + 1)?,
            None => Value::Null,
        };
        out.insert(k.into(), v);
    }
    Ok(out)
}

fn json_value(v: &Value) -> Msg {
    match v {
        Value::Null => Msg::new().varint(1, 0),
        Value::Bool(b) => Msg::new().bool(4, *b),
        Value::Number(n) => Msg::new().double(2, n.as_f64().unwrap_or(0.0)),
        Value::String(s) => Msg::new().str(3, s),
        Value::Array(a) => {
            Msg::new().msg(6, a.iter().fold(Msg::new(), |m, x| m.msg(1, json_value(x))))
        }
        Value::Object(o) => Msg::new().msg(5, json_struct(o)),
    }
}

fn json_struct(o: &serde_json::Map<String, Value>) -> Msg {
    o.iter().fold(Msg::new(), |m, (k, v)| {
        m.msg(1, Msg::new().str(1, k).msg(2, json_value(v)))
    })
}

// ---------------------------------------------------------------------------
// Cursor's request -> an OpenAI chat completion

fn text_of_parts(b: &[u8], images: &mut Vec<Value>) -> anyhow::Result<String> {
    let mut text = Vec::new();
    for p in pb::all(&pb::fields(b)?, 1) {
        let p = pb::fields(p.bytes().unwrap_or_default())?;
        if let Some(t) = pb::get(&p, 1).and_then(|v| v.bytes()) {
            let t = pb::fields(t)?;
            text.push(
                pb::get(&t, 1)
                    .and_then(|v| v.str())
                    .unwrap_or_default()
                    .to_string(),
            );
        } else if let Some(i) = pb::get(&p, 2).and_then(|v| v.bytes()) {
            let i = pb::fields(i)?;
            let data = pb::get(&i, 1).and_then(|v| v.str()).unwrap_or_default();
            let mime = pb::get(&i, 2).and_then(|v| v.str()).unwrap_or("image/png");
            let url = if data.starts_with("data:") || data.starts_with("https://") {
                data.to_string()
            } else {
                format!("data:{mime};base64,{data}")
            };
            images.push(json!({ "type": "image_url", "image_url": { "url": url } }));
        } else if let Some(f) = pb::get(&p, 3).and_then(|v| v.bytes()) {
            let f = pb::fields(f)?;
            let name = pb::get(&f, 3).and_then(|v| v.str()).unwrap_or("a file");
            text.push(format!(
                "[{name} was attached but cannot be passed to this model]"
            ));
        }
    }
    Ok(text.join("\n"))
}

/// The OpenAI messages and tools for one `InferenceStreamRequest`.
pub fn openai_turn(req: &[u8]) -> anyhow::Result<(Vec<Value>, Vec<Value>)> {
    let fs = pb::fields(req)?;
    let mut messages = Vec::new();
    for m in pb::all(&fs, 1) {
        let m = pb::fields(m.bytes().unwrap_or_default())?;
        let role = pb::get(&m, 1).and_then(|v| v.varint()).unwrap_or(0);
        let mut images = Vec::new();
        let text = match (pb::get(&m, 2), pb::get(&m, 3)) {
            (Some(t), _) => t.str().unwrap_or_default().to_string(),
            (None, Some(p)) => text_of_parts(p.bytes().unwrap_or_default(), &mut images)?,
            _ => String::new(),
        };
        match role {
            ROLE_SYSTEM => messages.push(json!({ "role": "system", "content": text })),
            ROLE_USER if images.is_empty() => {
                messages.push(json!({ "role": "user", "content": text }))
            }
            ROLE_USER => {
                let mut content = vec![json!({ "type": "text", "text": text })];
                content.extend(images);
                messages.push(json!({ "role": "user", "content": content }));
            }
            ROLE_ASSISTANT => {
                let mut calls = Vec::new();
                for c in pb::all(&m, 4) {
                    let c = pb::fields(c.bytes().unwrap_or_default())?;
                    let args = match pb::get(&c, 3).and_then(|v| v.bytes()) {
                        Some(s) => Value::Object(struct_json(s, 0)?).to_string(),
                        None => pb::get(&c, 4)
                            .and_then(|v| v.str())
                            .unwrap_or("{}")
                            .to_string(),
                    };
                    calls.push(json!({
                        "id": pb::get(&c, 1).and_then(|v| v.str()).unwrap_or_default(),
                        "type": "function",
                        "function": {
                            "name": pb::get(&c, 2).and_then(|v| v.str()).unwrap_or_default(),
                            "arguments": args,
                        },
                    }));
                }
                let mut a = json!({ "role": "assistant", "content": text });
                if !calls.is_empty() {
                    if text.is_empty() {
                        a["content"] = Value::Null;
                    }
                    a["tool_calls"] = Value::Array(calls);
                }
                messages.push(a);
            }
            ROLE_TOOL => {
                let parts = pb::get(&m, 6).and_then(|v| v.bytes()).unwrap_or_default();
                for p in pb::all(&pb::fields(parts)?, 1) {
                    let p = pb::fields(p.bytes().unwrap_or_default())?;
                    let result = match pb::get(&p, 3).and_then(|v| v.bytes()) {
                        Some(v) => match value_json(v, 0)? {
                            Value::String(s) => s,
                            other => other.to_string(),
                        },
                        None => String::new(),
                    };
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": pb::get(&p, 1).and_then(|v| v.str()).unwrap_or_default(),
                        "content": result,
                    }));
                }
            }
            _ => {}
        }
    }
    let mut tools = Vec::new();
    for t in pb::all(&fs, 2) {
        let t = pb::fields(t.bytes().unwrap_or_default())?;
        let params = match pb::get(&t, 3).and_then(|v| v.bytes()) {
            Some(p) => Value::Object(struct_json(p, 0)?),
            None => json!({}),
        };
        // Cursor wraps the schema: `{"jsonSchema": {...}}`.
        let schema = match params.get("jsonSchema") {
            Some(s) => s.clone(),
            None => params,
        };
        tools.push(json!({
            "type": "function",
            "function": {
                "name": pb::get(&t, 1).and_then(|v| v.str()).unwrap_or_default(),
                "description": pb::get(&t, 2).and_then(|v| v.str()).unwrap_or_default(),
                "parameters": schema,
            },
        }));
    }
    Ok((messages, tools))
}

// ---------------------------------------------------------------------------
// Frames Edge sends

fn server(case: u32, m: Msg) -> Bytes {
    connect::message(&Msg::new().msg(case, m).finish(), false)
}

fn heartbeat() -> Bytes {
    server(S_HEARTBEAT, Msg::new())
}

fn response(inv: &str, case: u32, m: Msg) -> Bytes {
    server(
        S_RESPONSE,
        Msg::new().str(1, inv).msg(2, Msg::new().msg(case, m)),
    )
}

fn invocation_end(inv: &str, error: Option<(i32, &str)>) -> Bytes {
    let mut m = Msg::new().str(1, inv);
    if let Some((code, msg)) = error {
        m = m.msg(2, Msg::new().varint(1, code as u64).str(2, msg));
    }
    server(S_END, m)
}

fn delta_refused(inv: &str) -> Bytes {
    server(S_END, Msg::new().str(1, inv).varint(3, DELTA_NOT_ACCEPTED))
}

/// The prompt template Cursor should render, from the ones it offers.
fn prompt_version(offered: &[String]) -> Option<&str> {
    offered
        .iter()
        .find(|v| *v == "latest")
        .or_else(|| offered.first())
        .map(String::as_str)
}

fn label(m: &AllowedModel) -> &str {
    m.display_name.as_deref().unwrap_or(m.name())
}

/// The reply to `run_request`: the model (by the name the picker shows), and
/// what the client may send.
fn run_ready(model: &AllowedModel, name: &str, prompt_versions: &[String]) -> Bytes {
    use sha2::Digest as _;
    let mut meta = Msg::new().str(1, "cursor");
    if let Some(v) = prompt_version(prompt_versions) {
        meta = meta.str(2, v);
    }
    let meta = meta
        .varint(32, CONTEXT_WINDOW as u64)
        .str(35, label(model))
        .str(44, label(model));
    let fingerprint = sha2::Sha256::digest(format!("ogr-edge:{}", model.id).as_bytes());
    server(
        S_RUN_READY,
        Msg::new()
            .msg(1, Msg::new().str(1, name))
            .msg(4, meta)
            .bool(7, true) // client heartbeats
            .bool(13, true) // aborted finish
            .bytes(17, &fingerprint),
    )
}

/// The gateway model for the one Cursor asked for: the allowed model of that
/// name, or else the first allowed one (the admin's default).
pub fn resolve<'a>(list: &'a AllowedModels, requested: &str) -> Option<&'a AllowedModel> {
    list.models
        .iter()
        .find(|m| m.id == requested || m.name() == requested)
        .or_else(|| list.models.first())
}

// ---------------------------------------------------------------------------
// The model picker

/// The name Cursor shows and sends back: the model's own name, or its
/// gateway id when two providers serve that name.
fn picker_name<'a>(list: &AllowedModels, m: &'a AllowedModel) -> &'a str {
    if list.models.iter().filter(|o| o.name() == m.name()).count() > 1 {
        &m.id
    } else {
        m.name()
    }
}

/// The answer to one of Cursor's model-picker calls: only the gateway's
/// models, in the admin's order, the first one the default.
pub fn picker(path: &str, list: &AllowedModels) -> Option<Bytes> {
    let first = picker_name(list, list.models.first()?).to_string();
    let m = match path.rsplit('/').next()? {
        "AvailableModels" => {
            let mut r = Msg::new();
            for m in &list.models {
                let name = picker_name(list, m);
                let shown = label(m);
                r = r.msg(
                    2,
                    Msg::new()
                        .str(1, name)
                        .bool(2, true) // on by default
                        .bool(5, true) // agent
                        .bool(10, true) // images
                        .bool(14, false) // max mode
                        .varint(15, CONTEXT_WINDOW as u64)
                        .str(17, shown)
                        .str(18, name)
                        .bool(19, true) // non-max mode
                        .bool(22, true) // plan mode
                        .str(24, shown)
                        .msg(
                            30,
                            Msg::new()
                                .str(2, shown)
                                .bool(4, true)
                                .bool(5, true)
                                .str(9, &format!("{name}[]"))
                                .str(11, name),
                        )
                        .str(41, &m.provider),
                );
            }
            let default = || Msg::new().str(1, &first);
            r.msg(4, default()) // agent
                .msg(6, default()) // background agent
                .msg(7, default()) // plan execution
                .msg(10, default()) // quick agent
                .bool(11, true)
        }
        "GetDefaultModel" => Msg::new().str(1, &first),
        "GetDefaultModelNudgeData" => Msg::new().msg(5, Msg::new().str(1, &first)),
        _ => return None,
    };
    Some(Bytes::from(m.finish()))
}

// ---------------------------------------------------------------------------
// The gateway's streamed answer -> Cursor's frames

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
    started: bool,
}

/// Turns the gateway's chat-completion chunks into one invocation's frames.
pub struct Answer {
    inv: String,
    model: String,
    text: String,
    calls: BTreeMap<u64, Call>,
    usage: Value,
}

impl Answer {
    pub fn new(inv: &str, model: &str) -> Self {
        Self {
            inv: inv.into(),
            model: model.into(),
            text: String::new(),
            calls: BTreeMap::new(),
            usage: Value::Null,
        }
    }

    /// The frames for one chunk.
    pub fn chunk(&mut self, v: &Value) -> Vec<Bytes> {
        let mut out = Vec::new();
        if v["usage"].is_object() {
            self.usage = v["usage"].clone();
        }
        let d = &v["choices"][0]["delta"];
        for k in ["reasoning_content", "reasoning"] {
            if let Some(t) = d[k].as_str().filter(|t| !t.is_empty()) {
                out.push(response(&self.inv, R_THINKING, Msg::new().str(1, t)));
                break;
            }
        }
        if let Some(t) = d["content"].as_str().filter(|t| !t.is_empty()) {
            self.text.push_str(t);
            out.push(response(&self.inv, R_TEXT, Msg::new().str(1, t)));
        }
        for c in d["tool_calls"].as_array().into_iter().flatten() {
            let i = c["index"].as_u64().unwrap_or(0);
            let call = self.calls.entry(i).or_default();
            if let Some(id) = c["id"].as_str().filter(|s| !s.is_empty()) {
                call.id = id.into();
            }
            if let Some(n) = c["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                call.name.push_str(n);
            }
            if let Some(a) = c["function"]["arguments"].as_str() {
                call.args.push_str(a);
            }
            if !call.started && !call.name.is_empty() {
                if call.id.is_empty() {
                    call.id = format!("call_{}", uuid::Uuid::new_v4().simple());
                }
                call.started = true;
                out.push(response(
                    &self.inv,
                    R_TOOL_CALL,
                    Msg::new().str(1, &call.id).str(2, &call.name),
                ));
            }
        }
        out
    }

    /// The frames that close the invocation: tool calls, usage, the whole
    /// assistant message, the end.
    pub fn finish(mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        let mut message = Msg::new()
            .str(1, &format!("msg_{}", uuid::Uuid::new_v4().simple()))
            .varint(2, ROLE_ASSISTANT);
        if !self.text.is_empty() {
            message = message.str(3, &self.text);
        }
        for call in self.calls.values_mut() {
            if call.id.is_empty() {
                call.id = format!("call_{}", uuid::Uuid::new_v4().simple());
            }
            if !call.started {
                out.push(response(
                    &self.inv,
                    R_TOOL_CALL,
                    Msg::new().str(1, &call.id).str(2, &call.name),
                ));
            }
            let args = if call.args.trim().is_empty() {
                "{}".to_string()
            } else {
                call.args.clone()
            };
            out.push(response(
                &self.inv,
                R_TOOL_CALL,
                Msg::new()
                    .str(1, &call.id)
                    .str(2, &call.name)
                    .str(3, &args)
                    .bool(4, true),
            ));
            let parsed = match serde_json::from_str::<Value>(&args) {
                Ok(Value::Object(o)) => o,
                _ => serde_json::Map::new(),
            };
            message = message.msg(
                4,
                Msg::new()
                    .str(1, &call.id)
                    .str(2, &call.name)
                    .msg(3, json_struct(&parsed)),
            );
        }
        let n = |v: &Value| v.as_i64().unwrap_or(0).max(0) as u64;
        let (input, output) = (
            n(&self.usage["prompt_tokens"]),
            n(&self.usage["completion_tokens"]),
        );
        out.push(response(
            &self.inv,
            R_USAGE,
            Msg::new()
                .varint(1, input)
                .varint(2, output)
                .varint(3, input + output),
        ));
        let mut ext = Msg::new()
            .varint(1, input)
            .varint(2, output)
            .varint(3, n(&self.usage["prompt_tokens_details"]["cached_tokens"]))
            .varint(5, CONTEXT_WINDOW as u64);
        let reasoning = n(&self.usage["completion_tokens_details"]["reasoning_tokens"]);
        if reasoning > 0 {
            ext = ext.varint(6, reasoning);
        }
        out.push(response(&self.inv, R_EXTENDED_USAGE, ext));
        out.push(response(
            &self.inv,
            R_INVOCATION_ID,
            Msg::new().str(1, &self.inv),
        ));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        out.push(response(
            &self.inv,
            R_INFO,
            Msg::new()
                .str(1, "1")
                .str(2, &self.model)
                .varint(3, now)
                .msg(4, message),
        ));
        out.push(invocation_end(&self.inv, None));
        out
    }
}

/// `data:` payloads of a server-sent event stream, as they complete.
#[derive(Default)]
struct Sse {
    buf: Vec<u8>,
}

impl Sse {
    fn push(&mut self, b: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(b);
        let mut out = Vec::new();
        while let Some(i) = self.buf.iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(d) = line.strip_prefix("data:") {
                out.push(d.trim_start().to_string());
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// The stream

/// A body fed from a channel.
struct Channel(mpsc::Receiver<Bytes>);

impl hyper::body::Body for Channel {
    type Data = Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.0.poll_recv(cx).map(|o| o.map(|b| Ok(Frame::data(b))))
    }
}

pub async fn handle(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    req: Request<Incoming>,
) -> Response<Body> {
    // The picker: answered while the device has its allowed models.
    if req.method() == Method::POST
        && let Some(list) = engine.models.get().filter(|l| !l.models.is_empty())
        && let Some(answer) = picker(req.uri().path(), &list)
    {
        let mut r = Response::new(
            http_body_util::Full::new(answer)
                .map_err(|e| match e {})
                .boxed(),
        );
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/proto"),
        );
        return r;
    }
    if req.method() != Method::POST || req.uri().path() != RUN_INFERENCE {
        return proxy::vendor(engine, conn, proxy::boxed(req), false).await;
    }
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(run(engine, conn, req.into_body(), tx));
    let mut r = Response::new(Channel(rx).boxed());
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/connect+proto"),
    );
    r
}

/// The run's state between client frames.
struct Run {
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    tx: mpsc::Sender<Bytes>,
    model: Option<AllowedModel>,
    calls: HashMap<String, tokio::task::JoinHandle<()>>,
}

async fn run(engine: Arc<Engine>, conn: Arc<Conn>, mut body: Incoming, tx: mpsc::Sender<Bytes>) {
    let beat = {
        let tx = tx.clone();
        tokio::spawn(async move {
            loop {
                if tx.send(heartbeat()).await.is_err() {
                    break;
                }
                tokio::time::sleep(HEARTBEAT).await;
            }
        })
    };
    let mut r = Run {
        engine,
        conn,
        tx: tx.clone(),
        model: None,
        calls: HashMap::new(),
    };
    let mut decoder = connect::Decoder::default();
    let mut aborted = false;
    let outcome: Result<(), (&str, String)> = 'read: loop {
        let frame = match body.frame().await {
            None => break Ok(()),
            Some(Err(e)) => {
                tracing::debug!(error = %e, "Cursor ended the run");
                aborted = true;
                break Ok(());
            }
            Some(Ok(f)) => f,
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        decoder.push(&data);
        loop {
            match decoder.next() {
                Ok(None) => break,
                Ok(Some(connect::Frame::End(_))) => break 'read Ok(()),
                Ok(Some(connect::Frame::Message(m))) => match r.client(&m).await {
                    Ok(Some(abort)) => {
                        aborted = abort;
                        break 'read Ok(());
                    }
                    Ok(None) => {}
                    Err(e) => break 'read Err(e),
                },
                Err(e) => break 'read Err(("invalid_argument", format!("{e:#}"))),
            }
        }
    };
    for (_, call) in r.calls.drain() {
        if aborted {
            call.abort();
        } else {
            let _ = call.await;
        }
    }
    beat.abort();
    let end = match &outcome {
        Ok(()) => connect::end(None),
        Err((code, msg)) => {
            tracing::info!(app = %r.conn.app, code, message = %msg, "Cursor run refused");
            connect::end(Some((code, msg)))
        }
    };
    let _ = tx.send(end).await;
}

impl Run {
    /// One client message. `Some(aborted)` ends the run.
    async fn client(&mut self, m: &[u8]) -> Result<Option<bool>, (&'static str, String)> {
        let bad = |e: anyhow::Error| ("invalid_argument", format!("{e:#}"));
        let fs = pb::fields(m).map_err(bad)?;
        let Some((case, v)) = fs.iter().find(|(n, _)| *n < 100).cloned() else {
            return Ok(None);
        };
        let body = v.bytes().unwrap_or_default();
        match case {
            1 => self.start(body).await.map(|()| None),
            2 => {
                self.invoke(body).await.map_err(bad)?;
                Ok(None)
            }
            3 => {
                let f = pb::fields(body).map_err(bad)?;
                let inv = pb::get(&f, 1).and_then(|v| v.str()).unwrap_or_default();
                if let Some(call) = self.calls.remove(inv)
                    && !call.is_finished()
                {
                    call.abort();
                    let _ = self.tx.send(invocation_end(inv, None)).await;
                }
                Ok(None)
            }
            4 => {
                let f = pb::fields(body).map_err(bad)?;
                let aborted = pb::get(&f, 1).and_then(|v| v.varint()).unwrap_or(0) != 0;
                Ok(Some(aborted))
            }
            // Heartbeats and analytics need no answer.
            _ => Ok(None),
        }
    }

    async fn start(&mut self, body: &[u8]) -> Result<(), (&'static str, String)> {
        let bad = |e: anyhow::Error| ("invalid_argument", format!("{e:#}"));
        let f = pb::fields(body).map_err(bad)?;
        let requested = pb::get(&f, 3)
            .and_then(|v| v.bytes())
            .and_then(|b| pb::fields(b).ok())
            .and_then(|m| pb::get(&m, 1).and_then(|v| v.str()).map(String::from))
            .unwrap_or_default();
        let versions: Vec<String> = pb::get(&f, 11)
            .and_then(|v| v.bytes())
            .and_then(|b| pb::fields(b).ok())
            .map(|m| {
                pb::all(&m, 6)
                    .filter_map(|v| v.str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let list = self.engine.models.get();
        let Some((model, name)) = list.as_deref().and_then(|l| {
            resolve(l, &requested).map(|m| (m.clone(), picker_name(l, m).to_string()))
        }) else {
            return Err((
                "permission_denied",
                "No models are available to you through OpenGuardrails. Contact your admin.".into(),
            ));
        };
        tracing::info!(app = %self.conn.app, requested, model = %model.id, "Cursor run");
        let _ = self.tx.send(run_ready(&model, &name, &versions)).await;
        self.model = Some(model);
        Ok(())
    }

    async fn invoke(&mut self, body: &[u8]) -> anyhow::Result<()> {
        self.calls.retain(|_, c| !c.is_finished());
        let f = pb::fields(body)?;
        let inv = pb::get(&f, 1)
            .and_then(|v| v.str())
            .unwrap_or_default()
            .to_string();
        if pb::get(&f, 5).is_some() {
            // A delta: never offered, so ask for the whole request.
            let _ = self.tx.send(delta_refused(&inv)).await;
            return Ok(());
        }
        let Some(model) = self.model.clone() else {
            let _ = self
                .tx
                .send(invocation_end(
                    &inv,
                    Some((INVALID_ARGUMENT, "the run has not started")),
                ))
                .await;
            return Ok(());
        };
        let Some(request) = pb::get(&f, 2).and_then(|v| v.bytes()) else {
            let _ = self
                .tx
                .send(invocation_end(
                    &inv,
                    Some((INVALID_ARGUMENT, "compressed requests are not supported")),
                ))
                .await;
            return Ok(());
        };
        let (messages, tools) = match openai_turn(request) {
            Ok(t) => t,
            Err(e) => {
                let msg = format!("cannot read this request: {e:#}");
                let _ = self
                    .tx
                    .send(invocation_end(&inv, Some((INVALID_ARGUMENT, &msg))))
                    .await;
                return Ok(());
            }
        };
        let mut chat = json!({
            "model": model.id,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !tools.is_empty() {
            chat["tools"] = Value::Array(tools);
        }
        let task = tokio::spawn(call(
            self.engine.clone(),
            self.conn.clone(),
            self.tx.clone(),
            inv.clone(),
            model.id.clone(),
            chat,
        ));
        self.calls.insert(inv, task);
        Ok(())
    }
}

/// One model call on the gateway, streamed back as Cursor's frames.
async fn call(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    tx: mpsc::Sender<Bytes>,
    inv: String,
    model: String,
    chat: Value,
) {
    let resp = match send(&engine, &conn, &chat).await {
        Ok(r) => r,
        Err((code, msg)) => {
            let _ = tx.send(invocation_end(&inv, Some((code, &msg)))).await;
            return;
        }
    };
    let mut body = resp.into_body();
    let mut sse = Sse::default();
    let mut answer = Answer::new(&inv, &model);
    loop {
        match body.frame().await {
            None => break,
            Some(Err(e)) => {
                tracing::warn!(error = %e, "gateway stream broke");
                let _ = tx
                    .send(invocation_end(
                        &inv,
                        Some((
                            UNAVAILABLE,
                            "the OpenGuardrails gateway stream was interrupted",
                        )),
                    ))
                    .await;
                return;
            }
            Some(Ok(f)) => {
                let Ok(data) = f.into_data() else { continue };
                for d in sse.push(&data) {
                    if d == "[DONE]" {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&d) else {
                        continue;
                    };
                    if let Some(msg) = v["error"]["message"].as_str() {
                        let _ = tx.send(invocation_end(&inv, Some((INTERNAL, msg)))).await;
                        return;
                    }
                    for b in answer.chunk(&v) {
                        if tx.send(b).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
    for b in answer.finish() {
        if tx.send(b).await.is_err() {
            return;
        }
    }
}

/// The Connect code for a gateway refusal.
fn code_for(status: StatusCode) -> i32 {
    match status.as_u16() {
        400 | 413 | 422 => INVALID_ARGUMENT,
        // 446: a guardrail intervened.
        401 | 403 | 446 => PERMISSION_DENIED,
        429 => RESOURCE_EXHAUSTED,
        _ => UNAVAILABLE,
    }
}

async fn send(
    engine: &Engine,
    conn: &Conn,
    chat: &Value,
) -> Result<Response<Incoming>, (i32, String)> {
    let url = format!("{}/v1/chat/completions", engine.control.gateway);
    let uri = url.parse::<Uri>().map_err(|_| {
        (
            INTERNAL,
            "the OpenGuardrails gateway address is invalid".to_string(),
        )
    })?;
    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let policy = engine.policy();
    proxy::gateway_headers(
        &mut headers,
        false,
        policy.config.virtual_key.as_deref(),
        &engine.device_id,
        conn,
    );
    let mut req = Request::new(
        http_body_util::Full::new(Bytes::from(chat.to_string()))
            .map_err(|e| match e {})
            .boxed(),
    );
    *req.method_mut() = Method::POST;
    *req.uri_mut() = uri;
    *req.version_mut() = Version::HTTP_11;
    *req.headers_mut() = headers;
    let resp = engine.control.http.request(req).await.map_err(|e| {
        tracing::warn!(error = %e, "gateway unreachable");
        (
            UNAVAILABLE,
            "the OpenGuardrails gateway is unreachable".to_string(),
        )
    })?;
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let body = http_body_util::Limited::new(resp.into_body(), 1 << 20)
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
    tracing::info!(app = %conn.app, %status, "gateway refused a Cursor model call");
    Err((code_for(status), msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, provider: &str) -> AllowedModel {
        AllowedModel {
            id: id.into(),
            provider: provider.into(),
            ..Default::default()
        }
    }

    /// Server messages in a byte stream.
    fn decode(frames: &[Bytes]) -> Vec<Vec<u8>> {
        let mut d = connect::Decoder::default();
        for f in frames {
            d.push(f);
        }
        let mut out = Vec::new();
        while let Some(connect::Frame::Message(m)) = d.next().unwrap() {
            out.push(m);
        }
        out
    }

    /// (case, inner bytes) of a server message, and of the response inside
    /// an invocation_response.
    fn case(m: &[u8]) -> (u32, Vec<u8>) {
        let f = pb::fields(m).unwrap();
        let (n, v) = &f[0];
        (*n, v.bytes().unwrap().to_vec())
    }

    fn inner(m: &[u8]) -> (u32, Vec<u8>) {
        let (n, b) = case(m);
        assert_eq!(n, S_RESPONSE);
        let f = pb::fields(&b).unwrap();
        case(pb::get(&f, 2).unwrap().bytes().unwrap())
    }

    fn s(b: &[u8], no: u32) -> String {
        pb::get(&pb::fields(b).unwrap(), no)
            .and_then(|v| v.str().map(String::from))
            .unwrap_or_default()
    }

    #[test]
    fn struct_round_trip() {
        let v = json!({"command": "ls -la", "limit": 40, "ratio": 0.5, "on": true,
                       "none": null, "list": ["a", 2], "nested": {"x": "y"}});
        let Value::Object(o) = &v else { panic!() };
        let back = struct_json(&json_struct(o).finish(), 0).unwrap();
        assert_eq!(Value::Object(back), v);
    }

    #[test]
    fn a_cursor_request_becomes_openai_messages_and_tools() {
        let schema = json!({"jsonSchema": {"type": "object", "properties": {"command": {"type": "string"}}}});
        let Value::Object(schema) = schema else {
            panic!()
        };
        let args = json!({"command": "ls", "limit": 40});
        let Value::Object(args) = args else { panic!() };
        let req = Msg::new()
            .msg(
                1,
                Msg::new()
                    .varint(1, ROLE_SYSTEM)
                    .str(2, "You are an AI coding assistant"),
            )
            .msg(
                1,
                Msg::new().varint(1, ROLE_USER).msg(
                    3,
                    Msg::new()
                        .msg(
                            1,
                            Msg::new().msg(1, Msg::new().str(1, "<user_query>run ls</user_query>")),
                        )
                        .msg(
                            1,
                            Msg::new().msg(2, Msg::new().str(1, "iVBORw0").str(2, "image/png")),
                        ),
                ),
            )
            .msg(
                1,
                Msg::new()
                    .varint(1, ROLE_ASSISTANT)
                    .str(2, "Running it.")
                    .msg(
                        4,
                        Msg::new()
                            .str(1, "call_1")
                            .str(2, "Shell")
                            .msg(3, json_struct(&args)),
                    ),
            )
            .msg(
                1,
                Msg::new().varint(1, ROLE_TOOL).msg(
                    6,
                    Msg::new().msg(
                        1,
                        Msg::new()
                            .str(1, "call_1")
                            .str(2, "Shell")
                            .msg(3, json_value(&json!("Exit code: 0\na\nb"))),
                    ),
                ),
            )
            .msg(
                2,
                Msg::new()
                    .str(1, "Shell")
                    .str(2, "Run a command")
                    .msg(3, json_struct(&schema)),
            )
            .finish();
        let (messages, tools) = openai_turn(&req).unwrap();
        assert_eq!(
            messages[0],
            json!({"role": "system", "content": "You are an AI coding assistant"})
        );
        assert_eq!(
            messages[1]["content"][0]["text"],
            "<user_query>run ls</user_query>"
        );
        assert_eq!(
            messages[1]["content"][1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0"
        );
        assert_eq!(messages[2]["content"], "Running it.");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
        let a: Value = serde_json::from_str(
            messages[2]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(a, json!({"command": "ls", "limit": 40}));
        assert_eq!(
            messages[3],
            json!({"role": "tool", "tool_call_id": "call_1", "content": "Exit code: 0\na\nb"})
        );
        assert_eq!(tools[0]["function"]["name"], "Shell");
        assert_eq!(
            tools[0]["function"]["parameters"]["properties"]["command"]["type"],
            "string"
        );
    }

    #[test]
    fn a_streamed_answer_becomes_cursor_frames() {
        let mut a = Answer::new("req-0-abcd", "openai/gpt-5");
        let mut frames = Vec::new();
        for c in [
            json!({"choices": [{"delta": {"reasoning_content": "thinking"}}]}),
            json!({"choices": [{"delta": {"content": "I'll run "}}]}),
            json!({"choices": [{"delta": {"content": "ls."}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_9", "function": {"name": "Shell", "arguments": "{\"comm"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "and\":\"ls\"}"}}]}}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 20,
                   "prompt_tokens_details": {"cached_tokens": 64}}}),
        ] {
            frames.extend(a.chunk(&c));
        }
        frames.extend(a.finish());
        let msgs = decode(&frames);
        let cases: Vec<u32> = msgs
            .iter()
            .map(|m| {
                let (n, _) = case(m);
                if n == S_RESPONSE { inner(m).0 } else { 100 + n }
            })
            .collect();
        assert_eq!(
            cases,
            vec![
                R_THINKING,
                R_TEXT,
                R_TEXT,
                R_TOOL_CALL,
                R_TOOL_CALL,
                R_USAGE,
                R_EXTENDED_USAGE,
                R_INVOCATION_ID,
                R_INFO,
                100 + S_END
            ]
        );
        // Every frame carries the client's invocation id.
        for m in &msgs {
            assert_eq!(s(&case(m).1, 1), "req-0-abcd");
        }
        let (_, start) = inner(&msgs[3]);
        assert_eq!(
            (s(&start, 1), s(&start, 2), s(&start, 3)),
            ("call_9".into(), "Shell".into(), String::new())
        );
        let (_, done) = inner(&msgs[4]);
        assert_eq!(s(&done, 3), "{\"command\":\"ls\"}");
        assert_eq!(
            pb::get(&pb::fields(&done).unwrap(), 4).unwrap().varint(),
            Some(1)
        );
        let (_, usage) = inner(&msgs[5]);
        let u = pb::fields(&usage).unwrap();
        assert_eq!(pb::get(&u, 3).unwrap().varint(), Some(120));
        // The whole assistant message, for Cursor's history.
        let (_, info) = inner(&msgs[8]);
        assert_eq!(s(&info, 2), "openai/gpt-5");
        let msg = pb::fields(&info).unwrap();
        let msg = pb::get(&msg, 4).unwrap().bytes().unwrap().to_vec();
        assert_eq!(s(&msg, 3), "I'll run ls.");
        let call = pb::get(&pb::fields(&msg).unwrap(), 4)
            .unwrap()
            .bytes()
            .unwrap()
            .to_vec();
        let args = pb::get(&pb::fields(&call).unwrap(), 3)
            .unwrap()
            .bytes()
            .unwrap()
            .to_vec();
        assert_eq!(
            Value::Object(struct_json(&args, 0).unwrap()),
            json!({"command": "ls"})
        );
    }

    #[test]
    fn run_ready_names_the_gateway_model_and_offers_no_deltas() {
        let m = model("openai/gpt-5", "openai");
        let versions = ["cursor-0226".to_string(), "latest".to_string()];
        let (n, b) = case(&decode(&[run_ready(&m, "gpt-5", &versions)])[0]);
        assert_eq!(n, S_RUN_READY);
        let f = pb::fields(&b).unwrap();
        assert_eq!(s(pb::get(&f, 1).unwrap().bytes().unwrap(), 1), "gpt-5");
        let meta = pb::get(&f, 4).unwrap().bytes().unwrap().to_vec();
        assert_eq!(s(&meta, 2), "latest");
        assert_eq!(s(&meta, 44), "gpt-5");
        // No deltas (18), no compression (19), no resumption (31).
        for no in [18, 19, 31] {
            assert!(pb::get(&f, no).is_none(), "{no}");
        }
    }

    #[test]
    fn models_resolve_to_allowed_ones() {
        let list = AllowedModels {
            models: vec![
                model("openai/gpt-5", "openai"),
                model("anthropic/claude-sonnet-5-5", "anthropic"),
            ],
        };
        assert_eq!(
            resolve(&list, "claude-sonnet-5-5").unwrap().id,
            "anthropic/claude-sonnet-5-5"
        );
        assert_eq!(resolve(&list, "openai/gpt-5").unwrap().id, "openai/gpt-5");
        // Cursor's own model: the admin's default.
        assert_eq!(resolve(&list, "grok-4.7").unwrap().id, "openai/gpt-5");
        assert!(resolve(&AllowedModels::default(), "grok-4.7").is_none());
    }

    #[test]
    fn guardrail_blocks_are_permission_errors() {
        assert_eq!(
            code_for(StatusCode::from_u16(446).unwrap()),
            PERMISSION_DENIED
        );
        assert_eq!(code_for(StatusCode::TOO_MANY_REQUESTS), RESOURCE_EXHAUSTED);
        assert_eq!(code_for(StatusCode::BAD_GATEWAY), UNAVAILABLE);
    }

    #[test]
    fn the_picker_lists_only_gateway_models() {
        let list = AllowedModels {
            models: vec![
                AllowedModel {
                    display_name: Some("GPT-5".into()),
                    ..model("openai/gpt-5", "openai")
                },
                model("anthropic/claude-sonnet-5-5", "anthropic"),
                model("bedrock/claude-sonnet-5-5", "bedrock"),
            ],
        };
        let b = picker("/aiserver.v1.AiService/AvailableModels", &list).unwrap();
        let f = pb::fields(&b).unwrap();
        let names: Vec<String> = pb::all(&f, 2).map(|m| s(m.bytes().unwrap(), 1)).collect();
        // A name two providers share is told apart by its gateway id.
        assert_eq!(
            names,
            [
                "gpt-5",
                "anthropic/claude-sonnet-5-5",
                "bedrock/claude-sonnet-5-5"
            ]
        );
        let first = pb::all(&f, 2).next().unwrap().bytes().unwrap();
        assert_eq!(s(first, 17), "GPT-5");
        let variant = pb::get(&pb::fields(first).unwrap(), 30)
            .unwrap()
            .bytes()
            .unwrap()
            .to_vec();
        assert_eq!(s(&variant, 9), "gpt-5[]");
        assert_eq!(s(pb::get(&f, 4).unwrap().bytes().unwrap(), 1), "gpt-5");
        // Nothing locks the selection to a model the gateway does not have.
        assert!(pb::get(&f, 15).is_none());
        // What the user picks comes back as a model the gateway allows.
        for n in &names {
            assert!(list.models.contains(resolve(&list, n).unwrap()));
        }
        assert_eq!(
            resolve(&list, "bedrock/claude-sonnet-5-5")
                .unwrap()
                .provider,
            "bedrock"
        );
        let d = picker("/aiserver.v1.AiService/GetDefaultModel", &list).unwrap();
        assert_eq!(s(&d, 1), "gpt-5");
        let n = picker("/aiserver.v1.AiService/GetDefaultModelNudgeData", &list).unwrap();
        assert_eq!(
            s(
                pb::get(&pb::fields(&n).unwrap(), 5)
                    .unwrap()
                    .bytes()
                    .unwrap(),
                1
            ),
            "gpt-5"
        );
        assert!(picker("/aiserver.v1.AiService/StreamCpp", &list).is_none());
        assert!(
            picker(
                "/aiserver.v1.AiService/AvailableModels",
                &AllowedModels::default()
            )
            .is_none()
        );
    }

    #[test]
    fn sse_lines_split_anywhere() {
        let mut s = Sse::default();
        let mut got = s.push(b"data: {\"a\":1}\n\nda");
        got.extend(s.push(b"ta: [DONE]\r\n\r\n"));
        assert_eq!(got, vec!["{\"a\":1}", "[DONE]"]);
    }

    #[test]
    fn malformed_requests_are_errors() {
        assert!(openai_turn(&[0x0a, 0x05, 1]).is_err());
        // Nesting past the bound.
        let mut v = json!("x");
        for _ in 0..(MAX_DEPTH + 2) {
            v = json!([v]);
        }
        assert!(value_json(&json_value(&v).finish(), 0).is_err());
    }
}
