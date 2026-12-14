//! `cluster_config` in config.json (Bifrost's field names, plus a few
//! OpenGuardrails additions marked below). Parsed and validated at startup;
//! changes need a restart.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Discovery types this release supports. Bifrost's `consul`, `etcd`, `udp`
/// and `mdns` are phase 2 (see docs/design/clustering.md).
pub const DISCOVERY_TYPES: &[&str] = &["static", "dns", "kubernetes"];
pub const PHASE2_DISCOVERY: &[&str] = &["consul", "etcd", "udp", "mdns"];

pub const DEFAULT_PORT: u16 = 10101;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClusterConfig {
    pub enabled: bool,
    /// Defaults to `<hostname>-<port>`.
    pub node_id: String,
    /// Defaults to `unknown`.
    pub region: String,
    /// `host:port` of other nodes' cluster ports.
    pub peers: Vec<String>,
    pub discovery: DiscoveryConfig,
    pub gossip: GossipConfig,
    pub grpc: GrpcConfig,
    /// OGR: shared secret that authenticates peers (HMAC). `env.VAR` reads
    /// a variable; `OGR_CLUSTER_SECRET` is used when empty.
    pub secret: String,
    /// OGR: interface the cluster port binds (default `0.0.0.0`).
    pub bind_address: String,
    /// OGR: address peers use to reach this node (default: the address
    /// peers see our heartbeats come from).
    pub advertise_address: String,
    /// OGR: TLS for the cluster port.
    pub tls: TlsConfig,
    /// OGR: replication and usage sharing intervals.
    pub sync: SyncConfig,
    /// OGR: send management writes to the leader (single writer).
    pub forward_writes: Option<bool>,
    /// Bifrost's broker mode (`type: "broker"`) is phase 2.
    #[serde(rename = "type")]
    pub mode: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    #[serde(rename = "type")]
    pub kind: String,
    pub service_name: String,
    /// Port appended to discovered addresses (default: the gossip port).
    pub bind_port: Option<u16>,
    /// e.g. `"10s"`.
    pub dial_timeout: String,
    /// CIDRs discovered addresses must fall in.
    pub allowed_address_space: Vec<String>,
    pub dns_names: Vec<String>,
    pub k8s_namespace: String,
    pub k8s_label_selector: String,
    /// OGR: how often discovery runs again (default 30).
    pub interval_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GossipConfig {
    /// The cluster port: membership and every replicated message.
    pub port: Option<u16>,
    pub config: GossipTimings,
    /// OGR: heartbeat interval (default 1000).
    pub interval_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GossipTimings {
    /// Without a successful heartbeat for this long, a peer is dead.
    pub timeout_seconds: Option<u64>,
    /// Consecutive successes before a new or dead peer counts as alive.
    pub success_threshold: Option<u32>,
    /// Consecutive failures before a peer is suspect.
    pub failure_threshold: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GrpcConfig {
    /// Accepted for compatibility; OGR carries everything on the gossip port.
    pub port: Option<u16>,
    pub dial_timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TlsConfig {
    pub enabled: bool,
    pub cert_file: String,
    pub key_file: String,
    /// CA that signs peers' certificates; set it to require client
    /// certificates too (mutual TLS).
    pub ca_file: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    /// Usage deltas (default 500).
    pub usage_interval_ms: Option<u64>,
    /// Full counter states, repairing lost deltas (default 5).
    pub state_interval_seconds: Option<u64>,
    /// Config replication: local changes are sent within (default 200).
    pub replicate_interval_ms: Option<u64>,
    /// Config anti-entropy with one peer (default 10).
    pub anti_entropy_seconds: Option<u64>,
}

/// Validated settings with defaults applied.
#[derive(Debug, Clone)]
pub struct Settings {
    pub node_id: String,
    pub region: String,
    pub port: u16,
    pub bind_address: String,
    pub advertise_address: String,
    pub secret: String,
    pub peers: Vec<String>,
    pub discovery: Option<DiscoveryConfig>,
    pub discovery_interval: Duration,
    pub heartbeat: Duration,
    pub dead_after: Duration,
    pub success_threshold: u32,
    pub failure_threshold: u32,
    pub dial_timeout: Duration,
    pub tls: Option<TlsConfig>,
    pub usage_interval: Duration,
    pub state_interval: Duration,
    pub replicate_interval: Duration,
    pub anti_entropy: Duration,
    pub forward_writes: bool,
}

fn resolve_secret(raw: &str) -> String {
    let raw = raw.trim();
    let v = match raw.strip_prefix("env.") {
        Some(var) => std::env::var(var).unwrap_or_default(),
        None => raw.to_string(),
    };
    if v.is_empty() {
        std::env::var("OGR_CLUSTER_SECRET").unwrap_or_default()
    } else {
        v
    }
}

/// Parse a Go-style duration (`10s`, `500ms`, `1m`); bare numbers are seconds.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (n, unit) = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .map(|i| s.split_at(i))
        .unwrap_or((s, "s"));
    let n: f64 = n.parse().ok()?;
    let secs = match unit {
        "ms" => n / 1000.0,
        "s" => n,
        "m" => n * 60.0,
        "h" => n * 3600.0,
        _ => return None,
    };
    Some(Duration::from_secs_f64(secs))
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "ogr".into())
}

impl ClusterConfig {
    /// `cluster_config` from config.json, if present.
    pub fn from_json(raw: Option<&Value>) -> Result<Option<Self>, String> {
        let Some(v) = raw.and_then(|r| r.get("cluster_config")) else {
            return Ok(None);
        };
        if v.is_null() {
            return Ok(None);
        }
        serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| format!("cluster_config: {e}"))
    }

    /// Check the config and fill in defaults.
    pub fn settings(&self) -> Result<Settings, String> {
        if !self.mode.is_empty() && self.mode != "mesh" {
            return Err(format!(
                "cluster_config.type {:?} is not supported in this release (only \"mesh\"; broker mode is planned)",
                self.mode
            ));
        }
        let port = self.gossip.port.unwrap_or(DEFAULT_PORT);
        let secret = resolve_secret(&self.secret);
        if secret.len() < 16 {
            return Err(
                "cluster_config.secret (or OGR_CLUSTER_SECRET) must be set to a shared secret of at least 16 characters"
                    .into(),
            );
        }
        let discovery = if self.discovery.enabled {
            let d = &self.discovery;
            let kind = d.kind.trim();
            if PHASE2_DISCOVERY.contains(&kind) {
                return Err(format!(
                    "cluster_config.discovery.type {kind:?} is not supported in this release; use one of {DISCOVERY_TYPES:?}"
                ));
            }
            if !DISCOVERY_TYPES.contains(&kind) {
                return Err(format!(
                    "cluster_config.discovery.type must be one of {DISCOVERY_TYPES:?}, got {kind:?}"
                ));
            }
            if kind == "dns" && d.dns_names.iter().all(|n| n.trim().is_empty()) {
                return Err(
                    "cluster_config.discovery.dns_names is required for dns discovery".into(),
                );
            }
            if kind == "kubernetes"
                && d.k8s_label_selector.trim().is_empty()
                && d.service_name.trim().is_empty()
            {
                return Err(
                    "kubernetes discovery needs cluster_config.discovery.k8s_label_selector (pods) or service_name (endpoints)"
                        .into(),
                );
            }
            for c in &d.allowed_address_space {
                super::discovery::Cidr::parse(c).ok_or_else(|| {
                    format!("cluster_config.discovery.allowed_address_space: invalid CIDR {c:?}")
                })?;
            }
            if !d.dial_timeout.is_empty() && parse_duration(&d.dial_timeout).is_none() {
                return Err(format!(
                    "cluster_config.discovery.dial_timeout: invalid duration {:?}",
                    d.dial_timeout
                ));
            }
            Some(d.clone())
        } else {
            None
        };
        let peers: Vec<String> = self
            .peers
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        for p in &peers {
            if !p.contains(':') {
                return Err(format!("cluster_config.peers: {p:?} must be host:port"));
            }
        }
        if peers.is_empty() && discovery.as_ref().is_none_or(|d| d.kind == "static") {
            return Err(
                "cluster mode needs a non-empty cluster_config.peers list or cluster_config.discovery.enabled".into(),
            );
        }
        let tls = if self.tls.enabled {
            if self.tls.cert_file.is_empty() || self.tls.key_file.is_empty() {
                return Err("cluster_config.tls needs cert_file and key_file".into());
            }
            Some(self.tls.clone())
        } else {
            None
        };
        let t = &self.gossip.config;
        let heartbeat = Duration::from_millis(self.gossip.interval_ms.unwrap_or(1000).max(20));
        let dead_after = Duration::from_secs(t.timeout_seconds.unwrap_or(10).max(1));
        let node_id = match self.node_id.trim() {
            "" => format!("{}-{port}", hostname()),
            id => id.to_string(),
        };
        if node_id.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("cluster_config.node_id must not contain spaces".into());
        }
        let ms = |v: Option<u64>, d: u64| Duration::from_millis(v.unwrap_or(d).max(10));
        let secs = |v: Option<u64>, d: u64| Duration::from_secs(v.unwrap_or(d).max(1));
        Ok(Settings {
            node_id,
            region: match self.region.trim() {
                "" => "unknown".into(),
                r => r.to_string(),
            },
            port,
            bind_address: match self.bind_address.trim() {
                "" => "0.0.0.0".into(),
                a => a.to_string(),
            },
            advertise_address: self.advertise_address.trim().to_string(),
            secret,
            peers,
            discovery_interval: Duration::from_secs(
                discovery
                    .as_ref()
                    .and_then(|d| d.interval_seconds)
                    .unwrap_or(30)
                    .max(1),
            ),
            discovery,
            heartbeat,
            dead_after,
            success_threshold: t.success_threshold.unwrap_or(3).max(1),
            failure_threshold: t.failure_threshold.unwrap_or(3).max(1),
            dial_timeout: Duration::from_secs(self.grpc.dial_timeout_seconds.unwrap_or(5).max(1)),
            tls,
            usage_interval: ms(self.sync.usage_interval_ms, 500),
            state_interval: secs(self.sync.state_interval_seconds, 5),
            replicate_interval: ms(self.sync.replicate_interval_ms, 200),
            anti_entropy: secs(self.sync.anti_entropy_seconds, 10),
            forward_writes: self.forward_writes.unwrap_or(true),
        })
    }

    /// The config as the API shows it (secret redacted).
    pub fn redacted(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(o) = v.as_object_mut() {
            let set = !resolve_secret(&self.secret).is_empty();
            o.insert("secret".into(), json!(if set { "<redacted>" } else { "" }));
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(v: Value) -> Result<Settings, String> {
        ClusterConfig::from_json(Some(&json!({ "cluster_config": v })))?
            .unwrap()
            .settings()
    }

    const SECRET: &str = "0123456789abcdef";

    #[test]
    fn defaults_and_bifrost_shape() {
        let s = parse(json!({
            "enabled": true, "node_id": "n1", "region": "eu", "secret": SECRET,
            "discovery": {"enabled": true, "type": "kubernetes", "service_name": "ogr-cluster",
                          "k8s_label_selector": "app=ogr"},
            "gossip": {"port": 10101, "config": {"timeout_seconds": 7, "success_threshold": 2, "failure_threshold": 4}},
            "grpc": {"port": 10102, "dial_timeout_seconds": 3}
        }))
        .unwrap();
        assert_eq!(
            (s.node_id.as_str(), s.region.as_str(), s.port),
            ("n1", "eu", 10101)
        );
        assert_eq!(s.dead_after, Duration::from_secs(7));
        assert_eq!((s.success_threshold, s.failure_threshold), (2, 4));
        assert_eq!(s.dial_timeout, Duration::from_secs(3));
        assert!(s.forward_writes);
        let s = parse(json!({"enabled": true, "secret": SECRET, "peers": ["a:10101"]})).unwrap();
        assert_eq!(s.region, "unknown");
        assert!(s.node_id.ends_with("-10101"));
        assert_eq!(s.heartbeat, Duration::from_secs(1));
    }

    #[test]
    fn rejects_bad_configs() {
        let e = |v: Value| parse(v).unwrap_err();
        assert!(e(json!({"enabled": true, "peers": ["a:1"]})).contains("secret"));
        assert!(e(json!({"enabled": true, "secret": SECRET})).contains("peers"));
        assert!(
            e(json!({"enabled": true, "secret": SECRET, "peers": ["nohost"]}))
                .contains("host:port")
        );
        assert!(
            e(json!({"enabled": true, "secret": SECRET, "discovery": {"enabled": true, "type": "consul"}}))
                .contains("not supported")
        );
        assert!(e(json!({"enabled": true, "secret": SECRET, "type": "broker"})).contains("broker"));
        assert!(
            e(json!({"enabled": true, "secret": SECRET, "discovery": {"enabled": true, "type": "dns"}}))
                .contains("dns_names")
        );
        assert!(
            e(json!({"enabled": true, "secret": SECRET,
                     "discovery": {"enabled": true, "type": "dns", "dns_names": ["x"], "allowed_address_space": ["10.0.0.0/33"]}}))
            .contains("CIDR")
        );
        assert!(e(json!({"enabled": true, "secret": SECRET, "peers": ["a:1"], "tls": {"enabled": true}})).contains("cert_file"));
    }

    #[test]
    fn durations_and_redaction() {
        assert_eq!(parse_duration("10s"), Some(Duration::from_secs(10)));
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("7"), Some(Duration::from_secs(7)));
        assert_eq!(parse_duration("x"), None);
        let c: ClusterConfig = serde_json::from_value(json!({"secret": SECRET})).unwrap();
        assert_eq!(c.redacted()["secret"], "<redacted>");
    }
}
