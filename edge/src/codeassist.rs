//! Antigravity Desktop through the gateway (Bifrost Edge v0.9.4). Its language
//! server talks to Google's Code Assist API (`cloudcode-pa`, `v1internal`):
//! the model picker comes from `fetchAvailableModels`, and the chat from
//! `streamGenerateContent`, `generateContent` and `countTokens`, whose
//! `request` is a Gemini request. Edge lists the gateway's models instead of
//! Google's, and sends a request for one of them to the gateway's Gemini
//! route, wrapping the answers back in Code Assist's envelope. Sign-in,
//! onboarding and quota calls still go to Google.

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Request, Response, StatusCode, Uri, Version};
use ogr_edge_proto::{AllowedModels, Inspect};
use serde_json::{Map, Value, json};

use crate::engine::Engine;
use crate::net::Body;
use crate::proxy::{self, Conn};

/// The app whose model list and chat the gateway serves.
pub const APP: &str = "antigravity-desktop";

/// `exa.codeium_common_pb.Model` has placeholders `MODEL_PLACEHOLDER_M0` to
/// `M1650` for models the server defines. Edge takes them from this range.
const FIRST: u32 = 600;
const SPAN: u32 = 1000;

fn fnv1a(s: &str) -> u32 {
    s.bytes().fold(0x811c_9dc5u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// A placeholder for each model, the same one on every refresh unless two
/// names collide (then the later name, in sorted order, takes the next free).
pub fn placeholders(list: &AllowedModels) -> HashMap<String, String> {
    let mut ids: Vec<&str> = list.models.iter().map(|m| m.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut used = HashSet::new();
    let mut out = HashMap::new();
    for id in ids.into_iter().take(SPAN as usize) {
        let mut n = fnv1a(id) % SPAN;
        while !used.insert(n) {
            n = (n + 1) % SPAN;
        }
        out.insert(id.to_string(), format!("MODEL_PLACEHOLDER_M{}", FIRST + n));
    }
    out
}

/// `exa.codeium_common_pb.ModelProvider`, for the icon and grouping.
fn model_provider(provider: &str, name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    let has = |w: &str| n.contains(w) || provider.contains(w);
    if has("claude") || provider == "anthropic" {
        "MODEL_PROVIDER_ANTHROPIC"
    } else if has("gemini") || provider == "vertex" {
        "MODEL_PROVIDER_GOOGLE"
    } else if has("gpt")
        || (n.starts_with('o') && n[1..].starts_with(char::is_numeric))
        || provider == "openai"
        || provider == "azure"
    {
        "MODEL_PROVIDER_OPENAI"
    } else if has("grok") || provider == "xai" {
        "MODEL_PROVIDER_XAI"
    } else if has("deepseek") {
        "MODEL_PROVIDER_DEEPSEEK"
    } else if has("glm") || has("zhipu") {
        "MODEL_PROVIDER_GLM"
    } else if has("kimi") || has("moonshot") {
        "MODEL_PROVIDER_KIMI"
    } else {
        "MODEL_PROVIDER_UNSPECIFIED"
    }
}

/// Google's fields that describe its own models and would be wrong for ours.
const GOOGLE_ONLY: &[&str] = &[
    "beyondModelInfo",
    "modelExperiments",
    "modelExperimentIds",
    "ignoreExperimentNames",
    "betaWarningMessage",
    "beta",
    "preview",
    "tagTitle",
    "tagDescription",
    "vertexModelId",
    "modelUrl",
    "iconDetails",
    "recommended",
    "disabled",
    "isInternal",
];

/// The model list Antigravity shows: the gateway's models, described like one
/// of Google's Gemini models (`vendor`, when Google answered) so the app
/// sends them Gemini requests, which the gateway serves for any provider.
pub fn models_response(vendor: Option<&Value>, list: &AllowedModels) -> Value {
    let theirs = vendor.and_then(|v| v["models"].as_object());
    let template = theirs
        .and_then(|m| {
            m.values()
                .find(|d| d["apiProvider"] == "API_PROVIDER_GOOGLE_GEMINI")
                .or_else(|| m.values().next())
        })
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            json!({"supportsImages": true, "supportsPdf": true, "maxTokens": 1_000_000,
                   "maxOutputTokens": 65_536})
            .as_object()
            .cloned()
            .unwrap_or_default()
        });
    let enums = placeholders(list);
    let mut models = Map::new();
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for m in &list.models {
        let Some(e) = enums.get(&m.id) else { continue };
        let mut d = template.clone();
        for k in GOOGLE_ONLY {
            d.remove(*k);
        }
        d.insert(
            "displayName".into(),
            json!(m.display_name.clone().unwrap_or_else(|| m.id.clone())),
        );
        d.insert("description".into(), json!(m.id));
        d.insert("model".into(), json!(e));
        d.insert("apiProvider".into(), json!("API_PROVIDER_GOOGLE_GEMINI"));
        d.insert(
            "modelProvider".into(),
            json!(model_provider(&m.provider, m.name())),
        );
        // Quota is the gateway's budget, not Google's.
        d.insert("quotaInfo".into(), json!({"remainingFraction": 1}));
        models.insert(m.id.clone(), Value::Object(d));
        match groups.iter_mut().find(|(p, _)| *p == m.provider) {
            Some((_, ids)) => ids.push(m.id.clone()),
            None => groups.push((m.provider.clone(), vec![m.id.clone()])),
        }
    }
    let first = list
        .models
        .iter()
        .find(|m| models.contains_key(&m.id))
        .map(|m| m.id.clone());
    let one: Vec<String> = first.iter().cloned().collect();
    let mut out = vendor
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Lists that name Google's models (tab, image, search, …) go: those
    // models are not offered here.
    for k in [
        "deprecatedModelIds",
        "battleModeModelSorts",
        "tieredModelIds",
        "groupedModels",
        "sharedModelExperiments",
        "tabModelIds",
        "imageGenerationModelIds",
        "mqueryModelIds",
        "webSearchModelIds",
        "audioTranscriptionModelIds",
    ] {
        out.remove(k);
    }
    out.insert("models".into(), Value::Object(models));
    out.insert("defaultAgentModelId".into(), json!(first));
    out.insert(
        "agentModelSorts".into(),
        json!([{
            "displayName": "OpenGuardrails",
            "groups": groups.iter().map(|(p, ids)| json!({"displayName": p, "modelIds": ids})).collect::<Vec<_>>(),
        }]),
    );
    out.insert("commandModelIds".into(), json!(one));
    out.insert("commitMessageModelIds".into(), json!(one));
    Value::Object(out)
}

/// The gateway model a request names: by id, or by the placeholder that
/// stands for it. Google's own names are not the gateway's.
pub fn gateway_model(list: &AllowedModels, body: &Value) -> Option<String> {
    let named = body["model"]
        .as_str()
        .or_else(|| body["request"]["model"].as_str())?;
    // `models/x` and `projects/…/models/x` name the same model.
    let named = named.rsplit_once("models/").map_or(named, |(_, m)| m);
    if list.models.iter().any(|m| m.id == named) {
        return Some(named.to_string());
    }
    placeholders(list)
        .into_iter()
        .find(|(_, e)| e == named)
        .map(|(id, _)| id)
}

/// One Gemini answer in Code Assist's envelope.
pub fn wrap(event: &str, trace: &str) -> String {
    format!("{{\"response\":{event},\"traceId\":\"{trace}\"}}")
}

/// Rewrites a gateway SSE stream (`data: <gemini response>`) event by event.
#[derive(Default)]
pub struct Rewrap {
    buf: Vec<u8>,
    trace: String,
}

impl Rewrap {
    pub fn new(trace: String) -> Self {
        Self {
            buf: Vec::new(),
            trace,
        }
    }

    /// Whole events in `chunk` (and before it), wrapped; the rest waits.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((end, sep)) = find_event_end(&self.buf) {
            let event: Vec<u8> = self.buf.drain(..end + sep).collect();
            self.event(&event[..end], &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let rest = std::mem::take(&mut self.buf);
        let mut out = Vec::new();
        if !rest.iter().all(u8::is_ascii_whitespace) {
            self.event(&rest, &mut out);
        }
        out
    }

    fn event(&self, raw: &[u8], out: &mut Vec<u8>) {
        let text = String::from_utf8_lossy(raw);
        for line in text.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            // Errors are already in Google's shape; answers get the envelope.
            let line = if data.starts_with("{\"error\"") {
                data.to_string()
            } else {
                wrap(data, &self.trace)
            };
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(line.as_bytes());
            out.extend_from_slice(b"\r\n\r\n");
        }
    }
}

fn find_event_end(b: &[u8]) -> Option<(usize, usize)> {
    let lf = b.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2));
    let crlf = b.windows(4).position(|w| w == b"\r\n\r\n").map(|i| (i, 4));
    match (lf, crlf) {
        (Some(a), Some(c)) => Some(if a.0 < c.0 { a } else { c }),
        (a, c) => a.or(c),
    }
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

/// A Code Assist request from Antigravity Desktop, in gateway mode.
pub fn handle(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    req: Request<Incoming>,
) -> Pin<Box<dyn std::future::Future<Output = Response<Body>> + Send>> {
    Box::pin(serve(engine, conn, req))
}

async fn serve(engine: Arc<Engine>, conn: Arc<Conn>, req: Request<Incoming>) -> Response<Body> {
    let method = req
        .uri()
        .path()
        .rsplit_once(':')
        .map(|(_, m)| m.to_string())
        .unwrap_or_default();
    let ours = conn.app == APP;
    match method.as_str() {
        "fetchAvailableModels" if ours => return models(engine, conn, req).await,
        "streamGenerateContent" | "generateContent" | "countTokens" => {}
        _ => {
            return proxy::vendor(engine, conn, proxy::boxed(req), false).await;
        }
    }
    let (parts, body) = req.into_parts();
    let bytes = match proxy::read_body(&conn, body, Inspect::Cloudcode).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let target = ours
        .then(|| engine.models.get())
        .flatten()
        .zip(serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|(list, v)| gateway_model(&list, &v).map(|m| (m, v)));
    match target {
        Some((model, v)) => gateway(&engine, &conn, &parts, &method, &model, &v).await,
        // Google's own models: the prompt is checked, Google answers.
        None if method == "countTokens" => {
            proxy::vendor(engine, conn, Request::from_parts(parts, full(bytes)), false).await
        }
        None => proxy::checked_bytes(engine, conn, parts, bytes, Inspect::Cloudcode).await,
    }
}

/// Google's answer, with the gateway's models in place of Google's. Without a
/// model list Google's own is shown (and its requests are only checked).
async fn models(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    mut req: Request<Incoming>,
) -> Response<Body> {
    // A compressed answer could not be rewritten.
    req.headers_mut().remove(header::ACCEPT_ENCODING);
    let Some(list) = engine.models.get() else {
        return proxy::vendor(engine, conn, proxy::boxed(req), false).await;
    };
    let resp = proxy::vendor(engine, conn, proxy::boxed(req), false).await;
    let (mut parts, body) = resp.into_parts();
    let theirs = if parts.status.is_success()
        && parts
            .headers
            .get(header::CONTENT_ENCODING)
            .is_none_or(|v| v.as_bytes() == b"identity")
    {
        // Google's own short list; `Limited` here would keep this future from
        // being provably `Send`.
        body.collect()
            .await
            .ok()
            .and_then(|c| serde_json::from_slice::<Value>(&c.to_bytes()).ok())
    } else {
        None
    };
    let out = Bytes::from(models_response(theirs.as_ref(), &list).to_string());
    parts.status = StatusCode::OK;
    parts.headers.remove(header::CONTENT_ENCODING);
    parts.headers.remove(header::TRANSFER_ENCODING);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
    Response::from_parts(parts, full(out))
}

/// The request on the gateway's Gemini route, the answer in Code Assist's
/// envelope.
async fn gateway(
    engine: &Engine,
    conn: &Conn,
    parts: &hyper::http::request::Parts,
    method: &str,
    model: &str,
    body: &Value,
) -> Response<Body> {
    let stream = method == "streamGenerateContent";
    // The app's choice of SSE or a JSON array; the gateway is asked for SSE.
    let sse = parts
        .uri
        .query()
        .is_some_and(|q| q.split('&').any(|kv| kv == "alt=sse"));
    let url = format!(
        "{}/genai/v1beta/models/{model}:{method}{}",
        engine.control.gateway,
        if stream { "?alt=sse" } else { "" }
    );
    let Ok(uri) = url.parse::<Uri>() else {
        return proxy::answer(StatusCode::BAD_REQUEST, "invalid model name");
    };
    let inner = Bytes::from(body["request"].to_string());
    let mut headers = parts.headers.clone();
    proxy::strip_hop(&mut headers);
    for h in [
        header::HOST,
        header::CONTENT_LENGTH,
        header::ACCEPT_ENCODING,
        header::CONTENT_ENCODING,
    ] {
        headers.remove(h);
    }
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
    let mut req = Request::new(full(inner));
    *req.method_mut() = hyper::Method::POST;
    *req.uri_mut() = uri;
    *req.version_mut() = Version::HTTP_11;
    *req.headers_mut() = headers;
    tracing::info!(app = %conn.app, %model, method, "served by the gateway");
    let resp = match engine.control.http.request(req).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "gateway unreachable");
            return proxy::refused(
                Inspect::Cloudcode,
                "the OpenGuardrails gateway is unreachable",
            );
        }
    };
    if !resp.status().is_success() || method == "countTokens" {
        // Gemini's error shape is Code Assist's; so is a token count.
        return proxy::respond(resp);
    }
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let (mut rp, mut upstream) = resp.into_parts();
    rp.version = Version::HTTP_11;
    rp.extensions.clear();
    proxy::strip_hop(&mut rp.headers);
    rp.headers.remove(header::CONTENT_LENGTH);
    if !stream {
        let Ok(c) = upstream.collect().await else {
            return proxy::answer(StatusCode::BAD_GATEWAY, "the gateway's answer was cut off");
        };
        let out = Bytes::from(wrap(&String::from_utf8_lossy(&c.to_bytes()), &trace));
        rp.headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
        return Response::from_parts(rp, full(out));
    }
    rp.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if sse {
            "text/event-stream"
        } else {
            "application/json"
        }),
    );
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(async move {
        let mut w = Rewrap::new(trace);
        let mut first = true;
        // Without `alt=sse` the app reads one JSON array of answers.
        let emit = |events: Vec<u8>, first: &mut bool| -> Option<Bytes> {
            if sse {
                return (!events.is_empty()).then(|| Bytes::from(events));
            }
            let mut out = Vec::new();
            for line in String::from_utf8_lossy(&events).lines() {
                if let Some(d) = line.strip_prefix("data: ") {
                    out.extend_from_slice(if *first { b"[" } else { b",\r\n" });
                    out.extend_from_slice(d.as_bytes());
                    *first = false;
                }
            }
            (!out.is_empty()).then(|| Bytes::from(out))
        };
        loop {
            match upstream.frame().await {
                Some(Ok(f)) => {
                    if let Ok(d) = f.into_data()
                        && let Some(b) = emit(w.push(&d), &mut first)
                        && tx.send(Ok(b)).await.is_err()
                    {
                        return;
                    }
                }
                Some(Err(e)) => {
                    // Cut off: the app must not see a complete answer.
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    return;
                }
                None => break,
            }
        }
        if let Some(b) = emit(w.finish(), &mut first) {
            let _ = tx.send(Ok(b)).await;
        }
        if !sse {
            let _ = tx
                .send(Ok(Bytes::from_static(if first { b"[]" } else { b"]" })))
                .await;
        }
    });
    Response::from_parts(rp, Channel(rx).boxed())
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
                "gemini/gemini-3-pro",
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
    fn placeholders_are_distinct_and_stable() {
        let a = placeholders(&list());
        let mut more = list();
        more.models.push(AllowedModel {
            id: "xai/grok-4".into(),
            provider: "xai".into(),
            ..Default::default()
        });
        let b = placeholders(&more);
        for (id, e) in &a {
            assert_eq!(b[id], *e, "{id} keeps its placeholder");
            let n: u32 = e
                .strip_prefix("MODEL_PLACEHOLDER_M")
                .unwrap()
                .parse()
                .unwrap();
            assert!((FIRST..FIRST + SPAN).contains(&n));
        }
        let set: HashSet<_> = b.values().collect();
        assert_eq!(set.len(), b.len());
    }

    #[test]
    fn the_picker_lists_the_gateways_models_like_googles() {
        let google = json!({
            "models": {
                "gemini-3-pro-high": {"displayName": "Gemini 3 Pro (High)", "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
                    "model": "MODEL_PLACEHOLDER_M7", "promptTemplaterType": "PROMPT_TEMPLATER_TYPE_GEMINI",
                    "maxTokens": 1048576, "quotaInfo": {"remainingFraction": 0.2}, "recommended": true,
                    "modelExperiments": {"experiments": {}}},
                "claude-sonnet-4-5": {"displayName": "Claude Sonnet 4.5", "apiProvider": "API_PROVIDER_ANTHROPIC_VERTEX"}
            },
            "defaultAgentModelId": "gemini-3-pro-high",
            "tabModelIds": ["tab-flash-lite"],
            "commandModelIds": ["gemini-3-flash"],
            "experimentIds": [1, 2]
        });
        let v = models_response(Some(&google), &list());
        let m = v["models"].as_object().unwrap();
        assert_eq!(m.len(), 3);
        assert!(!m.contains_key("gemini-3-pro-high"));
        let c = &m["anthropic/claude-sonnet-4-5"];
        assert_eq!(c["displayName"], "anthropic/claude-sonnet-4-5");
        assert_eq!(c["apiProvider"], "API_PROVIDER_GOOGLE_GEMINI");
        assert_eq!(c["modelProvider"], "MODEL_PROVIDER_ANTHROPIC");
        assert_eq!(c["promptTemplaterType"], "PROMPT_TEMPLATER_TYPE_GEMINI");
        assert_eq!(c["maxTokens"], 1048576);
        assert_eq!(c["quotaInfo"]["remainingFraction"], 1);
        assert!(c.get("recommended").is_none() && c.get("modelExperiments").is_none());
        assert_ne!(c["model"], m["openai/gpt-5"]["model"]);
        assert_eq!(m["openai/gpt-5"]["modelProvider"], "MODEL_PROVIDER_OPENAI");
        assert_eq!(v["defaultAgentModelId"], "anthropic/claude-sonnet-4-5");
        assert_eq!(v["commandModelIds"], json!(["anthropic/claude-sonnet-4-5"]));
        assert!(v.get("tabModelIds").is_none());
        assert_eq!(v["experimentIds"], json!([1, 2]));
        let groups = &v["agentModelSorts"][0]["groups"];
        assert_eq!(groups.as_array().unwrap().len(), 3);
        assert_eq!(groups[1]["modelIds"], json!(["openai/gpt-5"]));
        // Without Google's answer, still a usable list.
        let v = models_response(None, &list());
        assert_eq!(v["models"].as_object().unwrap().len(), 3);
    }

    #[test]
    fn requests_name_gateway_models_by_id_or_placeholder() {
        let l = list();
        let e = placeholders(&l)["openai/gpt-5"].clone();
        let by = |m: &str| gateway_model(&l, &json!({"model": m, "request": {}}));
        assert_eq!(by("openai/gpt-5").as_deref(), Some("openai/gpt-5"));
        assert_eq!(by(&e).as_deref(), Some("openai/gpt-5"));
        assert_eq!(by("models/openai/gpt-5").as_deref(), Some("openai/gpt-5"));
        assert_eq!(by("gemini-3-pro-high"), None);
        let count = json!({"request": {"model": "models/gemini/gemini-3-pro", "contents": []}});
        assert_eq!(
            gateway_model(&l, &count).as_deref(),
            Some("gemini/gemini-3-pro")
        );
    }

    #[test]
    fn stream_events_get_the_envelope() {
        let mut w = Rewrap::new("t1".into());
        let a = w.push(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\r\n\r\ndata: {\"candi");
        assert_eq!(
            String::from_utf8(a).unwrap(),
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]},\"traceId\":\"t1\"}\r\n\r\n"
        );
        let b = w.push(b"dates\":[]}\n\n");
        assert!(
            String::from_utf8(b)
                .unwrap()
                .starts_with("data: {\"response\":{\"candidates\":[]}")
        );
        let c = w.push(b"data: {\"error\":{\"code\":403,\"message\":\"no\"}}\r\n\r\n");
        assert_eq!(
            String::from_utf8(c).unwrap(),
            "data: {\"error\":{\"code\":403,\"message\":\"no\"}}\r\n\r\n"
        );
        assert!(w.finish().is_empty());
        let mut w = Rewrap::new("t".into());
        w.push(b"data: {\"x\":1}");
        assert_eq!(
            String::from_utf8(w.finish()).unwrap(),
            "data: {\"response\":{\"x\":1},\"traceId\":\"t\"}\r\n\r\n"
        );
    }
}
