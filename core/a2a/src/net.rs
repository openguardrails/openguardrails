//! Outbound connection policy and upstream HTTP clients
//! (Bifrost `core/agent/networkpolicy.go`, `clientFor`, OAuth client credentials).
//!
//! * Destinations are resolved and checked before connecting: public addresses
//!   are allowed; private, loopback and CGNAT addresses need an entry in
//!   `client_config.a2a_private_allowlist` (hostname, IP or CIDR); link-local
//!   and cloud metadata addresses are always blocked.
//! * Each upstream connection (card fetch, runtime) gets its own client with
//!   the configured TLS settings; redirects are never followed.
//! * OAuth 2.0 client-credentials tokens are cached until shortly before expiry.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ipnet::IpNet;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use url::Url;

use crate::config::{AuthType, OAuthConfig, UpstreamAuth, origin_of, validated_http_url};

/// A destination refused by the private-network policy.
#[derive(Debug, Clone, PartialEq)]
pub struct Blocked(pub String);

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn always_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_link_local() // 169.254.0.0/16 incl. 169.254.169.254 metadata
                || v4.octets() == [100, 100, 100, 200] // Alibaba metadata
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            (v6.segments()[0] & 0xffc0) == 0xfe80 // link-local
                || v6.segments() == [0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254] // AWS IMDS v6
                || v6.to_ipv4_mapped().is_some_and(|m| always_blocked(IpAddr::V4(m)))
        }
    }
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_unspecified()
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10
                || o[0] == 0
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // unique local
                || v6.to_ipv4_mapped().is_some_and(|m| is_private(IpAddr::V4(m)))
        }
    }
}

/// Whether `host`/`ip` matches an allowlist entry (hostname, IP or CIDR).
fn allowlisted(host: &str, ip: IpAddr, allowlist: &[String]) -> bool {
    allowlist.iter().any(|entry| {
        let e = entry.trim();
        if e.is_empty() {
            return false;
        }
        if e.eq_ignore_ascii_case(host) {
            return true;
        }
        if let Ok(a) = e.parse::<IpAddr>() {
            return a == ip;
        }
        if let Ok(net) = e.parse::<IpNet>() {
            return net.contains(&ip);
        }
        false
    })
}

/// Resolve `url`'s host and refuse disallowed destinations.
pub async fn check_destination(url: &Url, allowlist: &[String]) -> Result<(), Blocked> {
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs: Vec<IpAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(it) => it.map(|a| a.ip()).collect(),
            Err(e) => return Err(Blocked(format!("cannot resolve {host}: {e}"))),
        },
    };
    if addrs.is_empty() {
        return Err(Blocked(format!("cannot resolve {host}")));
    }
    for ip in addrs {
        if always_blocked(ip) {
            return Err(Blocked(format!(
                "destination {host} ({ip}) is a link-local or metadata address and is always blocked"
            )));
        }
        if is_private(ip) && !allowlisted(&host, ip, allowlist) {
            return Err(Blocked(format!(
                "destination {host} ({ip}) is a private address; add it to the Agent Gateway private network allowlist (Agent Settings)"
            )));
        }
    }
    Ok(())
}

/// Build an upstream HTTP client honoring the connection's TLS settings.
pub fn build_client(auth: Option<&UpstreamAuth>) -> Result<reqwest::Client, String> {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(90));
    if let Some(tls) = auth.and_then(|a| a.tls.as_ref()) {
        if tls.insecure_skip_verify {
            b = b.tls_danger_accept_invalid_certs(true);
        }
        if let Some(ca) = tls
            .ca_cert_pem
            .as_ref()
            .map(|s| s.resolve())
            .filter(|s| !s.is_empty())
        {
            let certs = reqwest::Certificate::from_pem_bundle(ca.as_bytes())
                .map_err(|e| format!("invalid CA certificate PEM: {e}"))?;
            for c in certs {
                b = b.add_root_certificate(c);
            }
        }
        let cert = tls
            .client_cert_pem
            .as_ref()
            .map(|s| s.resolve())
            .unwrap_or_default();
        let key = tls
            .client_key_pem
            .as_ref()
            .map(|s| s.resolve())
            .unwrap_or_default();
        if !cert.is_empty() && !key.is_empty() {
            let pem = format!("{cert}\n{key}");
            let id = reqwest::Identity::from_pem(pem.as_bytes())
                .map_err(|e| format!("invalid mTLS client certificate/key: {e}"))?;
            b = b.identity(id);
        }
    }
    b.build()
        .map_err(|e| format!("building upstream client: {e}"))
}

/// OAuth access-token cache keyed by credential id (`<agent>/<phase>`).
#[derive(Default)]
pub struct TokenCache {
    tokens: Mutex<HashMap<String, (String, Instant, u64)>>,
}

fn oauth_fingerprint(o: &OAuthConfig) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    o.provider_url.hash(&mut h);
    o.discovery_url.hash(&mut h);
    o.token_url.hash(&mut h);
    o.client_id.as_ref().map(|s| s.resolve()).hash(&mut h);
    o.client_secret.as_ref().map(|s| s.resolve()).hash(&mut h);
    o.scopes.hash(&mut h);
    o.resource.hash(&mut h);
    h.finish()
}

impl TokenCache {
    pub fn invalidate(&self, id: &str) {
        self.tokens.lock().unwrap().remove(id);
    }

    /// A valid access token for `oauth`, fetching one if needed.
    pub async fn token(
        &self,
        id: &str,
        oauth: &OAuthConfig,
        client: &reqwest::Client,
        allowlist: &[String],
    ) -> Result<String, String> {
        let fp = oauth_fingerprint(oauth);
        if let Some((tok, exp, f)) = self.tokens.lock().unwrap().get(id)
            && *f == fp
            && *exp > Instant::now()
        {
            return Ok(tok.clone());
        }
        let token_url = resolve_token_url(oauth, client, allowlist).await?;
        let url = validated_http_url(&token_url)?;
        check_destination(&url, allowlist).await.map_err(|b| b.0)?;
        let mut form: Vec<(&str, String)> = vec![
            ("grant_type", "client_credentials".into()),
            (
                "client_id",
                oauth
                    .client_id
                    .as_ref()
                    .map(|s| s.resolve())
                    .unwrap_or_default(),
            ),
            (
                "client_secret",
                oauth
                    .client_secret
                    .as_ref()
                    .map(|s| s.resolve())
                    .unwrap_or_default(),
            ),
        ];
        if !oauth.scopes.is_empty() {
            form.push(("scope", oauth.scopes.join(" ")));
        }
        if !oauth.resource.is_empty() {
            form.push(("resource", oauth.resource.clone()));
        }
        let body: String = form
            .iter()
            .map(|(k, v)| {
                format!(
                    "{k}={}",
                    url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        let resp = client
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(body)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| format!("oauth token request failed: {e}"))?;
        let status = resp.status();
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("oauth token response is not JSON: {e}"))?;
        if !status.is_success() {
            return Err(format!("oauth token request failed with HTTP {status}"));
        }
        let tok = v
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("oauth token response has no access_token")?
            .to_string();
        let ttl = v.get("expires_in").and_then(Value::as_u64).unwrap_or(300);
        let exp = Instant::now() + Duration::from_secs(ttl.saturating_sub(30).max(5));
        self.tokens
            .lock()
            .unwrap()
            .insert(id.to_string(), (tok.clone(), exp, fp));
        Ok(tok)
    }
}

/// `token_url`, or the `token_endpoint` from discovery (same-origin only).
async fn resolve_token_url(
    o: &OAuthConfig,
    client: &reqwest::Client,
    allowlist: &[String],
) -> Result<String, String> {
    if !o.token_url.is_empty() {
        return Ok(o.token_url.clone());
    }
    let discovery = if !o.discovery_url.is_empty() {
        o.discovery_url.clone()
    } else {
        format!(
            "{}/.well-known/oauth-authorization-server",
            o.provider_url.trim_end_matches('/')
        )
    };
    let du = validated_http_url(&discovery)?;
    check_destination(&du, allowlist).await.map_err(|b| b.0)?;
    let v: Value = client
        .get(du.clone())
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| format!("oauth discovery failed: {e}"))?
        .json()
        .await
        .map_err(|e| format!("oauth discovery document is not JSON: {e}"))?;
    let t = v
        .get("token_endpoint")
        .and_then(Value::as_str)
        .ok_or("oauth discovery document has no token_endpoint")?;
    let tu = validated_http_url(t)?;
    if origin_of(&tu) != origin_of(&du) {
        return Err(
            "discovered token endpoint has a different origin than the discovery document; set token_url explicitly"
                .into(),
        );
    }
    Ok(t.to_string())
}

/// Resolved credential headers for one connection.
pub async fn auth_headers(
    auth: Option<&UpstreamAuth>,
    cred_id: &str,
    tokens: &TokenCache,
    client: &reqwest::Client,
    allowlist: &[String],
) -> Result<HeaderMap, String> {
    let mut h = HeaderMap::new();
    let Some(auth) = auth else {
        return Ok(h);
    };
    match auth.kind {
        AuthType::None => {}
        AuthType::Headers => {
            for (k, v) in &auth.headers {
                let name = HeaderName::from_bytes(k.as_bytes())
                    .map_err(|_| format!("invalid header name {k:?}"))?;
                let value = v.resolve();
                if value.is_empty() {
                    return Err(format!(
                        "credential for header {k:?} resolved to an empty value"
                    ));
                }
                let value = HeaderValue::from_str(&value)
                    .map_err(|_| format!("invalid value for header {k:?}"))?;
                h.insert(name, value);
            }
        }
        AuthType::Oauth => {
            if let Some(o) = &auth.oauth {
                let tok = tokens.token(cred_id, o, client, allowlist).await?;
                h.insert(
                    reqwest::header::AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {tok}"))
                        .map_err(|_| "invalid oauth token".to_string())?,
                );
            }
        }
    }
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn destination_policy() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(
            check_destination(&u("http://127.0.0.1:9/x"), &[])
                .await
                .is_err()
        );
        assert!(
            check_destination(&u("http://127.0.0.1:9/x"), &["127.0.0.1".into()])
                .await
                .is_ok()
        );
        assert!(
            check_destination(&u("http://10.1.2.3/x"), &["10.0.0.0/8".into()])
                .await
                .is_ok()
        );
        assert!(
            check_destination(&u("http://169.254.169.254/x"), &["169.254.0.0/16".into()])
                .await
                .is_err()
        );
        assert!(
            check_destination(&u("http://[::1]:8080/"), &["::1".into()])
                .await
                .is_ok()
        );
        assert!(check_destination(&u("http://8.8.8.8/"), &[]).await.is_ok());
        assert!(
            check_destination(&u("http://localhost:1/"), &["localhost".into()])
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn header_auth_resolves() {
        let a: UpstreamAuth = serde_json::from_value(serde_json::json!({
            "type": "headers", "headers": {"X-Agent-Key": "k-123"}
        }))
        .unwrap();
        let c = build_client(Some(&a)).unwrap();
        let h = auth_headers(Some(&a), "x", &TokenCache::default(), &c, &[])
            .await
            .unwrap();
        assert_eq!(h["x-agent-key"], "k-123");
    }
}
