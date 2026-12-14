//! Webhook endpoints and signed delivery (Bifrost `framework/webhooks`), and
//! the async inference job store (Bifrost `framework/logstore/asyncjob.go`).
//!
//! Tables (all in the config database):
//! - `webhook_endpoints`: endpoints, as JSON documents (secret and header values raw).
//! - `webhook_jobs`: the delivery queue, one row per notification owed.
//! - `webhook_deliveries`: attempt history (retention: `client.webhook_config.delivery_history_retention_days`, default 30).
//! - `async_jobs`: see [`jobs`].
//!
//! Delivery is at-least-once: each attempt for one notification reuses the
//! same `webhook-id`; retryable failures (no response, 408, 429, 5xx) back off
//! exponentially up to `max_retries`, then the delivery is `exhausted`.

pub mod endpoints;
pub mod jobs;
pub mod signer;
pub mod ssrf;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ogr_framework::configstore::secret;
use ogr_framework::db::{SqlitePool, sqlx};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use tokio::sync::Notify;

pub use endpoints::{EVENT_COMPLETED, EVENT_FAILED, EVENTS, Endpoint, EndpointRequest, Tuning};
pub use jobs::{AsyncJob, AsyncJobs, JobFilter};

use jobs::{now_str, ts};

pub const OUTCOME_DELIVERED: &str = "delivered";
pub const OUTCOME_RETRYABLE: &str = "retryable_failure";
pub const OUTCOME_PERMANENT: &str = "permanent_failure";
pub const OUTCOME_EXHAUSTED: &str = "exhausted";

const USER_AGENT: &str = "OpenGuardrails-Webhooks/1.0";
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
const SCAN_BATCH: i64 = 64;
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Errors the management API maps to status codes.
#[derive(Debug)]
pub enum WebhookError {
    NotFound,
    Conflict(String),
    Invalid(String),
    Internal(anyhow::Error),
}

impl std::fmt::Display for WebhookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "Webhook endpoint not found"),
            Self::Conflict(m) | Self::Invalid(m) => write!(f, "{m}"),
            Self::Internal(e) => write!(f, "{e}"),
        }
    }
}

impl<E: Into<anyhow::Error>> From<E> for WebhookError {
    fn from(e: E) -> Self {
        Self::Internal(e.into())
    }
}

pub type Result<T> = std::result::Result<T, WebhookError>;

/// One delivery attempt (Bifrost `logstore.WebhookDelivery`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Delivery {
    pub id: String,
    /// The delivery run (the `webhook-id` header), shared by every attempt.
    pub webhook_id: String,
    pub endpoint_id: String,
    pub async_job_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub request_id: String,
    pub event: String,
    pub attempt_no: i64,
    pub outcome: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub status_code: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

type DeliveryRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
    i64,
    String,
    String,
    Option<String>,
);

const DELIVERY_COLS: &str = "id, webhook_id, endpoint_id, async_job_id, request_id, event, \
    attempt_no, outcome, status_code, error, created_at, expires_at";

fn delivery_from_row(r: DeliveryRow) -> Delivery {
    Delivery {
        id: r.0,
        webhook_id: r.1,
        endpoint_id: r.2,
        async_job_id: r.3,
        request_id: r.4,
        event: r.5,
        attempt_no: r.6,
        outcome: r.7,
        status_code: r.8,
        error: r.9,
        created_at: r.10,
        expires_at: r.11,
    }
}

/// Filters of `GET /api/webhooks/deliveries` (all optional).
#[derive(Debug, Default, Clone)]
pub struct DeliveryFilter {
    pub endpoint_ids: Vec<String>,
    pub events: Vec<String>,
    pub outcomes: Vec<String>,
    /// `2xx`, `4xx`, `5xx`, `none`.
    pub status_class: Vec<String>,
    pub request_id: Option<String>,
    pub delivery_id: Option<String>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
}

/// Filters of `GET /api/webhooks`.
#[derive(Debug, Default, Clone)]
pub struct EndpointFilter {
    pub search: Option<String>,
    pub events: Vec<String>,
    pub disabled: Option<bool>,
    pub limit: i64,
    pub offset: i64,
}

/// Result of a test delivery.
#[derive(Debug, Clone, PartialEq)]
pub struct AttemptResult {
    pub status_code: u16,
    pub error: String,
}

/// Webhook endpoints, delivery history and the delivery worker.
pub struct WebhookService {
    db: SqlitePool,
    notify: Notify,
    /// Queue rows being attempted right now (single node: no lease needed).
    inflight: Mutex<HashSet<String>>,
    per_endpoint: Mutex<HashMap<String, usize>>,
    retention_days: Mutex<i64>,
    /// Prefix for `result_url` (the gateway base path).
    result_url_prefix: Mutex<String>,
}

impl WebhookService {
    pub fn new(db: SqlitePool) -> Arc<Self> {
        Arc::new(Self {
            db,
            notify: Notify::new(),
            inflight: Mutex::new(HashSet::new()),
            per_endpoint: Mutex::new(HashMap::new()),
            retention_days: Mutex::new(30),
            result_url_prefix: Mutex::new(String::new()),
        })
    }

    pub async fn ensure_schema(&self) -> anyhow::Result<()> {
        for stmt in [
            "CREATE TABLE IF NOT EXISTS webhook_endpoints (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                data TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS webhook_jobs (
                id TEXT PRIMARY KEY,
                endpoint_id TEXT NOT NULL,
                async_job_id TEXT NOT NULL,
                event TEXT NOT NULL,
                attempt_count INTEGER NOT NULL DEFAULT 0,
                next_attempt_at TEXT NOT NULL,
                created_at TEXT NOT NULL
            )",
            "CREATE INDEX IF NOT EXISTS idx_webhook_jobs_next ON webhook_jobs(next_attempt_at)",
            "CREATE TABLE IF NOT EXISTS webhook_deliveries (
                id TEXT PRIMARY KEY,
                webhook_id TEXT NOT NULL,
                endpoint_id TEXT NOT NULL,
                async_job_id TEXT NOT NULL,
                request_id TEXT NOT NULL DEFAULT '',
                event TEXT NOT NULL,
                attempt_no INTEGER NOT NULL DEFAULT 0,
                outcome TEXT NOT NULL,
                status_code INTEGER NOT NULL DEFAULT 0,
                error TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                expires_at TEXT
            )",
            "CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_webhook ON webhook_deliveries(webhook_id)",
            "CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_endpoint ON webhook_deliveries(endpoint_id, created_at)",
        ] {
            sqlx::query(stmt).execute(&self.db).await?;
        }
        jobs::ensure_schema(&self.db).await?;
        Ok(())
    }

    /// Create tables, reconcile `webhooks` from `config.json`, read
    /// `client.webhook_config`, start the delivery worker and history cleaner.
    pub async fn bootstrap(self: &Arc<Self>, config: Option<&Value>) -> anyhow::Result<()> {
        self.ensure_schema().await?;
        if let Some(days) = config
            .and_then(|c| c.pointer("/client/webhook_config/delivery_history_retention_days"))
            .and_then(Value::as_i64)
            .filter(|d| *d > 0)
        {
            *self.retention_days.lock().unwrap() = days;
        }
        if let Some(list) = config
            .and_then(|c| c.get("webhooks"))
            .and_then(Value::as_array)
        {
            self.reconcile_config(list).await;
        }
        self.start();
        Ok(())
    }

    /// Set the prefix `result_url`s are built with (the gateway base path).
    pub fn set_result_url_prefix(&self, prefix: &str) {
        *self.result_url_prefix.lock().unwrap() = prefix.trim_end_matches('/').to_string();
    }

    /// Start the worker loop and the hourly history cleaner.
    pub fn start(self: &Arc<Self>) {
        let me: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(s) = me.upgrade() else { break };
                s.dispatch_once().await;
                let notified = s.notify.notified();
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
            }
        });
        let me: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tick.tick().await;
                let Some(s) = me.upgrade() else { break };
                if let Err(e) = sqlx::query(
                    "DELETE FROM webhook_deliveries WHERE expires_at IS NOT NULL AND expires_at < ?",
                )
                .bind(now_str())
                .execute(&s.db)
                .await
                {
                    tracing::warn!(error = %e, "webhook delivery history cleanup failed");
                }
            }
        });
    }

    /// Wake the worker (after enqueueing).
    pub fn wake(&self) {
        self.notify.notify_one();
    }

    // ------------------------------------------------------------ endpoints

    async fn reconcile_config(&self, list: &[Value]) {
        for item in list {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let req: EndpointRequest = match serde_json::from_value(item.clone()) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(webhook = name, error = %e, "skipping invalid webhook in config.json");
                    continue;
                }
            };
            if let Err(e) = self.upsert_from_config(&req).await {
                tracing::warn!(webhook = name, error = %e, "skipping invalid webhook in config.json");
            }
        }
    }

    async fn upsert_from_config(&self, req: &EndpointRequest) -> Result<()> {
        let existing = self.get_by_name(req.name.trim()).await?;
        let mut ep = existing.clone().unwrap_or_else(|| Endpoint {
            id: uuid::Uuid::new_v4().to_string(),
            created_at: now_str(),
            ..Default::default()
        });
        req.apply(&mut ep, existing.as_ref());
        if let Some(s) = req
            .secret
            .as_ref()
            .map(secret::to_raw)
            .filter(|s| !s.is_empty())
        {
            signer::validate_secret(&secret::resolve(&s)).map_err(WebhookError::Invalid)?;
            ep.secret = s;
        } else if ep.secret.is_empty() {
            ep.secret = signer::generate_secret();
        }
        ep.validate().map_err(WebhookError::Invalid)?;
        ssrf::validate_url(&ep.url, ep.allow_private_network)
            .await
            .map_err(WebhookError::Invalid)?;
        if existing.as_ref() == Some(&ep) {
            return Ok(());
        }
        ep.updated_at = now_str();
        self.save(&ep, existing.is_none()).await
    }

    async fn save(&self, ep: &Endpoint, insert: bool) -> Result<()> {
        let data = serde_json::to_string(ep)?;
        let r = if insert {
            sqlx::query(
                "INSERT INTO webhook_endpoints (id, name, data, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&ep.id)
            .bind(&ep.name)
            .bind(&data)
            .bind(&ep.created_at)
            .bind(&ep.updated_at)
            .execute(&self.db)
            .await
        } else {
            sqlx::query(
                "UPDATE webhook_endpoints SET name = ?, data = ?, updated_at = ? WHERE id = ?",
            )
            .bind(&ep.name)
            .bind(&data)
            .bind(&ep.updated_at)
            .bind(&ep.id)
            .execute(&self.db)
            .await
        };
        match r {
            Ok(r) if !insert && r.rows_affected() == 0 => Err(WebhookError::NotFound),
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.message().contains("UNIQUE") => Err(
                WebhookError::Conflict("A webhook endpoint with this name already exists".into()),
            ),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn get(&self, id: &str) -> Result<Option<Endpoint>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT data FROM webhook_endpoints WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
        Ok(match row {
            Some((d,)) => Some(serde_json::from_str(&d)?),
            None => None,
        })
    }

    pub async fn get_by_name(&self, name: &str) -> Result<Option<Endpoint>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT data FROM webhook_endpoints WHERE name = ?")
                .bind(name)
                .fetch_optional(&self.db)
                .await?;
        Ok(match row {
            Some((d,)) => Some(serde_json::from_str(&d)?),
            None => None,
        })
    }

    async fn all(&self) -> Result<Vec<Endpoint>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT data FROM webhook_endpoints ORDER BY created_at DESC, id")
                .fetch_all(&self.db)
                .await?;
        rows.into_iter()
            .map(|(d,)| serde_json::from_str(&d).map_err(Into::into))
            .collect()
    }

    /// Filtered page and total count (search: name or URL, case-insensitive;
    /// events: subscribed to any).
    pub async fn list(&self, f: &EndpointFilter) -> Result<(Vec<Endpoint>, i64)> {
        let search = f.search.as_deref().map(str::to_lowercase);
        let all: Vec<Endpoint> = self
            .all()
            .await?
            .into_iter()
            .filter(|e| {
                search.as_deref().is_none_or(|s| {
                    e.name.to_lowercase().contains(s) || e.url.to_lowercase().contains(s)
                })
            })
            .filter(|e| f.events.is_empty() || f.events.iter().any(|ev| e.subscribes_to(ev)))
            .filter(|e| f.disabled.is_none_or(|d| e.disabled == d))
            .collect();
        let total = all.len() as i64;
        let page = all
            .into_iter()
            .skip(f.offset.max(0) as usize)
            .take(f.limit.max(0) as usize)
            .collect();
        Ok((page, total))
    }

    /// Create from an API request; the secret is generated and returned once.
    pub async fn create(&self, req: &EndpointRequest) -> Result<(Endpoint, String)> {
        let now = now_str();
        let mut ep = Endpoint {
            id: uuid::Uuid::new_v4().to_string(),
            created_at: now.clone(),
            updated_at: now,
            secret: signer::generate_secret(),
            ..Default::default()
        };
        req.apply(&mut ep, None);
        self.check(&ep).await?;
        self.save(&ep, true).await?;
        let s = ep.secret.clone();
        Ok((ep, s))
    }

    /// Full replace of the caller-editable state (secret and counters kept).
    pub async fn update(&self, id: &str, req: &EndpointRequest) -> Result<Endpoint> {
        let stored = self.get(id).await?.ok_or(WebhookError::NotFound)?;
        let mut ep = stored.clone();
        req.apply(&mut ep, Some(&stored));
        self.check(&ep).await?;
        ep.updated_at = now_str();
        self.save(&ep, false).await?;
        Ok(ep)
    }

    /// Validation shared by create and update (fields + address policy).
    pub async fn check(&self, ep: &Endpoint) -> Result<()> {
        ep.validate().map_err(WebhookError::Invalid)?;
        ssrf::validate_url(&ep.url, ep.allow_private_network)
            .await
            .map_err(WebhookError::Invalid)?;
        Ok(())
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let r = sqlx::query("DELETE FROM webhook_endpoints WHERE id = ?")
            .bind(id)
            .execute(&self.db)
            .await?;
        if r.rows_affected() == 0 {
            return Err(WebhookError::NotFound);
        }
        sqlx::query("DELETE FROM webhook_jobs WHERE endpoint_id = ?")
            .bind(id)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Replace the signing secret; returns the endpoint and the new secret.
    pub async fn rotate_secret(&self, id: &str) -> Result<(Endpoint, String)> {
        let mut ep = self.get(id).await?.ok_or(WebhookError::NotFound)?;
        ep.secret = signer::generate_secret();
        ep.updated_at = now_str();
        self.save(&ep, false).await?;
        let s = ep.secret.clone();
        Ok((ep, s))
    }

    async fn record_result(&self, endpoint_id: &str, success: bool) {
        let Ok(Some(mut ep)) = self.get(endpoint_id).await else {
            return;
        };
        if success {
            ep.consecutive_failures = 0;
            ep.last_success_at = Some(now_str());
        } else {
            ep.consecutive_failures += 1;
            ep.last_failure_at = Some(now_str());
        }
        if let Err(e) = self.save(&ep, false).await {
            tracing::warn!(endpoint = endpoint_id, error = %e, "recording webhook result failed");
        }
    }

    // ------------------------------------------------------------- queue

    /// Queue the notification a finished async job owes (if it named an
    /// endpoint that is still enabled and subscribed).
    pub async fn enqueue_job_event(&self, job: &AsyncJob) {
        let Some(endpoint_id) = &job.webhook_endpoint_id else {
            return;
        };
        let event = match job.status.as_str() {
            jobs::STATUS_COMPLETED => EVENT_COMPLETED,
            jobs::STATUS_FAILED => EVENT_FAILED,
            _ => return,
        };
        match self.get(endpoint_id).await {
            Ok(Some(ep)) if !ep.disabled && ep.subscribes_to(event) => {}
            _ => {
                tracing::debug!(job = %job.id, endpoint = %endpoint_id, "webhook skipped: endpoint gone, disabled or unsubscribed");
                return;
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        if let Err(e) = self.queue(&id, endpoint_id, &job.id, event).await {
            tracing::warn!(job = %job.id, error = %e, "dropping webhook notification: enqueue failed");
            return;
        }
        self.wake();
    }

    async fn queue(&self, id: &str, endpoint_id: &str, job_id: &str, event: &str) -> Result<()> {
        let now = now_str();
        let r = sqlx::query(
            "INSERT INTO webhook_jobs (id, endpoint_id, async_job_id, event, attempt_count, next_attempt_at, created_at) \
             VALUES (?, ?, ?, ?, 0, ?, ?)",
        )
        .bind(id)
        .bind(endpoint_id)
        .bind(job_id)
        .bind(event)
        .bind(&now)
        .bind(&now)
        .execute(&self.db)
        .await;
        match r {
            Ok(_) => Ok(()),
            Err(sqlx::Error::Database(e)) if e.message().contains("UNIQUE") => Err(
                WebhookError::Conflict("This delivery is already in flight".into()),
            ),
            Err(e) => Err(e.into()),
        }
    }

    /// Re-queue a past delivery under its original `webhook-id`.
    pub async fn redeliver(&self, delivery: &Delivery) -> Result<()> {
        self.queue(
            &delivery.webhook_id,
            &delivery.endpoint_id,
            &delivery.async_job_id,
            &delivery.event,
        )
        .await?;
        self.wake();
        Ok(())
    }

    async fn dispatch_once(self: &Arc<Self>) {
        let due: Vec<(String, String, String, String, i64)> = match sqlx::query_as(
            "SELECT id, endpoint_id, async_job_id, event, attempt_count FROM webhook_jobs \
             WHERE next_attempt_at <= ? ORDER BY next_attempt_at LIMIT ?",
        )
        .bind(now_str())
        .bind(SCAN_BATCH)
        .fetch_all(&self.db)
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "listing due webhook jobs failed");
                return;
            }
        };
        for (id, endpoint_id, job_id, event, attempts) in due {
            let ep = self.get(&endpoint_id).await.ok().flatten();
            let tuning = Tuning::for_endpoint(ep.as_ref());
            {
                let mut inflight = self.inflight.lock().unwrap();
                let mut per = self.per_endpoint.lock().unwrap();
                let n = per.entry(endpoint_id.clone()).or_default();
                if inflight.contains(&id) || *n >= tuning.max_concurrent_deliveries {
                    continue;
                }
                inflight.insert(id.clone());
                *n += 1;
            }
            let me = self.clone();
            tokio::spawn(async move {
                me.attempt(&id, &endpoint_id, &job_id, &event, attempts, ep, tuning)
                    .await;
                me.inflight.lock().unwrap().remove(&id);
                let mut per = me.per_endpoint.lock().unwrap();
                if let Some(n) = per.get_mut(&endpoint_id) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        per.remove(&endpoint_id);
                    }
                }
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn attempt(
        &self,
        queue_id: &str,
        endpoint_id: &str,
        job_id: &str,
        event: &str,
        attempts: i64,
        ep: Option<Endpoint>,
        tuning: Tuning,
    ) {
        let now = Utc::now();
        let attempt_no = attempts + 1;
        let job = jobs::find_live(&self.db, job_id).await.ok().flatten();
        let request_id = job
            .as_ref()
            .map(|j| j.request_id.clone())
            .unwrap_or_default();
        let Some(ep) = ep.filter(|e| !e.disabled) else {
            self.finalize(
                queue_id,
                endpoint_id,
                job_id,
                event,
                attempt_no,
                &request_id,
                AttemptResult {
                    status_code: 0,
                    error: "webhook endpoint deleted or disabled".into(),
                },
                OUTCOME_PERMANENT,
                &tuning,
                false,
            )
            .await;
            return;
        };
        let body = match &job {
            Some(j) => self.render_payload(
                j,
                event,
                ep.include_response,
                tuning.max_response_payload_bytes,
                now,
            ),
            None => expired_payload(job_id, event, now),
        };
        let result = match tokio::time::timeout(
            tuning.attempt_timeout,
            deliver(&ep, event, queue_id, body.as_bytes(), now.timestamp()),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => AttemptResult {
                status_code: 0,
                error: "delivery attempt timed out".into(),
            },
        };
        let mut outcome = classify(result.status_code);
        if outcome == OUTCOME_RETRYABLE && attempt_no > tuning.max_retries {
            outcome = OUTCOME_EXHAUSTED;
        }
        self.finalize(
            queue_id,
            endpoint_id,
            job_id,
            event,
            attempt_no,
            &request_id,
            result,
            outcome,
            &tuning,
            true,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize(
        &self,
        queue_id: &str,
        endpoint_id: &str,
        job_id: &str,
        event: &str,
        attempt_no: i64,
        request_id: &str,
        result: AttemptResult,
        outcome: &str,
        tuning: &Tuning,
        touch_counters: bool,
    ) {
        let now = Utc::now();
        let days = *self.retention_days.lock().unwrap();
        let d = Delivery {
            id: uuid::Uuid::new_v4().to_string(),
            webhook_id: queue_id.into(),
            endpoint_id: endpoint_id.into(),
            async_job_id: job_id.into(),
            request_id: request_id.into(),
            event: event.into(),
            attempt_no,
            outcome: outcome.into(),
            status_code: result.status_code as i64,
            error: result.error,
            created_at: ts(now),
            expires_at: Some(ts(now + chrono::Duration::days(days))),
        };
        if let Err(e) = self.insert_delivery(&d).await {
            tracing::warn!(error = %e, "recording webhook delivery failed");
        }
        let r = if outcome == OUTCOME_RETRYABLE {
            let jitter = (uuid::Uuid::new_v4().as_u128() % 1000) as f64 / 1000.0;
            let next = now
                + chrono::Duration::from_std(tuning.backoff(attempt_no, jitter))
                    .unwrap_or_default();
            sqlx::query(
                "UPDATE webhook_jobs SET attempt_count = ?, next_attempt_at = ? WHERE id = ?",
            )
            .bind(attempt_no)
            .bind(ts(next))
            .bind(queue_id)
            .execute(&self.db)
            .await
        } else {
            sqlx::query("DELETE FROM webhook_jobs WHERE id = ?")
                .bind(queue_id)
                .execute(&self.db)
                .await
        };
        if let Err(e) = r {
            tracing::warn!(error = %e, "updating webhook queue failed");
        }
        if touch_counters {
            self.record_result(endpoint_id, outcome == OUTCOME_DELIVERED)
                .await;
        }
    }

    async fn insert_delivery(&self, d: &Delivery) -> Result<()> {
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO webhook_deliveries ({DELIVERY_COLS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )))
        .bind(&d.id)
        .bind(&d.webhook_id)
        .bind(&d.endpoint_id)
        .bind(&d.async_job_id)
        .bind(&d.request_id)
        .bind(&d.event)
        .bind(d.attempt_no)
        .bind(&d.outcome)
        .bind(d.status_code)
        .bind(&d.error)
        .bind(&d.created_at)
        .bind(&d.expires_at)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Send one test delivery now (not queued, not recorded).
    pub async fn deliver_test(&self, ep: &Endpoint, event: &str) -> AttemptResult {
        let now = Utc::now();
        let sample = AsyncJob {
            id: format!("test-{}", uuid::Uuid::new_v4()),
            status: if event == EVENT_FAILED {
                jobs::STATUS_FAILED
            } else {
                jobs::STATUS_COMPLETED
            }
            .into(),
            request_type: "chat_completion".into(),
            status_code: if event == EVENT_FAILED { 500 } else { 200 },
            created_at: ts(now),
            completed_at: Some(ts(now)),
            ..Default::default()
        };
        let tuning = Tuning::for_endpoint(Some(ep));
        let body = self.render_payload(
            &sample,
            event,
            false,
            tuning.max_response_payload_bytes,
            now,
        );
        let id = uuid::Uuid::new_v4().to_string();
        match tokio::time::timeout(
            tuning.attempt_timeout,
            deliver(ep, event, &id, body.as_bytes(), now.timestamp()),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => AttemptResult {
                status_code: 0,
                error: "delivery attempt timed out".into(),
            },
        }
    }

    /// Payload for a job (Bifrost `renderPayload`).
    pub fn render_payload(
        &self,
        job: &AsyncJob,
        event: &str,
        include_response: bool,
        max_bytes: usize,
        now: DateTime<Utc>,
    ) -> String {
        let mut data = serde_json::Map::new();
        data.insert("job_id".into(), json!(job.id));
        if !job.request_type.is_empty() {
            data.insert("request_type".into(), json!(job.request_type));
        }
        data.insert("status".into(), json!(job.status));
        if job.status_code != 0 {
            data.insert("status_code".into(), json!(job.status_code));
        }
        data.insert("created_at".into(), json!(job.created_at));
        if let Some(c) = &job.completed_at {
            data.insert("completed_at".into(), json!(c));
        }
        if let Some(base) = async_result_path(&job.request_type) {
            let prefix = self.result_url_prefix.lock().unwrap().clone();
            data.insert(
                "result_url".into(),
                json!(format!("{prefix}{base}/{}", job.id)),
            );
        }
        if let Some(e) = &job.expires_at {
            data.insert("result_expires_at".into(), json!(e));
        }
        for (raw, key, omitted) in [
            (&job.response, "response", "response_omitted"),
            (&job.error, "error", "error_omitted"),
        ] {
            if include_response && !raw.is_empty() {
                match serde_json::from_str::<Value>(raw) {
                    Ok(v) if raw.len() <= max_bytes => {
                        data.insert(key.into(), v);
                    }
                    _ => {
                        data.insert(omitted.into(), json!(true));
                    }
                }
            }
        }
        json!({"event": event, "created_at": ts(now), "data": data}).to_string()
    }

    // ------------------------------------------------------------ history

    pub async fn find_delivery(&self, id: &str) -> Result<Option<Delivery>> {
        let row: Option<DeliveryRow> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {DELIVERY_COLS} FROM webhook_deliveries WHERE id = ?"
        )))
        .bind(id)
        .fetch_optional(&self.db)
        .await?;
        Ok(row.map(delivery_from_row))
    }

    /// Search delivery history, grouped by delivery run (Bifrost
    /// `SearchWebhookDeliveries`): `limit`/`offset` page over runs, most
    /// recently active first, and every attempt of each run on the page is
    /// returned. `total` counts runs.
    pub async fn search_deliveries(
        &self,
        f: &DeliveryFilter,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Delivery>, i64)> {
        let mut w: Vec<String> = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        fn any_of(col: &str, vals: &[String], w: &mut Vec<String>, binds: &mut Vec<String>) {
            if !vals.is_empty() {
                w.push(format!("{col} IN ({})", vec!["?"; vals.len()].join(",")));
                binds.extend(vals.iter().cloned());
            }
        }
        any_of("endpoint_id", &f.endpoint_ids, &mut w, &mut binds);
        any_of("event", &f.events, &mut w, &mut binds);
        any_of("outcome", &f.outcomes, &mut w, &mut binds);
        if let Some(r) = &f.request_id {
            any_of("request_id", std::slice::from_ref(r), &mut w, &mut binds);
        }
        if let Some(d) = &f.delivery_id {
            any_of("webhook_id", std::slice::from_ref(d), &mut w, &mut binds);
        }
        if let Some(t) = f.start_time {
            w.push("created_at >= ?".into());
            binds.push(ts(t));
        }
        if let Some(t) = f.end_time {
            w.push("created_at <= ?".into());
            binds.push(ts(t));
        }
        if !f.status_class.is_empty() {
            let parts: Vec<&str> = f
                .status_class
                .iter()
                .map(|c| match c.as_str() {
                    "2xx" => "(status_code >= 200 AND status_code < 300)",
                    "4xx" => "(status_code >= 400 AND status_code < 500)",
                    "5xx" => "(status_code >= 500 AND status_code < 600)",
                    _ => "(status_code = 0)",
                })
                .collect();
            w.push(format!("({})", parts.join(" OR ")));
        }
        let where_sql = if w.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", w.join(" AND "))
        };
        let count_sql =
            format!("SELECT COUNT(DISTINCT webhook_id) FROM webhook_deliveries {where_sql}");
        let mut q = sqlx::query_as::<_, (i64,)>(AssertSqlSafe(count_sql.as_str()));
        for b in &binds {
            q = q.bind(b);
        }
        let (total,) = q.fetch_one(&self.db).await?;
        let page_sql = format!(
            "SELECT webhook_id FROM webhook_deliveries {where_sql} GROUP BY webhook_id \
             ORDER BY MAX(created_at) DESC, webhook_id DESC LIMIT ? OFFSET ?"
        );
        let mut q = sqlx::query_as::<_, (String,)>(AssertSqlSafe(page_sql.as_str()));
        for b in &binds {
            q = q.bind(b);
        }
        let ids: Vec<String> = q
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.db)
            .await?
            .into_iter()
            .map(|(i,)| i)
            .collect();
        if ids.is_empty() {
            return Ok((vec![], total));
        }
        let sql = format!(
            "SELECT {DELIVERY_COLS} FROM webhook_deliveries WHERE webhook_id IN ({}) ORDER BY created_at DESC, id DESC",
            vec!["?"; ids.len()].join(",")
        );
        let mut q = sqlx::query_as::<_, DeliveryRow>(AssertSqlSafe(sql.as_str()));
        for i in &ids {
            q = q.bind(i);
        }
        let rows = q.fetch_all(&self.db).await?;
        Ok((rows.into_iter().map(delivery_from_row).collect(), total))
    }
}

/// Relative poll path for a request type (Bifrost `AsyncResultPath`).
pub fn async_result_path(request_type: &str) -> Option<&'static str> {
    Some(match request_type {
        "text_completion" => "/v1/async/completions",
        "chat_completion" => "/v1/async/chat/completions",
        "responses" => "/v1/async/responses",
        "embedding" => "/v1/async/embeddings",
        _ => return None,
    })
}

fn expired_payload(job_id: &str, event: &str, now: DateTime<Utc>) -> String {
    let status = if event == EVENT_FAILED {
        jobs::STATUS_FAILED
    } else {
        jobs::STATUS_COMPLETED
    };
    json!({"event": event, "created_at": ts(now),
           "data": {"job_id": job_id, "status": status, "result_expired": true}})
    .to_string()
}

/// Outcome of one attempt (Bifrost `classify`).
pub fn classify(status: u16) -> &'static str {
    match status {
        200..=299 => OUTCOME_DELIVERED,
        0 | 408 | 429 | 500.. => OUTCOME_RETRYABLE,
        _ => OUTCOME_PERMANENT,
    }
}

/// POST one signed delivery. The receiver's address is resolved and checked
/// against the endpoint's network policy, then pinned for the connection;
/// redirects are not followed.
pub async fn deliver(
    ep: &Endpoint,
    event: &str,
    webhook_id: &str,
    body: &[u8],
    timestamp: i64,
) -> AttemptResult {
    let fail = |e: String| AttemptResult {
        status_code: 0,
        error: e,
    };
    let Ok(u) = url::Url::parse(&ep.url) else {
        return fail("invalid webhook URL scheme".into());
    };
    match u.scheme() {
        "https" => {}
        "http" if ep.allow_private_network => {}
        "http" => return fail("https is required unless allow_private_network is set".into()),
        _ => return fail("invalid webhook URL scheme".into()),
    }
    let signature = match signer::sign(&secret::resolve(&ep.secret), webhook_id, timestamp, body) {
        Ok(s) => s,
        Err(e) => return fail(format!("cannot sign delivery: {e}")),
    };
    let host = u.host_str().unwrap_or_default().to_string();
    let port = u.port_or_known_default().unwrap_or(443);
    let addrs = match ssrf::resolve_checked(&host, port, ep.allow_private_network).await {
        Ok(a) => a,
        Err(e) => return fail(e),
    };
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if host.parse::<std::net::IpAddr>().is_err() {
        builder = builder.resolve_to_addrs(&host, &addrs);
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(e) => return fail(e.to_string()),
    };
    let mut req = client.post(u.as_str());
    for (name, raw) in &ep.headers {
        if !endpoints::is_protected_header(name) {
            req = req.header(name, secret::resolve(raw));
        }
    }
    let resp = req
        .header("content-type", "application/json")
        .header("user-agent", USER_AGENT)
        .header("webhook-id", webhook_id)
        .header("webhook-timestamp", timestamp.to_string())
        .header("webhook-signature", signature)
        .header("x-ogr-event", event)
        .body(body.to_vec())
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return fail(e.to_string()),
    };
    let status = resp.status().as_u16();
    let text = resp.bytes().await.unwrap_or_default();
    if (200..300).contains(&status) {
        return AttemptResult {
            status_code: status,
            error: String::new(),
        };
    }
    let snippet = String::from_utf8_lossy(&text[..text.len().min(MAX_ERROR_BODY_BYTES)]);
    AttemptResult {
        status_code: status,
        error: format!("receiver responded {status}: {snippet}"),
    }
}

#[cfg(test)]
mod tests;
