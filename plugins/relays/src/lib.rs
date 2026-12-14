//! Relays (Bifrost `core/relay`): governed, priced passthrough to non-LLM HTTP
//! APIs at `/relay/{name}/{path}`, plus the Relay Logs store.
//!
//! One call: match the route (404 when none and `skip_route_check` is off),
//! read the model, refuse an unmeasurable request body, run the relay
//! pre-hooks (governance may refuse), send the request to the relay's pinned
//! base URL with the caller's credentials stripped and the relay's credential
//! added, price the reply (buffered, or when a stream ends), run the
//! post-hooks and write a Relay Logs row.

pub mod auth;
pub mod bodyoverrides;
pub mod config;
pub mod glob;
pub mod governance;
pub mod plugin;
pub mod preview;
pub mod routeorder;
pub mod routes;
pub mod store;
pub mod usage;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use bytes::Bytes;
use chrono::Utc;
use futures::stream::BoxStream;
use futures::{StreamExt, TryStreamExt};
use ogr_framework::db::SqlitePool;
use ogr_schemas::OgrError;
use serde_json::Value;
use tokio::sync::mpsc;

pub use config::RelayConfig;
pub use plugin::{RelayContext, RelayPlugin, RelayPreOutcome, RelayRequest, RelayResponse};
pub use store::{Pagination, RelayLog, RelayLogFilters, RelayLogStore};

use routes::{CompiledRelay, StreamMode};
use usage::{ResolvedUsage, UsageFields, is_event_stream};

/// Largest buffered (non-streamed) reply.
pub const MAX_BUFFERED_BYTES: usize = 64 * 1024 * 1024;
/// Largest body kept on a log row.
const MAX_LOGGED_BODY: usize = 1024 * 1024;

/// Errors of the management operations.
#[derive(Debug)]
pub enum RelayStoreError {
    NotFound,
    Conflict(String),
    Invalid(String),
    Db(String),
}

impl std::fmt::Display for RelayStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "relay not found"),
            Self::Conflict(m) | Self::Invalid(m) | Self::Db(m) => write!(f, "{m}"),
        }
    }
}

impl From<ogr_framework::db::sqlx::Error> for RelayStoreError {
    fn from(e: ogr_framework::db::sqlx::Error) -> Self {
        Self::Db(e.to_string())
    }
}

/// A live relay: compiled config and its HTTP client.
pub struct Endpoint {
    pub relay: CompiledRelay,
    client: reqwest::Client,
}

impl Endpoint {
    fn new(cfg: RelayConfig) -> Result<Self, String> {
        let client = build_client(&cfg)?;
        Ok(Self {
            relay: CompiledRelay::new(cfg),
            client,
        })
    }

    fn timeout(&self) -> Duration {
        let n = self
            .relay
            .cfg
            .network
            .as_ref()
            .map(|n| n.timeout_seconds)
            .unwrap_or(0);
        Duration::from_secs(if n > 0 {
            n as u64
        } else {
            config::DEFAULT_TIMEOUT_SECONDS
        })
    }

    fn idle_timeout(&self) -> Duration {
        let n = self
            .relay
            .cfg
            .network
            .as_ref()
            .map(|n| n.stream_idle_timeout_in_seconds)
            .unwrap_or(0);
        Duration::from_secs(if n > 0 {
            n as u64
        } else {
            config::DEFAULT_STREAM_IDLE_TIMEOUT_SECONDS
        })
    }
}

fn build_client(cfg: &RelayConfig) -> Result<reqwest::Client, String> {
    let net = cfg.network.clone().unwrap_or_default();
    let max_idle = if net.max_conns_per_host > 0 {
        net.max_conns_per_host as usize
    } else {
        config::DEFAULT_MAX_CONNS_PER_HOST
    };
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(max_idle)
        .user_agent(concat!("OpenGuardrails-Relay/", env!("CARGO_PKG_VERSION")));
    if net.insecure_skip_verify {
        b = b.tls_danger_accept_invalid_certs(true);
    }
    if !net.ca_cert_pem.trim().is_empty() {
        let cert = reqwest::Certificate::from_pem(net.ca_cert_pem.as_bytes())
            .map_err(|e| format!("network.ca_cert_pem: {e}"))?;
        b = b.add_root_certificate(cert);
    }
    if let Some(p) = &cfg.proxy_config {
        match p.kind.as_str() {
            "none" => b = b.no_proxy(),
            "http" => {
                let url = p.url.as_ref().map(|u| u.value()).unwrap_or_default();
                let mut proxy =
                    reqwest::Proxy::all(&url).map_err(|e| format!("proxy_config.url: {e}"))?;
                let user = p.username.as_ref().map(|u| u.value()).unwrap_or_default();
                if !user.is_empty() {
                    let pass = p.password.as_ref().map(|u| u.value()).unwrap_or_default();
                    proxy = proxy.basic_auth(&user, &pass);
                }
                if let Some(ca) = p
                    .ca_cert_pem
                    .as_ref()
                    .map(|c| c.value())
                    .filter(|c| !c.is_empty())
                {
                    let cert = reqwest::Certificate::from_pem(ca.as_bytes())
                        .map_err(|e| format!("proxy_config.ca_cert_pem: {e}"))?;
                    b = b.add_root_certificate(cert);
                }
                b = b.proxy(proxy);
            }
            // "environment" and unset use HTTP(S)_PROXY from the process environment.
            _ => {}
        }
    }
    b.build().map_err(|e| format!("building relay client: {e}"))
}

/// One caller request, as the transport hands it over.
#[derive(Debug, Clone, Default)]
pub struct RelayCall {
    pub relay: String,
    pub method: String,
    /// Decoded, rooted path below the relay.
    pub path: String,
    pub raw_query: String,
    /// Lower-cased caller headers already filtered by the transport.
    pub headers: HashMap<String, String>,
    pub body: Bytes,
    pub virtual_key: Option<String>,
    pub request_id: Option<String>,
    /// Lower-cased `x-ogr-*` headers (session ids, correlation ids).
    pub gateway_headers: HashMap<String, String>,
    pub user_agent: Option<String>,
    pub client_ip: Option<String>,
}

pub enum RelayBody {
    Full(Bytes),
    Stream(BoxStream<'static, Result<Bytes, std::io::Error>>),
}

/// The reply to send back to the caller.
pub struct RelayReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: RelayBody,
    pub streamed: bool,
    pub request_id: String,
}

/// Relay configs, the forwarding clients, relay plugins and the relay log store.
pub struct RelayService {
    db: SqlitePool,
    logs: OnceLock<RelayLogStore>,
    relays: ArcSwap<HashMap<String, Arc<Endpoint>>>,
    plugins: RwLock<Vec<Arc<dyn RelayPlugin>>>,
    content_logging: AtomicBool,
    /// Serializes read-modify-write management operations.
    pub write_lock: tokio::sync::Mutex<()>,
}

/// What bootstrap needs from the gateway.
#[derive(Default)]
pub struct RelayBootstrap<'a> {
    /// `config.json` (its `relays` array is reconciled by name).
    pub config: Option<&'a Value>,
    /// The log store's pool (`logs.db`); `None` puts relay logs in the config database.
    pub logs: Option<SqlitePool>,
    pub content_logging: bool,
    pub log_retention_days: Option<u32>,
}

fn status_error(status: u16, message: impl Into<String>) -> OgrError {
    let kind = match status {
        400 => "invalid_request_error",
        404 => "not_found",
        502 => "upstream_error",
        504 => "timeout",
        _ => "relay_error",
    };
    OgrError::gateway(status, kind, message)
}

impl RelayService {
    pub fn new(db: SqlitePool) -> Arc<Self> {
        Arc::new(Self {
            db,
            logs: OnceLock::new(),
            relays: ArcSwap::from_pointee(HashMap::new()),
            plugins: RwLock::new(Vec::new()),
            content_logging: AtomicBool::new(true),
            write_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Create tables, open the relay log store, reconcile `config.json` relays
    /// and load every stored relay.
    pub async fn bootstrap(&self, b: RelayBootstrap<'_>) -> anyhow::Result<()> {
        store::ensure_config_schema(&self.db).await?;
        let pool = b.logs.unwrap_or_else(|| self.db.clone());
        let logs = RelayLogStore::new(pool).await?;
        if let Some(days) = b.log_retention_days.filter(|d| *d > 0) {
            let l = logs.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(3600));
                loop {
                    tick.tick().await;
                    let cutoff = Utc::now() - chrono::Duration::days(days as i64);
                    if let Err(e) = l.delete_older_than(cutoff).await {
                        tracing::warn!(error = %e, "relay log retention failed");
                    }
                }
            });
        }
        let _ = self.logs.set(logs);
        self.content_logging
            .store(b.content_logging, Ordering::Relaxed);
        if let Some(list) = b
            .config
            .and_then(|c| c.get("relays"))
            .and_then(Value::as_array)
        {
            for raw in list {
                let cfg: RelayConfig = match serde_json::from_value(raw.clone()) {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(error = %e, "config.json relay skipped: invalid");
                        continue;
                    }
                };
                if let Err(e) = cfg
                    .validate_endpoint()
                    .and_then(|_| build_client(&cfg).map(|_| ()))
                {
                    tracing::warn!(relay = %cfg.name, error = %e, "config.json relay skipped");
                    continue;
                }
                let existing = store::list_relays(&self.db)
                    .await?
                    .into_iter()
                    .find(|r| r.name == cfg.name);
                match existing {
                    None => {
                        store::insert_relay(&self.db, &cfg).await?;
                    }
                    Some(e) if e != cfg => {
                        store::update_relay(&self.db, &cfg).await?;
                    }
                    Some(_) => {}
                }
            }
        }
        self.reload().await?;
        Ok(())
    }

    /// Rebuild the live relays from the store.
    pub async fn reload(&self) -> anyhow::Result<()> {
        let mut map = HashMap::new();
        for cfg in store::list_relays(&self.db).await? {
            let name = cfg.name.clone();
            match Endpoint::new(cfg) {
                Ok(e) => {
                    map.insert(name, Arc::new(e));
                }
                Err(e) => tracing::warn!(relay = %name, error = %e, "relay not loaded"),
            }
        }
        self.relays.store(Arc::new(map));
        Ok(())
    }

    pub fn add_plugin(&self, p: Arc<dyn RelayPlugin>) {
        self.plugins.write().unwrap().push(p);
    }

    pub fn plugins(&self) -> Vec<Arc<dyn RelayPlugin>> {
        self.plugins.read().unwrap().clone()
    }

    pub fn set_content_logging(&self, on: bool) {
        self.content_logging.store(on, Ordering::Relaxed);
    }

    pub fn logs(&self) -> Option<&RelayLogStore> {
        self.logs.get()
    }

    // ------------------------------------------------------------ management

    pub async fn list(&self) -> Result<Vec<RelayConfig>, RelayStoreError> {
        Ok(store::list_relays(&self.db).await?)
    }

    pub async fn get(&self, name: &str) -> Result<RelayConfig, RelayStoreError> {
        store::list_relays(&self.db)
            .await?
            .into_iter()
            .find(|r| r.name == name)
            .ok_or(RelayStoreError::NotFound)
    }

    fn check(cfg: &RelayConfig) -> Result<(), RelayStoreError> {
        cfg.validate_endpoint().map_err(RelayStoreError::Invalid)?;
        build_client(cfg).map_err(RelayStoreError::Invalid)?;
        Ok(())
    }

    pub async fn create(&self, mut cfg: RelayConfig) -> Result<RelayConfig, RelayStoreError> {
        cfg.name = cfg.name.trim().to_string();
        Self::check(&cfg)?;
        if !store::insert_relay(&self.db, &cfg).await? {
            return Err(RelayStoreError::Conflict(format!(
                "relay {:?} already exists",
                cfg.name
            )));
        }
        self.reload()
            .await
            .map_err(|e| RelayStoreError::Db(e.to_string()))?;
        Ok(cfg)
    }

    /// Replace a relay. The name is immutable: the path name wins.
    pub async fn update(
        &self,
        name: &str,
        mut cfg: RelayConfig,
    ) -> Result<RelayConfig, RelayStoreError> {
        if !cfg.name.trim().is_empty() && cfg.name.trim() != name {
            return Err(RelayStoreError::Invalid(
                "a relay's name cannot be changed".into(),
            ));
        }
        cfg.name = name.to_string();
        Self::check(&cfg)?;
        if !store::update_relay(&self.db, &cfg).await? {
            return Err(RelayStoreError::NotFound);
        }
        self.reload()
            .await
            .map_err(|e| RelayStoreError::Db(e.to_string()))?;
        Ok(cfg)
    }

    pub async fn delete(&self, name: &str) -> Result<(), RelayStoreError> {
        if !store::delete_relay(&self.db, name).await? {
            return Err(RelayStoreError::NotFound);
        }
        self.reload()
            .await
            .map_err(|e| RelayStoreError::Db(e.to_string()))?;
        Ok(())
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.relays.load().keys().cloned().collect();
        v.sort();
        v
    }

    // ----------------------------------------------------------------- serve

    /// Relay one caller request.
    pub async fn serve(self: &Arc<Self>, mut call: RelayCall) -> Result<RelayReply, OgrError> {
        let Some(ep) = self.relays.load().get(&call.relay).cloned() else {
            return Err(status_error(
                404,
                format!("relay {:?} not found", call.relay),
            ));
        };
        let relay = &ep.relay;
        let content_type = relay
            .header_value("content-type", &call.headers)
            .unwrap_or("")
            .to_string();
        let plan = relay.plan(&call.method, &call.path, &call.headers);
        if !plan.allowed {
            let what = if plan.disabled_match {
                "is disabled"
            } else {
                "has no route"
            };
            return Err(status_error(
                404,
                match plan.disabled_match {
                    true => format!(
                        "route {} {} on relay {:?} {what}",
                        call.method, call.path, call.relay
                    ),
                    false => format!(
                        "no route for {} {} on relay {:?}",
                        call.method, call.path, call.relay
                    ),
                },
            ));
        }
        // Before anything reads the body: the model, units, hooks, the log row
        // and the upstream all see what is sent.
        let mut content_type = content_type;
        if let Some((body, created)) = relay
            .force_body(plan.index, &call.method, &content_type, &call.body)
            .map_err(|e| status_error(400, e))?
        {
            call.body = Bytes::from(body);
            if created && !bodyoverrides::is_json_type(&content_type) {
                content_type = "application/json".into();
                call.headers
                    .insert("content-type".into(), content_type.clone());
            }
        }
        let model = usage::read_request_model(
            &plan.usage.model_source,
            &call.body,
            &content_type,
            &call.raw_query,
            &plan.usage.model_path,
        )
        .map_err(|e| status_error(400, e))?;
        if plan.billing
            && let Some(e) = plan.usage.request_body_error(&call.body)
        {
            return Err(status_error(400, e));
        }
        let request_id = call
            .request_id
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut ctx = RelayContext::new(request_id.clone(), call.virtual_key.clone());
        ctx.gateway_headers = call.gateway_headers.clone();
        let mut req = RelayRequest {
            relay_name: relay.cfg.name.clone(),
            method: call.method.to_ascii_uppercase(),
            path: call.path.clone(),
            raw_query: call.raw_query.clone(),
            headers: call.headers.clone(),
            body: call.body.clone(),
            model,
            route_path: plan.index.map(|i| relay.cfg.routes[i].path.clone()),
            route_index: plan.index,
            route_headers: plan
                .index
                .map(|i| relay.matched_headers(i, &call.headers))
                .unwrap_or_default(),
            billable: plan.billing,
            streams: plan.stream == StreamMode::On,
        };
        let meta = CallMeta {
            user_agent: call.user_agent.clone(),
            client_ip: call.client_ip.clone(),
        };

        // Pre-hooks.
        let plugins = self.plugins();
        let mut ran = 0;
        for p in &plugins {
            ran += 1;
            match p.pre_relay_hook(&mut ctx, &mut req).await {
                Ok(RelayPreOutcome::Continue) => {}
                Ok(RelayPreOutcome::ShortCircuit(mut resp)) => {
                    resp.relay_name = req.relay_name.clone();
                    resp.latency_ms = ctx.started_at.elapsed().as_secs_f64() * 1000.0;
                    self.finish(&plugins[..ran], &mut ctx, &req, Some(&resp), None, &meta)
                        .await;
                    return Ok(RelayReply {
                        status: resp.status_code,
                        headers: resp.headers.clone(),
                        body: RelayBody::Full(resp.body.clone()),
                        streamed: false,
                        request_id,
                    });
                }
                Ok(RelayPreOutcome::Deny(e)) => {
                    self.finish(&plugins[..ran], &mut ctx, &req, None, Some(&e), &meta)
                        .await;
                    return Err(e);
                }
                Err(err) => tracing::warn!(plugin = p.name(), %err, "relay pre hook failed"),
            }
        }
        let active: Vec<Arc<dyn RelayPlugin>> = plugins[..ran].to_vec();

        // Upstream request.
        let cfg = &relay.cfg;
        let url = match auth::build_url(cfg, &req.path, &req.raw_query) {
            Ok(u) => u,
            Err(e) => {
                let e = status_error(400, e);
                self.finish(&active, &mut ctx, &req, None, Some(&e), &meta)
                    .await;
                return Err(e);
            }
        };
        let mut headers = auth::build_headers(cfg, &req.headers);
        if cfg.auth_type() == "aws_sigv4" {
            let signed = auth::aws_keys(cfg).and_then(|keys| {
                let service = cfg
                    .auth
                    .aws
                    .as_ref()
                    .map(|a| a.service.clone())
                    .unwrap_or_default();
                auth::sign_sigv4(
                    &req.method,
                    &url,
                    &mut headers,
                    &req.body,
                    &service,
                    &keys,
                    Utc::now(),
                )
            });
            if let Err(e) = signed {
                let e = status_error(400, e);
                self.finish(&active, &mut ctx, &req, None, Some(&e), &meta)
                    .await;
                return Err(e);
            }
        }
        let method =
            reqwest::Method::from_bytes(req.method.as_bytes()).unwrap_or(reqwest::Method::POST);
        let mut rb = ep.client.request(method, &url).body(req.body.clone());
        for (k, v) in &headers {
            if k == "host" {
                continue;
            }
            rb = rb.header(k.as_str(), v.as_str());
        }
        let upstream_start = Instant::now();
        let sent = tokio::time::timeout(ep.timeout(), rb.send()).await;
        let resp = match sent {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let msg = auth::redact_secret(cfg, &e.without_url().to_string());
                let e = status_error(502, format!("relay upstream request failed: {msg}"));
                self.finish(&active, &mut ctx, &req, None, Some(&e), &meta)
                    .await;
                return Err(e);
            }
            Err(_) => {
                let e = status_error(
                    504,
                    format!(
                        "relay {:?}: the upstream did not answer within network.timeout_seconds ({}s)",
                        cfg.name,
                        ep.timeout().as_secs()
                    ),
                );
                self.finish(&active, &mut ctx, &req, None, Some(&e), &meta)
                    .await;
                return Err(e);
            }
        };
        let status = resp.status().as_u16();
        let resp_headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "content-length" | "transfer-encoding" | "connection" | "keep-alive"
                )
            })
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (k.as_str().to_string(), auth::redact_secret(cfg, v)))
            })
            .collect();
        let resp_ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let streams = plan.stream == StreamMode::On
            || (plan.stream == StreamMode::Auto && is_event_stream(&resp_ct));
        let request_units = plan.usage.request_units(&req.body);

        if streams {
            return Ok(self.stream_reply(StreamJob {
                ep: ep.clone(),
                resp,
                status,
                headers: resp_headers,
                usage: plan.usage.clone(),
                billing: plan.billing,
                request_units,
                upstream_start,
                plugins: active,
                ctx,
                req,
                meta,
                request_id,
            }));
        }

        // Buffered: read the whole reply within what is left of the timeout.
        let left = ep.timeout().saturating_sub(upstream_start.elapsed());
        let read = tokio::time::timeout(left, read_limited(resp, MAX_BUFFERED_BYTES)).await;
        let upstream_ms = upstream_start.elapsed().as_secs_f64() * 1000.0;
        let body = match read {
            Ok(Ok(b)) => b,
            Ok(Err(msg)) => {
                let e = status_error(502, msg);
                self.finish(&active, &mut ctx, &req, None, Some(&e), &meta)
                    .await;
                return Err(e);
            }
            Err(_) => {
                let e = status_error(
                    504,
                    format!(
                        "relay {:?}: the upstream reply was not complete within network.timeout_seconds ({}s)",
                        cfg.name,
                        ep.timeout().as_secs()
                    ),
                );
                self.finish(&active, &mut ctx, &req, None, Some(&e), &meta)
                    .await;
                return Err(e);
            }
        };
        let counted = plan.billing && (200..300).contains(&status);
        let usage = counted.then(|| {
            let mut f = request_units.clone();
            f.merge(&plan.usage.parse(&resp_ct, &body));
            plan.usage.build(&f)
        });
        let out = RelayResponse {
            relay_name: req.relay_name.clone(),
            status_code: status,
            headers: resp_headers.clone(),
            body: body.clone(),
            streamed: false,
            cancelled: false,
            bytes_out: body.len() as i64,
            latency_ms: ctx.started_at.elapsed().as_secs_f64() * 1000.0,
            upstream_latency_ms: Some(upstream_ms),
            usage,
        };
        self.finish(&active, &mut ctx, &req, Some(&out), None, &meta)
            .await;
        Ok(RelayReply {
            status,
            headers: resp_headers,
            body: RelayBody::Full(body),
            streamed: false,
            request_id,
        })
    }

    fn stream_reply(self: &Arc<Self>, job: StreamJob) -> RelayReply {
        let (tx, mut rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
        let status = job.status;
        let headers = job.headers.clone();
        let request_id = job.request_id.clone();
        let svc = self.clone();
        tokio::spawn(async move { svc.run_stream(job, tx).await });
        let body = futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed();
        RelayReply {
            status,
            headers,
            body: RelayBody::Stream(body),
            streamed: true,
            request_id,
        }
    }

    async fn run_stream(
        self: Arc<Self>,
        job: StreamJob,
        tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
    ) {
        let StreamJob {
            ep,
            resp,
            status,
            headers,
            usage,
            billing,
            request_units,
            upstream_start,
            plugins,
            mut ctx,
            req,
            meta,
            ..
        } = job;
        let capture = self.content_logging.load(Ordering::Relaxed);
        let observe_events = !usage.event_paths().is_empty();
        let mut fields = request_units;
        let mut body = resp.bytes_stream().map_err(std::io::Error::other);
        let mut bytes_out: i64 = 0;
        let mut chars: i64 = 0;
        let mut captured: Vec<u8> = Vec::new();
        let mut sse_buf: Vec<u8> = Vec::new();
        let mut cancelled = false;
        let mut failure: Option<OgrError> = None;
        let idle = ep.idle_timeout();
        loop {
            let next = tokio::time::timeout(idle, body.next()).await;
            let chunk = match next {
                Ok(Some(Ok(c))) => c,
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    failure = Some(status_error(
                        502,
                        format!("relay upstream stream failed: {e}"),
                    ));
                    break;
                }
                Err(_) => {
                    failure = Some(status_error(
                        504,
                        format!("relay stream idle for more than {}s", idle.as_secs()),
                    ));
                    break;
                }
            };
            bytes_out += chunk.len() as i64;
            chars += chunk.iter().filter(|b| (**b & 0xC0) != 0x80).count() as i64;
            if capture && captured.len() < MAX_LOGGED_BODY {
                let room = MAX_LOGGED_BODY - captured.len();
                captured.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            if observe_events {
                sse_buf.extend_from_slice(&chunk);
                while let Some(pos) = find_event_end(&sse_buf) {
                    let event: Vec<u8> = sse_buf.drain(..pos).collect();
                    for payload in usage::split_sse_payloads(&event) {
                        let f = usage.event_fields(&payload);
                        if f.any() {
                            fields.merge(&f);
                        }
                    }
                }
            }
            if tx.send(Ok(chunk)).await.is_err() {
                cancelled = true;
                break;
            }
        }
        if observe_events && !sse_buf.is_empty() && failure.is_none() && !cancelled {
            for payload in usage::split_sse_payloads(&sse_buf) {
                let f = usage.event_fields(&payload);
                if f.any() {
                    fields.merge(&f);
                }
            }
        }
        drop(tx);
        if usage.whole_body_response() {
            let q = if usage.units_measure == "body_chars" {
                chars
            } else {
                bytes_out
            };
            fields.merge(&UsageFields {
                units: Some(q as f64),
                ..Default::default()
            });
        }
        let counted = billing && (200..300).contains(&status);
        let out = RelayResponse {
            relay_name: req.relay_name.clone(),
            status_code: status,
            headers,
            body: Bytes::from(captured),
            streamed: true,
            cancelled,
            bytes_out,
            latency_ms: ctx.started_at.elapsed().as_secs_f64() * 1000.0,
            upstream_latency_ms: Some(upstream_start.elapsed().as_secs_f64() * 1000.0),
            usage: counted.then(|| usage.build(&fields)),
        };
        self.finish(
            &plugins,
            &mut ctx,
            &req,
            Some(&out),
            failure.as_ref(),
            &meta,
        )
        .await;
    }

    /// Post-hooks (reverse order), then the Relay Logs row.
    async fn finish(
        &self,
        plugins: &[Arc<dyn RelayPlugin>],
        ctx: &mut RelayContext,
        req: &RelayRequest,
        resp: Option<&RelayResponse>,
        err: Option<&OgrError>,
        meta: &CallMeta,
    ) {
        for p in plugins.iter().rev() {
            if let Err(e) = p.post_relay_hook(ctx, req, resp, err).await {
                tracing::warn!(plugin = p.name(), error = %e, "relay post hook failed");
            }
        }
        let Some(logs) = self.logs.get() else { return };
        let row = self.build_log(ctx, req, resp, err, meta);
        if let Err(e) = logs.insert(&row).await {
            tracing::warn!(error = %e, "writing relay log failed");
        }
    }

    fn build_log(
        &self,
        ctx: &RelayContext,
        req: &RelayRequest,
        resp: Option<&RelayResponse>,
        err: Option<&OgrError>,
        meta: &CallMeta,
    ) -> RelayLog {
        let now = Utc::now();
        let elapsed = ctx.started_at.elapsed();
        let started = now - chrono::Duration::from_std(elapsed).unwrap_or_default();
        let content = self.content_logging.load(Ordering::Relaxed);
        let text = |b: &Bytes| -> Option<String> {
            if !content || b.is_empty() {
                return None;
            }
            let slice = &b[..b.len().min(MAX_LOGGED_BODY)];
            std::str::from_utf8(slice).ok().map(String::from)
        };
        let status_code = resp
            .map(|r| r.status_code as i64)
            .or_else(|| err.map(|e| e.status() as i64))
            .unwrap_or(0);
        let status = if resp.is_some_and(|r| r.cancelled) {
            store::STATUS_CANCELLED
        } else if err.is_some() || status_code >= 400 {
            store::STATUS_ERROR
        } else {
            store::STATUS_SUCCESS
        };
        let latency = resp
            .map(|r| r.latency_ms)
            .unwrap_or(elapsed.as_secs_f64() * 1000.0);
        let upstream = resp.and_then(|r| r.upstream_latency_ms);
        let u = resp.and_then(|r| r.usage.as_ref());
        let gh = |k: &str| ctx.gateway_headers.get(k).cloned();
        RelayLog {
            id: uuid::Uuid::new_v4().to_string(),
            timestamp: started,
            created_at: now,
            relay_name: req.relay_name.clone(),
            kind: "call".into(),
            method: req.method.clone(),
            path: req.path.clone(),
            route_path: req.route_path.clone(),
            status: status.into(),
            status_code,
            streamed: resp.is_some_and(|r| r.streamed),
            billable: req.billable,
            model: (!req.model.is_empty()).then(|| req.model.clone()),
            latency: Some(latency),
            upstream_latency: upstream,
            overhead_latency: upstream.map(|up| (latency - up).max(0.0)),
            bytes_out: resp.map(|r| r.bytes_out).unwrap_or(0),
            cost: u.map(|u| u.cost),
            cost_per_request: u.map(|u| u.cost_per_request),
            cost_per_unit: u.map(|u| u.cost_per_unit),
            extracted_cost: u.and_then(|u| u.extracted_cost),
            units: u.and_then(|u| u.units),
            billed_units: u.and_then(|u| u.billed_units),
            input_tokens: u.map(|u| u.input_tokens).unwrap_or(0),
            output_tokens: u.map(|u| u.output_tokens).unwrap_or(0),
            total_tokens: u.map(|u| u.total_tokens).unwrap_or(0),
            virtual_key_id: ctx.virtual_key_id.clone(),
            virtual_key_name: ctx.virtual_key_name.clone(),
            team_id: ctx.team_id.clone(),
            customer_id: ctx.customer_id.clone(),
            project_id: ctx
                .values
                .get("project_id")
                .and_then(Value::as_str)
                .map(String::from),
            session_id: gh("x-ogr-session-id"),
            parent_request_id: gh("x-ogr-parent-request-id"),
            agent_correlation_id: gh("x-ogr-agent-correlation-id"),
            user_agent: meta.user_agent.clone(),
            client_ip: meta.client_ip.clone(),
            request_id: ctx.request_id.clone(),
            request_headers: (!req.route_headers.is_empty()).then(|| req.route_headers.clone()),
            request_body: text(&req.body),
            response_body: resp.and_then(|r| text(&r.body)),
            content_hidden: !content,
            error_details: err.and_then(|e| serde_json::to_value(e).ok()),
            budget_ids: ctx.budget_ids.clone(),
            rate_limit_ids: ctx.rate_limit_ids.clone(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
struct CallMeta {
    user_agent: Option<String>,
    client_ip: Option<String>,
}

struct StreamJob {
    ep: Arc<Endpoint>,
    resp: reqwest::Response,
    status: u16,
    headers: Vec<(String, String)>,
    usage: ResolvedUsage,
    billing: bool,
    request_units: UsageFields,
    upstream_start: Instant,
    plugins: Vec<Arc<dyn RelayPlugin>>,
    ctx: RelayContext,
    req: RelayRequest,
    meta: CallMeta,
    request_id: String,
}

/// End of the first complete SSE event (after its blank line).
fn find_event_end(buf: &[u8]) -> Option<usize> {
    let a = buf.windows(2).position(|w| w == b"\n\n").map(|p| p + 2);
    let b = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

async fn read_limited(resp: reqwest::Response, limit: usize) -> Result<Bytes, String> {
    let mut out = Vec::new();
    let mut s = resp.bytes_stream();
    while let Some(c) = s.next().await {
        let c = c.map_err(|e| format!("reading relay upstream reply: {}", e.without_url()))?;
        if out.len() + c.len() > limit {
            return Err(format!(
                "relay upstream reply is larger than {} MB; make the route stream",
                limit / (1024 * 1024)
            ));
        }
        out.extend_from_slice(&c);
    }
    Ok(Bytes::from(out))
}
