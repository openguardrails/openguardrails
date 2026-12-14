//! Peer discovery: a static list, DNS names (A/AAAA, e.g. a Kubernetes
//! headless service) or the Kubernetes API (pods by label selector, or a
//! service's endpoints). Discovery only yields candidate addresses; the
//! membership layer finds out who answers there.
//!
//! Extension point: a new method implements [`Source`] (Consul, etcd, mDNS
//! and UDP broadcast are planned; see docs/design/clustering.md).

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use super::config::DiscoveryConfig;

/// An IPv4 or IPv6 network.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cidr {
    net: IpAddr,
    bits: u8,
}

impl Cidr {
    pub fn parse(s: &str) -> Option<Self> {
        let (ip, bits) = match s.trim().split_once('/') {
            Some((ip, b)) => (ip.parse::<IpAddr>().ok()?, b.parse::<u8>().ok()?),
            None => {
                let ip: IpAddr = s.trim().parse().ok()?;
                (ip, if ip.is_ipv4() { 32 } else { 128 })
            }
        };
        let max = if ip.is_ipv4() { 32 } else { 128 };
        (bits <= max).then_some(Self { net: ip, bits })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        fn prefix(a: &[u8], b: &[u8], bits: u8) -> bool {
            let full = (bits / 8) as usize;
            if a[..full] != b[..full] {
                return false;
            }
            let rest = bits % 8;
            rest == 0 || (a[full] ^ b[full]) & (0xffu8 << (8 - rest)) == 0
        }
        match (self.net, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) => prefix(&n.octets(), &i.octets(), self.bits),
            (IpAddr::V6(n), IpAddr::V6(i)) => prefix(&n.octets(), &i.octets(), self.bits),
            (IpAddr::V6(n), IpAddr::V4(i)) => n.to_ipv4_mapped().is_some_and(|n4| {
                Cidr {
                    net: IpAddr::V4(n4),
                    bits: self.bits.saturating_sub(96),
                }
                .contains(IpAddr::V4(i))
            }),
            _ => false,
        }
    }
}

/// Keep addresses inside the allowed networks (all when none are given).
pub fn filter_allowed(addrs: Vec<String>, allowed: &[Cidr]) -> Vec<String> {
    if allowed.is_empty() {
        return addrs;
    }
    addrs
        .into_iter()
        .filter(|a| {
            let host = a.rsplit_once(':').map(|(h, _)| h).unwrap_or(a);
            let host = host.trim_start_matches('[').trim_end_matches(']');
            match host.parse::<IpAddr>() {
                Ok(ip) => allowed.iter().any(|c| c.contains(ip)),
                // Names are resolved later; the filter applies to addresses.
                Err(_) => true,
            }
        })
        .collect()
}

pub fn join_host_port(ip: &str, port: u16) -> String {
    if ip.contains(':') && !ip.starts_with('[') {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    }
}

/// Resolves DNS names to addresses.
#[async_trait]
pub trait Resolver: Send + Sync {
    async fn lookup(&self, name: &str) -> std::io::Result<Vec<IpAddr>>;
}

/// The system resolver (getaddrinfo: A and AAAA records, /etc/hosts).
pub struct SystemResolver;

#[async_trait]
impl Resolver for SystemResolver {
    async fn lookup(&self, name: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((name, 0))
            .await?
            .map(|sa| sa.ip())
            .collect())
    }
}

/// Reads the Kubernetes API.
#[async_trait]
pub trait KubeApi: Send + Sync {
    async fn get(&self, path: &str) -> anyhow::Result<Value>;
}

/// In-cluster access with the pod's service account.
pub struct InClusterKube {
    base: String,
    token_file: String,
    client: reqwest::Client,
}

const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

impl InClusterKube {
    pub fn new(timeout: Duration) -> anyhow::Result<Self> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| {
            anyhow::anyhow!("KUBERNETES_SERVICE_HOST is not set: not running in Kubernetes")
        })?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".into());
        let mut b = reqwest::Client::builder().timeout(timeout);
        if let Ok(ca) = std::fs::read(format!("{SA_DIR}/ca.crt")) {
            b = b.add_root_certificate(reqwest::Certificate::from_pem(&ca)?);
        }
        Ok(Self {
            base: format!(
                "https://{}",
                join_host_port(&host, port.parse().unwrap_or(443))
            ),
            token_file: format!("{SA_DIR}/token"),
            client: b.build()?,
        })
    }
}

#[async_trait]
impl KubeApi for InClusterKube {
    async fn get(&self, path: &str) -> anyhow::Result<Value> {
        // The token rotates: read it on every call.
        let token = std::fs::read_to_string(&self.token_file).unwrap_or_default();
        let r = self
            .client
            .get(format!("{}{path}", self.base))
            .bearer_auth(token.trim())
            .send()
            .await?;
        let status = r.status();
        let body: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            anyhow::bail!(
                "kubernetes API {path}: {status} {}",
                body.get("message").and_then(Value::as_str).unwrap_or("")
            );
        }
        Ok(body)
    }
}

/// IPs of running pods in a pod list.
pub fn pod_ips(list: &Value) -> Vec<String> {
    list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["status"]["phase"].as_str() == Some("Running"))
        .filter(|p| p["metadata"]["deletionTimestamp"].is_null())
        .filter_map(|p| p["status"]["podIP"].as_str().map(String::from))
        .collect()
}

/// IPs in a service's Endpoints, ready or not (a node joins the cluster
/// before it passes its readiness probe).
pub fn endpoint_ips(ep: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for s in ep["subsets"].as_array().into_iter().flatten() {
        for key in ["addresses", "notReadyAddresses"] {
            for a in s[key].as_array().into_iter().flatten() {
                if let Some(ip) = a["ip"].as_str() {
                    out.push(ip.to_string());
                }
            }
        }
    }
    out
}

fn url_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// One discovery method.
#[async_trait]
pub trait Source: Send + Sync {
    fn kind(&self) -> &'static str;
    /// Candidate `host:port` addresses.
    async fn discover(&self) -> anyhow::Result<Vec<String>>;
}

pub struct Static(pub Vec<String>);

#[async_trait]
impl Source for Static {
    fn kind(&self) -> &'static str {
        "static"
    }
    async fn discover(&self) -> anyhow::Result<Vec<String>> {
        Ok(self.0.clone())
    }
}

pub struct Dns {
    pub names: Vec<String>,
    pub port: u16,
    pub resolver: Box<dyn Resolver>,
}

#[async_trait]
impl Source for Dns {
    fn kind(&self) -> &'static str {
        "dns"
    }
    async fn discover(&self) -> anyhow::Result<Vec<String>> {
        let mut out = BTreeSet::new();
        let mut errors = Vec::new();
        for n in &self.names {
            // `name:port` overrides the port for that name.
            let (name, port) = match n.rsplit_once(':') {
                Some((h, p)) if p.parse::<u16>().is_ok() && !h.contains(':') => {
                    (h, p.parse().unwrap())
                }
                _ => (n.as_str(), self.port),
            };
            match self.resolver.lookup(name).await {
                Ok(ips) => out.extend(
                    ips.into_iter()
                        .map(|ip| join_host_port(&ip.to_string(), port)),
                ),
                Err(e) => errors.push(format!("dns lookup error for {name}: {e}")),
            }
        }
        if out.is_empty() && !errors.is_empty() {
            anyhow::bail!(errors.join("; "));
        }
        Ok(out.into_iter().collect())
    }
}

pub struct Kubernetes {
    pub namespace: String,
    pub label_selector: String,
    pub service_name: String,
    pub port: u16,
    pub api: Box<dyn KubeApi>,
}

#[async_trait]
impl Source for Kubernetes {
    fn kind(&self) -> &'static str {
        "kubernetes"
    }
    async fn discover(&self) -> anyhow::Result<Vec<String>> {
        let ns = &self.namespace;
        let ips = if !self.label_selector.is_empty() {
            let list = self
                .api
                .get(&format!(
                    "/api/v1/namespaces/{ns}/pods?labelSelector={}",
                    url_encode(&self.label_selector)
                ))
                .await
                .map_err(|e| anyhow::anyhow!("error listing pods: {e}"))?;
            pod_ips(&list)
        } else {
            let ep = self
                .api
                .get(&format!(
                    "/api/v1/namespaces/{ns}/endpoints/{}",
                    self.service_name
                ))
                .await
                .map_err(|e| anyhow::anyhow!("error reading endpoints: {e}"))?;
            endpoint_ips(&ep)
        };
        let set: BTreeSet<String> = ips.iter().map(|ip| join_host_port(ip, self.port)).collect();
        Ok(set.into_iter().collect())
    }
}

/// The namespace this pod runs in, else `default`.
fn own_namespace() -> String {
    std::fs::read_to_string(format!("{SA_DIR}/namespace"))
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".into())
}

/// Build the configured sources: the static peer list plus discovery.
pub fn sources(
    peers: &[String],
    d: Option<&DiscoveryConfig>,
    port: u16,
) -> anyhow::Result<Vec<Box<dyn Source>>> {
    let mut out: Vec<Box<dyn Source>> = Vec::new();
    if !peers.is_empty() {
        out.push(Box::new(Static(peers.to_vec())));
    }
    let Some(d) = d else { return Ok(out) };
    let port = d.bind_port.unwrap_or(port);
    let timeout = super::config::parse_duration(&d.dial_timeout).unwrap_or(Duration::from_secs(10));
    match d.kind.as_str() {
        "dns" => out.push(Box::new(Dns {
            names: d.dns_names.clone(),
            port,
            resolver: Box::new(SystemResolver),
        })),
        "kubernetes" => out.push(Box::new(Kubernetes {
            namespace: if d.k8s_namespace.is_empty() {
                own_namespace()
            } else {
                d.k8s_namespace.clone()
            },
            label_selector: d.k8s_label_selector.clone(),
            service_name: d.service_name.clone(),
            port,
            api: Box::new(InClusterKube::new(timeout)?),
        })),
        _ => {}
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    struct FakeDns(HashMap<&'static str, Vec<&'static str>>);

    #[async_trait]
    impl Resolver for FakeDns {
        async fn lookup(&self, name: &str) -> std::io::Result<Vec<IpAddr>> {
            self.0
                .get(name)
                .map(|ips| ips.iter().map(|i| i.parse().unwrap()).collect())
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "NXDOMAIN"))
        }
    }

    struct FakeKube(Value, std::sync::Mutex<Vec<String>>);

    #[async_trait]
    impl KubeApi for FakeKube {
        async fn get(&self, path: &str) -> anyhow::Result<Value> {
            self.1.lock().unwrap().push(path.to_string());
            Ok(self.0.clone())
        }
    }

    #[test]
    fn cidr_matching() {
        let c = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(c.contains("10.1.2.3".parse().unwrap()));
        assert!(!c.contains("11.0.0.1".parse().unwrap()));
        let c = Cidr::parse("192.168.1.0/25").unwrap();
        assert!(c.contains("192.168.1.127".parse().unwrap()));
        assert!(!c.contains("192.168.1.128".parse().unwrap()));
        let c = Cidr::parse("fd00::/8").unwrap();
        assert!(c.contains("fd12::1".parse().unwrap()));
        assert!(!c.contains("10.0.0.1".parse().unwrap()));
        assert!(
            Cidr::parse("10.0.0.1")
                .unwrap()
                .contains("10.0.0.1".parse().unwrap())
        );
        assert!(Cidr::parse("10.0.0.0/33").is_none());
        assert!(Cidr::parse("nope/8").is_none());
        let allowed = [Cidr::parse("10.0.0.0/8").unwrap()];
        assert_eq!(
            filter_allowed(
                vec![
                    "10.0.0.5:1".into(),
                    "8.8.8.8:1".into(),
                    "[fd00::1]:1".into(),
                    "node-a:1".into()
                ],
                &allowed
            ),
            vec!["10.0.0.5:1", "node-a:1"]
        );
    }

    #[tokio::test]
    async fn dns_resolves_all_names() {
        let d = Dns {
            names: vec![
                "ogr-cluster.default.svc".into(),
                "extra.local:2000".into(),
                "gone.local".into(),
            ],
            port: 10101,
            resolver: Box::new(FakeDns(HashMap::from([
                (
                    "ogr-cluster.default.svc",
                    vec!["10.0.0.2", "10.0.0.1", "fd00::3"],
                ),
                ("extra.local", vec!["10.0.0.1"]),
            ]))),
        };
        assert_eq!(
            d.discover().await.unwrap(),
            vec![
                "10.0.0.1:10101",
                "10.0.0.1:2000",
                "10.0.0.2:10101",
                "[fd00::3]:10101"
            ]
        );
        let none = Dns {
            names: vec!["gone.local".into()],
            port: 1,
            resolver: Box::new(FakeDns(HashMap::new())),
        };
        assert!(
            none.discover()
                .await
                .unwrap_err()
                .to_string()
                .contains("dns lookup error")
        );
    }

    #[tokio::test]
    async fn kubernetes_pods_by_label() {
        let pods = json!({"items": [
            {"metadata": {}, "status": {"phase": "Running", "podIP": "10.1.0.4"}},
            {"metadata": {}, "status": {"phase": "Pending", "podIP": "10.1.0.5"}},
            {"metadata": {"deletionTimestamp": "x"}, "status": {"phase": "Running", "podIP": "10.1.0.6"}},
            {"metadata": {}, "status": {"phase": "Running", "podIP": "10.1.0.3"}},
        ]});
        let api = FakeKube(pods, Default::default());
        let k = Kubernetes {
            namespace: "prod".into(),
            label_selector: "app=ogr,tier=gw".into(),
            service_name: String::new(),
            port: 10101,
            api: Box::new(api),
        };
        assert_eq!(
            k.discover().await.unwrap(),
            vec!["10.1.0.3:10101", "10.1.0.4:10101"]
        );
    }

    #[tokio::test]
    async fn kubernetes_endpoints_of_headless_service() {
        let ep = json!({"subsets": [
            {"addresses": [{"ip": "10.2.0.1"}], "notReadyAddresses": [{"ip": "10.2.0.2"}]},
        ]});
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        struct Rec(Value, std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        #[async_trait]
        impl KubeApi for Rec {
            async fn get(&self, path: &str) -> anyhow::Result<Value> {
                self.1.lock().unwrap().push(path.into());
                Ok(self.0.clone())
            }
        }
        let k = Kubernetes {
            namespace: "default".into(),
            label_selector: String::new(),
            service_name: "ogr-cluster".into(),
            port: 9000,
            api: Box::new(Rec(ep, calls.clone())),
        };
        assert_eq!(
            k.discover().await.unwrap(),
            vec!["10.2.0.1:9000", "10.2.0.2:9000"]
        );
        assert_eq!(
            calls.lock().unwrap()[0],
            "/api/v1/namespaces/default/endpoints/ogr-cluster"
        );
        assert_eq!(pod_ips(&json!({})), Vec::<String>::new());
        let _ = FakeKube(Value::Null, Default::default());
    }
}
