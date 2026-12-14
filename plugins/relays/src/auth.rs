//! Building the upstream request: host-pinned URL, caller headers minus
//! credentials, the relay's extra headers, then the relay's credential
//! (Bifrost `core/relay/auth.go`, `endpoint.go buildRequest`).

use std::collections::{BTreeMap, HashMap};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use hmac::{KeyInit, Mac};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sha2::{Digest, Sha256};

use crate::config::RelayConfig;

/// Caller headers never forwarded: credentials, cookies, hop-by-hop, framing
/// and method overrides (the upstream would run the call as another method than
/// the one the relay routed and priced).
pub const DROPPED_HEADERS: &[&str] = &[
    "authorization",
    "api-key",
    "x-api-key",
    "x-goog-api-key",
    "ocp-apim-subscription-key",
    "subscription-key",
    "x-functions-key",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "host",
    "connection",
    "transfer-encoding",
    "accept-encoding",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "proxy-connection",
    "proxy-authenticate",
    "content-length",
    "x-http-method-override",
    "x-http-method",
    "x-method-override",
];

/// Credential-looking headers an auth proxy may add (`*secret*`, `*-token`,
/// `cf-access-jwt-assertion`, `x-amzn-oidc-*`), never forwarded to a third party.
pub fn is_sensitive_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("secret")
        || n.contains("password")
        || n.ends_with("-token")
        || n == "cf-access-jwt-assertion"
        || n.starts_with("x-amzn-oidc-")
        || n == "x-forwarded-access-token"
}

/// Which caller headers (already lower-cased) reach the upstream.
pub fn caller_header_allowed(relay: &RelayConfig, name: &str) -> bool {
    if DROPPED_HEADERS.contains(&name) || name.starts_with("x-ogr-") || is_sensitive_header(name) {
        return false;
    }
    if let Some(h) = auth_header(relay)
        && h.eq_ignore_ascii_case(name)
    {
        return false;
    }
    // Under SigV4 only the operation name of the caller's x-amz-* headers is forwarded.
    !(relay.auth_type() == "aws_sigv4" && name.starts_with("x-amz-") && name != "x-amz-target")
}

/// The header the relay's credential travels in.
pub fn auth_header(relay: &RelayConfig) -> Option<&str> {
    match relay.auth_type() {
        "header" => Some(relay.auth.header_name.as_str()),
        "bearer" | "basic" | "aws_sigv4" => Some("authorization"),
        _ => None,
    }
}

pub fn auth_query_param(relay: &RelayConfig) -> Option<&str> {
    (relay.auth_type() == "query").then_some(relay.auth.query_param.as_str())
}

/// Remove the caller's own copy of the query credential, in any ASCII case:
/// some APIs read `KEY` as `key`.
pub fn strip_caller_query_credential(relay: &RelayConfig, raw: &str) -> Result<String, String> {
    let Some(param) = auth_query_param(relay) else {
        return Ok(raw.to_string());
    };
    let has_param = raw
        .to_ascii_lowercase()
        .contains(&param.to_ascii_lowercase());
    if raw.is_empty() || (!has_param && !raw.contains('%')) {
        return Ok(raw.to_string());
    }
    if raw.contains(';') {
        return Err(
            "query string cannot be parsed: a ; separator is ambiguous under query auth".into(),
        );
    }
    let kept: Vec<&str> = raw
        .split('&')
        .filter(|seg| {
            let name = seg.split('=').next().unwrap_or("");
            let decoded = percent_encoding::percent_decode_str(&name.replace('+', " "))
                .decode_utf8_lossy()
                .to_string();
            !decoded.eq_ignore_ascii_case(param)
        })
        .collect();
    Ok(kept.join("&"))
}

const PATH_ENCODE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');

const QUERY_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Percent-decode a raw relay path (`%2F` reads as `/`, as Bifrost matches decoded paths).
pub fn decode_path(raw: &str) -> String {
    percent_encoding::percent_decode_str(raw)
        .decode_utf8_lossy()
        .to_string()
}

/// Reject traversal and control characters in a decoded relay path.
pub fn validate_path(path: &str) -> Result<(), String> {
    if path.split('/').any(|s| s == ".." || s == ".") {
        return Err("relay path must not contain . or .. segments".into());
    }
    if path.chars().any(|c| c.is_control()) {
        return Err("relay path must not contain control characters".into());
    }
    Ok(())
}

/// Upstream URL: base URL (with its own path) + the decoded caller path + query,
/// then the query credential.
pub fn build_url(relay: &RelayConfig, path: &str, raw_query: &str) -> Result<String, String> {
    validate_path(path)?;
    let query = strip_caller_query_credential(relay, raw_query)?;
    let base = relay.base_url.trim().trim_end_matches('/');
    let encoded_path = utf8_percent_encode(path, PATH_ENCODE).to_string();
    let mut url = format!("{base}{encoded_path}");
    if !query.is_empty() {
        url.push('?');
        url.push_str(&query);
    }
    url::Url::parse(&url).map_err(|e| format!("invalid relay URL: {e}"))?;
    if let Some(param) = auth_query_param(relay) {
        let v = relay.credential_value();
        if !v.is_empty() {
            url.push(if query.is_empty() { '?' } else { '&' });
            url.push_str(&utf8_percent_encode(param, QUERY_COMPONENT).to_string());
            url.push('=');
            url.push_str(&utf8_percent_encode(&v, QUERY_COMPONENT).to_string());
        }
    }
    Ok(url)
}

/// Headers sent upstream: caller's allowed headers, then the relay's extra
/// headers (which replace a caller copy), then the credential (which always wins).
pub fn build_headers(
    relay: &RelayConfig,
    caller: &HashMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in caller {
        if caller_header_allowed(relay, k) {
            out.insert(k.to_ascii_lowercase(), v.clone());
        }
    }
    for (k, v) in &relay.extra_headers {
        out.insert(k.to_ascii_lowercase(), v.value());
    }
    let value = relay.credential_value();
    match relay.auth_type() {
        "bearer" if !value.is_empty() => {
            out.insert("authorization".into(), format!("Bearer {value}"));
        }
        "header" if !value.is_empty() => {
            out.insert(
                relay.auth.header_name.to_ascii_lowercase(),
                format!("{}{value}", relay.auth.value_prefix),
            );
        }
        "basic" if !value.is_empty() => {
            out.insert(
                "authorization".into(),
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
                ),
            );
        }
        _ => {}
    }
    out
}

/// AWS credentials for SigV4: explicit keys, else the process environment.
#[derive(Debug, Clone)]
pub struct AwsKeys {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
    pub region: String,
}

pub fn aws_keys(relay: &RelayConfig) -> Result<AwsKeys, String> {
    let a = relay
        .credential
        .as_ref()
        .and_then(|c| c.aws.as_ref())
        .ok_or("aws_sigv4 auth needs credential.aws.region")?;
    let get = |s: &Option<crate::config::Secret>| {
        s.as_ref()
            .map(|x| x.value())
            .filter(|x| !x.trim().is_empty())
    };
    let region = get(&a.region).ok_or("aws_sigv4 auth needs credential.aws.region")?;
    if get(&a.role_arn).is_some() {
        return Err("assuming an AWS role (credential.aws.role_arn) is not supported yet; use explicit keys or AWS_* environment variables".into());
    }
    let (ak, sk, token) = match (get(&a.access_key), get(&a.secret_key)) {
        (Some(ak), Some(sk)) => (ak, sk, get(&a.session_token)),
        _ => {
            let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
            match (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
                (Some(ak), Some(sk)) => (ak, sk, env("AWS_SESSION_TOKEN")),
                _ => {
                    return Err("aws_sigv4: no explicit keys and no AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY in the environment (instance roles are not supported yet)".into());
                }
            }
        }
    };
    Ok(AwsKeys {
        access_key: ak,
        secret_key: sk,
        session_token: token,
        region,
    })
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = hmac::Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key length");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn aws_encode(s: &str) -> String {
    utf8_percent_encode(s, QUERY_COMPONENT).to_string()
}

/// Sign a request with AWS Signature Version 4. Adds `x-amz-date`,
/// `x-amz-security-token` (when a session token is set) and `authorization`.
pub fn sign_sigv4(
    method: &str,
    url: &str,
    headers: &mut BTreeMap<String, String>,
    body: &[u8],
    service: &str,
    keys: &AwsKeys,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    for h in [
        "x-amz-date",
        "x-amz-security-token",
        "x-amz-content-sha256",
        "x-amz-credential",
        "x-amz-signature",
        "x-amz-algorithm",
        "x-amz-signedheaders",
        "x-amz-expires",
        "authorization",
    ] {
        headers.remove(h);
    }
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let host = match u.port() {
        Some(p) => format!("{}:{p}", u.host_str().unwrap_or("")),
        None => u.host_str().unwrap_or("").to_string(),
    };
    headers.insert("host".into(), host);
    headers.insert("x-amz-date".into(), amz_date.clone());
    if let Some(t) = &keys.session_token {
        headers.insert("x-amz-security-token".into(), t.clone());
    }
    let payload_hash = sha256_hex(body);
    if service == "s3" {
        headers.insert("x-amz-content-sha256".into(), payload_hash.clone());
    }
    // Canonical URI: every segment URI-encoded (twice for non-S3 services, as AWS requires).
    let raw_path = if u.path().is_empty() { "/" } else { u.path() };
    let canonical_uri = if service == "s3" {
        raw_path.to_string()
    } else {
        raw_path
            .split('/')
            .map(aws_encode)
            .collect::<Vec<_>>()
            .join("/")
    };
    let mut q: Vec<(String, String)> = u
        .query_pairs()
        .map(|(k, v)| (aws_encode(&k), aws_encode(&v)))
        .collect();
    q.sort();
    let canonical_query = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let signed: Vec<(&String, &String)> = headers
        .iter()
        .filter(|(k, _)| *k == "host" || *k == "content-type" || k.starts_with("x-amz-"))
        .collect();
    let canonical_headers: String = signed
        .iter()
        .map(|(k, v)| {
            format!(
                "{k}:{}\n",
                v.split_whitespace().collect::<Vec<_>>().join(" ")
            )
        })
        .collect();
    let signed_headers = signed
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        method.to_ascii_uppercase()
    );
    let scope = format!("{date}/{}/{service}/aws4_request", keys.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac(
        format!("AWS4{}", keys.secret_key).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac(&k_date, keys.region.as_bytes());
    let k_service = hmac(&k_region, service.as_bytes());
    let k_signing = hmac(&k_service, b"aws4_request");
    let signature = hex::encode(hmac(&k_signing, string_to_sign.as_bytes()));
    headers.insert(
        "authorization".into(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            keys.access_key
        ),
    );
    Ok(())
}

/// Hide the query credential in anything echoed back (redirect `Location`).
pub fn redact_secret(relay: &RelayConfig, s: &str) -> String {
    let Some(_) = auth_query_param(relay) else {
        return s.to_string();
    };
    let v = relay.credential_value();
    if v.is_empty() {
        return s.to_string();
    }
    s.replace(&aws_encode(&v), "<redacted>")
        .replace(&v, "<redacted>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn relay(v: serde_json::Value) -> RelayConfig {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn query_auth_replaces_caller_copy() {
        let r = relay(
            json!({"name":"m","base_url":"https://maps.example.com/api/",
            "auth":{"type":"query","query_param":"key"},"credential":{"value":"s3cr3t"}}),
        );
        let u = build_url(&r, "/geo code", "q=1&key=mine&x=2").unwrap();
        assert_eq!(
            u,
            "https://maps.example.com/api/geo%20code?q=1&x=2&key=s3cr3t"
        );
        assert!(build_url(&r, "/a/../b", "").is_err());
        assert_eq!(
            redact_secret(&r, "https://x/?key=s3cr3t"),
            "https://x/?key=<redacted>"
        );
    }

    #[test]
    fn headers_strip_credentials_and_apply_auth() {
        let r = relay(json!({"name":"t","base_url":"https://x",
            "auth":{"type":"header","header_name":"X-Api-Key","value_prefix":"Token "},
            "credential":{"value":"k1"},"extra_headers":{"X-Team":"research"}}));
        let mut caller = HashMap::new();
        for (k, v) in [
            ("authorization", "Bearer sk-ogr-x"),
            ("x-api-key", "caller"),
            ("x-team", "mine"),
            ("x-ogr-vk", "sk-ogr-x"),
            ("content-type", "application/json"),
            ("x-client-secret", "s"),
        ] {
            caller.insert(k.to_string(), v.to_string());
        }
        let h = build_headers(&r, &caller);
        assert_eq!(h.get("x-api-key").unwrap(), "Token k1");
        assert_eq!(h.get("x-team").unwrap(), "research");
        assert_eq!(h.get("content-type").unwrap(), "application/json");
        assert!(!h.contains_key("authorization"));
        assert!(!h.contains_key("x-ogr-vk"));
        assert!(!h.contains_key("x-client-secret"));
        let b = relay(
            json!({"name":"b","base_url":"https://x","auth":{"type":"basic"},"credential":{"value":"u:p"}}),
        );
        assert_eq!(
            build_headers(&b, &HashMap::new())["authorization"],
            "Basic dTpw"
        );
    }

    // Bifrost #10494: the caller's credential is dropped in any ASCII case.
    #[test]
    fn query_auth_strips_caller_copy_in_any_case() {
        let r = relay(
            json!({"name":"m","base_url":"https://x","auth":{"type":"query","query_param":"api_key"},
            "credential":{"value":"s3cr3t"}}),
        );
        let strip = |q: &str| strip_caller_query_credential(&r, q).unwrap();
        assert_eq!(strip("API_KEY=caller&q=1"), "q=1");
        assert_eq!(strip("q=1&Api_Key=caller"), "q=1");
        assert_eq!(strip("API%5FKEY=caller&q=1"), "q=1");
        assert_eq!(strip("my_api_key=1&q=2"), "my_api_key=1&q=2");
        // A Kelvin sign is not k to any API, raw or encoded.
        assert_eq!(strip("API_\u{212a}EY=c&q=1"), "API_\u{212a}EY=c&q=1");
        assert_eq!(strip("API_%E2%84%AAEY=c&q=1"), "API_%E2%84%AAEY=c&q=1");
    }

    // Bifrost #10494: a caller cannot run a call as another method than the
    // one the relay routed and priced.
    #[test]
    fn caller_method_override_headers_are_dropped() {
        let mut caller = HashMap::new();
        for k in [
            "x-http-method-override",
            "x-http-method",
            "x-method-override",
        ] {
            caller.insert(k.to_string(), "POST".to_string());
        }
        let r = relay(json!({"name":"t","base_url":"https://x","auth":{"type":"none"}}));
        assert!(build_headers(&r, &caller).is_empty());
        // The operator may still configure one.
        let r = relay(
            json!({"name":"t","base_url":"https://x","auth":{"type":"none"},
            "extra_headers":{"X-HTTP-Method-Override":"PATCH"}}),
        );
        assert_eq!(
            build_headers(&r, &caller)["x-http-method-override"],
            "PATCH"
        );
    }

    #[test]
    fn sigv4_get_vanilla_vector() {
        // AWS SigV4 test suite: get-vanilla.
        let keys = AwsKeys {
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
            region: "us-east-1".into(),
        };
        let mut h = BTreeMap::new();
        let now = Utc.with_ymd_and_hms(2015, 8, 30, 12, 36, 0).unwrap();
        sign_sigv4(
            "GET",
            "https://example.amazonaws.com/",
            &mut h,
            b"",
            "service",
            &keys,
            now,
        )
        .unwrap();
        assert_eq!(
            h["authorization"],
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }
}
