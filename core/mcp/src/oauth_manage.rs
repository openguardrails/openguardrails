//! OAuth and per-user credential management on [`McpManager`] (Bifrost
//! `handlers/mcp.go` OAuth paths, `mcpsessions.go`, `mcpheaders.go`):
//! create-with-OAuth, completion, verification, reauthorization,
//! re-registration, per-caller credentials (per-user OAuth and per-user
//! headers) and the MCP sessions view.

use std::collections::BTreeMap;
use std::sync::Arc;

use ogr_core::Context;
use ogr_schemas::{McpToolCall, McpToolResult, OgrError};
use serde_json::{Value, json};

use crate::config::McpClientConfig;
use crate::manager::{ManageError, McpManager, caller_identity, oauth_config_id, with_headers};
use crate::oauth::{
    CredentialError, FLOW_TTL_SECS, HeaderCredential, HeaderFlow, OAuthConfigRecord, OAuthFlow,
    OAuthSettings, OAuthToken, keys, now_rfc3339,
};
use crate::session::McpSession;
use crate::transport::McpError;

pub fn is_per_user(cfg: &McpClientConfig) -> bool {
    matches!(
        cfg.auth_type.as_str(),
        "per_user_oauth" | "per_user_headers"
    )
}

pub fn is_oauth(cfg: &McpClientConfig) -> bool {
    matches!(cfg.auth_type.as_str(), "oauth" | "per_user_oauth")
}

/// Header names each caller of a `per_user_headers` client must supply.
pub fn per_user_header_keys(cfg: &McpClientConfig) -> Vec<String> {
    cfg.extra
        .get("per_user_header_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

// Existing credentials retain the header spelling used when they were saved.
fn has_header(values: &BTreeMap<String, String>, key: &str) -> bool {
    values.keys().any(|name| name.eq_ignore_ascii_case(key))
}

fn err500(e: impl std::fmt::Display) -> ManageError {
    ManageError::new(500, e.to_string())
}

/// The `pending_oauth` payload (Bifrost create / initiate-verification / reauthorize).
fn pending_payload(
    cfg: &OAuthConfigRecord,
    flow: &OAuthFlow,
    message: &str,
    with_flow: bool,
) -> Value {
    let complete_url = format!("/api/mcp/client/{}/complete-oauth", cfg.id);
    let status_url = format!("/api/oauth/config/{}/status", cfg.id);
    let mut v = json!({
        "status": "pending_oauth",
        "message": message,
        "oauth_config_id": cfg.id,
        "authorize_url": flow.authorize_url,
        "expires_at": flow.expires_at,
        "mcp_client_id": cfg.mcp_client_id,
        "complete_url": complete_url,
        "status_url": status_url,
        "next_steps": [
            "1. Open authorize_url in a browser to approve access",
            "2. Poll status_url to check when status becomes 'authorized'",
            "3. POST complete_url to activate the MCP client",
        ],
    });
    if with_flow {
        v["flow_id"] = json!(flow.id);
    }
    v
}

impl McpManager {
    pub fn oauth_service(&self) -> &Arc<crate::oauth::OAuthService> {
        &self.oauth
    }

    /// Remember the gateway's public URL (redirect URIs and auth links).
    pub fn set_external_base_url(&self, url: &str) {
        self.oauth.set_base_url(url);
    }

    async fn oauth_config(&self, id: &str) -> Option<OAuthConfigRecord> {
        self.oauth.get(&keys::config(id)).await
    }

    async fn save_oauth_config(&self, c: &OAuthConfigRecord) -> Result<(), ManageError> {
        self.oauth
            .put(&keys::config(&c.id), c)
            .await
            .map_err(err500)
    }

    // -------------------------------------------------------- shared OAuth lifecycle

    /// Create an OAuth client (`oauth` / `per_user_oauth`): discover + register,
    /// stash the client, and hand back the authorize URL. The client is added
    /// when `complete-oauth` is called after the provider callback.
    pub async fn begin_oauth_create(
        &self,
        mut cfg: McpClientConfig,
        settings: Option<OAuthSettings>,
    ) -> Result<Value, ManageError> {
        cfg.normalize();
        cfg.validate().map_err(ManageError::bad_request)?;
        if !matches!(
            cfg.connection_type,
            crate::ConnectionType::Http | crate::ConnectionType::Sse
        ) {
            return Err(ManageError::bad_request(
                "OAuth authentication is only supported for http and sse connections",
            ));
        }
        if self.get_client(&cfg.id).is_some()
            || self
                .list_clients()
                .iter()
                .any(|c| c.config.name == cfg.name)
        {
            return Err(ManageError::new(
                409,
                format!("MCP client with name '{}' already exists", cfg.name),
            ));
        }
        let settings = settings.ok_or_else(|| {
            ManageError::bad_request("OAuth configuration is required when auth_type is 'oauth'")
        })?;
        let mut rec = self
            .oauth
            .prepare_config(&cfg, settings)
            .await
            .map_err(ManageError::bad_request)?;
        cfg.extra.remove("oauth_config");
        rec.pending_client = Some(cfg);
        self.save_oauth_config(&rec).await?;
        let flow = self
            .oauth
            .start_flow(&rec, "admin", "", "")
            .await
            .map_err(err500)?;
        Ok(pending_payload(
            &rec,
            &flow,
            "OAuth authorization required",
            false,
        ))
    }

    /// `POST /api/mcp/client/{oauth_config_id}/complete-oauth`.
    pub async fn complete_oauth(&self, config_id: &str) -> Result<String, ManageError> {
        let mut rec = self
            .oauth_config(config_id)
            .await
            .ok_or_else(|| ManageError::new(404, "OAuth config not found"))?;
        if rec.status != "authorized" {
            return Err(ManageError::bad_request(format!(
                "OAuth not authorized yet. Current status: {}",
                rec.status
            )));
        }
        if let Some(mut pending) = rec.pending_client.take() {
            pending
                .extra
                .insert("oauth_config_id".into(), json!(rec.id));
            self.add_client(pending).await?;
            self.save_oauth_config(&rec).await?;
            return Ok("MCP client connected successfully".into());
        }
        if self.get_client(&rec.mcp_client_id).is_none() {
            return Err(ManageError::new(
                404,
                "MCP client not found for this OAuth flow. The flow may have expired or already been completed.",
            ));
        }
        self.bind_oauth_config(&rec.mcp_client_id, &rec.id).await?;
        self.reconnect_client(&rec.mcp_client_id).await?;
        Ok("MCP client re-authorized and reconnected successfully".into())
    }

    /// Record the OAuth config on a client (verification of a config.json client).
    async fn bind_oauth_config(&self, client_id: &str, config_id: &str) -> Result<(), ManageError> {
        let snap = self
            .get_client(client_id)
            .ok_or_else(|| ManageError::new(404, "MCP client not found"))?;
        if oauth_config_id(&snap.config).as_deref() == Some(config_id) {
            return Ok(());
        }
        self.update_client(client_id, &json!({"oauth_config_id": config_id}))
            .await
            .map(|_| ())
    }

    fn oauth_client(&self, client_id: &str) -> Result<McpClientConfig, ManageError> {
        let snap = self
            .get_client(client_id)
            .ok_or_else(|| ManageError::new(404, "MCP client not found"))?;
        if !is_oauth(&snap.config) {
            return Err(ManageError::bad_request(format!(
                "MCP client is not OAuth-based (auth_type={:?})",
                snap.config.auth_type
            )));
        }
        Ok(snap.config)
    }

    /// `POST /api/mcp/client/{id}/initiate-verification`: first sign-in of an
    /// OAuth client declared in config.json (settings from its `oauth_config`).
    pub async fn initiate_verification(&self, client_id: &str) -> Result<Value, ManageError> {
        let cfg = self.oauth_client(client_id)?;
        let rec = match oauth_config_id(&cfg) {
            Some(id) => match self.oauth_config(&id).await {
                Some(r) => r,
                None => self.new_oauth_config_for(&cfg).await?,
            },
            None => self.new_oauth_config_for(&cfg).await?,
        };
        let flow = self
            .oauth
            .start_flow(&rec, "admin", "", "")
            .await
            .map_err(err500)?;
        Ok(pending_payload(
            &rec,
            &flow,
            "OAuth authorization required",
            false,
        ))
    }

    async fn new_oauth_config_for(
        &self,
        cfg: &McpClientConfig,
    ) -> Result<OAuthConfigRecord, ManageError> {
        let settings: OAuthSettings = cfg
            .extra
            .get("oauth_config")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let rec = self
            .oauth
            .prepare_config(cfg, settings)
            .await
            .map_err(ManageError::bad_request)?;
        self.save_oauth_config(&rec).await?;
        self.bind_oauth_config(&cfg.id, &rec.id).await?;
        Ok(rec)
    }

    /// `POST /api/mcp/client/{id}/reauthorize`: redo consent for an authorized client.
    pub async fn reauthorize(&self, client_id: &str) -> Result<Value, ManageError> {
        let cfg = self.oauth_client(client_id)?;
        let rec = match oauth_config_id(&cfg) {
            Some(id) => self.oauth_config(&id).await,
            None => None,
        };
        let rec = rec
            .filter(|r| r.status == "authorized" || r.status == "revoked")
            .ok_or_else(|| {
                ManageError::bad_request(
                    "MCP client has not completed its initial OAuth authorization: use initiate-verification instead",
                )
            })?;
        let flow = self
            .oauth
            .start_flow(&rec, "admin", "", "")
            .await
            .map_err(err500)?;
        Ok(pending_payload(
            &rec,
            &flow,
            "OAuth re-authorization required",
            true,
        ))
    }

    /// `POST /api/mcp/client/{id}/reregister`: register a replacement client
    /// (dynamic registration), invalidate tokens under the old one, then consent.
    pub async fn reregister(&self, client_id: &str) -> Result<Value, ManageError> {
        let cfg = self.oauth_client(client_id)?;
        let mut rec = match oauth_config_id(&cfg) {
            Some(id) => self.oauth_config(&id).await,
            None => None,
        }
        .ok_or_else(|| {
            ManageError::bad_request(
                "MCP client has not completed its initial OAuth authorization: use initiate-verification instead",
            )
        })?;
        let reg = rec.registration_url.clone().ok_or_else(|| {
            ManageError::bad_request(
                "the OAuth config has no registration_url: register a client at the provider and set its client_id",
            )
        })?;
        let redirect = self.oauth.redirect_uri();
        let (new_id, secret) = self
            .oauth
            .register_client(&reg, &redirect, &rec.scopes)
            .await
            .map_err(|e| {
                if e.contains("HTTP 4") {
                    ManageError::bad_request(e)
                } else {
                    err500(e)
                }
            })?;
        let previous = rec
            .client_id
            .as_ref()
            .map(|c| c.resolve())
            .unwrap_or_default();
        rec.client_id = Some(crate::SecretVar {
            value: new_id.clone(),
            reference: String::new(),
        });
        rec.client_secret = secret.map(|s| crate::SecretVar {
            value: s,
            reference: String::new(),
        });
        rec.redirect_uri = redirect;
        rec.registered = true;
        rec.updated_at = now_rfc3339();
        self.save_oauth_config(&rec).await?;
        // Every token issued to the old client is dead.
        if let Some(mut t) = self
            .oauth
            .get::<OAuthToken>(&keys::admin_token(&rec.id))
            .await
        {
            t.status = "needs_reauth".into();
            t.status_reason = Some("OAuth client re-registered".into());
            let _ = self.oauth.put(&keys::admin_token(&rec.id), &t).await;
        }
        for (k, mut t) in self
            .oauth
            .list::<OAuthToken>(&format!("{}{}:", keys::USER_TOKEN_PREFIX, client_id))
            .await
        {
            t.status = "needs_reauth".into();
            t.status_reason = Some("OAuth client re-registered".into());
            let _ = self.oauth.put(&k, &t).await;
        }
        let flow = self
            .oauth
            .start_flow(&rec, "admin", "", "")
            .await
            .map_err(err500)?;
        let mut v = pending_payload(&rec, &flow, "OAuth re-authorization required", true);
        v["registered_client_id"] = json!(new_id);
        v["previous_client_id"] = json!(previous);
        Ok(v)
    }

    /// `GET /api/oauth/config/{id}/status[?flow_id=]`.
    pub async fn oauth_status(
        &self,
        config_id: &str,
        flow_id: Option<&str>,
    ) -> Result<Value, ManageError> {
        let rec = self
            .oauth_config(config_id)
            .await
            .ok_or_else(|| ManageError::new(404, "OAuth config not found"))?;
        let mut v = json!({"id": rec.id, "status": rec.status, "created_at": rec.created_at});
        if let Some(fid) = flow_id.filter(|f| !f.is_empty()) {
            let flow: OAuthFlow = self
                .oauth
                .get(&keys::flow(fid))
                .await
                .filter(|f: &OAuthFlow| f.oauth_config_id == rec.id)
                .ok_or_else(|| {
                    ManageError::new(404, "OAuth flow not found for this OAuth config")
                })?;
            v["flow_id"] = json!(fid);
            v["flow_status"] = json!(flow.status);
            v["status"] = json!(match flow.effective_status() {
                "authorized" => "authorized",
                "failed" => "failed",
                "expired" => "expired",
                _ => "pending",
            });
        }
        if v["status"] == "authorized"
            && let Some(t) = self
                .oauth
                .get::<OAuthToken>(&keys::admin_token(&rec.id))
                .await
        {
            v["token_id"] = json!(t.id);
            if let Some(e) = t.expires_at {
                v["token_expires_at"] = json!(e);
            }
            if !t.scopes.is_empty() {
                v["token_scopes"] = json!(t.scopes.join(" "));
            }
        }
        Ok(v)
    }

    /// `DELETE /api/oauth/config/{id}`: drop the stored token, mark revoked.
    pub async fn revoke_oauth_config(&self, config_id: &str) -> Result<(), ManageError> {
        let mut rec = self
            .oauth_config(config_id)
            .await
            .ok_or_else(|| ManageError::new(404, "OAuth config not found"))?;
        self.oauth.delete(&keys::admin_token(&rec.id)).await;
        rec.status = "revoked".into();
        rec.updated_at = now_rfc3339();
        self.save_oauth_config(&rec).await
    }

    /// The provider redirected back. Returns the completed flow (its
    /// `purpose` says which page to land on).
    pub async fn oauth_callback(&self, state: &str, code: &str) -> Result<OAuthFlow, String> {
        let flow = self.oauth.complete_flow(state, code).await?;
        // A per-user client that just got its first admin token can now discover tools.
        if flow.purpose == "admin"
            && let Some(c) = self.get_client(&flow.mcp_client_id)
            && !c.config.disabled
        {
            let _ = self.reconnect_client(&flow.mcp_client_id).await;
        }
        Ok(flow)
    }

    pub async fn oauth_callback_error(&self, state: &str) {
        self.oauth.fail_flow(state).await;
    }

    // -------------------------------------------------------- per-user execution

    /// Execute a tool on a per-user client with the caller's own credential,
    /// over a connection opened for this call. A caller without a credential
    /// gets a tool result telling it where to authenticate.
    pub(crate) async fn invoke_per_user(
        &self,
        ctx: &Context,
        cfg: &McpClientConfig,
        call: &McpToolCall,
    ) -> Result<McpToolResult, OgrError> {
        let Some((mode, identity)) = caller_identity(ctx) else {
            return Ok(McpToolResult::text(
                format!(
                    "Authentication required for {}: send a virtual key or an mcp-session-id header so your own credential can be used.",
                    cfg.name
                ),
                true,
            ));
        };
        let conn = match self.caller_connection_config(cfg, &mode, &identity).await {
            Ok(c) => c,
            Err(message) => return Ok(McpToolResult::text(message, true)),
        };
        let timeout = cfg
            .tool_execution_timeout
            .unwrap_or(self.settings().tool_execution_timeout);
        let session = McpSession::connect(&conn, None).await.map_err(|e| {
            OgrError::gateway(502, "mcp_tool_error", format!("Tool execution failed: {e}"))
        })?;
        let r = session
            .call_tool_with_headers(
                &call.tool,
                &call.arguments,
                timeout,
                crate::progress::sink(ctx),
                &self.tool_headers(ctx, &conn),
            )
            .await;
        session.close().await;
        r.map_err(|e| match e {
            McpError::Timeout(d) => OgrError::gateway(
                504,
                "mcp_timeout",
                format!(
                    "MCP tool '{}-{}' timed out after {d:?}",
                    cfg.name, call.tool
                ),
            ),
            other => OgrError::gateway(
                502,
                "mcp_tool_error",
                format!("Tool execution failed: {other}"),
            ),
        })
    }

    /// The caller's connection config, or the auth-required message.
    async fn caller_connection_config(
        &self,
        cfg: &McpClientConfig,
        mode: &str,
        identity: &str,
    ) -> Result<McpClientConfig, String> {
        let base = self.oauth.base_url();
        if cfg.auth_type == "per_user_headers" {
            let key = keys::header_cred(&cfg.id, mode, identity);
            let required = per_user_header_keys(cfg);
            if let Some(c) = self.oauth.get::<HeaderCredential>(&key).await
                && c.status == "active"
                && required.iter().all(|k| has_header(&c.headers, k))
            {
                let pairs: Vec<(String, String)> = c.headers.into_iter().collect();
                return Ok(with_headers(cfg, &pairs));
            }
            let flow = self
                .new_header_flow(&cfg.id, mode, identity)
                .await
                .map_err(|e| e.message)?;
            return Err(format!(
                "Authentication required for {}. Open this URL to submit the required headers: {base}/workspace/mcp-sessions/auth?flow={}&kind=headers",
                cfg.name, flow.id
            ));
        }
        let key = keys::user_token(&cfg.id, mode, identity);
        match self.oauth.usable_token(&key).await {
            Ok(t) => Ok(with_headers(
                cfg,
                &[("Authorization".into(), format!("Bearer {}", t.access_token))],
            )),
            Err(CredentialError::Transient(e)) => Err(format!(
                "Authentication with {} failed temporarily: {e}. Try again.",
                cfg.name
            )),
            Err(_) => {
                let rec = match oauth_config_id(cfg) {
                    Some(id) => self.oauth_config(&id).await,
                    None => None,
                };
                let Some(rec) = rec else {
                    return Err(format!(
                        "Authentication required for {}, but the server has not completed its OAuth setup yet.",
                        cfg.name
                    ));
                };
                let flow = self.oauth.start_flow(&rec, "user", mode, identity).await?;
                Err(format!(
                    "Authentication required for {}. Open this URL to connect your account: {base}/workspace/mcp-sessions/auth?flow={}",
                    cfg.name, flow.id
                ))
            }
        }
    }

    async fn new_header_flow(
        &self,
        client_id: &str,
        mode: &str,
        identity: &str,
    ) -> Result<HeaderFlow, ManageError> {
        let now = chrono::Utc::now();
        let f = HeaderFlow {
            id: uuid::Uuid::new_v4().to_string(),
            mcp_client_id: client_id.into(),
            mode: mode.into(),
            identity: identity.into(),
            status: "pending".into(),
            created_at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            expires_at: (now + chrono::Duration::seconds(FLOW_TTL_SECS))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        };
        self.oauth
            .put(&keys::header_flow(&f.id), &f)
            .await
            .map_err(err500)?;
        Ok(f)
    }

    // -------------------------------------------------------- per-user headers

    /// Store admin sample values for a `per_user_headers` client after
    /// verifying them against the upstream. Returns the tool count.
    pub async fn verify_headers(
        &self,
        client_id: &str,
        values: BTreeMap<String, String>,
    ) -> Result<usize, ManageError> {
        let snap = self
            .get_client(client_id)
            .ok_or_else(|| ManageError::new(404, "MCP client not found"))?;
        if snap.config.auth_type != "per_user_headers" {
            return Err(ManageError::bad_request(
                "MCP client is not a per_user_headers client",
            ));
        }
        self.verify_and_store_admin_headers(&snap.config, values)
            .await?;
        self.reconnect_client(client_id).await?;
        Ok(self
            .get_client(client_id)
            .map(|c| c.tools.len())
            .unwrap_or(0))
    }

    /// Verify sample values upstream (handshake + tools/list) and keep them
    /// as the client's admin discovery credential.
    pub async fn verify_and_store_admin_headers(
        &self,
        cfg: &McpClientConfig,
        values: BTreeMap<String, String>,
    ) -> Result<usize, ManageError> {
        let missing: Vec<String> = per_user_header_keys(cfg)
            .into_iter()
            .filter(|k| !has_header(&values, k))
            .collect();
        if !missing.is_empty() {
            return Err(ManageError::bad_request(format!(
                "user_headers must cover every per_user_header_keys entry; missing: {}",
                missing.join(", ")
            )));
        }
        let pairs: Vec<(String, String)> = values.clone().into_iter().collect();
        let probe = with_headers(cfg, &pairs);
        let n = probe_tools(&probe)
            .await
            .map_err(|e| ManageError::new(422, format!("upstream verification failed: {e}")))?;
        let ts = now_rfc3339();
        let cred = HeaderCredential {
            id: uuid::Uuid::new_v4().to_string(),
            mcp_client_id: cfg.id.clone(),
            mode: "admin".into(),
            identity: String::new(),
            headers: values,
            status: "active".into(),
            created_at: ts.clone(),
            updated_at: ts,
        };
        self.oauth
            .put(&keys::admin_headers(&cfg.id), &cred)
            .await
            .map_err(err500)?;
        Ok(n)
    }

    pub async fn header_flow(&self, id: &str) -> Option<HeaderFlow> {
        self.oauth.get(&keys::header_flow(id)).await
    }

    /// Submit a caller's header values for a pending flow (verified upstream first).
    pub async fn submit_header_flow(
        &self,
        flow_id: &str,
        values: BTreeMap<String, String>,
    ) -> Result<HeaderCredential, ManageError> {
        let flow = self
            .header_flow(flow_id)
            .await
            .filter(|f| f.effective_status() == "pending")
            .ok_or_else(|| {
                ManageError::new(
                    404,
                    "This authentication flow has expired or been completed",
                )
            })?;
        let snap = self
            .get_client(&flow.mcp_client_id)
            .ok_or_else(|| ManageError::new(404, "MCP client not found"))?;
        let required = per_user_header_keys(&snap.config);
        let values: BTreeMap<String, String> = values
            .into_iter()
            .filter(|(k, v)| {
                required.iter().any(|name| name.eq_ignore_ascii_case(k)) && !v.is_empty()
            })
            .collect();
        let missing: Vec<String> = required
            .iter()
            .filter(|k| !has_header(&values, k))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(ManageError::bad_request(format!(
                "missing header values: {}",
                missing.join(", ")
            )));
        }
        let pairs: Vec<(String, String)> = values.clone().into_iter().collect();
        probe_tools(&with_headers(&snap.config, &pairs))
            .await
            .map_err(|e| ManageError::new(422, format!("upstream verification failed: {e}")))?;
        let key = keys::header_cred(&flow.mcp_client_id, &flow.mode, &flow.identity);
        let prev: Option<HeaderCredential> = self.oauth.get(&key).await;
        let ts = now_rfc3339();
        let cred = HeaderCredential {
            id: prev
                .as_ref()
                .map(|p| p.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            mcp_client_id: flow.mcp_client_id.clone(),
            mode: flow.mode.clone(),
            identity: flow.identity.clone(),
            headers: values,
            status: "active".into(),
            created_at: prev.map(|p| p.created_at).unwrap_or_else(|| ts.clone()),
            updated_at: ts,
        };
        self.oauth.put(&key, &cred).await.map_err(err500)?;
        self.oauth.delete(&keys::header_flow(flow_id)).await;
        Ok(cred)
    }

    pub async fn oauth_flow(&self, id: &str) -> Option<OAuthFlow> {
        self.oauth.get(&keys::flow(id)).await
    }

    pub async fn has_active_user_token(&self, flow: &OAuthFlow) -> bool {
        self.oauth
            .get::<OAuthToken>(&keys::user_token(
                &flow.mcp_client_id,
                &flow.mode,
                &flow.identity,
            ))
            .await
            .is_some_and(|t| t.status == "active")
    }

    pub async fn header_credential(
        &self,
        client_id: &str,
        mode: &str,
        identity: &str,
    ) -> Option<HeaderCredential> {
        self.oauth
            .get(&keys::header_cred(client_id, mode, identity))
            .await
    }

    // -------------------------------------------------------- sessions view

    /// Every per-caller credential and pending flow, as Bifrost session rows
    /// (without VK names; the HTTP layer fills those in).
    pub async fn session_rows(&self) -> Vec<Value> {
        let clients = self.list_clients();
        let summary = |id: &str| {
            clients
                .iter()
                .find(|c| c.config.id == id)
                .map(|c| json!({"client_id": c.config.id, "name": c.config.name}))
                .unwrap_or_else(|| json!({"client_id": id, "name": ""}))
        };
        let bind = |row: &mut Value, mode: &str, identity: &str| {
            row["auth_mode"] = json!(mode);
            match mode {
                "vk" => row["virtual_key"] = json!({"id": identity, "name": ""}),
                _ => row["session_id"] = json!(identity),
            }
        };
        let mut rows = Vec::new();
        let mut bound: std::collections::HashSet<(String, String, String)> = Default::default();
        for (_, t) in self.oauth.list::<OAuthToken>(keys::USER_TOKEN_PREFIX).await {
            bound.insert((t.mcp_client_id.clone(), t.mode.clone(), t.identity.clone()));
            let mut r = json!({
                "id": t.id, "kind": "token", "auth_kind": "oauth",
                "mcp_client": summary(&t.mcp_client_id), "status": t.status,
                "expires_at": t.expires_at, "created_at": t.created_at,
                "last_refreshed_at": t.last_refreshed_at, "oauth_config_id": t.oauth_config_id,
                "has_refresh_token": t.refresh_token.is_some(), "can_reauth": true, "can_refresh": false,
            });
            if !t.scopes.is_empty() {
                r["scopes"] = json!(t.scopes);
            }
            bind(&mut r, &t.mode, &t.identity);
            rows.push(r);
        }
        for (_, c) in self
            .oauth
            .list::<HeaderCredential>(keys::HEADER_CRED_PREFIX)
            .await
        {
            bound.insert((c.mcp_client_id.clone(), c.mode.clone(), c.identity.clone()));
            let required = clients
                .iter()
                .find(|x| x.config.id == c.mcp_client_id)
                .map(|x| per_user_header_keys(&x.config))
                .unwrap_or_default();
            let status =
                if c.status == "active" && !required.iter().all(|k| has_header(&c.headers, k)) {
                    "needs_update"
                } else {
                    c.status.as_str()
                };
            let mut r = json!({
                "id": c.id, "kind": "header", "auth_kind": "headers",
                "mcp_client": summary(&c.mcp_client_id), "status": status,
                "created_at": c.created_at, "updated_at": c.updated_at,
                "can_reauth": true, "can_refresh": false,
            });
            bind(&mut r, &c.mode, &c.identity);
            rows.push(r);
        }
        for (_, f) in self.oauth.list::<OAuthFlow>("oauth:flow:").await {
            if f.purpose != "user"
                || f.effective_status() != "pending"
                || bound.contains(&(f.mcp_client_id.clone(), f.mode.clone(), f.identity.clone()))
            {
                continue;
            }
            let mut r = json!({
                "id": f.id, "kind": "flow", "auth_kind": "oauth",
                "mcp_client": summary(&f.mcp_client_id), "status": "pending",
                "expires_at": f.expires_at, "created_at": f.created_at,
                "oauth_config_id": f.oauth_config_id, "can_reauth": false,
            });
            bind(&mut r, &f.mode, &f.identity);
            rows.push(r);
        }
        for (_, f) in self
            .oauth
            .list::<HeaderFlow>(keys::HEADER_FLOW_PREFIX)
            .await
        {
            if f.effective_status() != "pending"
                || bound.contains(&(f.mcp_client_id.clone(), f.mode.clone(), f.identity.clone()))
            {
                continue;
            }
            let mut r = json!({
                "id": f.id, "kind": "flow", "auth_kind": "headers",
                "mcp_client": summary(&f.mcp_client_id), "status": "pending",
                "expires_at": f.expires_at, "created_at": f.created_at, "can_reauth": false,
            });
            bind(&mut r, &f.mode, &f.identity);
            rows.push(r);
        }
        rows.sort_by(|a, b| b["created_at"].as_str().cmp(&a["created_at"].as_str()));
        rows
    }

    /// Find a session row's storage key by its id.
    async fn session_key(&self, id: &str) -> Option<(String, &'static str)> {
        for (k, t) in self.oauth.list::<OAuthToken>(keys::USER_TOKEN_PREFIX).await {
            if t.id == id {
                return Some((k, "token"));
            }
        }
        for (k, c) in self
            .oauth
            .list::<HeaderCredential>(keys::HEADER_CRED_PREFIX)
            .await
        {
            if c.id == id {
                return Some((k, "header"));
            }
        }
        if self.oauth_flow(id).await.is_some() {
            return Some((keys::flow(id), "flow"));
        }
        if self.header_flow(id).await.is_some() {
            return Some((keys::header_flow(id), "flow"));
        }
        None
    }

    /// `DELETE /api/mcp/sessions/{id}`.
    pub async fn revoke_session(&self, id: &str) -> Result<(), ManageError> {
        let (key, kind) = self
            .session_key(id)
            .await
            .ok_or_else(|| ManageError::new(404, "session not found"))?;
        if kind == "flow"
            && let Some(f) = self.oauth_flow(id).await
        {
            self.oauth.delete(&keys::state(&f.state)).await;
        }
        self.oauth.delete(&key).await;
        Ok(())
    }

    /// `POST /api/mcp/sessions/{id}/reauth`: a fresh flow for the row's binding.
    pub async fn reauth_session(&self, id: &str) -> Result<Value, ManageError> {
        let base = self.oauth.base_url();
        let (key, kind) = self
            .session_key(id)
            .await
            .ok_or_else(|| ManageError::new(404, "session not found"))?;
        match kind {
            "token" => {
                let t: OAuthToken = self
                    .oauth
                    .get(&key)
                    .await
                    .ok_or_else(|| ManageError::new(404, "session not found"))?;
                let rec = self
                    .oauth_config(&t.oauth_config_id)
                    .await
                    .ok_or_else(|| ManageError::new(404, "OAuth config not found"))?;
                let flow = self
                    .oauth
                    .start_flow(&rec, "user", &t.mode, &t.identity)
                    .await
                    .map_err(err500)?;
                Ok(json!({"authorize_url": flow.authorize_url, "session_id": id, "kind": "oauth"}))
            }
            "header" => {
                let c: HeaderCredential = self
                    .oauth
                    .get(&key)
                    .await
                    .ok_or_else(|| ManageError::new(404, "session not found"))?;
                let f = self
                    .new_header_flow(&c.mcp_client_id, &c.mode, &c.identity)
                    .await?;
                let url = format!(
                    "{base}/workspace/mcp-sessions/auth?flow={}&kind=headers",
                    f.id
                );
                Ok(
                    json!({"authorize_url": url, "submit_url": url, "session_id": id, "kind": "headers"}),
                )
            }
            _ => Err(ManageError::bad_request(
                "pending flows are completed from their auth link, not re-authenticated",
            )),
        }
    }

    /// Forget OAuth / per-user state of a deleted client.
    pub(crate) async fn forget_client_credentials(&self, cfg: &McpClientConfig) {
        self.oauth
            .forget_client(&cfg.id, oauth_config_id(cfg).as_deref())
            .await;
    }
}

/// Connect, list tools, disconnect: the upstream verification of a credential.
async fn probe_tools(cfg: &McpClientConfig) -> Result<usize, McpError> {
    let s = McpSession::connect(cfg, None).await?;
    let r = s.list_tools(std::time::Duration::from_secs(30)).await;
    s.close().await;
    r.map(|t| t.len())
}
