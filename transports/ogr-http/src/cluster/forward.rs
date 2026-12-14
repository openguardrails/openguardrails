//! Management writes go to the cluster leader.
//!
//! Replication alone is multi-writer (last writer wins per row), which loses
//! one of two concurrent edits of the same row and lets two nodes hand out
//! the same integer id. So a follower sends config writes (`POST`/`PUT`/
//! `PATCH`/`DELETE` on the management API) to the leader over the cluster
//! port; the leader runs them through its own router (same auth, RBAC and
//! audit) and replicates the result to every peer before answering. The
//! caller then reads its own write on any node.
//!
//! When the leader cannot be reached the write runs locally (availability
//! first) and replication reconciles it.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;

use super::{ForwardReq, ForwardResp, P_FORWARD};
use crate::state::SharedState;

/// Marks a request a peer forwarded (never forwarded again).
pub const FORWARDED_HEADER: &str = "x-ogr-cluster-forwarded";
/// On responses: the node that ran the write.
pub const RAN_ON_HEADER: &str = "x-ogr-cluster-node";

/// Config writes whose results live in replicated tables.
const FORWARD_PREFIXES: &[&str] = &[
    "/api/config",
    "/api/branding",
    "/api/proxy-config",
    "/api/governance/",
    "/api/providers",
    "/api/keys",
    "/api/models/",
    "/api/pricing/force-sync",
    "/api/guardrails/providers",
    "/api/guardrails/rules",
    "/api/guardrails/settings",
    "/api/mcp/client",
    "/api/mcp/tool-groups",
    "/api/mcp/virtual-mcps",
    "/api/oauth/config",
    "/api/plugins",
    "/api/relays",
    "/api/routing/",
    "/api/rss/",
    "/api/webhooks",
    "/api/agents",
    "/api/session/login",
    "/api/session/logout",
    "/scim/v2/",
];

/// Writes under those prefixes that are node-local or read-only.
const LOCAL: &[&str] = &[
    "/api/relays/usage-preview",
    "/api/relays/openapi-spec",
    "/api/routing/complexity-analyzer-status",
    // Request logs are node-local: an outcome runs where its log is (the handler asks
    // the peers, `on_peers`, when this node does not hold the log).
    "/api/routing/outcomes",
    "/api/webhooks/deliveries",
    "/api/agents/inspect",
    "/api/agents/history",
    "/api/agents/push-configs",
    "/api/governance/identity/preview",
];

pub fn forwardable(method: &Method, path: &str) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && FORWARD_PREFIXES.iter().any(|p| path.starts_with(p))
        && !LOCAL.iter().any(|p| path.starts_with(p))
        && !path.ends_with("/search")
}

const HOP: &[&str] = &[
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "proxy-connection",
];

pub fn copy_headers(h: &HeaderMap) -> Vec<(String, String)> {
    h.iter()
        .filter(|(k, _)| !HOP.contains(&k.as_str()))
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect()
}

/// Gateway middleware (outermost): forward config writes to the leader.
pub async fn middleware(State(state): State<SharedState>, req: Request, next: Next) -> Response {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    let Some(c) = state.cluster.get() else {
        return next.run(req).await;
    };
    if !c.s.forward_writes
        || req.headers().contains_key(FORWARDED_HEADER)
        || !forwardable(req.method(), req.uri().path())
        || c.is_leader()
    {
        return next.run(req).await;
    }
    let leader = c.leader();
    let Some(addr) = c
        .live_peers("forward:v1")
        .into_iter()
        .find(|p| p.node_id == leader)
        .map(|p| p.addr)
    else {
        // The leader is unknown or too old to take writes: run here.
        return next.run(req).await;
    };
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, super::transport::MAX_BODY).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response(),
    };
    let msg = ForwardReq {
        method: parts.method.to_string(),
        uri: parts
            .uri
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "/".into()),
        headers: copy_headers(&parts.headers),
        body: base64::engine::general_purpose::STANDARD.encode(&bytes),
    };
    let r: Result<ForwardResp, _> = c
        .client
        .post(&addr, P_FORWARD, &msg, std::time::Duration::from_secs(120))
        .await;
    match r {
        Ok(f) => {
            c.stats
                .forwarded
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            response_of(f, &leader)
        }
        Err(e) => {
            c.stats
                .forward_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(leader = %leader, error = %e, "forwarding a write to the cluster leader failed; running it here");
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
    }
}

/// A peer's answer as this node's response, marked with the node that ran it.
fn response_of(f: ForwardResp, node: &str) -> Response {
    let mut resp = Response::new(Body::from(
        base64::engine::general_purpose::STANDARD
            .decode(&f.body)
            .unwrap_or_default(),
    ));
    *resp.status_mut() = StatusCode::from_u16(f.status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (k, v) in f.headers {
        if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::try_from(v)) {
            resp.headers_mut().append(k, v);
        }
    }
    if let Ok(v) = HeaderValue::try_from(node) {
        resp.headers_mut().insert(RAN_ON_HEADER, v);
    }
    resp
}

/// Run a request about node-local data (a request log, its outcome) on the peers, when
/// this node does not hold it: every live peer runs it through its own router (same
/// auth and RBAC, marked forwarded so it goes no further), and the first answer that
/// is not 404 is the response. `None`: not clustered, the request came from a peer, or
/// no peer has it.
pub async fn on_peers(
    state: &crate::state::AppState,
    method: &Method,
    uri: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Option<Response> {
    let c = state.cluster.get()?;
    if headers.contains_key(FORWARDED_HEADER) {
        return None;
    }
    let peers = c.live_peers("forward:v1");
    if peers.is_empty() {
        return None;
    }
    let msg = ForwardReq {
        method: method.to_string(),
        uri: uri.to_string(),
        headers: copy_headers(headers),
        body: base64::engine::general_purpose::STANDARD.encode(body),
    };
    let t = c.timeout().max(std::time::Duration::from_secs(10));
    let answers = futures::future::join_all(peers.iter().map(|p| {
        let msg = &msg;
        async move {
            let r: Result<ForwardResp, _> = c.client.post(&p.addr, P_FORWARD, msg, t).await;
            (p.node_id.clone(), r)
        }
    }))
    .await;
    let (node, f) = answers.into_iter().find_map(|(node, r)| match r {
        Ok(f) if f.status != StatusCode::NOT_FOUND.as_u16() => Some((node, f)),
        Ok(_) => None,
        Err(e) => {
            tracing::debug!(peer = %node, error = %e, "asking a peer for node-local data failed");
            None
        }
    })?;
    c.stats
        .forwarded
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(response_of(f, &node))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_forwarded() {
        let f = |m: Method, p: &str| forwardable(&m, p);
        assert!(f(Method::POST, "/api/governance/virtual-keys"));
        assert!(f(Method::PUT, "/api/providers/openai"));
        assert!(f(Method::DELETE, "/api/guardrails/rules/3"));
        assert!(f(Method::POST, "/api/session/login"));
        assert!(!f(Method::GET, "/api/governance/virtual-keys"));
        assert!(!f(Method::POST, "/v1/chat/completions"));
        assert!(!f(Method::POST, "/api/logs/search"));
        assert!(!f(Method::DELETE, "/api/logs"));
        assert!(!f(Method::POST, "/api/cluster/diagnostics"));
        assert!(!f(Method::POST, "/api/relays/usage-preview"));
        assert!(!f(Method::POST, "/api/guardrails/evaluate"));
        assert!(!f(Method::POST, "/api/edge/enrollment-tokens"));
        let mut h = HeaderMap::new();
        h.insert("host", "x".parse().unwrap());
        h.insert("authorization", "Bearer t".parse().unwrap());
        assert_eq!(
            copy_headers(&h),
            vec![("authorization".into(), "Bearer t".into())]
        );
    }
}
