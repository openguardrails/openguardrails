//! AWS Bedrock via the Converse / ConverseStream API, signed with SigV4
//! (or a Bedrock API key sent as a bearer token).

use std::collections::HashMap;

use async_trait::async_trait;
use bytes::{Buf, BytesMut};
use futures::StreamExt;
use ogr_core::provider::ChunkStream;
use ogr_core::{Context, Key, Provider, ProviderConfig};
use ogr_schemas::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, Choice, ChunkChoice, Delta, FunctionCall,
    MessageContent, OgrError, Role, ToolCall, Usage,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::anthropic::{MIN_THINKING_BUDGET, parse_data_url};
use crate::common::{
    HttpClient, budget_from_effort, gen_id, network_error, now_secs, parse_args, parse_error,
};

const DEFAULT_REGION: &str = "us-east-1";

pub struct BedrockProvider {
    name: String,
    base_url: Option<String>,
    http: HttpClient,
}

/// Credentials resolved from a key's `bedrock_key_config`.
#[derive(Debug, Clone, Default)]
pub struct AwsCreds {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
    pub region: String,
}

/// Read a `SecretVar` (plain string, `{"value": …}`, or `env.VAR`).
fn secret(v: Option<&Value>) -> Option<String> {
    let s = match v? {
        Value::String(s) => s.clone(),
        Value::Object(o) => o.get("value")?.as_str()?.to_string(),
        _ => return None,
    };
    let s = match s.strip_prefix("env.") {
        Some(var) => std::env::var(var).ok()?,
        None => s,
    };
    (!s.is_empty()).then_some(s)
}

impl BedrockProvider {
    pub fn new(name: &str, config: &ProviderConfig) -> Result<Self, String> {
        Ok(Self {
            name: name.to_string(),
            base_url: config
                .network_config
                .base_url
                .clone()
                .filter(|b| !b.trim().is_empty())
                .map(|b| b.trim_end_matches('/').to_string()),
            http: HttpClient::new(config)?,
        })
    }

    fn creds(key: Option<&Key>) -> (Option<AwsCreds>, String) {
        let cfg = key.and_then(|k| k.extra.get("bedrock_key_config"));
        let region = secret(cfg.and_then(|c| c.get("region")))
            .or_else(|| std::env::var("AWS_REGION").ok())
            .unwrap_or_else(|| DEFAULT_REGION.into());
        let ak = secret(cfg.and_then(|c| c.get("access_key")));
        let sk = secret(cfg.and_then(|c| c.get("secret_key")));
        let creds = match (ak, sk) {
            (Some(access_key), Some(secret_key)) => Some(AwsCreds {
                access_key,
                secret_key,
                session_token: secret(cfg.and_then(|c| c.get("session_token"))),
                region: region.clone(),
            }),
            _ => None,
        };
        (creds, region)
    }

    fn model_id(key: Option<&Key>, model: &str) -> String {
        let cfg = key.and_then(|k| k.extra.get("bedrock_key_config"));
        let deployed = key
            .and_then(|k| {
                k.extra
                    .get("deployments")
                    .or_else(|| cfg?.get("deployments"))
            })
            .and_then(|d| d.get(model))
            .and_then(Value::as_str)
            .unwrap_or(model);
        match secret(cfg.and_then(|c| c.get("arn"))) {
            Some(arn) if !deployed.starts_with("arn:") => format!("{arn}/{deployed}"),
            _ => deployed.to_string(),
        }
    }

    fn url(&self, region: &str, model_id: &str, op: &str) -> String {
        let base = self
            .base_url
            .clone()
            .unwrap_or_else(|| format!("https://bedrock-runtime.{region}.amazonaws.com"));
        format!("{base}/model/{}/{op}", uri_encode(model_id, true))
    }

    async fn post(
        &self,
        key: Option<&Key>,
        model: &str,
        op: &str,
        body: &Value,
    ) -> Result<reqwest::Response, OgrError> {
        let (creds, region) = Self::creds(key);
        let url = self.url(&region, &Self::model_id(key, model), op);
        let payload = serde_json::to_vec(body).unwrap_or_default();
        let bearer = key.map(|k| k.value.clone()).filter(|v| !v.is_empty());
        if creds.is_none() && bearer.is_none() {
            return Err(OgrError::unauthorized(
                "bedrock key needs bedrock_key_config.access_key/secret_key or an API key value",
            ));
        }
        let stream = op == "converse-stream";
        self.http
            .send(stream, |c| {
                let mut rb = c
                    .post(&url)
                    .header("content-type", "application/json")
                    .body(payload.clone());
                if let Some(cr) = &creds {
                    let now = chrono::Utc::now();
                    for (k, v) in sigv4_headers(cr, "bedrock", "POST", &url, &payload, now) {
                        rb = rb.header(k, v);
                    }
                } else if let Some(b) = &bearer {
                    rb = rb.bearer_auth(b);
                }
                if stream {
                    rb = rb.header("accept", "application/vnd.amazon.eventstream");
                }
                rb
            })
            .await
    }
}

#[async_trait]
impl Provider for BedrockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn chat(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        let body = to_converse_request(req);
        let resp = self.post(key, &req.model, "converse", &body).await?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(network_error)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| parse_error(status, &bytes))?;
        Ok(from_converse_response(&v, &req.model))
    }

    async fn chat_stream(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChunkStream, OgrError> {
        let body = to_converse_request(req);
        let resp = self.post(key, &req.model, "converse-stream", &body).await?;
        let idle = self.http.stream_idle_timeout;
        let model = req.model.clone();
        let mut body = resp.bytes_stream();
        Ok(async_stream::stream! {
            let mut buf = BytesMut::new();
            let mut dec = ConverseStreamDecoder::new(&model);
            loop {
                let next = match tokio::time::timeout(idle, body.next()).await {
                    Ok(n) => n,
                    Err(_) => { yield Err(OgrError::upstream(504, "provider stream idle timeout", None)); return; }
                };
                match next {
                    Some(Ok(b)) => buf.extend_from_slice(&b),
                    Some(Err(e)) => { yield Err(network_error(e)); return; }
                    None => {
                        if let Err(e) = dec.check_end(&buf) { yield Err(e); }
                        return;
                    }
                }
                while let Some(frame) = next_frame(&mut buf) {
                    match frame {
                        Ok(f) => match dec.decode(&f) {
                            Ok(chunks) => for c in chunks { yield Ok(c); },
                            Err(e) => { yield Err(e); return; }
                        },
                        Err(e) => { yield Err(e); return; }
                    }
                }
            }
        }
        .boxed())
    }
}

// ================================================================ SigV4

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new()
        .chain_update(ipad)
        .chain_update(data)
        .finalize();
    Sha256::new()
        .chain_update(opad)
        .chain_update(inner)
        .finalize()
        .into()
}

/// RFC 3986 encoding as SigV4 expects (`/` kept unless `encode_slash`).
pub fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b'/' if !encode_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Headers (`authorization`, `x-amz-date`, optional `x-amz-security-token`)
/// signing a request with AWS Signature Version 4.
pub fn sigv4_headers(
    creds: &AwsCreds,
    service: &str,
    method: &str,
    url: &str,
    payload: &[u8],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let parsed = reqwest::Url::parse(url).expect("valid url");
    let host = match parsed.port() {
        Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or_default()),
        None => parsed.host_str().unwrap_or_default().to_string(),
    };
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    // Non-S3 services: each (already-encoded) path segment is encoded again.
    let canonical_uri = parsed
        .path()
        .split('/')
        .map(|seg| uri_encode(seg, true))
        .collect::<Vec<_>>()
        .join("/");
    let mut query: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (uri_encode(&k, true), uri_encode(&v, true)))
        .collect();
    query.sort();
    let canonical_query = query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let mut headers = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("host".to_string(), host),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if let Some(t) = &creds.session_token {
        headers.push(("x-amz-security-token".into(), t.clone()));
    }
    headers.sort();
    let canonical_headers: String = headers
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let payload_hash = hex::encode(Sha256::digest(payload));
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date}/{}/{service}/aws4_request", creds.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    let k_date = hmac_sha256(
        format!("AWS4{}", creds.secret_key).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, creds.region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));
    let mut out = vec![
        (
            "authorization".to_string(),
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
                creds.access_key
            ),
        ),
        ("x-amz-date".to_string(), amz_date),
    ];
    if let Some(t) = &creds.session_token {
        out.push(("x-amz-security-token".into(), t.clone()));
    }
    out
}

// ======================================================== AWS event stream

/// One decoded `application/vnd.amazon.eventstream` frame.
#[derive(Debug, Clone, Default)]
pub struct Frame {
    pub headers: HashMap<String, String>,
    pub payload: Vec<u8>,
}

/// Pop the next complete frame from `buf`, if any.
pub fn next_frame(buf: &mut BytesMut) -> Option<Result<Frame, OgrError>> {
    if buf.len() < 12 {
        return None;
    }
    let total = u32::from_be_bytes(buf[0..4].try_into().ok()?) as usize;
    let hlen = u32::from_be_bytes(buf[4..8].try_into().ok()?) as usize;
    if total < 16 || hlen + 16 > total {
        return Some(Err(OgrError::upstream(
            502,
            "malformed event stream frame",
            None,
        )));
    }
    if buf.len() < total {
        return None;
    }
    let frame = buf.split_to(total);
    let mut h = &frame[12..12 + hlen];
    let payload = frame[12 + hlen..total - 4].to_vec();
    let mut headers = HashMap::new();
    while h.has_remaining() {
        let nlen = h.get_u8() as usize;
        if h.remaining() < nlen + 1 {
            break;
        }
        let name = String::from_utf8_lossy(&h[..nlen]).into_owned();
        h.advance(nlen);
        let ty = h.get_u8();
        let skip = match ty {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => {
                if h.remaining() < 2 {
                    break;
                }
                let l = h.get_u16() as usize;
                if h.remaining() < l {
                    break;
                }
                if ty == 7 {
                    headers.insert(name, String::from_utf8_lossy(&h[..l]).into_owned());
                }
                h.advance(l);
                continue;
            }
            _ => break,
        };
        if h.remaining() < skip {
            break;
        }
        h.advance(skip);
    }
    Some(Ok(Frame { headers, payload }))
}

// ================================================== canonical → Converse

fn content_blocks(c: Option<&MessageContent>) -> Vec<Value> {
    match c {
        None => vec![],
        Some(MessageContent::Text(s)) if s.is_empty() => vec![],
        Some(MessageContent::Text(s)) => vec![json!({"text": s})],
        Some(MessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|p| match p.kind.as_str() {
                "text" | "input_text" => p
                    .text
                    .as_ref()
                    .filter(|t| !t.is_empty())
                    .map(|t| json!({"text": t})),
                "image_url" => {
                    let url = p.extra.get("image_url")?.get("url")?.as_str()?;
                    let (mime, data) = parse_data_url(url)?;
                    let format = mime
                        .strip_prefix("image/")
                        .unwrap_or("png")
                        .replace("jpg", "jpeg");
                    Some(json!({"image": {"format": format, "source": {"bytes": data}}}))
                }
                _ => None,
            })
            .collect(),
    }
}

pub fn to_converse_request(req: &ChatRequest) -> Value {
    let mut system = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let push = |messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = messages.last_mut()
            && last["role"] == role
            && let Some(a) = last["content"].as_array_mut()
        {
            a.extend(blocks);
            return;
        }
        messages.push(json!({"role": role, "content": blocks}));
    };
    for m in &req.messages {
        match m.role {
            Role::System | Role::Developer => system.extend(content_blocks(m.content.as_ref())),
            Role::User => push(&mut messages, "user", content_blocks(m.content.as_ref())),
            Role::Assistant => {
                let mut blocks = Vec::new();
                if let Some(details) = m.extra.get("reasoning_details").and_then(Value::as_array) {
                    for d in details {
                        if let (Some(t), Some(s)) = (
                            d.get("text").and_then(Value::as_str),
                            d.get("signature").and_then(Value::as_str),
                        ) {
                            blocks.push(json!({"reasoningContent":{"reasoningText":{"text": t, "signature": s}}}));
                        }
                    }
                }
                blocks.extend(content_blocks(m.content.as_ref()));
                for tc in m.tool_calls.iter().flatten() {
                    let mut input = parse_args(tc.function.arguments.as_deref());
                    if !input.is_object() {
                        input = json!({"input": input});
                    }
                    blocks.push(json!({"toolUse": {
                        "toolUseId": tc.id.clone().unwrap_or_else(|| gen_id("tooluse_")),
                        "name": tc.function.name.clone().unwrap_or_default(),
                        "input": input,
                    }}));
                }
                push(&mut messages, "assistant", blocks);
            }
            Role::Tool | Role::Function => {
                let parts = match &m.content {
                    Some(MessageContent::Parts(_)) => content_blocks(m.content.as_ref()),
                    _ => vec![],
                };
                // Several parts, or one that is not text, go as they are.
                let content = if parts.len() > 1 || parts.iter().any(|p| p.get("text").is_none()) {
                    Value::Array(parts)
                } else {
                    let text = m.text_content();
                    match serde_json::from_str::<Value>(&text) {
                        Ok(v @ Value::Object(_)) => json!([{"json": v}]),
                        _ => json!([{"text": text}]),
                    }
                };
                push(
                    &mut messages,
                    "user",
                    vec![
                        json!({"toolResult": {"toolUseId": m.tool_call_id.clone().unwrap_or_default(), "content": content}}),
                    ],
                );
            }
        }
    }
    let x = &req.extra;
    let mut body = Map::new();
    body.insert("messages".into(), Value::Array(messages));
    if !system.is_empty() {
        body.insert("system".into(), Value::Array(system));
    }
    let mut inf = Map::new();
    let max = x
        .get("max_completion_tokens")
        .or_else(|| x.get("max_tokens"))
        .and_then(Value::as_u64);
    if let Some(m) = max {
        inf.insert("maxTokens".into(), json!(m));
    }
    let effort = x.get("reasoning_effort").and_then(Value::as_str);
    let budget = x
        .get("reasoning_max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            effort.and_then(|e| budget_from_effort(e, MIN_THINKING_BUDGET, max.unwrap_or(8192)))
        });
    if let Some(b) = budget.filter(|b| *b > 0) {
        body.insert(
            "additionalModelRequestFields".into(),
            json!({"thinking": {"type":"enabled","budget_tokens": b}}),
        );
        if max.is_none_or(|m| m <= b) {
            inf.insert("maxTokens".into(), json!(b + 4096));
        }
    } else {
        if let Some(t) = x.get("temperature") {
            inf.insert("temperature".into(), t.clone());
        }
        if let Some(t) = x.get("top_p") {
            inf.insert("topP".into(), t.clone());
        }
    }
    match x.get("stop") {
        Some(Value::String(s)) => {
            inf.insert("stopSequences".into(), json!([s]));
        }
        Some(Value::Array(a)) if !a.is_empty() => {
            inf.insert("stopSequences".into(), Value::Array(a.clone()));
        }
        _ => {}
    }
    if !inf.is_empty() {
        body.insert("inferenceConfig".into(), Value::Object(inf));
    }
    let tool_choice = x.get("tool_choice");
    let none = tool_choice.and_then(Value::as_str) == Some("none");
    if let Some(tools) = req.tools.as_ref().filter(|_| !none) {
        let specs: Vec<Value> = tools
            .iter()
            .filter_map(|t| t.function.as_ref())
            .map(|f| {
                let mut schema = f
                    .parameters
                    .clone()
                    .unwrap_or_else(|| json!({"type":"object","properties":{}}));
                ogr_schemas::toolschema::flatten_root_composition(&mut schema);
                let mut s = json!({"name": f.name, "inputSchema": {"json": schema}});
                // Converse rejects an empty description.
                if let Some(d) = f.description.as_ref().filter(|d| !d.is_empty()) {
                    s["description"] = Value::String(d.clone());
                }
                json!({"toolSpec": s})
            })
            .collect();
        if !specs.is_empty() {
            let mut tc = json!({"tools": specs});
            let choice = match tool_choice {
                Some(Value::String(s)) if s == "required" => Some(json!({"any": {}})),
                Some(Value::String(s)) if s == "auto" => Some(json!({"auto": {}})),
                Some(Value::Object(o)) => o
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .map(|n| json!({"tool": {"name": n}})),
                _ => None,
            };
            if let Some(c) = choice {
                tc["toolChoice"] = c;
            }
            body.insert("toolConfig".into(), tc);
        }
    }
    Value::Object(body)
}

fn finish_from_converse(s: &str) -> &'static str {
    match s {
        "max_tokens" | "model_context_window_exceeded" => "length",
        "tool_use" => "tool_calls",
        "guardrail_intervened" | "content_filtered" => "content_filter",
        _ => "stop",
    }
}

fn usage_from_converse(u: &Value) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = n("cacheReadInputTokens");
    let cache_write = n("cacheWriteInputTokens");
    let prompt = n("inputTokens") + cache_read + cache_write;
    let completion = n("outputTokens");
    let mut extra = Map::new();
    extra.insert(
        "prompt_tokens_details".into(),
        json!({"cached_tokens": cache_read, "cache_creation_tokens": cache_write}),
    );
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        extra,
    }
}

pub fn from_converse_response(v: &Value, model: &str) -> ChatResponse {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut details = Vec::new();
    let mut calls = Vec::new();
    for b in v
        .pointer("/output/message/content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(t) = b.get("text").and_then(Value::as_str) {
            text.push_str(t);
        } else if let Some(tu) = b.get("toolUse") {
            calls.push(ToolCall {
                index: None,
                id: tu
                    .get("toolUseId")
                    .and_then(Value::as_str)
                    .map(String::from),
                kind: Some("function".into()),
                function: FunctionCall {
                    name: tu.get("name").and_then(Value::as_str).map(String::from),
                    arguments: Some(
                        tu.get("input")
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                            .to_string(),
                    ),
                },
            });
        } else if let Some(rt) = b.pointer("/reasoningContent/reasoningText") {
            let t = rt.get("text").and_then(Value::as_str).unwrap_or_default();
            reasoning.push_str(t);
            details.push(json!({"index": details.len(), "type":"reasoning.text","text": t,"signature": rt.get("signature")}));
        }
    }
    let mut msg = ChatMessage {
        role: Role::Assistant,
        content: Some(MessageContent::Text(text)),
        tool_calls: (!calls.is_empty()).then_some(calls),
        ..Default::default()
    };
    if !reasoning.is_empty() {
        msg.extra
            .insert("reasoning".into(), Value::String(reasoning));
        msg.extra
            .insert("reasoning_details".into(), Value::Array(details));
    }
    ChatResponse {
        id: gen_id("chatcmpl-"),
        object: "chat.completion".into(),
        created: now_secs(),
        model: model.to_string(),
        choices: vec![Choice {
            index: 0,
            message: msg,
            finish_reason: v
                .get("stopReason")
                .and_then(Value::as_str)
                .map(|s| finish_from_converse(s).to_string()),
            extra: Map::new(),
        }],
        usage: v.get("usage").map(usage_from_converse),
        extra: Map::new(),
    }
}

/// ConverseStream frames → canonical chunks.
pub struct ConverseStreamDecoder {
    id: String,
    model: String,
    created: u64,
    tool_index: HashMap<u64, u32>,
    next_tool: u32,
    finish: Option<String>,
}

impl ConverseStreamDecoder {
    pub fn new(model: &str) -> Self {
        Self {
            id: gen_id("chatcmpl-"),
            model: model.to_string(),
            created: now_secs(),
            tool_index: HashMap::new(),
            next_tool: 0,
            finish: None,
        }
    }

    fn chunk(&self, delta: Delta, finish: Option<String>) -> ChatChunk {
        ChatChunk {
            id: self.id.clone(),
            object: "chat.completion.chunk".into(),
            created: self.created,
            model: self.model.clone(),
            choices: vec![ChunkChoice {
                index: 0,
                delta,
                finish_reason: finish,
                extra: Map::new(),
            }],
            usage: None,
            extra: Map::new(),
            raw: None,
        }
    }

    fn check_end(&self, pending: &[u8]) -> Result<(), OgrError> {
        if self.finish.is_none() || !pending.is_empty() {
            return Err(OgrError::upstream(
                502,
                "Incomplete Bedrock Converse stream",
                None,
            ));
        }
        Ok(())
    }

    pub fn decode(&mut self, f: &Frame) -> Result<Vec<ChatChunk>, OgrError> {
        let mtype = f
            .headers
            .get(":message-type")
            .map(String::as_str)
            .unwrap_or("event");
        let v: Value = serde_json::from_slice(&f.payload).unwrap_or(Value::Null);
        if mtype != "event" {
            let kind = f
                .headers
                .get(":exception-type")
                .or_else(|| f.headers.get(":error-code"))
                .cloned()
                .unwrap_or_else(|| "exception".into());
            let status = match kind.as_str() {
                "throttlingException" => 429,
                "validationException" => 400,
                "serviceUnavailableException" => 503,
                "modelStreamErrorException" => 424,
                _ => 500,
            };
            let msg = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(&kind)
                .to_string();
            let mut e = OgrError::upstream(status, msg, Some(v));
            e.error.kind = Some(kind);
            return Err(e);
        }
        let ev = f
            .headers
            .get(":event-type")
            .map(String::as_str)
            .unwrap_or_default();
        let mut out = Vec::new();
        match ev {
            "messageStart" => out.push(self.chunk(
                Delta {
                    role: Some(Role::Assistant),
                    content: Some(String::new()),
                    ..Default::default()
                },
                None,
            )),
            "contentBlockStart" => {
                if let Some(tu) = v.pointer("/start/toolUse") {
                    let idx = v
                        .get("contentBlockIndex")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let ti = self.next_tool;
                    self.next_tool += 1;
                    self.tool_index.insert(idx, ti);
                    out.push(self.chunk(
                        Delta {
                            tool_calls: Some(vec![ToolCall {
                                index: Some(ti),
                                id: tu.get("toolUseId").and_then(Value::as_str).map(String::from),
                                kind: Some("function".into()),
                                function: FunctionCall {
                                    name: tu.get("name").and_then(Value::as_str).map(String::from),
                                    arguments: Some(String::new()),
                                },
                            }]),
                            ..Default::default()
                        },
                        None,
                    ));
                }
            }
            "contentBlockDelta" => {
                let idx = v
                    .get("contentBlockIndex")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let d = &v["delta"];
                if let Some(t) = d.get("text").and_then(Value::as_str) {
                    out.push(self.chunk(
                        Delta {
                            content: Some(t.into()),
                            ..Default::default()
                        },
                        None,
                    ));
                } else if let Some(input) = d.pointer("/toolUse/input").and_then(Value::as_str) {
                    let ti = self.tool_index.get(&idx).copied().unwrap_or(0);
                    out.push(self.chunk(
                        Delta {
                            tool_calls: Some(vec![ToolCall {
                                index: Some(ti),
                                function: FunctionCall {
                                    name: None,
                                    arguments: Some(input.into()),
                                },
                                ..Default::default()
                            }]),
                            ..Default::default()
                        },
                        None,
                    ));
                } else if let Some(rc) = d.get("reasoningContent") {
                    let mut delta = Delta::default();
                    if let Some(t) = rc.get("text").and_then(Value::as_str) {
                        delta
                            .extra
                            .insert("reasoning".into(), Value::String(t.into()));
                        delta.extra.insert(
                            "reasoning_details".into(),
                            json!([{"index": idx, "type":"reasoning.text","text": t}]),
                        );
                    }
                    if let Some(s) = rc.get("signature").and_then(Value::as_str) {
                        delta.extra.insert(
                            "reasoning_details".into(),
                            json!([{"index": idx, "type":"reasoning.text","signature": s}]),
                        );
                    }
                    out.push(self.chunk(delta, None));
                }
            }
            "messageStop" => {
                let f = v
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .map(|s| finish_from_converse(s).to_string());
                self.finish = f.clone();
                out.push(self.chunk(Delta::default(), f));
            }
            "metadata" => {
                if let Some(u) = v.get("usage") {
                    let mut c = self.chunk(Delta::default(), None);
                    c.choices.clear();
                    c.usage = Some(usage_from_converse(u));
                    out.push(c);
                }
            }
            _ => {}
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::ChunkAccumulator;

    #[test]
    fn hmac_rfc4231_case2() {
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn sigv4_is_deterministic_and_well_formed() {
        let creds = AwsCreds {
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: Some("tok".into()),
            region: "us-east-1".into(),
        };
        let now = chrono::DateTime::parse_from_rfc3339("2015-08-30T12:36:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let url =
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/anthropic.claude-3%3A0/converse";
        let h1 = sigv4_headers(&creds, "bedrock", "POST", url, b"{}", now);
        let h2 = sigv4_headers(&creds, "bedrock", "POST", url, b"{}", now);
        assert_eq!(h1, h2);
        let auth = &h1[0].1;
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/bedrock/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature="));
        assert_eq!(h1[1].1, "20150830T123600Z");
        assert_eq!(
            uri_encode("anthropic.claude-3:0", true),
            "anthropic.claude-3%3A0"
        );
    }

    fn frame(event: &str, payload: &Value) -> Vec<u8> {
        let mut headers = Vec::new();
        for (k, v) in [
            (":event-type", event),
            (":message-type", "event"),
            (":content-type", "application/json"),
        ] {
            headers.push(k.len() as u8);
            headers.extend_from_slice(k.as_bytes());
            headers.push(7);
            headers.extend_from_slice(&(v.len() as u16).to_be_bytes());
            headers.extend_from_slice(v.as_bytes());
        }
        let body = serde_json::to_vec(payload).unwrap();
        let total = 12 + headers.len() + body.len() + 4;
        let mut out = Vec::new();
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&headers);
        out.extend_from_slice(&body);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out
    }

    #[test]
    fn decodes_event_stream() {
        let mut bytes = Vec::new();
        bytes.extend(frame("messageStart", &json!({"role":"assistant"})));
        bytes.extend(frame(
            "contentBlockDelta",
            &json!({"contentBlockIndex":0,"delta":{"text":"Hi"}}),
        ));
        bytes.extend(frame(
            "contentBlockStart",
            &json!({"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"t1","name":"f"}}}),
        ));
        bytes.extend(frame(
            "contentBlockDelta",
            &json!({"contentBlockIndex":1,"delta":{"toolUse":{"input":"{\"a\":1}"}}}),
        ));
        bytes.extend(frame("messageStop", &json!({"stopReason":"tool_use"})));
        bytes.extend(frame(
            "metadata",
            &json!({"usage":{"inputTokens":3,"outputTokens":4,"totalTokens":7}}),
        ));
        let mut buf = BytesMut::new();
        let mut dec = ConverseStreamDecoder::new("m");
        // Bifrost #10823: incomplete provider streams must not be billed.
        assert!(dec.check_end(&[]).is_err());
        let mut acc = ChunkAccumulator::default();
        // feed in two pieces to exercise partial frames
        let (a, b) = bytes.split_at(30);
        for piece in [a, b] {
            buf.extend_from_slice(piece);
            while let Some(f) = next_frame(&mut buf) {
                for c in dec.decode(&f.unwrap()).unwrap() {
                    acc.push(&c);
                }
            }
        }
        assert!(dec.check_end(&buf).is_ok());
        assert!(dec.check_end(&[1]).is_err());
        let r = acc.finish();
        assert_eq!(r.choices[0].message.text_content(), "Hi");
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        let tc = &r.choices[0].message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.function.arguments.as_deref(), Some("{\"a\":1}"));
        assert_eq!(r.usage.unwrap().total_tokens, 7);
    }

    #[test]
    fn converse_request_mapping() {
        let req: ChatRequest = serde_json::from_value(json!({
            "model":"m","messages":[
                {"role":"system","content":"s"},
                {"role":"user","content":"hi"},
                {"role":"assistant","content":null,"tool_calls":[{"id":"t1","type":"function","function":{"name":"f","arguments":"{\"a\":1}"}}]},
                {"role":"tool","tool_call_id":"t1","content":"ok"}],
            "tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object"}}}],
            "tool_choice":"required","max_tokens":100,"temperature":0.1
        })).unwrap();
        let v = to_converse_request(&req);
        assert_eq!(v["system"][0]["text"], "s");
        assert_eq!(v["messages"][1]["content"][0]["toolUse"]["input"]["a"], 1);
        assert_eq!(
            v["messages"][2]["content"][0]["toolResult"]["toolUseId"],
            "t1"
        );
        assert_eq!(v["toolConfig"]["toolChoice"], json!({"any":{}}));
        assert_eq!(v["inferenceConfig"]["maxTokens"], 100);
        let r = from_converse_response(
            &json!({"output":{"message":{"role":"assistant","content":[{"text":"yo"},{"toolUse":{"toolUseId":"t2","name":"f","input":{}}}]}},"stopReason":"tool_use","usage":{"inputTokens":1,"outputTokens":2}}),
            "m",
        );
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(
            r.choices[0].message.tool_calls.as_ref().unwrap()[0]
                .id
                .as_deref(),
            Some("t2")
        );
    }

    // Bifrost #10078: images and several text parts in a tool result.
    #[test]
    fn tool_result_keeps_every_part() {
        let req: ChatRequest = serde_json::from_value(json!({"model":"m","messages":[
            {"role":"user","content":"x"},
            {"role":"assistant","tool_calls":[{"id":"t1","type":"function","function":{"name":"f","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"t1","content":[
                {"type":"text","text":"one"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,AAA"}},
                {"type":"text","text":"two"}]}]}))
        .unwrap();
        let v = to_converse_request(&req);
        assert_eq!(
            v["messages"][2]["content"][0]["toolResult"]["content"],
            json!([{"text":"one"},{"image":{"format":"png","source":{"bytes":"AAA"}}},{"text":"two"}])
        );
    }

    // Bifrost #10464: Converse rejects an empty tool description.
    #[test]
    fn empty_tool_description_is_omitted() {
        let req: ChatRequest = serde_json::from_value(
            json!({"model":"m","messages":[{"role":"user","content":"x"}],
            "tools":[{"type":"function","function":{"name":"f","description":"","parameters":{
                "type":"object","anyOf":[{"properties":{"a":{"type":"string"}}}]}}}]}),
        )
        .unwrap();
        let spec = &to_converse_request(&req)["toolConfig"]["tools"][0]["toolSpec"];
        assert!(spec.get("description").is_none());
        assert!(spec["inputSchema"]["json"].get("anyOf").is_none());
    }
}
