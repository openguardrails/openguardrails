//! What kind of credential a captured request carries. A subscription token is
//! itself the upstream credential and must reach its own vendor unchanged
//! (Bifrost `applyPassthroughCallerAuth`); anything else is replaced by the
//! gateway's keys.

use base64::Engine as _;
use hyper::{HeaderMap, header};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Credential {
    /// Claude OAuth token or ChatGPT sign-in token.
    Subscription,
    /// API key, or nothing.
    ApiKey,
}

pub fn classify(h: &HeaderMap) -> Credential {
    let auth = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some((scheme, token)) = auth.split_once(' ') else {
        return Credential::ApiKey;
    };
    let token = token.trim();
    // As upstream: an x-api-key alongside means API mode.
    let api_key = h.get("x-api-key").is_some_and(|v| !v.is_empty());
    let claude = !api_key && token.to_ascii_lowercase().starts_with("sk-ant-oat");
    if scheme.eq_ignore_ascii_case("bearer") && (claude || is_chatgpt(token)) {
        Credential::Subscription
    } else {
        Credential::ApiKey
    }
}

/// A JWT whose (unverified) issuer is auth.openai.com; the vendor verifies it.
fn is_chatgpt(token: &str) -> bool {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 || !parts[0].starts_with("eyJ") {
        return false;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .ok()
        .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
        .is_some_and(|v| v["iss"] == "https://auth.openai.com")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(auth: &str, key: Option<&str>) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert(header::AUTHORIZATION, auth.parse().unwrap());
        if let Some(k) = key {
            m.insert("x-api-key", k.parse().unwrap());
        }
        m
    }

    #[test]
    fn classification() {
        use Credential::*;
        let jwt = |iss: &str| {
            let e = |s: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
            format!(
                "Bearer {}.{}.sig",
                e("{\"alg\":\"RS256\"}".into()),
                e(format!("{{\"iss\":\"{iss}\"}}"))
            )
        };
        assert_eq!(classify(&h("Bearer sk-ant-oat01-x", None)), Subscription);
        assert_eq!(classify(&h("bearer SK-ANT-OAT01-x", None)), Subscription);
        assert_eq!(classify(&h("Bearer sk-ant-oat01-x", Some("k"))), ApiKey);
        assert_eq!(classify(&h("Bearer sk-ant-api03-x", None)), ApiKey);
        assert_eq!(
            classify(&h(&jwt("https://auth.openai.com"), None)),
            Subscription
        );
        assert_eq!(classify(&h(&jwt("https://idp.corp"), None)), ApiKey);
        assert_eq!(classify(&HeaderMap::new()), ApiKey);
    }
}
