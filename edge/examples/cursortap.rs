//! Development tool: record Cursor's traffic to its own servers, to learn the
//! agent protocol Edge has to serve. Not part of Edge.
//!
//! An HTTPS proxy on 127.0.0.1 that opens `*.cursor.sh` with its own CA and
//! tunnels everything else untouched. Each request becomes one JSON-lines
//! file: headers (credentials removed) and every body chunk, both ways, with
//! timestamps. Start Cursor with:
//!
//! ```text
//! HTTPS_PROXY=http://127.0.0.1:8899 NODE_EXTRA_CA_CERTS=<out>/ca.pem \
//!   "/Applications/Grok Build.app/Contents/MacOS/Cursor"
//! ```
//!
//! `cargo run -p ogr-edge --example cursortap -- <out-dir> [port]`

use std::convert::Infallible;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap};
use hyper::{Request, Response, Uri, Version};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type Body = http_body_util::combinators::BoxBody<Bytes, Box<dyn std::error::Error + Send + Sync>>;
type Upstream = Client<hyper_rustls::HttpsConnector<Dial>, Body>;

/// Where outbound connections go: straight out, or through the machine's own
/// proxy (`UPSTREAM_PROXY=host:port`) with CONNECT.
#[derive(Clone)]
struct Dial(Option<String>);

impl Dial {
    async fn open(&self, target: &str) -> std::io::Result<TcpStream> {
        let Some(proxy) = &self.0 else {
            return TcpStream::connect(target).await;
        };
        let mut s = TcpStream::connect(proxy).await?;
        s.write_all(format!("CONNECT {target} HTTP/1.1\r\nhost: {target}\r\n\r\n").as_bytes())
            .await?;
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if s.read(&mut b).await? == 0 {
                return Err(std::io::Error::other("proxy closed"));
            }
            head.push(b[0]);
        }
        if !head.starts_with(b"HTTP/1.1 200") && !head.starts_with(b"HTTP/1.0 200") {
            return Err(std::io::Error::other(
                String::from_utf8_lossy(&head).into_owned(),
            ));
        }
        Ok(s)
    }
}

impl tower_service::Service<Uri> for Dial {
    type Response = TokioIo<TcpStream>;
    type Error = std::io::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<Self::Response>> + Send>,
    >;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let d = self.clone();
        Box::pin(async move {
            let host = uri.host().unwrap_or_default();
            let port = uri.port_u16().unwrap_or(443);
            d.open(&format!("{host}:{port}")).await.map(TokioIo::new)
        })
    }
}

struct Tap {
    out: PathBuf,
    seq: AtomicU64,
    ca: rcgen::Issuer<'static, rcgen::KeyPair>,
    leaf_key: rcgen::KeyPair,
    leaves: Mutex<std::collections::HashMap<String, Arc<rustls::ServerConfig>>>,
    upstream: Upstream,
    dial: Dial,
}

/// Credentials are never written down.
const SECRET: &[&str] = &[
    "authorization",
    "cookie",
    "set-cookie",
    "proxy-authorization",
    "x-api-key",
];

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn headers(h: &HeaderMap) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for (k, v) in h {
        let v = if SECRET.contains(&k.as_str()) {
            format!("<{} bytes>", v.len())
        } else {
            String::from_utf8_lossy(v.as_bytes()).into_owned()
        };
        out.insert(k.as_str().into(), v.into());
    }
    out.into()
}

#[derive(Clone)]
struct Log(Arc<Mutex<std::fs::File>>);

impl Log {
    fn write(&self, ev: &str, mut v: serde_json::Value) {
        v["t"] = (now_ms() as u64).into();
        v["ev"] = ev.into();
        let mut f = self.0.lock().unwrap();
        let _ = writeln!(f, "{v}");
        let _ = f.flush();
    }

    /// The body, passed on unchanged, every frame logged under `side`.
    fn tee(&self, side: &'static str, b: Incoming) -> Body {
        let log = self.clone();
        b.map_frame(move |f| {
            if let Some(d) = f.data_ref() {
                log.write(
                    &format!("{side}_data"),
                    serde_json::json!({ "b64": base64::engine::general_purpose::STANDARD.encode(d) }),
                );
            } else if let Some(t) = f.trailers_ref() {
                log.write(&format!("{side}_trailers"), serde_json::json!({ "headers": headers(t) }));
            }
            f
        })
        .map_err(Into::into)
        .boxed()
    }
}

impl Tap {
    fn leaf(&self, host: &str) -> anyhow::Result<Arc<rustls::ServerConfig>> {
        if let Some(c) = self.leaves.lock().unwrap().get(host) {
            return Ok(c.clone());
        }
        let params = rcgen::CertificateParams::new(vec![host.to_string()])?;
        let cert = params.signed_by(&self.leaf_key, &self.ca)?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.leaf_key.serialize_der()));
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(cert.der().to_vec())], key)?;
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let tls = Arc::new(tls);
        self.leaves.lock().unwrap().insert(host.into(), tls.clone());
        Ok(tls)
    }

    fn open_log(&self, host: &str, path: &str) -> Log {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let slug: String = path
            .trim_start_matches('/')
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .take(80)
            .collect();
        let name = format!("{n:05}-{host}-{slug}.jsonl");
        let f = std::fs::File::create(self.out.join(&name)).expect("log file");
        Log(Arc::new(Mutex::new(f)))
    }

    async fn handle(self: Arc<Self>, host: String, req: Request<Incoming>) -> Response<Body> {
        let pq = req
            .uri()
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or("/".into());
        let log = self.open_log(&host, req.uri().path());
        log.write(
            "req_head",
            serde_json::json!({
                "method": req.method().as_str(), "host": host, "path": pq,
                "version": format!("{:?}", req.version()), "headers": headers(req.headers()),
            }),
        );
        eprintln!("{} {host}{pq}", req.method());
        let (mut parts, body) = req.into_parts();
        parts.uri = format!("https://{host}{pq}").parse::<Uri>().unwrap();
        parts.version = Version::HTTP_11;
        parts.headers.remove(header::HOST);
        for h in [
            "connection",
            "proxy-connection",
            "keep-alive",
            "transfer-encoding",
            "upgrade",
        ] {
            parts.headers.remove(h);
        }
        let req = Request::from_parts(parts, log.tee("req", body));
        match self.upstream.request(req).await {
            Ok(r) => {
                log.write(
                    "resp_head",
                    serde_json::json!({ "status": r.status().as_u16(), "headers": headers(r.headers()) }),
                );
                let (mut parts, body) = r.into_parts();
                parts.version = Version::HTTP_11;
                parts.headers.remove("connection");
                parts.headers.remove("transfer-encoding");
                Response::from_parts(parts, log.tee("resp", body))
            }
            Err(e) => {
                log.write("error", serde_json::json!({ "error": format!("{e:?}") }));
                let mut r = Response::new(
                    http_body_util::Full::new(Bytes::from("upstream failed"))
                        .map_err(|e| match e {})
                        .boxed(),
                );
                *r.status_mut() = hyper::StatusCode::BAD_GATEWAY;
                r
            }
        }
    }

    async fn client(self: Arc<Self>, mut sock: TcpStream) -> anyhow::Result<()> {
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if sock.read(&mut b).await? == 0 || head.len() > 16384 {
                return Ok(());
            }
            head.push(b[0]);
        }
        let line = String::from_utf8_lossy(&head)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        let Some(target) = line
            .strip_prefix("CONNECT ")
            .and_then(|l| l.split(' ').next())
        else {
            sock.write_all(b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\n\r\n")
                .await?;
            eprintln!("not CONNECT: {line}");
            return Ok(());
        };
        let target = target.to_string();
        let host = target
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(&target)
            .to_string();
        sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        if !host.ends_with(".cursor.sh") {
            let mut up = self.dial.open(&target).await?;
            tokio::io::copy_bidirectional(&mut sock, &mut up).await?;
            return Ok(());
        }
        let start =
            tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), sock)
                .await
                .map_err(|e| anyhow::anyhow!("{target}: before ClientHello: {e}"))?;
        let hello = start.client_hello();
        let alpn: Vec<String> = hello
            .alpn()
            .map(|a| a.map(|p| String::from_utf8_lossy(p).into_owned()).collect())
            .unwrap_or_default();
        let sni = hello.server_name().unwrap_or("-").to_string();
        let tls = start
            .into_stream(self.leaf(&host)?)
            .await
            .map_err(|e| anyhow::anyhow!("{target} sni={sni} alpn={alpn:?}: {e}"))?;
        let svc = hyper::service::service_fn(move |req| {
            let (tap, host) = (self.clone(), host.clone());
            async move { Ok::<_, Infallible>(tap.handle(host, req).await) }
        });
        let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
        if let Err(e) = builder.serve_connection(TokioIo::new(tls), svc).await {
            eprintln!("connection ended: {e}");
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().expect("usage: cursortap <out-dir> [port]"));
    let port: u16 = args.next().map(|p| p.parse()).transpose()?.unwrap_or(8899);
    std::fs::create_dir_all(&out)?;

    let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "cursortap (development only)");
    // Can only ever vouch for Cursor's own hosts, even if the key leaked.
    params.name_constraints = Some(rcgen::NameConstraints {
        permitted_subtrees: vec![rcgen::GeneralSubtree::DnsName("cursor.sh".into())],
        excluded_subtrees: vec![],
    });
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    // Kept across restarts so a running Cursor keeps trusting the recorder.
    let key = |name: &str| -> anyhow::Result<rcgen::KeyPair> {
        let p = out.join(name);
        if let Ok(pem) = std::fs::read_to_string(&p) {
            return Ok(rcgen::KeyPair::from_pem(&pem)?);
        }
        let k = rcgen::KeyPair::generate()?;
        std::fs::write(&p, k.serialize_pem())?;
        Ok(k)
    };
    let ca_key = key("ca-key.pem")?;
    if !out.join("ca.pem").exists() {
        std::fs::write(out.join("ca.pem"), params.self_signed(&ca_key)?.pem())?;
    }

    let dial = Dial(std::env::var("UPSTREAM_PROXY").ok());
    // Chromium (Cursor's own network stack) trusts the system store only;
    // `--ignore-certificate-errors-spki-list` lets it accept exactly this key.
    let leaf_key = key("leaf-key.pem")?;
    {
        use sha2::Digest as _;
        let spki = sha2::Sha256::digest(rcgen::PublicKeyData::subject_public_key_info(&leaf_key));
        std::fs::write(
            out.join("spki.txt"),
            base64::engine::general_purpose::STANDARD.encode(spki),
        )?;
    }
    let roots = {
        let mut r = rustls::RootCertStore::empty();
        for c in rustls_native_certs::load_native_certs().certs {
            let _ = r.add(c);
        }
        r
    };
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let conn = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_only()
        .enable_http1()
        .enable_http2()
        .wrap_connector(dial.clone());
    let tap = Arc::new(Tap {
        out: out.clone(),
        seq: AtomicU64::new(0),
        ca: rcgen::Issuer::new(params, ca_key),
        leaf_key,
        leaves: Mutex::default(),
        upstream: Client::builder(TokioExecutor::new()).build(conn),
        dial,
    });
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    eprintln!(
        "cursortap on 127.0.0.1:{port}, CA at {}",
        out.join("ca.pem").display()
    );
    loop {
        let (sock, _) = listener.accept().await?;
        let tap = tap.clone();
        tokio::spawn(async move {
            if let Err(e) = tap.client(sock).await {
                eprintln!("client: {e:#}");
            }
        });
    }
}
