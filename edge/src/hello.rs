//! Read a TLS ClientHello, or the head of a plain HTTP request, without
//! consuming it.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};

const MAX_HELLO: usize = 64 * 1024;

pub struct Hello {
    /// Everything read so far; must be replayed to whoever speaks next.
    pub bytes: Vec<u8>,
    pub tls: bool,
    /// SNI, or the Host header of a plain HTTP request (without port).
    pub host: Option<String>,
}

/// Never fails on content: anything unrecognized has no host and is
/// relayed. Reads no more than needed to decide.
pub async fn peek<S: AsyncRead + Unpin>(s: &mut S) -> io::Result<Hello> {
    let mut bytes = Vec::new();
    let mut acceptor = rustls::server::Acceptor::default();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut buf = vec![0u8; 8192];
    loop {
        let n = match tokio::time::timeout_at(deadline, s.read(&mut buf)).await {
            Ok(n) => n?,
            Err(_) => 0, // a server-speaks-first protocol: relay it
        };
        bytes.extend_from_slice(&buf[..n]);
        let done = |bytes, host| {
            Ok(Hello {
                bytes,
                tls: true,
                host,
            })
        };
        if n == 0 || bytes.len() > MAX_HELLO {
            return done(bytes, None);
        }
        // 0x16: TLS handshake record.
        if bytes.first() != Some(&0x16) {
            match http_host(&bytes) {
                HttpHead::Partial => continue,
                HttpHead::Not => return done(bytes, None),
                HttpHead::Host(host) => {
                    return Ok(Hello {
                        bytes,
                        tls: false,
                        host,
                    });
                }
            }
        }
        let mut chunk = &buf[..n];
        while !chunk.is_empty() {
            if acceptor.read_tls(&mut chunk).is_err() {
                return done(bytes, None);
            }
            match acceptor.accept() {
                Ok(Some(a)) => {
                    let sni = a.client_hello().server_name().map(str::to_ascii_lowercase);
                    return done(bytes, sni);
                }
                Ok(None) => {}
                Err(_) => return done(bytes, None),
            }
        }
    }
}

enum HttpHead {
    Partial,
    Not,
    Host(Option<String>),
}

/// The Host of an HTTP/1 request head.
fn http_host(b: &[u8]) -> HttpHead {
    let method_len = b.iter().take_while(|c| c.is_ascii_uppercase()).count();
    let rest = &b[method_len..];
    if method_len == 0 || method_len > 16 || rest.first().is_some_and(|c| *c != b' ') {
        return HttpHead::Not;
    }
    let Some(end) = b.windows(4).position(|w| w == b"\r\n\r\n") else {
        return HttpHead::Partial;
    };
    let head = String::from_utf8_lossy(&b[..end]);
    let mut lines = head.split("\r\n");
    if !lines.next().is_some_and(|l| l.contains(" HTTP/1.")) {
        return HttpHead::Not;
    }
    let host = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| strip_port(v.trim()).to_ascii_lowercase());
    HttpHead::Host(host)
}

/// `host`, `host:port`, `[v6]:port` → host.
pub fn strip_port(h: &str) -> &str {
    if let Some(v6) = h.strip_prefix('[') {
        return v6.split(']').next().unwrap_or(v6);
    }
    match h.rsplit_once(':') {
        Some((name, p)) if !name.contains(':') && p.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => h,
    }
}

/// A stream that yields `prefix` before its own bytes.
pub struct Prefixed<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> Prefixed<S> {
    pub fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = &mut *self;
        if me.pos < me.prefix.len() {
            let n = buf.remaining().min(me.prefix.len() - me.pos);
            buf.put_slice(&me.prefix[me.pos..me.pos + n]);
            me.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut me.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, b)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn non_tls_is_kept_for_replay() {
        let mut s: &[u8] = b"SSH-2.0-x\r\n";
        let h = peek(&mut s).await.unwrap();
        assert_eq!((h.bytes.as_slice(), h.host), (&b"SSH-2.0-x\r\n"[..], None));
    }

    #[tokio::test]
    async fn plain_http_host() {
        let req = b"POST /v1/x HTTP/1.1\r\nhost: 10.9.0.1:56691\r\n\r\nbody";
        let (mut a, mut b) = tokio::io::duplex(5);
        tokio::spawn(async move {
            let _ = tokio::io::AsyncWriteExt::write_all(&mut a, req).await;
        });
        let h = peek(&mut b).await.unwrap();
        assert!(!h.tls);
        assert_eq!(h.host.as_deref(), Some("10.9.0.1"));
        assert!(req.starts_with(&h.bytes));
        assert_eq!(strip_port("[::1]:80"), "::1");
        assert_eq!(strip_port("a.b"), "a.b");
    }

    #[tokio::test]
    async fn sni_across_split_reads() {
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        let cfg = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let mut c = rustls::ClientConnection::new(
            std::sync::Arc::new(cfg),
            "api.anthropic.com".try_into().unwrap(),
        )
        .unwrap();
        let mut hello = Vec::new();
        c.write_tls(&mut hello).unwrap();
        let (mut a, mut b) = tokio::io::duplex(7);
        let sent = hello.clone();
        tokio::spawn(async move {
            tokio::io::AsyncWriteExt::write_all(&mut a, &sent)
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let h = peek(&mut b).await.unwrap();
        assert_eq!(h.host.as_deref(), Some("api.anthropic.com"));
        assert_eq!(h.bytes, hello);
    }
}
