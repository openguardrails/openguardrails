//! HTTP inside an intercepted connection: matching requests go to the gateway
//! with the device's virtual key, the rest to the vendor as they are.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, Uri, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use ogr_edge_proto::DomainRule;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::creds::{self, Credential};
use crate::engine::{Engine, Verdict, decide};
use crate::hello::strip_port;
use crate::net::Body;

pub struct Conn {
    pub app: String,
    pub host: String,
    pub dst: SocketAddr,
    pub tls: bool,
}

impl Conn {
    fn origin(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match (self.tls, self.dst.port()) {
            (true, 443) => format!("https://{host}"),
            (true, p) => format!("https://{host}:{p}"),
            (false, 80) => format!("http://{host}"),
            (false, p) => format!("http://{host}:{p}"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Upstream {
    /// Gateway path prefix; the caller's API key is replaced.
    Gateway(String),
    /// Gateway path prefix; the caller's token is the upstream credential.
    Subscription(String),
    Vendor,
}

pub fn choose(rule: &DomainRule, path: &str, cred: Credential) -> Upstream {
    match (rule.route(path), cred) {
        (None, _) => Upstream::Vendor,
        (Some(r), Credential::ApiKey) => match &r.target {
            Some(t) => Upstream::Gateway(t.clone()),
            None => Upstream::Vendor,
        },
        (Some(r), Credential::Subscription) => match &r.subscription_target {
            Some(t) => Upstream::Subscription(t.clone()),
            None => Upstream::Vendor,
        },
    }
}

const HOP: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];
const CREDENTIALS: &[&str] = &[
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "api-key",
    "cookie",
    "proxy-authorization",
    "openai-organization",
    "openai-project",
];
/// Chooses the gateway's provider; only a rule may set it.
const PROVIDER: &str = "x-model-provider";

pub(crate) fn strip_hop(h: &mut HeaderMap) {
    let named: Vec<String> = h
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    for n in HOP.iter().copied().chain(named.iter().map(String::as_str)) {
        h.remove(n);
    }
}

/// Headers for the gateway. Anything the app could use to talk to the gateway
/// as someone else (`x-ogr-*`, `x-forwarded-for`) is ours to set.
pub fn gateway_headers(
    h: &mut HeaderMap,
    keep_auth: bool,
    vk: Option<&str>,
    device: &str,
    conn: &Conn,
) {
    for n in CREDENTIALS {
        if !(keep_auth && *n == "authorization") {
            h.remove(*n);
        }
    }
    h.remove(PROVIDER);
    let ours: Vec<HeaderName> = h
        .keys()
        .filter(|k| k.as_str().starts_with("x-ogr-"))
        .cloned()
        .collect();
    for k in ours {
        h.remove(k);
    }
    let mut set = |k: &'static str, v: &str| {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(k, v);
        }
    };
    if let Some(vk) = vk {
        set("x-ogr-vk", vk);
    }
    // Log metadata (`x-ogr-lh-*`), named after Bifrost's log columns.
    set("x-ogr-lh-source", "edge");
    set("x-ogr-lh-app_key", &conn.app);
    set("x-ogr-lh-device_id", device);
    set("x-forwarded-for", &conn.dst.ip().to_string());
}

/// Drop `key=` (Google API keys travel in the query).
pub fn strip_query_key(q: &str) -> String {
    q.split('&')
        .filter(|kv| {
            !kv.split('=')
                .next()
                .unwrap_or("")
                .eq_ignore_ascii_case("key")
        })
        .collect::<Vec<_>>()
        .join("&")
}

pub async fn serve<S>(engine: Arc<Engine>, tls: S, conn: Arc<Conn>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let svc = service_fn(move |req| {
        let (engine, conn) = (engine.clone(), conn.clone());
        async move { Ok::<_, Infallible>(handle(engine, conn, req).await) }
    });
    let mut b = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    b.http1().title_case_headers(false);
    if let Err(e) = b
        .serve_connection_with_upgrades(TokioIo::new(tls), svc)
        .await
    {
        tracing::debug!(error = %e, "app connection ended");
    }
}

pub(crate) fn answer(status: StatusCode, msg: &str) -> Response<Body> {
    let body = serde_json::json!({
        "type": "error",
        "error": { "type": "edge_error", "message": msg },
    });
    let mut r = Response::new(
        Full::new(Bytes::from(body.to_string()))
            .map_err(|e| match e {})
            .boxed(),
    );
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

fn upgrade_requested<B>(req: &Request<B>) -> bool {
    req.headers().contains_key(header::UPGRADE)
}

async fn handle(engine: Arc<Engine>, conn: Arc<Conn>, req: Request<Incoming>) -> Response<Body> {
    // The host this connection was opened for; a different one would let a
    // request escape that host's rule.
    let authority = req
        .uri()
        .authority()
        .map(|a| a.as_str().to_string())
        .or_else(|| {
            req.headers()
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .map(String::from)
        })
        .unwrap_or_default();
    let name = strip_port(&authority).trim_end_matches('.');
    if !name.eq_ignore_ascii_case(&conn.host) {
        return answer(
            StatusCode::MISDIRECTED_REQUEST,
            "host does not match the connection",
        );
    }

    // Policy is re-read per request: connections outlive policy changes.
    let policy = engine.policy();
    let rule = policy
        .config
        .settings
        .rule(&conn.host, conn.dst.port(), conn.tls);
    // A remote MCP server this app may not use.
    if let Some(r) = engine.blocked_remote(&policy).into_iter().find(|r| {
        r.app == conn.app
            && r.host.eq_ignore_ascii_case(&conn.host)
            && r.port == conn.dst.port()
            && r.covers(req.uri().path())
    }) {
        return answer(
            StatusCode::FORBIDDEN,
            &crate::engine::denied_message(&r.name),
        );
    }
    if rule.is_none() {
        let upgrade = upgrade_requested(&req);
        return vendor(engine, conn, boxed(req), upgrade).await;
    }
    let upstream = match decide(&policy, rule, &conn.app) {
        Verdict::Block(_) => {
            return answer(
                StatusCode::FORBIDDEN,
                "blocked by your organization's policy",
            );
        }
        Verdict::Deny => {
            return answer(
                StatusCode::BAD_REQUEST,
                &crate::engine::denied_message(&conn.app),
            );
        }
        Verdict::Relay(_) => Upstream::Vendor,
        Verdict::Intercept => {
            use ogr_edge_proto::Inspect;
            let post = req.method() == hyper::Method::POST;
            match rule
                .and_then(|r| r.route(req.uri().path()))
                .and_then(|r| r.inspect)
            {
                // Claude Desktop's Chat: the gateway answers its turns.
                Some(Inspect::Claude) if conn.app == crate::claudechat::APP => {
                    return crate::claudechat::handle(engine, conn, req).await;
                }
                // Cursor's model calls: the gateway answers them.
                Some(Inspect::Cursor) => {
                    return crate::cursor::handle(engine, conn, req).await;
                }
                Some(Inspect::Cloudcode) if post => {
                    return crate::codeassist::handle(engine, conn, req).await;
                }
                Some(format) if post => return checked(engine, conn, req, format).await,
                _ => {}
            }
            match rule {
                Some(rule) => choose(rule, req.uri().path(), creds::classify(req.headers())),
                None => Upstream::Vendor,
            }
        }
    };
    let upgrade = upgrade_requested(&req);
    tracing::info!(
        app = %conn.app, host = %conn.host, method = %req.method(),
        path = req.uri().path(), ?upstream, "request"
    );

    let (prefix, keep_auth) = match upstream {
        Upstream::Vendor => return vendor(engine, conn, boxed(req), upgrade).await,
        // The picker shows what the gateway allows this device.
        Upstream::Gateway(p)
            if req.method() == hyper::Method::GET
                && let Some(list) = crate::models::Answer::for_target(&p, req.uri().path()) =>
        {
            let (status, body) = list.render(engine.models.get().as_deref());
            return json_response(status, body);
        }
        Upstream::Gateway(p) => (p, false),
        Upstream::Subscription(p) => (p, true),
    };
    if upgrade {
        // No governed WebSocket route yet; clients fall back to HTTP.
        return answer(
            StatusCode::UPGRADE_REQUIRED,
            "WebSocket is not available through the gateway; use HTTP",
        );
    }
    let mut url = format!("{}{}{}", engine.control.gateway, prefix, req.uri().path());
    if let Some(q) = req
        .uri()
        .query()
        .map(strip_query_key)
        .filter(|q| !q.is_empty())
    {
        url.push('?');
        url.push_str(&q);
    }
    let Ok(uri) = url.parse::<Uri>() else {
        return answer(StatusCode::BAD_REQUEST, "invalid request target");
    };
    let route = rule.and_then(|r| r.route(req.uri().path()));
    let (mut parts, body) = req.into_parts();
    parts.uri = uri;
    parts.version = Version::HTTP_11;
    parts.extensions.clear();
    strip_hop(&mut parts.headers);
    parts.headers.remove(header::HOST);
    gateway_headers(
        &mut parts.headers,
        keep_auth,
        policy.config.virtual_key.as_deref(),
        &engine.device_id,
        &conn,
    );
    // A subscription request has its own upstream.
    if !keep_auth
        && let Some(p) = route.and_then(|r| r.provider.as_deref())
        && let Ok(v) = HeaderValue::from_str(p)
    {
        parts.headers.insert(PROVIDER, v);
    }
    let req = Request::from_parts(parts, boxed_body(body));
    match engine.control.http.request(req).await {
        Ok(r) => respond(r),
        Err(e) => {
            // Never retried against the vendor: that would skip governance.
            tracing::warn!(error = %e, "gateway unreachable");
            answer(
                StatusCode::BAD_GATEWAY,
                "the OpenGuardrails gateway is unreachable",
            )
        }
    }
}

pub(crate) fn respond(r: Response<Incoming>) -> Response<Body> {
    let (mut parts, body) = r.into_parts();
    strip_hop(&mut parts.headers);
    parts.extensions.clear();
    parts.version = Version::HTTP_11;
    Response::from_parts(parts, boxed_body(body))
}

/// A plain function: inline in an `async fn`, this conversion keeps the
/// future from being provably `Send` behind `dyn Future + Send`.
fn boxed_body(b: Incoming) -> Body {
    b.map_err(Into::into).boxed()
}

pub(crate) fn boxed(req: Request<Incoming>) -> Request<Body> {
    req.map(boxed_body)
}

/// Largest request whose prompt is checked; chat requests are a few KB.
const INSPECT_LIMIT: usize = 4 << 20;

/// A chat app's own request: the guardrails see the prompt first, then the
/// vendor gets it (redacted when they say so), or the app shows a refusal.
async fn checked(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    req: Request<Incoming>,
    format: ogr_edge_proto::Inspect,
) -> Response<Body> {
    let (parts, body) = req.into_parts();
    match read_body(&conn, body, format).await {
        Ok(bytes) => checked_bytes(engine, conn, parts, bytes, format).await,
        Err(r) => *r,
    }
}

/// The request body, or the refusal to send when it cannot be read.
pub(crate) async fn read_body(
    conn: &Conn,
    body: Incoming,
    format: ogr_edge_proto::Inspect,
) -> Result<Bytes, Box<Response<Body>>> {
    match http_body_util::Limited::new(body, INSPECT_LIMIT)
        .collect()
        .await
    {
        Ok(c) => Ok(c.to_bytes()),
        Err(e) => {
            tracing::info!(app = %conn.app, host = %conn.host, error = %e, "prompt not readable");
            Err(Box::new(refused(
                format,
                "this request is too large to be checked by your organization's AI policy",
            )))
        }
    }
}

pub(crate) async fn checked_bytes(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    mut parts: hyper::http::request::Parts,
    bytes: Bytes,
    format: ogr_edge_proto::Inspect,
) -> Response<Body> {
    use crate::inspect;
    let encoded = parts
        .headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| v.as_bytes() != b"identity");
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let parsed = if encoded {
        None
    } else {
        inspect::Doc::parse(content_type, &bytes)
    };
    let mut out = bytes.clone();
    // An answer that will be read must come uncompressed.
    if crate::reply::reads(format, engine.policy().config.responses) {
        parts.headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
    }
    if let Some(mut doc) = parsed {
        let fields = inspect::prompt_fields(format, doc.json());
        let text = inspect::prompt_text(doc.json(), &fields);
        if !text.is_empty() {
            let ask = ogr_edge_proto::PromptInspect {
                app: conn.app.clone(),
                host: conn.host.clone(),
                format,
                content: text,
                output: false,
            };
            let verdict = match engine.control.inspect_prompt(&ask).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "cannot check a prompt");
                    let open =
                        engine.policy().config.settings.fail_mode == ogr_edge_proto::FailMode::Open;
                    if !open {
                        return refused(format, "the OpenGuardrails gateway is unreachable");
                    }
                    ogr_edge_proto::PromptVerdict {
                        allow: true,
                        ..Default::default()
                    }
                }
            };
            tracing::info!(app = %conn.app, host = %conn.host, allow = verdict.allow, "prompt checked");
            let why = if verdict.reason.is_empty() {
                "blocked by your organization's AI policy"
            } else {
                verdict.reason.as_str()
            };
            if !verdict.allow {
                return refused(format, why);
            }
            if let Some(r) = &verdict.replace {
                // A redaction that cannot be put back is not sent unredacted.
                if !inspect::replace(doc.json_mut(), &fields, r) {
                    return refused(format, why);
                }
                out = doc.encode();
                parts.headers.remove(header::CONTENT_LENGTH);
                parts
                    .headers
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
            }
        }
    } else if !bytes.is_empty() {
        tracing::debug!(app = %conn.app, host = %conn.host, "request has no readable prompt; not checked");
    }
    let req = Request::from_parts(parts, Full::new(out).map_err(|e| match e {}).boxed());
    let resp = vendor(engine.clone(), conn.clone(), req, false).await;
    crate::reply::answer(engine, conn, format, resp).await
}

pub(crate) fn refused(format: ogr_edge_proto::Inspect, message: &str) -> Response<Body> {
    let (status, body) = crate::inspect::refusal(format, message);
    json_response(status, body)
}

pub(crate) fn json_response(status: StatusCode, body: Bytes) -> Response<Body> {
    let mut r = Response::new(Full::new(body).map_err(|e| match e {}).boxed());
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

pub(crate) async fn vendor(
    engine: Arc<Engine>,
    conn: Arc<Conn>,
    mut req: Request<Body>,
    upgrade: bool,
) -> Response<Body> {
    let pq = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    let Ok(uri) = format!("{}{pq}", conn.origin()).parse::<Uri>() else {
        return answer(StatusCode::BAD_REQUEST, "invalid request target");
    };
    let client_side = upgrade.then(|| hyper::upgrade::on(&mut req));
    let (mut parts, body) = req.into_parts();
    parts.uri = uri;
    parts.version = Version::HTTP_11;
    parts.extensions.clear();
    if !upgrade {
        strip_hop(&mut parts.headers);
    }
    parts.headers.remove(header::HOST);
    let req = Request::from_parts(parts, body);
    let client = if upgrade {
        &engine.vendor_h1
    } else {
        &engine.vendor
    };
    let mut resp = match client.request(req).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(host = %conn.host, error = %e, "vendor unreachable");
            return answer(StatusCode::BAD_GATEWAY, "upstream is unreachable");
        }
    };
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS
        && let Some(client_side) = client_side
    {
        let server_side = hyper::upgrade::on(&mut resp);
        tokio::spawn(async move {
            if let (Ok(a), Ok(b)) = tokio::join!(client_side, server_side) {
                let (mut a, mut b) = (TokioIo::new(a), TokioIo::new(b));
                let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
            }
        });
        let (mut parts, body) = resp.into_parts();
        parts.extensions.clear();
        return Response::from_parts(parts, boxed_body(body));
    }
    respond(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_edge_proto::EdgeSettings;

    #[test]
    fn subscription_tokens_never_become_gateway_keys() {
        let mut rule = EdgeSettings::default().domains[0].clone();
        rule.routes[0].subscription_target = None;
        let c = |r: &DomainRule, p, cred| choose(r, p, cred);
        assert_eq!(
            c(&rule, "/v1/messages", Credential::ApiKey),
            Upstream::Gateway("/anthropic".into())
        );
        assert_eq!(
            c(&rule, "/v1/messages", Credential::Subscription),
            Upstream::Vendor
        );
        rule.routes[0].subscription_target = Some("/anthropic".into());
        assert_eq!(
            c(&rule, "/v1/messages", Credential::Subscription),
            Upstream::Subscription("/anthropic".into())
        );
        assert_eq!(
            c(&rule, "/api/oauth/usage", Credential::ApiKey),
            Upstream::Vendor
        );
    }

    #[test]
    fn gateway_headers_drop_credentials_and_spoofing() {
        let conn = Conn {
            app: "claude-code".into(),
            host: "api.anthropic.com".into(),
            dst: "203.0.113.9:443".parse().unwrap(),
            tls: true,
        };
        let make = || {
            let mut h = HeaderMap::new();
            for (k, v) in [
                ("authorization", "Bearer sk-ant-oat01-x"),
                ("x-api-key", "sk-ant"),
                ("cookie", "a=b"),
                ("x-ogr-vk", "sk-ogr-someone-else"),
                ("x-ogr-api-key-id", "k"),
                ("x-forwarded-for", "1.1.1.1"),
                ("x-model-provider", "someone-elses"),
                ("anthropic-version", "2023-06-01"),
            ] {
                h.insert(k, v.parse().unwrap());
            }
            h
        };
        let mut h = make();
        gateway_headers(&mut h, false, None, "dev1", &conn);
        for k in [
            "authorization",
            "x-api-key",
            "cookie",
            "x-ogr-vk",
            "x-ogr-api-key-id",
            "x-model-provider",
        ] {
            assert!(!h.contains_key(k), "{k}");
        }
        assert_eq!(h["x-forwarded-for"], "203.0.113.9");
        assert_eq!(h["x-ogr-lh-app_key"], "claude-code");
        assert!(h.contains_key("anthropic-version"));

        let mut h = make();
        gateway_headers(&mut h, true, Some("sk-ogr-vk"), "dev1", &conn);
        assert_eq!(h["authorization"], "Bearer sk-ant-oat01-x");
        assert_eq!(h["x-ogr-vk"], "sk-ogr-vk");
        assert!(!h.contains_key("x-api-key"));
    }

    #[test]
    fn google_query_keys_are_dropped() {
        assert_eq!(strip_query_key("key=abc&alt=sse"), "alt=sse");
        assert_eq!(strip_query_key("KEY=abc"), "");
        assert_eq!(strip_query_key("monkey=1"), "monkey=1");
    }
}
