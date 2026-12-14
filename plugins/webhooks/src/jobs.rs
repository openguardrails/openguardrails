//! Async inference job store (Bifrost `framework/logstore/asyncjob.go`).
//!
//! One row per submitted job in `async_jobs`. The TTL starts when the job
//! reaches a terminal state; reads ignore rows whose `expires_at` has passed,
//! and a cleaner deletes them every minute.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use ogr_framework::db::{SqlitePool, sqlx};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sqlx::AssertSqlSafe;

pub const DEFAULT_RESULT_TTL: i64 = 3600;

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_PROCESSING: &str = "processing";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_FAILED: &str = "failed";

pub(crate) fn now_str() -> String {
    ts(Utc::now())
}

pub(crate) fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// One async job (Bifrost `logstore.AsyncJob`).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct AsyncJob {
    pub id: String,
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub request_id: String,
    /// `chat_completion`, `text_completion`, `responses`, `embedding`.
    pub request_type: String,
    /// Raw JSON of the result (completed jobs).
    #[serde(skip)]
    pub response: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub status_code: i64,
    /// Raw JSON of the error body (failed jobs).
    #[serde(skip)]
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_key_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_endpoint_id: Option<String>,
    #[serde(skip)]
    pub result_ttl: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

impl AsyncJob {
    pub fn is_terminal(&self) -> bool {
        self.status == STATUS_COMPLETED || self.status == STATUS_FAILED
    }

    /// The public envelope (Bifrost `AsyncJobResponse`): `id`, `status`,
    /// `created_at`, plus `completed_at`, `expires_at`, `status_code`,
    /// `result` / `error` once terminal.
    pub fn to_response(&self) -> Value {
        let mut o = Map::new();
        o.insert("id".into(), json!(self.id));
        if !self.request_id.is_empty() {
            o.insert("request_id".into(), json!(self.request_id));
        }
        o.insert("status".into(), json!(self.status));
        if let Some(e) = &self.expires_at {
            o.insert("expires_at".into(), json!(e));
        }
        o.insert("created_at".into(), json!(self.created_at));
        if let Some(c) = &self.completed_at {
            o.insert("completed_at".into(), json!(c));
        }
        if self.status_code != 0 {
            o.insert("status_code".into(), json!(self.status_code));
        }
        if !self.response.is_empty()
            && let Ok(v) = serde_json::from_str::<Value>(&self.response)
        {
            o.insert("result".into(), v);
        }
        if !self.error.is_empty()
            && let Ok(v) = serde_json::from_str::<Value>(&self.error)
        {
            o.insert("error".into(), v);
        }
        Value::Object(o)
    }

    /// Management view (`/api/async-jobs`): the envelope plus routing metadata.
    pub fn to_admin(&self) -> Value {
        let mut v = self.to_response();
        v["request_type"] = json!(self.request_type);
        if let Some(id) = &self.virtual_key_id {
            v["virtual_key_id"] = json!(id);
        }
        if let Some(id) = &self.webhook_endpoint_id {
            v["webhook_endpoint_id"] = json!(id);
        }
        v["result_ttl"] = json!(self.result_ttl);
        v
    }
}

type Row = (
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
    String,
    Option<String>,
);

const COLS: &str = "id, status, request_id, request_type, response, status_code, error, \
    virtual_key_id, webhook_endpoint_id, result_ttl, expires_at, created_at, completed_at";

fn from_row(r: Row) -> AsyncJob {
    AsyncJob {
        id: r.0,
        status: r.1,
        request_id: r.2,
        request_type: r.3,
        response: r.4,
        status_code: r.5,
        error: r.6,
        virtual_key_id: r.7,
        webhook_endpoint_id: r.8,
        result_ttl: r.9,
        expires_at: r.10,
        created_at: r.11,
        completed_at: r.12,
    }
}

pub(crate) async fn ensure_schema(pool: &SqlitePool) -> sqlx::Result<()> {
    for stmt in [
        "CREATE TABLE IF NOT EXISTS async_jobs (
            id TEXT PRIMARY KEY,
            status TEXT NOT NULL,
            request_id TEXT NOT NULL DEFAULT '',
            request_type TEXT NOT NULL,
            response TEXT NOT NULL DEFAULT '',
            status_code INTEGER NOT NULL DEFAULT 0,
            error TEXT NOT NULL DEFAULT '',
            virtual_key_id TEXT,
            webhook_endpoint_id TEXT,
            result_ttl INTEGER NOT NULL DEFAULT 3600,
            expires_at TEXT,
            created_at TEXT NOT NULL,
            completed_at TEXT
        )",
        "CREATE INDEX IF NOT EXISTS idx_async_jobs_expires_at ON async_jobs(expires_at)",
        "CREATE INDEX IF NOT EXISTS idx_async_jobs_created_at ON async_jobs(created_at)",
    ] {
        sqlx::query(stmt).execute(pool).await?;
    }
    Ok(())
}

/// Find a job that has not expired (Bifrost `FindAsyncJobByID`).
pub(crate) async fn find_live(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<AsyncJob>> {
    let row: Option<Row> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {COLS} FROM async_jobs WHERE id = ? AND (expires_at IS NULL OR expires_at > ?)"
    )))
    .bind(id)
    .bind(now_str())
    .fetch_optional(pool)
    .await?;
    Ok(row.map(from_row))
}

/// Filters for the management listing.
#[derive(Debug, Default, Clone)]
pub struct JobFilter {
    pub status: Option<String>,
    pub request_type: Option<String>,
    pub virtual_key_id: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

/// Async inference jobs (submit / poll / TTL cleanup).
pub struct AsyncJobs {
    db: SqlitePool,
}

impl AsyncJobs {
    pub fn new(db: SqlitePool) -> Arc<Self> {
        Arc::new(Self { db })
    }

    /// Create the table, fail jobs a previous process left unfinished (their
    /// execution was in memory), and start the minute-by-minute cleaner.
    pub async fn bootstrap(self: &Arc<Self>) -> anyhow::Result<()> {
        ensure_schema(&self.db).await?;
        let failed = self.fail_unfinished().await?;
        if failed > 0 {
            tracing::warn!(
                failed,
                "async jobs left pending/processing by a previous run were marked failed"
            );
        }
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tick.tick().await;
                let Some(me) = me.upgrade() else { break };
                match me.delete_expired().await {
                    Ok(n) if n > 0 => tracing::debug!(deleted = n, "expired async jobs cleaned"),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "async job cleanup failed"),
                }
            }
        });
        Ok(())
    }

    /// Ensure the table exists (tests that skip bootstrap).
    pub async fn ensure_schema(&self) -> anyhow::Result<()> {
        ensure_schema(&self.db).await?;
        Ok(())
    }

    async fn fail_unfinished(&self) -> sqlx::Result<u64> {
        let now = Utc::now();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id, result_ttl FROM async_jobs WHERE status IN ('pending', 'processing')",
        )
        .fetch_all(&self.db)
        .await?;
        let err = json!({"is_ogr_error": true, "status_code": 500,
            "error": {"message": "the gateway restarted before the job finished"}})
        .to_string();
        for (id, ttl) in &rows {
            let exp = ts(now + chrono::Duration::seconds(*ttl));
            sqlx::query(
                "UPDATE async_jobs SET status = 'failed', status_code = 500, error = ?, \
                 completed_at = ?, expires_at = ? WHERE id = ?",
            )
            .bind(&err)
            .bind(ts(now))
            .bind(exp)
            .bind(id)
            .execute(&self.db)
            .await?;
        }
        Ok(rows.len() as u64)
    }

    /// Insert a new pending job.
    pub async fn create(&self, job: &AsyncJob) -> anyhow::Result<()> {
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO async_jobs ({COLS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        )))
        .bind(&job.id)
        .bind(&job.status)
        .bind(&job.request_id)
        .bind(&job.request_type)
        .bind(&job.response)
        .bind(job.status_code)
        .bind(&job.error)
        .bind(&job.virtual_key_id)
        .bind(&job.webhook_endpoint_id)
        .bind(job.result_ttl)
        .bind(&job.expires_at)
        .bind(&job.created_at)
        .bind(&job.completed_at)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    pub async fn mark_processing(&self, id: &str) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE async_jobs SET status = 'processing' WHERE id = ? AND status = 'pending'",
        )
        .bind(id)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Record the terminal state; the TTL starts now. Returns the updated row.
    pub async fn finish(
        &self,
        id: &str,
        success: bool,
        status_code: i64,
        body: &str,
    ) -> anyhow::Result<Option<AsyncJob>> {
        let now = Utc::now();
        let ttl: Option<(i64,)> = sqlx::query_as("SELECT result_ttl FROM async_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.db)
            .await?;
        let Some((ttl,)) = ttl else { return Ok(None) };
        let ttl = if ttl > 0 { ttl } else { DEFAULT_RESULT_TTL };
        let (status, response, error) = if success {
            (STATUS_COMPLETED, body, "")
        } else {
            (STATUS_FAILED, "", body)
        };
        sqlx::query(
            "UPDATE async_jobs SET status = ?, status_code = ?, response = ?, error = ?, \
             completed_at = ?, expires_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(status_code)
        .bind(response)
        .bind(error)
        .bind(ts(now))
        .bind(ts(now + chrono::Duration::seconds(ttl)))
        .bind(id)
        .execute(&self.db)
        .await?;
        self.get(id).await
    }

    /// A job that has not expired.
    pub async fn get(&self, id: &str) -> anyhow::Result<Option<AsyncJob>> {
        Ok(find_live(&self.db, id).await?)
    }

    pub async fn delete(&self, id: &str) -> anyhow::Result<bool> {
        let r = sqlx::query("DELETE FROM async_jobs WHERE id = ?")
            .bind(id)
            .execute(&self.db)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Delete jobs whose result TTL has passed. Jobs still running are kept.
    pub async fn delete_expired(&self) -> anyhow::Result<u64> {
        let r =
            sqlx::query("DELETE FROM async_jobs WHERE expires_at IS NOT NULL AND expires_at <= ?")
                .bind(now_str())
                .execute(&self.db)
                .await?;
        Ok(r.rows_affected())
    }

    /// Newest-first page of live jobs and the total matching count.
    pub async fn list(&self, f: &JobFilter) -> anyhow::Result<(Vec<AsyncJob>, i64)> {
        let mut where_ = vec!["(expires_at IS NULL OR expires_at > ?)".to_string()];
        let mut binds = vec![now_str()];
        for (col, v) in [
            ("status", &f.status),
            ("request_type", &f.request_type),
            ("virtual_key_id", &f.virtual_key_id),
        ] {
            if let Some(v) = v {
                where_.push(format!("{col} = ?"));
                binds.push(v.clone());
            }
        }
        let w = where_.join(" AND ");
        let count_sql = format!("SELECT COUNT(*) FROM async_jobs WHERE {w}");
        let mut q = sqlx::query_as::<_, (i64,)>(AssertSqlSafe(count_sql.as_str()));
        for b in &binds {
            q = q.bind(b);
        }
        let (total,) = q.fetch_one(&self.db).await?;
        let sql = format!(
            "SELECT {COLS} FROM async_jobs WHERE {w} ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut q = sqlx::query_as::<_, Row>(AssertSqlSafe(sql.as_str()));
        for b in &binds {
            q = q.bind(b);
        }
        let rows = q.bind(f.limit).bind(f.offset).fetch_all(&self.db).await?;
        Ok((rows.into_iter().map(from_row).collect(), total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, ttl: i64) -> AsyncJob {
        AsyncJob {
            id: id.into(),
            status: STATUS_PENDING.into(),
            request_type: "chat_completion".into(),
            result_ttl: ttl,
            created_at: now_str(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn lifecycle_and_ttl() {
        let db = ogr_framework::db::open_memory().await.unwrap();
        let jobs = AsyncJobs::new(db);
        jobs.ensure_schema().await.unwrap();
        jobs.create(&job("a", 3600)).await.unwrap();
        let a = jobs.get("a").await.unwrap().unwrap();
        assert_eq!(a.to_response()["status"], "pending");
        assert!(a.to_response().get("expires_at").is_none());
        jobs.mark_processing("a").await.unwrap();
        let a = jobs
            .finish("a", true, 200, r#"{"id":"x"}"#)
            .await
            .unwrap()
            .unwrap();
        assert!(a.is_terminal());
        let r = a.to_response();
        assert_eq!(r["result"]["id"], "x");
        assert_eq!(r["status_code"], 200);
        let created = DateTime::parse_from_rfc3339(r["completed_at"].as_str().unwrap()).unwrap();
        let exp = DateTime::parse_from_rfc3339(r["expires_at"].as_str().unwrap()).unwrap();
        assert_eq!((exp - created).num_seconds(), 3600);

        // A job whose TTL already passed is invisible and cleaned.
        jobs.create(&job("b", 1)).await.unwrap();
        sqlx::query("UPDATE async_jobs SET status='failed', expires_at = '2000-01-01T00:00:00.000Z' WHERE id='b'")
            .execute(&jobs.db)
            .await
            .unwrap();
        assert!(jobs.get("b").await.unwrap().is_none());
        assert_eq!(jobs.delete_expired().await.unwrap(), 1);
        let (list, total) = jobs
            .list(&JobFilter {
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(list[0].id, "a");
    }

    #[tokio::test]
    async fn unfinished_jobs_fail_on_restart() {
        let db = ogr_framework::db::open_memory().await.unwrap();
        let jobs = AsyncJobs::new(db);
        jobs.ensure_schema().await.unwrap();
        jobs.create(&job("p", 60)).await.unwrap();
        assert_eq!(jobs.fail_unfinished().await.unwrap(), 1);
        let p = jobs.get("p").await.unwrap().unwrap();
        assert_eq!(p.status, STATUS_FAILED);
        assert_eq!(p.to_response()["error"]["status_code"], 500);
    }
}
