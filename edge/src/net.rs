//! Outgoing sockets. While TUN capture is on, our own connections carry a
//! routing mark so they take the normal route instead of looping back in.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use hyper::Uri;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::{TcpSocket, TcpStream};

/// Routing mark ("OG").
#[cfg(target_os = "linux")]
pub const MARK: u32 = 0x4f47;

static PROTECT: AtomicBool = AtomicBool::new(false);

/// macOS has no routing mark: a captured address's original interface, which
/// our own connections to it are bound to.
#[cfg(target_os = "macos")]
static EGRESS: std::sync::LazyLock<
    std::sync::RwLock<std::collections::HashMap<std::net::IpAddr, std::num::NonZeroU32>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(target_os = "macos")]
pub fn set_egress(a: std::net::IpAddr, interface: Option<&str>) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let mut map = EGRESS.write().unwrap();
    match interface {
        Some(name) => {
            let c = std::ffi::CString::new(name)?;
            // SAFETY: `c` is a valid NUL-terminated string for the call.
            let idx = unsafe { libc::if_nametoindex(c.as_ptr()) };
            let idx = std::num::NonZeroU32::new(idx).context("unknown interface")?;
            map.insert(a, idx);
        }
        None => {
            map.remove(&a);
        }
    }
    Ok(())
}

/// Mark every later connection (call before capture routes are installed).
pub fn protect_sockets() {
    PROTECT.store(true, Ordering::SeqCst);
}

pub async fn dial(addr: SocketAddr) -> io::Result<TcpStream> {
    let sock = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    if PROTECT.load(Ordering::SeqCst) {
        #[cfg(target_os = "linux")]
        socket2::SockRef::from(&sock).set_mark(MARK)?;
        #[cfg(target_os = "macos")]
        if let Some(idx) = EGRESS.read().unwrap().get(&addr.ip()).copied() {
            let s = socket2::SockRef::from(&sock);
            if addr.is_ipv4() {
                s.bind_device_by_index_v4(Some(idx))?;
            } else {
                s.bind_device_by_index_v6(Some(idx))?;
            }
        }
    }
    let s = tokio::time::timeout(Duration::from_secs(10), sock.connect(addr))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    s.set_nodelay(true)?;
    Ok(s)
}

pub async fn dial_host(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "host resolved to no address");
    for addr in tokio::net::lookup_host((host, port)).await? {
        match dial(addr).await {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[derive(Clone)]
pub struct Dialer;

impl tower_service::Service<Uri> for Dialer {
    type Response = TokioIo<TcpStream>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        Box::pin(async move {
            let host = uri.host().unwrap_or_default().trim_matches(['[', ']']);
            let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
                Some("http") => 80,
                _ => 443,
            });
            Ok(TokioIo::new(dial_host(host, port).await?))
        })
    }
}

pub type Body = BoxBody<Bytes, Box<dyn std::error::Error + Send + Sync>>;
pub type HttpClient = Client<HttpsConnector<Dialer>, Body>;

/// TLS client settings trusting the system roots, plus `extra` PEM (tests,
/// private gateway CAs).
pub fn client_tls(extra: Option<&std::path::Path>) -> anyhow::Result<rustls::ClientConfig> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if let Some(p) = extra {
        for c in CertificateDer::pem_file_iter(p)? {
            roots.add(c?)?;
        }
    }
    Ok(rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth())
}

/// `http1_only` is needed to carry WebSocket upgrades.
pub fn http_client(tls: rustls::ClientConfig, http1_only: bool) -> HttpClient {
    let b = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http();
    let conn = if http1_only {
        b.enable_http1().wrap_connector(Dialer)
    } else {
        b.enable_http1().enable_http2().wrap_connector(Dialer)
    };
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(60))
        .build(conn)
}
