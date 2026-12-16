//! `client_credentials` auth for upstream MCP servers (Bifrost
//! `framework/oauth2/clientcredentials.go`): one token per client, minted with
//! the OAuth client credentials grant and shared by every caller.
//!
//! Not ported: `private_key_jwt`, and discovering `token_url` from the server.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::SecretVar;

pub const CLIENT_SECRET_BASIC: &str = "client_secret_basic";
pub const CLIENT_SECRET_POST: &str = "client_secret_post";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientCredentials {
    #[serde(default)]
    pub token_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<SecretVar>,
    /// `client_secret_basic` (default) or `client_secret_post`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth_method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// RFC 8707 resource: absent sends the server URL, empty sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// Optional OAuth audience (e.g. Auth0), independent of resource.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub audience: String,
}

fn is_set(s: &Option<SecretVar>) -> bool {
    s.as_ref().is_some_and(|s| !s.is_empty())
}

impl ClientCredentials {
    pub fn validate(&self) -> Result<(), String> {
        if !is_set(&self.client_id) {
            return Err("client_credentials.client_id is required".into());
        }
        if is_set(&self.private_key) {
            return Err(
                "client_credentials.private_key is not supported yet: set client_secret".into(),
            );
        }
        if !is_set(&self.client_secret) {
            return Err("client_credentials.client_secret is required".into());
        }
        if !matches!(
            self.auth_method.as_str(),
            "" | CLIENT_SECRET_BASIC | CLIENT_SECRET_POST
        ) {
            return Err(format!(
                "client_credentials.auth_method {:?} must be {CLIENT_SECRET_BASIC} or {CLIENT_SECRET_POST}",
                self.auth_method
            ));
        }
        // Not discovered at run time: the server could then name any endpoint
        // and be sent the secret.
        if self.token_url.trim().is_empty() {
            return Err("client_credentials.token_url is required".into());
        }
        let u = url::Url::parse(self.token_url.trim())
            .map_err(|e| format!("client_credentials.token_url: {e}"))?;
        let loopback = match u.host() {
            Some(url::Host::Domain(d)) => d == "localhost",
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if u.scheme() != "https" && !(u.scheme() == "http" && loopback) {
            return Err("client_credentials.token_url must be https (or http on loopback)".into());
        }
        Ok(())
    }

    /// Copy with secrets redacted for API responses.
    pub fn redacted(&self) -> Self {
        let mut c = self.clone();
        for s in [&mut c.client_id, &mut c.client_secret, &mut c.private_key] {
            *s = s.as_ref().map(SecretVar::redacted);
        }
        c
    }

    /// The block an update replaces this one with: secrets sent back redacted
    /// keep their stored value.
    pub fn updated(&self, mut new: Self) -> Self {
        for (n, old) in [
            (&mut new.client_id, &self.client_id),
            (&mut new.client_secret, &self.client_secret),
            (&mut new.private_key, &self.private_key),
        ] {
            if n.as_ref().is_some_and(SecretVar::is_redacted) {
                *n = old.clone();
            }
        }
        new
    }
}

/// A minted token, or the refusal to mint one, with what it was minted for.
pub(crate) struct Minted {
    pub cfg: ClientCredentials,
    pub server_url: String,
    pub result: Result<String, String>,
    pub until: DateTime<Utc>,
}
