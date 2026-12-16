//! OAuth 2.1 for upstream MCP servers (Bifrost `framework/oauth2`), plus the
//! per-user credential state shared with per-user headers.
//!
//! * Shared OAuth (`auth_type: "oauth"`): the admin signs in once; the token is
//!   stored under the OAuth config and sent as `Authorization: Bearer …` when
//!   connecting. Refreshed before it expires.
//! * Per-user OAuth (`per_user_oauth`): each caller identity (virtual key, or an
//!   MCP session id) signs in on first use; the admin's sign-in is kept as the
//!   discovery credential used to list tools.
//! * Discovery: RFC 9728 protected-resource metadata on the MCP server, then
//!   RFC 8414 / OpenID metadata on the authorization server. Dynamic client
//!   registration (RFC 7591) when no `client_id` is given. PKCE (S256) always.
//!
//! State (configs, in-flight flows, tokens, header credentials) lives in the
//! MCP key/value table (`ogr_mcp_kv`), JSON per record.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::SecretVar;
use crate::client_credentials::{CLIENT_SECRET_POST, ClientCredentials, Minted};
use crate::config::McpClientConfig;
use crate::store::McpStore;

pub const CALLBACK_PATH: &str = "/api/oauth/callback";
pub const CLIENT_METADATA_PATH: &str = "/api/oauth/client-metadata.json";
pub const CLIENT_NAME: &str = "OpenGuardrails";
/// Pending flows expire after this long.
pub const FLOW_TTL_SECS: i64 = 15 * 60;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// Refresh this long before the access token expires.
const REFRESH_SKEW_SECS: i64 = 60;
/// A refused client credential is not sent again for this long.
const REFUSED_BACKOFF_SECS: i64 = 30;

pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn parse_time(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// Whether the access token has expired or is about to.
fn expiring(tok: &OAuthToken) -> bool {
    tok.refresh_at().is_some_and(|t| t <= chrono::Utc::now())
}

fn random_token(bytes: usize) -> String {
    let mut buf = Vec::with_capacity(bytes);
    while buf.len() < bytes {
        buf.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    buf.truncate(bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// PKCE S256 challenge for a verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

// ------------------------------------------------------------ records

/// `oauth_config` as given on a create request (Bifrost `OAuthConfig`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OAuthSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<SecretVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorize_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_url: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default)]
    pub use_client_metadata_document: bool,
}

/// A stored OAuth configuration (one per OAuth MCP client).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OAuthConfigRecord {
    pub id: String,
    /// `pending` | `authorized` | `failed` | `expired` | `revoked`
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub mcp_client_id: String,
    #[serde(default)]
    pub client_id: Option<SecretVar>,
    #[serde(default)]
    pub client_secret: Option<SecretVar>,
    pub authorize_url: String,
    pub token_url: String,
    #[serde(default)]
    pub registration_url: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub server_url: Option<String>,
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub issuer: Option<String>,
    pub redirect_uri: String,
    /// The client id came from dynamic registration.
    #[serde(default)]
    pub registered: bool,
    /// The client being created (persisted when the flow completes).
    #[serde(default)]
    pub pending_client: Option<McpClientConfig>,
}

/// One authorization-code flow in progress.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OAuthFlow {
    pub id: String,
    pub state: String,
    pub oauth_config_id: String,
    pub mcp_client_id: String,
    pub code_verifier: String,
    pub redirect_uri: String,
    pub authorize_url: String,
    /// `admin` (shared / discovery credential) or `user` (per-caller).
    pub purpose: String,
    /// Per-user flows: `vk` | `session`.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub identity: String,
    /// `pending` | `authorized` | `failed` | `expired`
    pub status: String,
    pub created_at: String,
    pub expires_at: String,
}

impl OAuthFlow {
    pub fn expired(&self) -> bool {
        parse_time(&self.expires_at).is_some_and(|t| t <= chrono::Utc::now())
    }

    /// Status as polled: a pending flow past its expiry reads `expired`.
    pub fn effective_status(&self) -> &str {
        if self.status == "pending" && self.expired() {
            "expired"
        } else {
            &self.status
        }
    }
}

/// A stored OAuth token (shared/admin, or one caller's).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OAuthToken {
    pub id: String,
    pub oauth_config_id: String,
    pub mcp_client_id: String,
    /// `admin`, or the per-user identity mode (`vk` | `session`).
    pub mode: String,
    #[serde(default)]
    pub identity: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub token_type: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// `active` | `needs_reauth`
    pub status: String,
    #[serde(default)]
    pub status_reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub last_refreshed_at: Option<String>,
}

impl OAuthToken {
    /// When the access token needs refreshing, if it expires.
    pub fn refresh_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let t = self.expires_at.as_deref().and_then(parse_time)?;
        Some(t - chrono::Duration::seconds(REFRESH_SKEW_SECS))
    }
}

/// Header values one caller submitted for a `per_user_headers` client
/// (or, with mode `admin`, the admin's sample values used for discovery).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeaderCredential {
    pub id: String,
    pub mcp_client_id: String,
    pub mode: String,
    #[serde(default)]
    pub identity: String,
    pub headers: BTreeMap<String, String>,
    /// `active` | `needs_update`
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

/// A pending per-user headers submission.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeaderFlow {
    pub id: String,
    pub mcp_client_id: String,
    pub mode: String,
    #[serde(default)]
    pub identity: String,
    /// `pending` | `completed`
    pub status: String,
    pub created_at: String,
    pub expires_at: String,
}

impl HeaderFlow {
    pub fn effective_status(&self) -> &str {
        if self.status == "pending"
            && parse_time(&self.expires_at).is_some_and(|t| t <= chrono::Utc::now())
        {
            "expired"
        } else {
            &self.status
        }
    }
}

/// Authorization server metadata (the parts used).
#[derive(Debug, Clone, Default)]
pub struct AsMetadata {
    pub issuer: Option<String>,
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub registration_endpoint: Option<String>,
    pub scopes_supported: Vec<String>,
}

// ------------------------------------------------------------ key/value backend

enum Kv {
    Db(McpStore),
    Mem(Mutex<BTreeMap<String, String>>),
}

/// Key layout.
pub mod keys {
    pub fn config(id: &str) -> String {
        format!("oauth:cfg:{id}")
    }
    pub fn flow(id: &str) -> String {
        format!("oauth:flow:{id}")
    }
    pub fn state(state: &str) -> String {
        format!("oauth:state:{state}")
    }
    pub fn admin_token(config_id: &str) -> String {
        format!("oauth:tok:{config_id}")
    }
    pub const USER_TOKEN_PREFIX: &str = "oauth:utok:";
    pub fn user_token(client_id: &str, mode: &str, identity: &str) -> String {
        format!("{USER_TOKEN_PREFIX}{client_id}:{mode}:{identity}")
    }
    pub const HEADER_CRED_PREFIX: &str = "puh:cred:";
    pub fn header_cred(client_id: &str, mode: &str, identity: &str) -> String {
        format!("{HEADER_CRED_PREFIX}{client_id}:{mode}:{identity}")
    }
    pub fn admin_headers(client_id: &str) -> String {
        format!("puh:admin:{client_id}")
    }
    pub const HEADER_FLOW_PREFIX: &str = "puh:flow:";
    pub fn header_flow(id: &str) -> String {
        format!("{HEADER_FLOW_PREFIX}{id}")
    }
}

// ------------------------------------------------------------ service

/// OAuth + per-user credential state and the HTTP calls to authorization servers.
pub struct OAuthService {
    kv: Kv,
    http: reqwest::Client,
    /// For requests carrying a client secret: a redirect is never followed.
    http_no_redirect: reqwest::Client,
    base_url: RwLock<String>,
    /// Serializes record writes, so a compare-and-write is atomic.
    write_lock: tokio::sync::Mutex<()>,
    /// One lock per token being refreshed: a refresh token is redeemed once.
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Client credentials tokens by MCP client id.
    minted: Mutex<HashMap<String, Minted>>,
}

impl OAuthService {
    pub fn new(store: Option<McpStore>) -> Self {
        Self {
            kv: match store {
                Some(s) => Kv::Db(s),
                None => Kv::Mem(Mutex::new(BTreeMap::new())),
            },
            http: reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .build()
                .expect("http client"),
            http_no_redirect: reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("http client"),
            base_url: RwLock::new("http://localhost:8080".into()),
            write_lock: tokio::sync::Mutex::new(()),
            refresh_locks: Mutex::new(HashMap::new()),
            minted: Mutex::new(HashMap::new()),
        }
    }

    /// Public base URL of the gateway (redirect URIs, auth links).
    pub fn base_url(&self) -> String {
        self.base_url.read().unwrap().clone()
    }

    pub fn set_base_url(&self, url: &str) {
        let u = url.trim().trim_end_matches('/');
        if !u.is_empty() {
            *self.base_url.write().unwrap() = u.to_string();
        }
    }

    pub fn redirect_uri(&self) -> String {
        format!("{}{CALLBACK_PATH}", self.base_url())
    }

    /// Bifrost's Client ID Metadata Document for this gateway.
    pub fn client_metadata_document(&self) -> Value {
        let base = self.base_url();
        json!({
            "client_id": format!("{base}{CLIENT_METADATA_PATH}"),
            "client_name": CLIENT_NAME,
            "client_uri": base,
            "redirect_uris": [format!("{base}{CALLBACK_PATH}")],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "application_type": "web",
        })
    }

    // -------------------------------------------------------- kv helpers

    pub async fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let raw = match &self.kv {
            Kv::Db(s) => s.kv_get(key).await.ok().flatten(),
            Kv::Mem(m) => m.lock().unwrap().get(key).cloned(),
        }?;
        serde_json::from_str(&raw).ok()
    }

    pub async fn put<T: Serialize>(&self, key: &str, v: &T) -> Result<(), String> {
        let _w = self.write_lock.lock().await;
        self.put_locked(key, v).await
    }

    /// [`Self::put`] for a caller holding `write_lock`.
    async fn put_locked<T: Serialize>(&self, key: &str, v: &T) -> Result<(), String> {
        let raw = serde_json::to_string(v).map_err(|e| e.to_string())?;
        match &self.kv {
            Kv::Db(s) => s.kv_put(key, &raw).await.map_err(|e| e.to_string()),
            Kv::Mem(m) => {
                m.lock().unwrap().insert(key.to_string(), raw);
                Ok(())
            }
        }
    }

    pub async fn delete(&self, key: &str) {
        let _w = self.write_lock.lock().await;
        match &self.kv {
            Kv::Db(s) => {
                let _ = s.kv_delete(key).await;
            }
            Kv::Mem(m) => {
                m.lock().unwrap().remove(key);
            }
        }
    }

    pub async fn list<T: DeserializeOwned>(&self, prefix: &str) -> Vec<(String, T)> {
        let rows: Vec<(String, String)> = match &self.kv {
            Kv::Db(s) => s.kv_list(prefix).await.unwrap_or_default(),
            Kv::Mem(m) => m
                .lock()
                .unwrap()
                .range(prefix.to_string()..)
                .take_while(|(k, _)| k.starts_with(prefix))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        };
        rows.into_iter()
            .filter_map(|(k, v)| serde_json::from_str(&v).ok().map(|t| (k, t)))
            .collect()
    }

    // -------------------------------------------------------- discovery / registration

    async fn get_json(&self, url: &str) -> Option<Value> {
        let r = self
            .http
            .get(url)
            .header("accept", "application/json")
            .header("mcp-protocol-version", crate::session::PROTOCOL_VERSION)
            .send()
            .await
            .ok()?;
        if !r.status().is_success() {
            return None;
        }
        r.json::<Value>().await.ok().filter(Value::is_object)
    }

    /// Discover the authorization server for an MCP server URL.
    pub async fn discover(&self, server_url: &str) -> AsMetadata {
        let Ok(u) = url::Url::parse(server_url) else {
            return AsMetadata::default();
        };
        let origin = u.origin().ascii_serialization();
        let path = u.path().trim_end_matches('/');
        // RFC 9728: which authorization server protects this resource.
        let mut issuer: Option<String> = None;
        let mut prm_urls = vec![];
        if !path.is_empty() {
            prm_urls.push(format!(
                "{origin}/.well-known/oauth-protected-resource{path}"
            ));
        }
        prm_urls.push(format!("{origin}/.well-known/oauth-protected-resource"));
        for p in prm_urls {
            if let Some(v) = self.get_json(&p).await
                && let Some(a) = v
                    .get("authorization_servers")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
            {
                issuer = Some(a.trim_end_matches('/').to_string());
                break;
            }
        }
        let issuer_url = issuer.clone().unwrap_or_else(|| origin.clone());
        let Ok(iu) = url::Url::parse(&issuer_url) else {
            return AsMetadata::default();
        };
        let i_origin = iu.origin().ascii_serialization();
        let i_path = iu.path().trim_end_matches('/');
        let mut candidates = vec![
            format!("{i_origin}/.well-known/oauth-authorization-server{i_path}"),
            format!("{i_origin}/.well-known/openid-configuration{i_path}"),
        ];
        if !i_path.is_empty() {
            candidates.push(format!("{issuer_url}/.well-known/openid-configuration"));
        }
        for c in candidates {
            if let Some(v) = self.get_json(&c).await {
                let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
                return AsMetadata {
                    issuer: s("issuer"),
                    authorization_endpoint: s("authorization_endpoint"),
                    token_endpoint: s("token_endpoint"),
                    registration_endpoint: s("registration_endpoint"),
                    scopes_supported: v
                        .get("scopes_supported")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(String::from)
                                .collect()
                        })
                        .unwrap_or_default(),
                };
            }
        }
        AsMetadata {
            issuer,
            ..Default::default()
        }
    }

    /// RFC 7591 dynamic client registration. Returns `(client_id, client_secret)`.
    pub async fn register_client(
        &self,
        registration_url: &str,
        redirect_uri: &str,
        scopes: &[String],
    ) -> Result<(String, Option<String>), String> {
        let mut body = json!({
            "client_name": CLIENT_NAME,
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        if !scopes.is_empty() {
            body["scope"] = json!(scopes.join(" "));
        }
        let r = self
            .http
            .post(registration_url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("dynamic client registration failed: {e}"))?;
        let status = r.status();
        let v: Value = r.json().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "dynamic client registration failed (HTTP {}): {}",
                status.as_u16(),
                v
            ));
        }
        let id = v
            .get("client_id")
            .and_then(Value::as_str)
            .ok_or("dynamic client registration returned no client_id")?;
        Ok((
            id.to_string(),
            v.get("client_secret")
                .and_then(Value::as_str)
                .map(String::from),
        ))
    }

    /// Build a stored config from request settings: discovery for missing
    /// endpoints, dynamic registration when no client id is given.
    pub async fn prepare_config(
        &self,
        mcp_client: &McpClientConfig,
        settings: OAuthSettings,
    ) -> Result<OAuthConfigRecord, String> {
        let server_url = settings
            .server_url
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| mcp_client.connection_string.as_ref().map(|c| c.resolve()))
            .unwrap_or_default();
        let need_discovery = settings.authorize_url.as_deref().is_none_or(str::is_empty)
            || settings.token_url.as_deref().is_none_or(str::is_empty)
            || (settings.client_id.as_ref().is_none_or(SecretVar::is_empty)
                && settings
                    .registration_url
                    .as_deref()
                    .is_none_or(str::is_empty));
        let meta = if need_discovery && !server_url.is_empty() {
            self.discover(&server_url).await
        } else {
            AsMetadata::default()
        };
        let pick = |given: &Option<String>, found: &Option<String>| {
            given
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| found.clone())
        };
        let authorize_url = pick(&settings.authorize_url, &meta.authorization_endpoint).ok_or(
            "could not discover the OAuth authorize URL: set oauth_config.authorize_url or server_url",
        )?;
        let token_url = pick(&settings.token_url, &meta.token_endpoint).ok_or(
            "could not discover the OAuth token URL: set oauth_config.token_url or server_url",
        )?;
        let registration_url = pick(&settings.registration_url, &meta.registration_endpoint);
        let redirect_uri = self.redirect_uri();
        let scopes = if settings.scopes.is_empty() {
            meta.scopes_supported.clone()
        } else {
            settings.scopes.clone()
        };
        let mut client_id = settings.client_id.clone().filter(|c| !c.is_empty());
        let mut client_secret = settings.client_secret.clone().filter(|c| !c.is_empty());
        let mut registered = false;
        if settings.use_client_metadata_document {
            if client_id.is_some() {
                return Err(
                    "use_client_metadata_document cannot be combined with oauth_config.client_id"
                        .into(),
                );
            }
            client_id = Some(SecretVar {
                value: format!("{}{CLIENT_METADATA_PATH}", self.base_url()),
                reference: String::new(),
            });
        } else if client_id.is_none() {
            let reg = registration_url.as_deref().ok_or(
                "oauth_config.client_id is required: the authorization server offers no dynamic client registration",
            )?;
            let (id, secret) = self.register_client(reg, &redirect_uri, &scopes).await?;
            client_id = Some(SecretVar {
                value: id,
                reference: String::new(),
            });
            client_secret = secret.map(|s| SecretVar {
                value: s,
                reference: String::new(),
            });
            registered = true;
        }
        let ts = now_rfc3339();
        Ok(OAuthConfigRecord {
            id: format!("oauth_cfg_{}", uuid::Uuid::new_v4().simple()),
            status: "pending".into(),
            created_at: ts.clone(),
            updated_at: ts,
            mcp_client_id: mcp_client.id.clone(),
            client_id,
            client_secret,
            authorize_url,
            token_url,
            registration_url,
            scopes,
            server_url: Some(server_url).filter(|s| !s.is_empty()),
            resource: settings.resource.filter(|r| !r.is_empty()),
            issuer: meta.issuer,
            redirect_uri,
            registered,
            pending_client: None,
        })
    }

    /// Start an authorization-code flow for a config.
    pub async fn start_flow(
        &self,
        cfg: &OAuthConfigRecord,
        purpose: &str,
        mode: &str,
        identity: &str,
    ) -> Result<OAuthFlow, String> {
        let state = random_token(24);
        let verifier = random_token(48);
        let mut u = url::Url::parse(&cfg.authorize_url)
            .map_err(|e| format!("invalid authorize URL '{}': {e}", cfg.authorize_url))?;
        {
            let mut q = u.query_pairs_mut();
            q.append_pair("response_type", "code");
            q.append_pair(
                "client_id",
                &cfg.client_id
                    .as_ref()
                    .map(SecretVar::resolve)
                    .unwrap_or_default(),
            );
            q.append_pair("redirect_uri", &cfg.redirect_uri);
            q.append_pair("state", &state);
            q.append_pair("code_challenge", &pkce_challenge(&verifier));
            q.append_pair("code_challenge_method", "S256");
            if !cfg.scopes.is_empty() {
                q.append_pair("scope", &cfg.scopes.join(" "));
            }
            if let Some(r) = &cfg.resource {
                q.append_pair("resource", r);
            }
        }
        let now = chrono::Utc::now();
        let flow = OAuthFlow {
            id: uuid::Uuid::new_v4().to_string(),
            state: state.clone(),
            oauth_config_id: cfg.id.clone(),
            mcp_client_id: cfg.mcp_client_id.clone(),
            code_verifier: verifier,
            redirect_uri: cfg.redirect_uri.clone(),
            authorize_url: u.to_string(),
            purpose: purpose.into(),
            mode: mode.into(),
            identity: identity.into(),
            status: "pending".into(),
            created_at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            expires_at: (now + chrono::Duration::seconds(FLOW_TTL_SECS))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        };
        self.put(&keys::flow(&flow.id), &flow).await?;
        self.put(&keys::state(&state), &flow.id).await?;
        Ok(flow)
    }

    pub async fn flow_by_state(&self, state: &str) -> Option<OAuthFlow> {
        let id: String = self.get(&keys::state(state)).await?;
        self.get(&keys::flow(&id)).await
    }

    async fn token_request(
        &self,
        cfg: &OAuthConfigRecord,
        mut form: Vec<(&str, String)>,
    ) -> Result<Value, String> {
        form.push((
            "client_id",
            cfg.client_id
                .as_ref()
                .map(SecretVar::resolve)
                .unwrap_or_default(),
        ));
        if let Some(s) = cfg
            .client_secret
            .as_ref()
            .map(SecretVar::resolve)
            .filter(|s| !s.is_empty())
        {
            form.push(("client_secret", s));
        }
        if let Some(r) = &cfg.resource {
            form.push(("resource", r.clone()));
        }
        self.token_post(&self.http.post(&cfg.token_url), &form)
            .await
    }

    /// Send a token request and read the token response.
    async fn token_post(
        &self,
        request: &reqwest::RequestBuilder,
        form: &[(&str, String)],
    ) -> Result<Value, String> {
        let body = form
            .iter()
            .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let r = request
            .try_clone()
            .ok_or("token request cannot be sent")?
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("token request failed: {e}"))?;
        let status = r.status();
        let text = r.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
            // Some providers (GitHub) answer form-encoded.
            let m: serde_json::Map<String, Value> = url::form_urlencoded::parse(text.as_bytes())
                .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
                .collect();
            Value::Object(m)
        });
        if !status.is_success() || v.get("error").is_some() {
            let err = v.get("error").and_then(Value::as_str).unwrap_or("error");
            let desc = v
                .get("error_description")
                .and_then(Value::as_str)
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            return Err(format!("HTTP {}, {err}{desc}", status.as_u16()));
        }
        if v.get("access_token").and_then(Value::as_str).is_none() {
            return Err("token response carried no access_token".into());
        }
        Ok(v)
    }

    fn token_from_response(
        v: &Value,
        cfg: &OAuthConfigRecord,
        previous: Option<&OAuthToken>,
    ) -> OAuthToken {
        let now = chrono::Utc::now();
        let ts = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let expires_at = v
            .get("expires_in")
            .and_then(|e| {
                e.as_i64()
                    .or_else(|| e.as_str().and_then(|s| s.parse().ok()))
            })
            .filter(|n| *n > 0)
            .map(|n| {
                (now + chrono::Duration::seconds(n))
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            });
        let scopes = v
            .get("scope")
            .and_then(Value::as_str)
            .map(|s| {
                s.split([' ', ','])
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        OAuthToken {
            id: previous
                .map(|p| p.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            oauth_config_id: cfg.id.clone(),
            mcp_client_id: cfg.mcp_client_id.clone(),
            mode: previous.map(|p| p.mode.clone()).unwrap_or_default(),
            identity: previous.map(|p| p.identity.clone()).unwrap_or_default(),
            access_token: v["access_token"].as_str().unwrap_or_default().to_string(),
            refresh_token: v
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| previous.and_then(|p| p.refresh_token.clone())),
            token_type: v
                .get("token_type")
                .and_then(Value::as_str)
                .unwrap_or("Bearer")
                .to_string(),
            expires_at,
            scopes,
            status: "active".into(),
            status_reason: None,
            created_at: previous
                .map(|p| p.created_at.clone())
                .unwrap_or_else(|| ts.clone()),
            updated_at: ts.clone(),
            last_refreshed_at: previous.map(|_| ts),
        }
    }

    /// Complete a flow from the provider callback: exchange the code and store
    /// the token (admin token under the config, user token under the identity).
    pub async fn complete_flow(&self, state: &str, code: &str) -> Result<OAuthFlow, String> {
        let mut flow = self
            .flow_by_state(state)
            .await
            .ok_or("unknown or expired OAuth state")?;
        if flow.status != "pending" {
            return Err("this OAuth flow has already been completed".into());
        }
        if flow.expired() {
            flow.status = "expired".into();
            self.put(&keys::flow(&flow.id), &flow).await?;
            return Err("this OAuth flow has expired".into());
        }
        let mut cfg: OAuthConfigRecord = self
            .get(&keys::config(&flow.oauth_config_id))
            .await
            .ok_or("OAuth config not found")?;
        let resp = self
            .token_request(
                &cfg,
                vec![
                    ("grant_type", "authorization_code".into()),
                    ("code", code.to_string()),
                    ("redirect_uri", flow.redirect_uri.clone()),
                    ("code_verifier", flow.code_verifier.clone()),
                ],
            )
            .await;
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                flow.status = "failed".into();
                self.put(&keys::flow(&flow.id), &flow).await?;
                if flow.purpose == "admin" && cfg.status == "pending" {
                    cfg.status = "failed".into();
                    self.put(&keys::config(&cfg.id), &cfg).await?;
                }
                return Err(format!("code exchange failed: {e}"));
            }
        };
        if flow.purpose == "admin" {
            let prev: Option<OAuthToken> = self.get(&keys::admin_token(&cfg.id)).await;
            let mut tok = Self::token_from_response(&resp, &cfg, prev.as_ref());
            tok.mode = "admin".into();
            tok.last_refreshed_at = prev.as_ref().map(|_| tok.updated_at.clone());
            self.put(&keys::admin_token(&cfg.id), &tok).await?;
            cfg.status = "authorized".into();
            cfg.updated_at = now_rfc3339();
            self.put(&keys::config(&cfg.id), &cfg).await?;
        } else {
            let key = keys::user_token(&flow.mcp_client_id, &flow.mode, &flow.identity);
            let prev: Option<OAuthToken> = self.get(&key).await;
            let mut tok = Self::token_from_response(&resp, &cfg, prev.as_ref());
            tok.mode = flow.mode.clone();
            tok.identity = flow.identity.clone();
            self.put(&key, &tok).await?;
        }
        flow.status = "authorized".into();
        self.put(&keys::flow(&flow.id), &flow).await?;
        Ok(flow)
    }

    /// Record a provider-reported error on a flow.
    pub async fn fail_flow(&self, state: &str) {
        if let Some(mut flow) = self.flow_by_state(state).await {
            flow.status = "failed".into();
            let _ = self.put(&keys::flow(&flow.id), &flow).await;
        }
    }

    /// A usable access token from the token stored at `key`, refreshing it
    /// when it is about to expire. A refresh the provider rejects marks the
    /// token `needs_reauth`.
    ///
    /// Concurrent callers share one refresh: providers that rotate refresh
    /// tokens reject (and may revoke the grant on) a second redemption.
    pub async fn usable_token(&self, key: &str) -> Result<OAuthToken, CredentialError> {
        let tok = self.active_token(key).await?;
        if !expiring(&tok) {
            return Ok(tok);
        }
        let lock = self.refresh_lock(key);
        let _refreshing = lock.lock().await;
        // Another caller may have refreshed it while this one waited.
        let tok = self.active_token(key).await?;
        if !expiring(&tok) {
            return Ok(tok);
        }
        let Some(refresh) = tok.refresh_token.clone() else {
            return self
                .mark_needs_reauth(
                    key,
                    &tok,
                    "access token expired and no refresh token was issued",
                )
                .await;
        };
        let cfg: OAuthConfigRecord = self
            .get(&keys::config(&tok.oauth_config_id))
            .await
            .ok_or(CredentialError::Missing)?;
        match self
            .token_request(
                &cfg,
                vec![
                    ("grant_type", "refresh_token".into()),
                    ("refresh_token", refresh),
                ],
            )
            .await
        {
            Ok(resp) => {
                let mut fresh = Self::token_from_response(&resp, &cfg, Some(&tok));
                fresh.last_refreshed_at = Some(fresh.updated_at.clone());
                if self.replace_token(key, &tok, &fresh).await? {
                    Ok(fresh)
                } else {
                    self.active_token(key).await
                }
            }
            Err(e) if e.starts_with("HTTP 4") => {
                self.mark_needs_reauth(key, &tok, &format!("provider rejected the refresh ({e})"))
                    .await
            }
            Err(e) => Err(CredentialError::Transient(e)),
        }
    }

    /// The shared token of a `client_credentials` client and when it needs
    /// replacing, minting one when none is cached. A refused credential is not
    /// sent again for a while.
    pub async fn client_credentials_token(
        &self,
        client_id: &str,
        server_url: &str,
        cfg: &ClientCredentials,
    ) -> Result<(String, chrono::DateTime<chrono::Utc>), String> {
        let cached = || {
            let m = self.minted.lock().unwrap();
            m.get(client_id)
                .filter(|m| {
                    m.until > chrono::Utc::now() && m.cfg == *cfg && m.server_url == server_url
                })
                .map(|m| m.result.clone().map(|t| (t, m.until)))
        };
        if let Some(hit) = cached() {
            return hit;
        }
        let lock = self.refresh_lock(&format!("cc:{client_id}"));
        let _minting = lock.lock().await;
        if let Some(hit) = cached() {
            return hit;
        }
        let secret = |s: &Option<SecretVar>| s.as_ref().map(SecretVar::resolve).unwrap_or_default();
        let (id, pass) = (secret(&cfg.client_id), secret(&cfg.client_secret));
        let mut form = vec![("grant_type", "client_credentials".to_string())];
        if !cfg.scopes.is_empty() {
            form.push(("scope", cfg.scopes.join(" ")));
        }
        if !cfg.audience.is_empty() {
            form.push(("audience", cfg.audience.clone()));
        }
        match cfg.resource.as_deref() {
            Some("") => {}
            Some(r) => form.push(("resource", r.to_string())),
            None => form.push(("resource", server_url.to_string())),
        }
        let mut request = self.http_no_redirect.post(cfg.token_url.trim());
        if cfg.auth_method == CLIENT_SECRET_POST {
            form.push(("client_id", id));
            form.push(("client_secret", pass));
        } else {
            // RFC 6749 section 2.3.1: both are form-encoded first.
            request = request.basic_auth(url_encode(&id), Some(url_encode(&pass)));
        }
        let now = chrono::Utc::now();
        let (result, secs) = match self.token_post(&request, &form).await {
            Ok(v) => {
                let token = v["access_token"].as_str().unwrap_or_default().to_string();
                let lifetime = v
                    .get("expires_in")
                    .and_then(|e| e.as_i64().or_else(|| e.as_str()?.parse().ok()))
                    .filter(|n| *n > 0)
                    .unwrap_or(5 * 60);
                // Replace it a little early; a very short one lives half its time.
                let skew = REFRESH_SKEW_SECS.min(lifetime / 2);
                (Ok(token), lifetime - skew)
            }
            Err(e) if e.starts_with("HTTP 4") => (
                Err(format!(
                    "the token endpoint refused the client credentials ({e})"
                )),
                REFUSED_BACKOFF_SECS,
            ),
            Err(e) => return Err(format!("could not obtain a client credentials token: {e}")),
        };
        let until = now + chrono::Duration::seconds(secs);
        self.minted.lock().unwrap().insert(
            client_id.to_string(),
            Minted {
                cfg: cfg.clone(),
                server_url: server_url.to_string(),
                result: result.clone(),
                until,
            },
        );
        result.map(|t| (t, until))
    }

    /// The token stored at `key`, if it is active.
    async fn active_token(&self, key: &str) -> Result<OAuthToken, CredentialError> {
        let tok: OAuthToken = self.get(key).await.ok_or(CredentialError::Missing)?;
        if tok.status != "active" {
            return Err(CredentialError::NeedsReauth(
                tok.status_reason
                    .clone()
                    .unwrap_or_else(|| "re-authorization required".into()),
            ));
        }
        Ok(tok)
    }

    fn refresh_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.refresh_locks.lock().unwrap();
        // Locks nobody holds or waits for are not needed any more.
        locks.retain(|_, l| Arc::strong_count(l) > 1);
        locks.entry(key.to_string()).or_default().clone()
    }

    /// Store `next` only while the record still holds the credentials of
    /// `expected`. False when it was signed in again or deleted meanwhile.
    async fn replace_token(
        &self,
        key: &str,
        expected: &OAuthToken,
        next: &OAuthToken,
    ) -> Result<bool, CredentialError> {
        let _w = self.write_lock.lock().await;
        let unchanged = self.get::<OAuthToken>(key).await.is_some_and(|cur| {
            cur.access_token == expected.access_token && cur.refresh_token == expected.refresh_token
        });
        if unchanged {
            self.put_locked(key, next)
                .await
                .map_err(CredentialError::Transient)?;
        }
        Ok(unchanged)
    }

    /// Mark `tok` as needing re-authorization, unless its record moved on; then
    /// the outcome is that of the current record.
    async fn mark_needs_reauth(
        &self,
        key: &str,
        tok: &OAuthToken,
        reason: &str,
    ) -> Result<OAuthToken, CredentialError> {
        let mut next = tok.clone();
        next.status = "needs_reauth".into();
        next.status_reason = Some(reason.to_string());
        next.updated_at = now_rfc3339();
        match self.replace_token(key, tok, &next).await {
            Ok(false) => self.active_token(key).await,
            _ => Err(CredentialError::NeedsReauth(reason.to_string())),
        }
    }

    /// Drop every credential and flow of an MCP client (client deleted).
    pub async fn forget_client(&self, client_id: &str, oauth_config_id: Option<&str>) {
        self.minted.lock().unwrap().remove(client_id);
        for prefix in [
            format!("{}{client_id}:", keys::USER_TOKEN_PREFIX),
            format!("{}{client_id}:", keys::HEADER_CRED_PREFIX),
        ] {
            for (k, _) in self.list::<Value>(&prefix).await {
                self.delete(&k).await;
            }
        }
        self.delete(&keys::admin_headers(client_id)).await;
        if let Some(id) = oauth_config_id {
            self.delete(&keys::admin_token(id)).await;
            self.delete(&keys::config(id)).await;
        }
    }
}

/// Why no credential could be produced.
#[derive(Debug, Clone)]
pub enum CredentialError {
    /// Never authorized (or revoked).
    Missing,
    /// Authorized once, but the credential is dead.
    NeedsReauth(String),
    /// Provider unreachable / server error: retry later.
    Transient(String),
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "OAuth authorization has not been completed"),
            Self::NeedsReauth(r) => write!(f, "OAuth re-authorization required: {r}"),
            Self::Transient(e) => write!(f, "OAuth token refresh failed: {e}"),
        }
    }
}

fn url_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn pkce_is_base64url_sha256() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mJ0kZoBe0YgNStRm8DZ7NjU3sgYbsw"),
            "iEOjbognb3jWjrSAAN8IIdIccfQbYAo5BBuQ94X0Hmg" // openssl dgst -sha256 | base64url
        );
    }

    #[tokio::test]
    async fn kv_memory_roundtrip_and_prefix_list() {
        let s = OAuthService::new(None);
        s.put("a:1", &json!({"x": 1})).await.unwrap();
        s.put("a:2", &json!({"x": 2})).await.unwrap();
        s.put("b:1", &json!({"x": 3})).await.unwrap();
        let l: Vec<(String, Value)> = s.list("a:").await;
        assert_eq!(l.len(), 2);
        s.delete("a:1").await;
        assert!(s.get::<Value>("a:1").await.is_none());
    }

    /// What the mock token endpoint does.
    #[derive(Clone, Copy, PartialEq)]
    enum Upstream {
        /// Rotate the refresh token; reject one that was already redeemed.
        Rotate,
        /// Reject every refresh.
        Reject,
    }

    /// Mock token endpoint (slow enough for callers to overlap); returns its
    /// URL and the number of calls it served.
    async fn token_endpoint(mode: Upstream) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let redeemed = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
        let c = calls.clone();
        let app = axum::Router::new().route(
            "/token",
            axum::routing::post(move |body: String| {
                let (calls, redeemed) = (c.clone(), redeemed.clone());
                async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let refresh = url::form_urlencoded::parse(body.as_bytes())
                        .find(|(k, _)| k == "refresh_token")
                        .map(|(_, v)| v.into_owned())
                        .unwrap_or_default();
                    let first = redeemed.lock().unwrap().insert(refresh);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if mode == Upstream::Reject || !first {
                        return (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(json!({"error": "invalid_grant"})),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({"access_token": format!("at-{n}"),
                            "refresh_token": format!("rt-{n}"), "expires_in": 3600})),
                    )
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (url, calls)
    }

    const TOKEN_KEY: &str = "oauth:tok:cfg1";

    /// Service holding one expired token whose refresh token is `rt-0`.
    async fn service_with_expired_token(token_url: &str) -> Arc<OAuthService> {
        let s = Arc::new(OAuthService::new(None));
        let cfg = OAuthConfigRecord {
            id: "cfg1".into(),
            token_url: token_url.into(),
            ..Default::default()
        };
        s.put(&keys::config("cfg1"), &cfg).await.unwrap();
        s.put(
            TOKEN_KEY,
            &stored_token("at-0", "rt-0", "2020-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
        s
    }

    fn stored_token(access: &str, refresh: &str, expires_at: &str) -> OAuthToken {
        OAuthToken {
            id: "t1".into(),
            oauth_config_id: "cfg1".into(),
            access_token: access.into(),
            refresh_token: Some(refresh.into()),
            expires_at: Some(expires_at.into()),
            status: "active".into(),
            ..Default::default()
        }
    }

    // Bifrost #10490: a refresh token is redeemed once.
    #[tokio::test]
    async fn concurrent_callers_redeem_a_refresh_token_once() {
        let (url, calls) = token_endpoint(Upstream::Rotate).await;
        let s = service_with_expired_token(&url).await;
        let all = futures::future::join_all((0..8).map(|_| {
            let s = s.clone();
            tokio::spawn(async move { s.usable_token(TOKEN_KEY).await.map(|t| t.access_token) })
        }))
        .await;
        for r in all {
            assert_eq!(r.unwrap().ok().as_deref(), Some("at-1"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let stored: OAuthToken = s.get(TOKEN_KEY).await.unwrap();
        assert_eq!(stored.status, "active");
        assert_eq!(stored.refresh_token.as_deref(), Some("rt-1"));
    }

    // Bifrost #10490: a refresh outcome never overwrites a newer sign-in.
    #[tokio::test]
    async fn refresh_outcome_keeps_a_newer_sign_in() {
        for mode in [Upstream::Reject, Upstream::Rotate] {
            let (url, calls) = token_endpoint(mode).await;
            let s = service_with_expired_token(&url).await;
            let s2 = s.clone();
            let refresh =
                tokio::spawn(
                    async move { s2.usable_token(TOKEN_KEY).await.map(|t| t.access_token) },
                );
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            s.put(
                TOKEN_KEY,
                &stored_token("signed-in", "rt-new", "2999-01-01T00:00:00Z"),
            )
            .await
            .unwrap();
            assert_eq!(refresh.await.unwrap().ok().as_deref(), Some("signed-in"));
            let stored: OAuthToken = s.get(TOKEN_KEY).await.unwrap();
            assert_eq!(stored.status, "active");
            assert_eq!(stored.refresh_token.as_deref(), Some("rt-new"));
        }
    }

    #[tokio::test]
    async fn refresh_does_not_bring_back_a_deleted_token() {
        let (url, calls) = token_endpoint(Upstream::Rotate).await;
        let s = service_with_expired_token(&url).await;
        let s2 = s.clone();
        let refresh = tokio::spawn(async move { s2.usable_token(TOKEN_KEY).await.is_ok() });
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        s.delete(TOKEN_KEY).await;
        assert!(!refresh.await.unwrap());
        assert!(s.get::<OAuthToken>(TOKEN_KEY).await.is_none());
    }

    #[tokio::test]
    async fn rejected_refresh_needs_reauth() {
        let (url, _) = token_endpoint(Upstream::Reject).await;
        let s = service_with_expired_token(&url).await;
        assert!(matches!(
            s.usable_token(TOKEN_KEY).await,
            Err(CredentialError::NeedsReauth(_))
        ));
        let stored: OAuthToken = s.get(TOKEN_KEY).await.unwrap();
        assert_eq!(stored.status, "needs_reauth");
    }
}
