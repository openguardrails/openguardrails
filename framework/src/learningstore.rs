//! Router learning storage (design note `docs/design/vllm-sr-port.md`, P4): the outcomes
//! posted against request logs and the learned counts per (rule or router, route).
//!
//! Two tables in the config store's SQLite database, **not replicated**: request logs are
//! node-local, so an outcome lives on the node that served the request; counts travel
//! between nodes over the `routing_learning` cluster topic instead (each node persists the
//! merged counts it holds, so a restart loses nothing).
//!
//! - `routing_outcomes`: one row per log id (first write wins, so posting an outcome is
//!   idempotent per log id).
//! - `routing_learning`: one row per `(subject, route)`: successes, failures and when they
//!   last changed (the counts forget with a half-life when read).

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

pub type Result<T> = std::result::Result<T, sqlx::Error>;

/// One outcome of a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub log_id: String,
    /// `rule:<id>` or `router:<id>`.
    pub subject: String,
    /// The `provider/model` that served the request.
    pub route: String,
    /// 1 = success, 0 = failure, or a score in between.
    pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `api`, `user_feedback` or `turn_relation`.
    pub source: String,
    /// Whether the outcome moved the counts (the route is one of the subject's candidates
    /// and learning was on when the request was routed).
    pub counted: bool,
    /// Unix milliseconds.
    pub created_at: i64,
}

/// The learned counts of one `(subject, route)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArmRow {
    pub subject: String,
    pub route: String,
    pub successes: f64,
    pub failures: f64,
    pub updated_ms: i64,
}

/// Handle to the learning tables.
#[derive(Clone)]
pub struct LearningStore {
    pool: SqlitePool,
}

type OutcomeRow = (
    String,
    String,
    String,
    f64,
    Option<String>,
    String,
    i64,
    i64,
);

fn outcome_of(r: OutcomeRow) -> Outcome {
    Outcome {
        log_id: r.0,
        subject: r.1,
        route: r.2,
        value: r.3,
        reason: r.4,
        source: r.5,
        counted: r.6 != 0,
        created_at: r.7,
    }
}

const OUTCOME_COLUMNS: &str = "log_id, subject, route, value, reason, source, counted, created_at";

impl LearningStore {
    pub async fn new(pool: SqlitePool) -> Result<Self> {
        for stmt in [
            "CREATE TABLE IF NOT EXISTS routing_outcomes (
                log_id TEXT PRIMARY KEY,
                subject TEXT NOT NULL,
                route TEXT NOT NULL,
                value REAL NOT NULL,
                reason TEXT,
                source TEXT NOT NULL,
                counted INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            )",
            "CREATE INDEX IF NOT EXISTS idx_routing_outcomes_subject ON routing_outcomes(subject, created_at)",
            "CREATE TABLE IF NOT EXISTS routing_learning (
                subject TEXT NOT NULL,
                route TEXT NOT NULL,
                successes REAL NOT NULL,
                failures REAL NOT NULL,
                updated_ms INTEGER NOT NULL,
                PRIMARY KEY (subject, route)
            )",
        ] {
            sqlx::query(stmt).execute(&pool).await?;
        }
        Ok(Self { pool })
    }

    /// Store an outcome unless the log already has one. `Ok(None)`: stored;
    /// `Ok(Some(existing))`: the log's earlier outcome, nothing changed.
    pub async fn insert_outcome(&self, o: &Outcome) -> Result<Option<Outcome>> {
        let done = sqlx::query(
            "INSERT OR IGNORE INTO routing_outcomes
             (log_id, subject, route, value, reason, source, counted, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&o.log_id)
        .bind(&o.subject)
        .bind(&o.route)
        .bind(o.value)
        .bind(&o.reason)
        .bind(&o.source)
        .bind(o.counted as i64)
        .bind(o.created_at)
        .execute(&self.pool)
        .await?;
        if done.rows_affected() == 1 {
            return Ok(None);
        }
        self.outcome(&o.log_id).await
    }

    /// The outcome of a request log.
    pub async fn outcome(&self, log_id: &str) -> Result<Option<Outcome>> {
        let sql = format!("SELECT {OUTCOME_COLUMNS} FROM routing_outcomes WHERE log_id = ?");
        let row: Option<OutcomeRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(log_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(outcome_of))
    }

    /// The newest outcomes, of one subject or all, newest first.
    pub async fn outcomes(&self, subject: Option<&str>, limit: i64) -> Result<Vec<Outcome>> {
        let sql = format!(
            "SELECT {OUTCOME_COLUMNS} FROM routing_outcomes
             WHERE (?1 IS NULL OR subject = ?1) ORDER BY created_at DESC, log_id LIMIT ?2"
        );
        let rows: Vec<OutcomeRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(subject)
            .bind(limit.clamp(1, 1000))
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(outcome_of).collect())
    }

    /// Write counts (replacing the stored ones of the same `(subject, route)`).
    pub async fn save_arms(&self, arms: &[ArmRow]) -> Result<()> {
        if arms.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for a in arms {
            sqlx::query(
                "INSERT OR REPLACE INTO routing_learning (subject, route, successes, failures, updated_ms)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&a.subject)
            .bind(&a.route)
            .bind(a.successes)
            .bind(a.failures)
            .bind(a.updated_ms)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }

    /// Every stored count.
    pub async fn arms(&self) -> Result<Vec<ArmRow>> {
        let rows: Vec<(String, String, f64, f64, i64)> = sqlx::query_as(
            "SELECT subject, route, successes, failures, updated_ms FROM routing_learning
             ORDER BY subject, route",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| ArmRow {
                subject: r.0,
                route: r.1,
                successes: r.2,
                failures: r.3,
                updated_ms: r.4,
            })
            .collect())
    }

    /// Forget the counts of one subject (`None`: every subject). Outcomes stay.
    pub async fn delete_arms(&self, subject: Option<&str>) -> Result<u64> {
        let r = sqlx::query("DELETE FROM routing_learning WHERE (?1 IS NULL OR subject = ?1)")
            .bind(subject)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn store() -> LearningStore {
        LearningStore::new(crate::db::open_memory().await.unwrap())
            .await
            .unwrap()
    }

    fn outcome(log: &str, value: f64) -> Outcome {
        Outcome {
            log_id: log.into(),
            subject: "rule:r1".into(),
            route: "openai/gpt-4o".into(),
            value,
            reason: Some("tests pass".into()),
            source: "api".into(),
            counted: true,
            created_at: 1,
        }
    }

    #[tokio::test]
    async fn an_outcome_is_stored_once_per_log() {
        let s = store().await;
        assert_eq!(s.insert_outcome(&outcome("l1", 1.0)).await.unwrap(), None);
        let again = s.insert_outcome(&outcome("l1", 0.0)).await.unwrap();
        assert_eq!(again, Some(outcome("l1", 1.0)));
        assert_eq!(s.outcome("l1").await.unwrap(), Some(outcome("l1", 1.0)));
        assert_eq!(s.outcome("l2").await.unwrap(), None);
        s.insert_outcome(&outcome("l2", 0.5)).await.unwrap();
        assert_eq!(s.outcomes(Some("rule:r1"), 10).await.unwrap().len(), 2);
        assert_eq!(s.outcomes(Some("rule:other"), 10).await.unwrap().len(), 0);
        assert_eq!(s.outcomes(None, 1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn arms_round_trip_and_reset() {
        let s = store().await;
        let arm = |subject: &str, route: &str, n: f64| ArmRow {
            subject: subject.into(),
            route: route.into(),
            successes: n,
            failures: 1.0,
            updated_ms: 5,
        };
        s.save_arms(&[arm("rule:a", "p/m1", 1.0), arm("router:b", "p/m2", 2.0)])
            .await
            .unwrap();
        s.save_arms(&[arm("rule:a", "p/m1", 3.0)]).await.unwrap();
        let all = s.arms().await.unwrap();
        assert_eq!(
            all,
            vec![arm("router:b", "p/m2", 2.0), arm("rule:a", "p/m1", 3.0)]
        );
        assert_eq!(s.delete_arms(Some("rule:a")).await.unwrap(), 1);
        assert_eq!(s.arms().await.unwrap().len(), 1);
        assert_eq!(s.delete_arms(None).await.unwrap(), 1);
    }
}
