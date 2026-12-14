//! Decides what happens to each captured connection, and keeps what that
//! needs: current policy, leaf certificates, apps that reject our CA.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ogr_edge_proto::{AgentConfig, Approvals, DomainRule, FailMode, Mode};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};

use crate::control::Control;
use crate::hello::{self, Prefixed};
use crate::net::{self, HttpClient};
use crate::{app, proxy};

/// Renew a leaf this long before it expires.
const RENEW: i64 = 3600;
/// After a failed signing, don't ask again for this long (per host).
const SIGN_RETRY: Duration = Duration::from_secs(5);

pub struct Policy {
    pub config: AgentConfig,
    /// Local apps trust the CA; until then nothing is intercepted.
    pub trusted: bool,
}

struct Leaf {
    tls: Arc<rustls::ServerConfig>,
    not_after: i64,
    ca_pem: String,
}

pub struct Engine {
    pub control: Control,
    pub device_id: String,
    local_gateway: bool,
    pub vendor: HttpClient,
    pub vendor_h1: HttpClient,
    policy: RwLock<Arc<Policy>>,
    key: rcgen::KeyPair,
    /// Held while signing, so a burst of connections asks once.
    leaves: tokio::sync::Mutex<HashMap<String, Leaf>>,
    sign_failures: Mutex<HashMap<String, Instant>>,
    /// (app, host) → relay until.
    pinned: Mutex<HashMap<(String, String), Instant>>,
    observed: Mutex<std::collections::BTreeSet<String>>,
    /// Tools each MCP server listed, by server key.
    tools: Mutex<HashMap<String, Vec<String>>>,
    /// Remote MCP servers in this machine's apps.
    remote: Mutex<Vec<RemoteMcp>>,
    /// The models the gateway allows this device.
    pub models: crate::models::Catalog,
    /// Claude Desktop chats the gateway answers.
    pub chats: crate::claudechat::Chats,
    /// Wakes the policy sync at once (the user picked another key).
    pub resync: tokio::sync::Notify,
}

/// A remote MCP server some app here is configured with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMcp {
    pub key: String,
    pub name: String,
    pub app: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub path: Vec<String>,
}

impl RemoteMcp {
    /// From an inventory key like `https://host:8443/a/*/mcp`.
    pub fn parse(key: &str, name: &str, app: &str) -> Option<Self> {
        let (scheme, rest) = key.split_once("://")?;
        let tls = match scheme {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h, p.parse().ok()?),
            _ => (authority, if tls { 443 } else { 80 }),
        };
        Some(Self {
            key: key.into(),
            name: name.into(),
            app: app.into(),
            host: host.trim_matches(['[', ']']).to_ascii_lowercase(),
            port,
            tls,
            path: path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
        })
    }

    /// The registered path or anything below it; `*` stands for one segment.
    pub fn covers(&self, path: &str) -> bool {
        let segs: Vec<&str> = path
            .split('?')
            .next()
            .unwrap_or("")
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        segs.len() >= self.path.len()
            && self
                .path
                .iter()
                .zip(&segs)
                .all(|(want, got)| want == "*" || want == got)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Relay(&'static str),
    Block(&'static str),
    /// The app is not approved: answer its requests with an explanation.
    Deny,
    Intercept,
}

/// Shown to the user inside the app (Bifrost's wording).
pub fn denied_message(app: &str) -> String {
    format!(
        "{app} is not approved by your organization's AI policy. Contact your IT admin to request access."
    )
}

/// What policy says, before any certificate work.
pub fn decide(p: &Policy, rule: Option<&DomainRule>, app: &str) -> Verdict {
    let s = &p.config.settings;
    let Some(rule) = rule else {
        return Verdict::Relay("not a managed host");
    };
    if !s.interception {
        return Verdict::Relay("interception is off");
    }
    let by_app = s.apps.get(app).copied();
    if rule.mode == Mode::Block || by_app == Some(Mode::Block) {
        return Verdict::Block("blocked by policy");
    }
    let covered = rule.only_apps.is_empty() || rule.only_apps.iter().any(|a| a == app);
    if covered && !Approvals::permits(p.config.approvals.apps.get(app), s.allow_pending) {
        return Verdict::Deny;
    }
    if rule.mode == Mode::Passthrough || by_app == Some(Mode::Passthrough) {
        return Verdict::Relay("passthrough by policy");
    }
    if !covered {
        return Verdict::Relay("rule does not cover this app");
    }
    // Governed (approved or denied) but nothing in it to inspect.
    if rule.routes.is_empty() {
        return Verdict::Relay("no inspected paths");
    }
    if rule.tls && (p.config.ca_pem.is_none() || !p.trusted) {
        return cannot_inspect(s.fail_mode, "CA not trusted on this device");
    }
    Verdict::Intercept
}

fn cannot_inspect(f: FailMode, why: &'static str) -> Verdict {
    match f {
        FailMode::Open => Verdict::Relay(why),
        FailMode::Closed => Verdict::Block(why),
    }
}

impl Engine {
    pub fn new(
        control: Control,
        policy: Policy,
        tls: rustls::ClientConfig,
        device_id: String,
    ) -> anyhow::Result<Arc<Self>> {
        let local_gateway = control
            .gateway
            .parse::<hyper::Uri>()
            .ok()
            .and_then(|u| u.host().map(String::from))
            .is_some_and(|h| crate::control::is_loopback(&h));
        Ok(Arc::new(Self {
            local_gateway,
            control,
            device_id,
            vendor: net::http_client(tls.clone(), false),
            vendor_h1: net::http_client(tls, true),
            policy: RwLock::new(Arc::new(policy)),
            key: rcgen::KeyPair::generate()?,
            leaves: Default::default(),
            sign_failures: Default::default(),
            pinned: Default::default(),
            observed: Default::default(),
            tools: Default::default(),
            remote: Default::default(),
            models: Default::default(),
            chats: Default::default(),
            resync: Default::default(),
        }))
    }

    pub fn policy(&self) -> Arc<Policy> {
        self.policy.read().unwrap().clone()
    }

    pub fn set_policy(&self, p: Policy) {
        *self.policy.write().unwrap() = Arc::new(p);
    }

    /// Handle one captured TCP connection from `src` to `dst`.
    pub async fn handle<S>(self: Arc<Self>, mut s: S, src: SocketAddr, dst: SocketAddr)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let policy = self.policy();
        let settings = &policy.config.settings;
        let port = dst.port();
        let blocked = self.blocked_remote(&policy);
        if !settings.watches(port, true)
            && !settings.watches(port, false)
            && !blocked.iter().any(|r| r.port == port)
        {
            return relay(s, Vec::new(), dst).await;
        }
        let Ok(hello) = hello::peek(&mut s).await else {
            return;
        };
        let host = hello.host.clone().unwrap_or_default();
        let rule = settings.rule(&host, port, hello.tls);
        let remote_here = |app: &str| {
            blocked.iter().any(|r| {
                r.host.eq_ignore_ascii_case(host.trim_end_matches('.'))
                    && r.port == port
                    && r.tls == hello.tls
                    && (app.is_empty() || r.app == app)
            })
        };
        let managed = rule.is_some() || remote_here("");
        // Scans /proc, so only for hosts where the answer matters.
        let app = if managed {
            tokio::task::spawn_blocking(move || app::lookup(src, dst))
                .await
                .ok()
                .flatten()
                .map(|a| app::surface(&a, &host))
                .unwrap_or_else(|| "unknown".into())
        } else {
            String::new()
        };
        let host = host.trim_end_matches('.').to_string();
        if managed && app != "unknown" {
            let mut seen = self.observed.lock().unwrap();
            if seen.len() < 200 {
                seen.insert(app.clone());
            }
        }
        // A gateway on this machine calls the same vendors: capturing it would
        // send its upstream requests back to itself.
        if app == "ogr-http" && self.local_gateway {
            return relay(s, hello.bytes, dst).await;
        }
        // A denied remote MCP server: only the apps configured with it are
        // stopped there; other traffic to that host is not ours.
        let mcp_block = rule.is_none() && remote_here(&app);
        if rule.is_none() && !mcp_block {
            return relay(s, hello.bytes, dst).await;
        }
        match decide(&policy, rule, &app) {
            _ if mcp_block => {}
            Verdict::Relay(why) => {
                tracing::debug!(%host, %app, why, "relaying");
                return relay(s, hello.bytes, dst).await;
            }
            Verdict::Block(why) => {
                tracing::info!(%host, %app, why, "blocked");
                return;
            }
            Verdict::Deny => {
                tracing::info!(%host, %app, "app is not approved");
            }
            Verdict::Intercept => {}
        }
        let denied = mcp_block || decide(&policy, rule, &app) == Verdict::Deny;
        // Without a trusted certificate there is no way to explain a refusal.
        if denied && hello.tls && (policy.config.ca_pem.is_none() || !policy.trusted) {
            return;
        }
        if !hello.tls {
            let conn = Arc::new(proxy::Conn {
                app,
                host,
                dst,
                tls: false,
            });
            let s = Prefixed::new(hello.bytes, s);
            return proxy::serve(self.clone(), s, conn).await;
        }
        // Rejecting our certificate must not let a denied app through.
        if !denied && self.is_pinned(&app, &host) {
            tracing::debug!(%host, %app, "relaying: app rejected our certificate before");
            return relay(s, hello.bytes, dst).await;
        }
        let tls = match self.leaf(&host, &policy).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(%host, error = %format!("{e:#}"), "cannot get a certificate");
                if denied {
                    return;
                }
                if cannot_inspect(policy.config.settings.fail_mode, "signing unavailable")
                    == Verdict::Relay("signing unavailable")
                {
                    relay(s, hello.bytes, dst).await;
                }
                return;
            }
        };
        let accept = tokio_rustls::TlsAcceptor::from(tls).accept(Prefixed::new(hello.bytes, s));
        match tokio::time::timeout(Duration::from_secs(15), accept).await {
            Ok(Ok(tls)) => {
                let conn = Arc::new(proxy::Conn {
                    app,
                    host,
                    dst,
                    tls: true,
                });
                proxy::serve(self, tls, conn).await;
            }
            Ok(Err(e)) => {
                tracing::info!(%host, %app, error = %e, "TLS handshake with app failed");
                if !denied && rejected_certificate(&e) {
                    self.pin(&app, &host, policy.config.settings.pin_failure_ttl_seconds);
                }
            }
            Err(_) => {}
        }
    }

    /// Tools each MCP server listed, by server key.
    pub fn record_tools(&self, key: String, mut tools: Vec<String>) {
        tools.truncate(200);
        let mut t = self.tools.lock().unwrap();
        if t.len() < 500 || t.contains_key(&key) {
            t.insert(key, tools);
        }
    }

    pub fn mcp_tools(&self) -> HashMap<String, Vec<String>> {
        self.tools.lock().unwrap().clone()
    }

    pub fn set_remote_mcp(&self, servers: Vec<RemoteMcp>) {
        *self.remote.lock().unwrap() = servers;
    }

    /// Remote MCP servers that are not allowed now, wherever they are.
    pub fn blocked_remote(&self, p: &Policy) -> Vec<RemoteMcp> {
        let s = &p.config.settings;
        if !(s.mcp_enforcement && s.interception) {
            return Vec::new();
        }
        self.remote
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !Approvals::permits(p.config.approvals.mcp.get(&r.key), s.allow_pending))
            .cloned()
            .collect()
    }

    /// Apps that called a managed host since the daemon started.
    pub fn observed_apps(&self) -> Vec<String> {
        self.observed.lock().unwrap().iter().cloned().collect()
    }

    /// Trust is checked when the policy changes; this checks again now.
    pub fn recheck_trust(&self) {
        let p = self.policy();
        if !p.trusted
            && p.config
                .ca_pem
                .as_deref()
                .is_some_and(crate::control::is_trusted)
        {
            tracing::info!("the Edge CA is trusted now");
            self.set_policy(Policy {
                config: p.config.clone(),
                trusted: true,
            });
        }
    }

    /// Apps whose certificate refusals are being honoured now.
    pub fn pinned_apps(&self) -> Vec<String> {
        let mut apps: Vec<String> = self
            .pinned
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, until)| **until > Instant::now())
            .map(|((app, _), _)| app.clone())
            .collect();
        apps.sort();
        apps.dedup();
        apps
    }

    fn pin(&self, app: &str, host: &str, ttl: u64) {
        // An app we could not identify would exempt every unidentified app.
        if ttl == 0 || app == "unknown" {
            return;
        }
        tracing::warn!(%host, %app, ttl, "app rejected the Edge certificate; relaying uninspected");
        let mut p = self.pinned.lock().unwrap();
        p.retain(|_, until| *until > Instant::now());
        let ttl = Duration::from_secs(ttl.min(30 * 24 * 3600));
        p.insert((app.into(), host.into()), Instant::now() + ttl);
    }

    fn is_pinned(&self, app: &str, host: &str) -> bool {
        self.pinned
            .lock()
            .unwrap()
            .get(&(app.to_string(), host.to_string()))
            .is_some_and(|t| *t > Instant::now())
    }

    async fn leaf(&self, host: &str, p: &Policy) -> anyhow::Result<Arc<rustls::ServerConfig>> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let ca = p.config.ca_pem.as_deref().unwrap_or_default();
        let mut leaves = self.leaves.lock().await;
        if let Some(l) = leaves.get(host)
            && l.ca_pem == ca
            && l.not_after - RENEW > now
        {
            return Ok(l.tls.clone());
        }
        let recent = self.sign_failures.lock().unwrap().get(host).copied();
        if recent.is_some_and(|t| t.elapsed() < SIGN_RETRY) {
            anyhow::bail!("signing failed moments ago");
        }
        let out = match self.control.sign(host, self.key.public_key_pem()).await {
            Ok(o) => {
                crate::health::update(|h| {
                    h.sign_ok_at = Some(crate::health::now());
                    h.sign_error = None;
                });
                o
            }
            Err(e) => {
                crate::health::update(|h| h.sign_error = Some(format!("{e:#}")));
                // Still valid, just due for renewal: keep using it.
                if let Some(l) = leaves.get(host)
                    && l.ca_pem == ca
                    && l.not_after > now
                {
                    return Ok(l.tls.clone());
                }
                self.sign_failures
                    .lock()
                    .unwrap()
                    .insert(host.into(), Instant::now());
                return Err(e);
            }
        };
        let chain = CertificateDer::pem_slice_iter(out.cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.serialize_der()));
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let tls = Arc::new(tls);
        leaves.insert(
            host.into(),
            Leaf {
                tls: tls.clone(),
                not_after: out.not_after,
                ca_pem: ca.into(),
            },
        );
        Ok(tls)
    }
}

/// The client refused our certificate (pinning, or it ignores the system store).
fn rejected_certificate(e: &std::io::Error) -> bool {
    use rustls::AlertDescription as A;
    matches!(
        e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()),
        Some(rustls::Error::AlertReceived(
            A::UnknownCA
                | A::BadCertificate
                | A::CertificateUnknown
                | A::UnsupportedCertificate
                | A::AccessDenied
        ))
    )
}

/// Copy bytes both ways between the app and the original destination.
async fn relay<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, first: Vec<u8>, dst: SocketAddr) {
    let r = async {
        let mut up = net::dial(dst).await?;
        up.write_all(&first).await?;
        tokio::io::copy_bidirectional(&mut s, &mut up).await
    };
    if let Err(e) = r.await {
        tracing::debug!(%dst, error = %e, "relay ended");
    }
    let _ = s.shutdown().await;
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use ogr_edge_proto::EdgeSettings;

    pub fn policy(settings: EdgeSettings) -> Policy {
        Policy {
            config: AgentConfig {
                settings,
                ca_pem: Some("pem".into()),
                virtual_key: Some("sk-ogr-vk".into()),
                approvals: Default::default(),
                responses: Default::default(),
            },
            trusted: true,
        }
    }

    #[test]
    fn decisions() {
        let mut p = policy(EdgeSettings::default());
        let go = |p: &Policy, app: &str| {
            let rule = p.config.settings.domain("api.anthropic.com");
            decide(p, rule, app)
        };
        assert_eq!(go(&p, "curl"), Verdict::Intercept);
        assert!(matches!(decide(&p, None, "curl"), Verdict::Relay(_)));
        // chatgpt.com is for Codex; ChatGPT itself is left alone by default.
        let chatgpt = p.config.settings.domain("chatgpt.com");
        assert_eq!(decide(&p, chatgpt, "codex-cli"), Verdict::Intercept);
        assert_eq!(decide(&p, chatgpt, "codex-desktop"), Verdict::Intercept);
        assert!(matches!(
            decide(&p, chatgpt, "chatgpt-web"),
            Verdict::Relay(_)
        ));
        // Cursor's other hosts have nothing to inspect: relayed once allowed.
        let cursor = p.config.settings.domain("api3.cursor.sh");
        assert!(matches!(decide(&p, cursor, "cursor"), Verdict::Relay(_)));

        p.config
            .settings
            .apps
            .insert("curl".into(), Mode::Passthrough);
        assert!(matches!(go(&p, "curl"), Verdict::Relay(_)));
        // A domain block beats an app passthrough.
        p.config.settings.domains[0].mode = Mode::Block;
        assert!(matches!(go(&p, "curl"), Verdict::Block(_)));
        // The kill switch beats everything.
        p.config.settings.interception = false;
        assert!(matches!(go(&p, "curl"), Verdict::Relay(_)));
    }

    #[test]
    fn approvals_decide_per_app() {
        use ogr_edge_proto::Approval;
        let mut p = policy(EdgeSettings::default());
        let go =
            |p: &Policy, app: &str| decide(p, p.config.settings.domain("api.anthropic.com"), app);
        let set = |p: &mut Policy, app: &str, a| {
            p.config.approvals.apps.insert(app.into(), a);
        };
        assert_eq!(go(&p, "cursor"), Verdict::Intercept);
        set(&mut p, "cursor", Approval::Denied);
        assert_eq!(go(&p, "cursor"), Verdict::Deny);
        // Denied beats a passthrough routing mode.
        p.config
            .settings
            .apps
            .insert("cursor".into(), Mode::Passthrough);
        assert_eq!(go(&p, "cursor"), Verdict::Deny);
        // Pending items stop only when the fleet says so.
        p.config.settings.allow_pending = false;
        assert_eq!(go(&p, "claude-code"), Verdict::Deny);
        set(&mut p, "claude-code", Approval::Approved);
        assert_eq!(go(&p, "claude-code"), Verdict::Intercept);
        // Web and desktop chat apps are approved apart from each other.
        p.config
            .settings
            .domains
            .retain(|d| d.host != "chatgpt.com");
        p.config
            .settings
            .domains
            .extend(ogr_edge_proto::chat_apps());
        let on = |p: &Policy, h: &str, app: &str| decide(p, p.config.settings.domain(h), app);
        set(&mut p, "chatgpt-web", Approval::Denied);
        set(&mut p, "chatgpt-desktop", Approval::Approved);
        assert_eq!(on(&p, "chatgpt.com", "chatgpt-web"), Verdict::Deny);
        assert_eq!(on(&p, "chatgpt.com", "chatgpt-desktop"), Verdict::Intercept);
        // A denied app is stopped even where nothing is inspected.
        let cursor = p.config.settings.domain("api3.cursor.sh");
        assert_eq!(decide(&p, cursor, "cursor"), Verdict::Deny);
        // The kill switch still relays everything.
        p.config.settings.interception = false;
        assert!(matches!(go(&p, "claude-code"), Verdict::Relay(_)));
    }

    #[test]
    fn remote_mcp_keys() {
        let r = RemoteMcp::parse("https://MCP.example.com/s/*/mcp", "n", "a").unwrap();
        assert_eq!(
            (r.host.as_str(), r.port, r.tls),
            ("mcp.example.com", 443, true)
        );
        assert!(r.covers("/s/abc/mcp") && r.covers("/s/abc/mcp/x?y=1"));
        assert!(!r.covers("/s/abc") && !r.covers("/other/abc/mcp"));
        let r = RemoteMcp::parse("http://10.0.0.5:8080/", "n", "a").unwrap();
        assert_eq!((r.port, r.tls), (8080, false));
        assert!(r.covers("/anything"));
        assert!(RemoteMcp::parse("ws://x/", "n", "a").is_none());
    }

    #[test]
    fn untrusted_ca_follows_fail_mode() {
        let mut p = policy(EdgeSettings::default());
        p.trusted = false;
        let go = |p: &Policy| decide(p, p.config.settings.domain("api.openai.com"), "x");
        assert!(matches!(go(&p), Verdict::Relay(_)));
        p.config.settings.fail_mode = FailMode::Closed;
        assert!(matches!(go(&p), Verdict::Block(_)));
        // Plain HTTP needs no certificate.
        let mut rule = p.config.settings.domains[0].clone();
        rule.tls = false;
        assert_eq!(decide(&p, Some(&rule), "x"), Verdict::Intercept);
    }
}
