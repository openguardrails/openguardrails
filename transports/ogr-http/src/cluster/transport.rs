//! Node-to-node transport: JSON over HTTP on the cluster port, every request
//! signed with the shared cluster secret (HMAC-SHA256 over method, path,
//! timestamp and body), optionally over TLS (mutual TLS when a CA is set).
//!
//! Plain HTTP + JSON instead of gRPC: no protobuf toolchain in the build, the
//! cluster port can be probed with curl, and unknown fields are ignored by
//! design, which is what mixed-version rollouts need. Each peer gets its own
//! pooled keep-alive connection, so one slow peer does not hold up another.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use super::config::TlsConfig;

pub const AUTH_HEADER: &str = "x-ogr-cluster-auth";
/// Signatures older or newer than this are refused (clock skew + replay window).
const MAX_SKEW_SECS: i64 = 300;
pub const MAX_BODY: usize = 64 * 1024 * 1024;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn mac(secret: &str, ts: i64, node: &str, method: &str, path: &str, body: &[u8]) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
    m.update(
        format!(
            "v1\n{ts}\n{node}\n{method}\n{path}\n{}",
            hex(&Sha256::digest(body))
        )
        .as_bytes(),
    );
    hex(&m.finalize().into_bytes())
}

/// The auth header value for a request.
pub fn sign(secret: &str, node: &str, method: &str, path: &str, body: &[u8]) -> String {
    let ts = chrono::Utc::now().timestamp();
    format!(
        "v1:{ts}:{}:{node}",
        mac(secret, ts, node, method, path, body)
    )
}

/// Check an auth header; returns the signing node id.
pub fn verify(
    secret: &str,
    header: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<String, &'static str> {
    let mut it = header.splitn(4, ':');
    let (Some("v1"), Some(ts), Some(sig), Some(node)) =
        (it.next(), it.next(), it.next(), it.next())
    else {
        return Err("malformed cluster auth header");
    };
    let ts: i64 = ts.parse().map_err(|_| "malformed cluster auth timestamp")?;
    if (chrono::Utc::now().timestamp() - ts).abs() > MAX_SKEW_SECS {
        return Err("cluster auth timestamp out of range (check clocks)");
    }
    let want = mac(secret, ts, node, method, path, body);
    // Constant-time compare.
    let ok = want.len() == sig.len()
        && want
            .bytes()
            .zip(sig.bytes())
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            == 0;
    if ok {
        Ok(node.to_string())
    } else {
        Err("bad cluster signature (is the cluster secret the same on every node?)")
    }
}

/// The node id a verified request came from.
#[derive(Clone, Debug)]
pub struct PeerId(pub String);

/// Middleware: refuse requests without a valid signature.
pub async fn authenticate(secret: Arc<str>, req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(_) => {
            return (axum::http::StatusCode::PAYLOAD_TOO_LARGE, "body too large").into_response();
        }
    };
    let header = parts
        .headers
        .get(AUTH_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let path = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    match verify(&secret, header, parts.method.as_str(), path, &bytes) {
        Ok(node) => {
            let mut req = Request::from_parts(parts, Body::from(bytes));
            req.extensions_mut().insert(PeerId(node));
            next.run(req).await
        }
        Err(e) => {
            tracing::warn!(error = e, "refused cluster request");
            (axum::http::StatusCode::UNAUTHORIZED, e).into_response()
        }
    }
}

#[derive(Debug)]
pub enum PeerError {
    /// Could not reach the peer.
    Transport(String),
    /// The peer does not know this message (older version).
    Unsupported,
    /// The peer answered with an error.
    Status(u16, String),
}

impl std::fmt::Display for PeerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "{e}"),
            Self::Unsupported => write!(f, "not supported by the peer's version"),
            Self::Status(s, b) => write!(f, "peer answered {s}: {b}"),
        }
    }
}

/// Signed requests to peers.
pub struct PeerClient {
    http: reqwest::Client,
    scheme: &'static str,
    secret: String,
    node: String,
}

impl PeerClient {
    pub fn new(
        node: &str,
        secret: &str,
        dial: Duration,
        tls: Option<&TlsConfig>,
    ) -> anyhow::Result<Self> {
        let mut b = reqwest::Client::builder()
            .connect_timeout(dial)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true);
        let mut scheme = "http";
        if let Some(t) = tls {
            scheme = "https";
            if !t.ca_file.is_empty() {
                let ca = std::fs::read(&t.ca_file)?;
                // Trust the cluster CA only; peers are addressed by IP, so
                // names are not checked (the CA vouches for the node).
                b = b
                    .tls_certs_only(reqwest::Certificate::from_pem_bundle(&ca)?)
                    .tls_danger_accept_invalid_hostnames(true);
                // Present our certificate: mutual TLS.
                let mut pem = std::fs::read(&t.cert_file)?;
                pem.extend_from_slice(b"\n");
                pem.extend_from_slice(&std::fs::read(&t.key_file)?);
                b = b.identity(reqwest::Identity::from_pem(&pem)?);
            }
        }
        Ok(Self {
            http: b.build()?,
            scheme,
            secret: secret.to_string(),
            node: node.to_string(),
        })
    }

    async fn send(
        &self,
        method: reqwest::Method,
        addr: &str,
        path: &str,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Bytes, PeerError> {
        let auth = sign(&self.secret, &self.node, method.as_str(), path, &body);
        let r = self
            .http
            .request(method, format!("{}://{addr}{path}", self.scheme))
            .header(AUTH_HEADER, auth)
            .header("content-type", "application/json")
            .timeout(timeout)
            .body(body)
            .send()
            .await
            .map_err(|e| PeerError::Transport(e.to_string()))?;
        let status = r.status().as_u16();
        let bytes = r
            .bytes()
            .await
            .map_err(|e| PeerError::Transport(e.to_string()))?;
        match status {
            200..=299 => Ok(bytes),
            404 | 405 => Err(PeerError::Unsupported),
            s => Err(PeerError::Status(
                s,
                String::from_utf8_lossy(&bytes).chars().take(300).collect(),
            )),
        }
    }

    pub async fn post<T: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        addr: &str,
        path: &str,
        body: &T,
        timeout: Duration,
    ) -> Result<R, PeerError> {
        let body = serde_json::to_vec(body).map_err(|e| PeerError::Transport(e.to_string()))?;
        let bytes = self
            .send(reqwest::Method::POST, addr, path, body, timeout)
            .await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| PeerError::Transport(format!("bad response: {e}")))
    }

    pub async fn get_bytes(
        &self,
        addr: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<Bytes, PeerError> {
        self.send(reqwest::Method::GET, addr, path, Vec::new(), timeout)
            .await
    }
}

/// Server TLS from PEM files; with a CA, client certificates are required.
pub fn server_tls(t: &TlsConfig) -> anyhow::Result<Arc<rustls::ServerConfig>> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(&t.cert_file)?.collect::<Result<_, _>>()?;
    let key = PrivateKeyDer::from_pem_file(&t.key_file)?;
    let b = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let b = if t.ca_file.is_empty() {
        b.with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        for c in CertificateDer::pem_file_iter(&t.ca_file)? {
            roots.add(c?)?;
        }
        let v =
            rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()?;
        b.with_client_cert_verifier(v)
    };
    let mut cfg = b.with_single_cert(certs, key)?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Serve the cluster router until `stop` fires.
pub async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let Some(tls) = tls else {
        let r = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop.wait_for(|s| *s).await;
        })
        .await;
        if let Err(e) = r {
            tracing::error!(error = %e, "cluster server stopped");
        }
        return;
    };
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    loop {
        let (tcp, addr) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "cluster accept failed");
                    continue;
                }
            },
            _ = stop.wait_for(|s| *s) => return,
        };
        let acceptor = acceptor.clone();
        let svc = app.clone().layer(axum::Extension(ConnectInfo(addr)));
        tokio::spawn(async move {
            let Ok(stream) = acceptor.accept(tcp).await else {
                return;
            };
            let svc = hyper_util::service::TowerToHyperService::new(svc);
            let _ =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                    .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify() {
        let h = sign("s3cret-s3cret-s3", "a", "POST", "/cluster/v1/x", b"{}");
        assert_eq!(
            verify("s3cret-s3cret-s3", &h, "POST", "/cluster/v1/x", b"{}"),
            Ok("a".into())
        );
        assert!(verify("other-secret-xxxx", &h, "POST", "/cluster/v1/x", b"{}").is_err());
        assert!(
            verify("s3cret-s3cret-s3", &h, "POST", "/cluster/v1/x", b"{ }").is_err(),
            "body bound"
        );
        assert!(
            verify("s3cret-s3cret-s3", &h, "POST", "/cluster/v1/y", b"{}").is_err(),
            "path bound"
        );
        assert!(
            verify("s3cret-s3cret-s3", &h, "GET", "/cluster/v1/x", b"{}").is_err(),
            "method bound"
        );
        let old = format!(
            "v1:1:{}:a",
            mac("s3cret-s3cret-s3", 1, "a", "POST", "/p", b"")
        );
        assert!(
            verify("s3cret-s3cret-s3", &old, "POST", "/p", b"")
                .unwrap_err()
                .contains("timestamp")
        );
        assert!(verify("k", "garbage", "GET", "/", b"").is_err());
        // Node ids may contain colons.
        let h = sign("k", "host:10101", "GET", "/", b"");
        assert_eq!(verify("k", &h, "GET", "/", b""), Ok("host:10101".into()));
    }
}
