//! Outbound address policy for webhook receivers (Bifrost
//! `core.ValidateExternalURL` + `network.SSRFSafeDialContext`).
//!
//! - Unspecified (`0.0.0.0`, `::`) and link-local (`169.254/16` — which holds
//!   the cloud metadata address — and `fe80::/10`) are always refused.
//! - Private networks (RFC 1918, CGNAT `100.64/10`, ULA `fc00::/7`) and
//!   loopback are refused unless the endpoint sets `allow_private_network`.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

/// Why an address is refused, or `None` when it may be dialed.
pub fn refuse_ip(ip: IpAddr, allow_private: bool) -> Option<&'static str> {
    if ip.is_unspecified() {
        return Some("unspecified IP addresses are not allowed");
    }
    if is_link_local(ip) {
        return Some("link-local IP addresses are not allowed");
    }
    if !allow_private && (ip.is_loopback() || is_private(ip)) {
        return Some("private IP addresses are not allowed");
    }
    None
}

fn is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_link_local();
            }
            (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private(IpAddr::V4(v4)) || v4.is_loopback();
            }
            (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Resolve `host:port` and apply the policy to every address. Returns the
/// addresses to dial (pinned, so a second lookup cannot rebind).
pub async fn resolve_checked(
    host: &str,
    port: u16,
    allow_private: bool,
) -> Result<Vec<SocketAddr>, String> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        match tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((host, port)),
        )
        .await
        {
            Ok(Ok(it)) => it.collect(),
            Ok(Err(e)) => return Err(format!("failed to resolve hostname: {e}")),
            Err(_) => return Err("failed to resolve hostname: timed out".into()),
        }
    };
    if addrs.is_empty() {
        return Err("failed to resolve hostname: no addresses".into());
    }
    for a in &addrs {
        if let Some(why) = refuse_ip(a.ip(), allow_private) {
            return Err(why.into());
        }
    }
    Ok(addrs)
}

/// Registration-time URL check (Bifrost `validateWebhookEndpointURL`):
/// http(s) only, https unless private networks are allowed, no credentials or
/// fragment, and the host must resolve to permitted addresses. Loopback passes
/// here (as in Bifrost) but is refused at delivery without `allow_private_network`.
pub async fn validate_url(raw: &str, allow_private: bool) -> Result<url::Url, String> {
    if raw.is_empty() {
        return Err("webhook URL cannot be empty".into());
    }
    let u = url::Url::parse(raw).map_err(|e| format!("invalid webhook URL: {e}"))?;
    match u.scheme() {
        "https" => {}
        "http" if allow_private => {}
        "http" => {
            return Err("webhook URL must use https (http requires allow_private_network)".into());
        }
        other => {
            return Err(format!(
                "only https and http schemes are allowed, got: {other}"
            ));
        }
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("webhook URL must not contain credentials".into());
    }
    if u.fragment().is_some() {
        return Err("webhook URL must not contain a fragment".into());
    }
    let host = u
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or("URL must have a hostname")?;
    let port = u.port_or_known_default().unwrap_or(443);
    let addrs = resolve_checked(host, port, true).await?;
    if !allow_private {
        for a in addrs {
            if !a.ip().is_loopback() && is_private(a.ip()) {
                return Err("private IP addresses are not allowed".into());
            }
        }
    }
    Ok(u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(refuse_ip(ip("169.254.169.254"), true).is_some());
        assert!(refuse_ip(ip("0.0.0.0"), true).is_some());
        assert!(refuse_ip(ip("fe80::1"), true).is_some());
        assert!(refuse_ip(ip("10.0.0.1"), false).is_some());
        assert!(refuse_ip(ip("100.64.1.1"), false).is_some());
        assert!(refuse_ip(ip("127.0.0.1"), false).is_some());
        assert!(refuse_ip(ip("10.0.0.1"), true).is_none());
        assert!(refuse_ip(ip("127.0.0.1"), true).is_none());
        assert!(refuse_ip(ip("8.8.8.8"), false).is_none());
        assert!(refuse_ip(ip("fd00::1"), false).is_some());
    }

    #[tokio::test]
    async fn url_rules() {
        assert!(validate_url("http://127.0.0.1:9/x", false).await.is_err());
        assert!(validate_url("http://127.0.0.1:9/x", true).await.is_ok());
        assert!(validate_url("https://10.1.2.3/x", false).await.is_err());
        assert!(
            validate_url("https://169.254.169.254/", true)
                .await
                .is_err()
        );
        assert!(validate_url("https://u:p@1.1.1.1/", false).await.is_err());
        assert!(validate_url("https://1.1.1.1/#f", false).await.is_err());
        assert!(validate_url("ftp://1.1.1.1/", true).await.is_err());
        assert!(validate_url("https://1.1.1.1/hook", false).await.is_ok());
    }
}
