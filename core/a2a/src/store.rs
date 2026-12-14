//! Agent Gateway persistence in the shared config DB: registrations, push
//! notification configs and the durable push-delivery outbox
//! (Bifrost `framework/configstore` agent tables, `agentpush.go`).

use chrono::{DateTime, TimeZone, Utc};
use serde::Serialize;
use sqlx::{Row, SqlitePool};

use crate::config::AgentRegistration;

pub type Result<T> = std::result::Result<T, sqlx::Error>;

const SCHEMA: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS agent_registrations (
        name TEXT PRIMARY KEY,
        config TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )"#,
    r#"CREATE TABLE IF NOT EXISTS agent_push_configs (
        agent_name TEXT NOT NULL,
        task_id TEXT NOT NULL,
        config_id TEXT NOT NULL,
        tenant TEXT NOT NULL DEFAULT '',
        url TEXT NOT NULL,
        token TEXT NOT NULL DEFAULT '',
        auth_scheme TEXT NOT NULL DEFAULT '',
        auth_credentials TEXT NOT NULL DEFAULT '',
        ingress_token_hash TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (agent_name, task_id, config_id)
    )"#,
    "CREATE INDEX IF NOT EXISTS idx_agent_push_configs_updated ON agent_push_configs(updated_at)",
    r#"CREATE TABLE IF NOT EXISTS agent_push_deliveries (
        id TEXT PRIMARY KEY,
        agent_name TEXT NOT NULL,
        task_id TEXT NOT NULL,
        config_id TEXT NOT NULL,
        payload TEXT NOT NULL,
        status TEXT NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0,
        next_attempt_at INTEGER NOT NULL,
        last_error TEXT NOT NULL DEFAULT '',
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )"#,
    "CREATE INDEX IF NOT EXISTS idx_agent_push_deliveries_due ON agent_push_deliveries(status, next_attempt_at)",
];

fn ts(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

/// One stored downstream push callback registration.
#[derive(Debug, Clone, PartialEq)]
pub struct PushConfig {
    pub agent_name: String,
    pub task_id: String,
    pub config_id: String,
    pub tenant: String,
    /// The client's own callback URL.
    pub url: String,
    /// The client's notification token (replayed on delivery).
    pub token: String,
    /// `Basic` / `Bearer` (empty: no callback auth).
    pub auth_scheme: String,
    pub auth_credentials: String,
    /// SHA-256 hex of the gateway-minted token the upstream agent presents.
    pub ingress_token_hash: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Management view (`AgentPushConfigView`): no secrets.
#[derive(Debug, Clone, Serialize)]
pub struct PushConfigView {
    pub agent_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tenant: String,
    pub task_id: String,
    pub config_id: String,
    pub url: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl PushConfig {
    pub fn view(&self) -> PushConfigView {
        PushConfigView {
            agent_name: self.agent_name.clone(),
            tenant: self.tenant.clone(),
            task_id: self.task_id.clone(),
            config_id: self.config_id.clone(),
            url: self.url.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PushConfigQuery {
    pub agent_names: Vec<String>,
    pub task_id: String,
    pub config_id: String,
    pub url: String,
    pub limit: i64,
    pub offset: i64,
}

/// One queued delivery.
#[derive(Debug, Clone, PartialEq)]
pub struct PushDelivery {
    pub id: String,
    pub agent_name: String,
    pub task_id: String,
    pub config_id: String,
    pub payload: String,
    pub status: String,
    pub attempts: i64,
}

pub const DELIVERY_PENDING: &str = "pending";
pub const DELIVERY_DELIVERED: &str = "delivered";
pub const DELIVERY_DEAD: &str = "dead";

#[derive(Clone, Debug)]
pub struct AgentStore {
    pool: SqlitePool,
}

fn row_to_push(r: &sqlx::sqlite::SqliteRow) -> PushConfig {
    PushConfig {
        agent_name: r.get("agent_name"),
        task_id: r.get("task_id"),
        config_id: r.get("config_id"),
        tenant: r.get("tenant"),
        url: r.get("url"),
        token: r.get("token"),
        auth_scheme: r.get("auth_scheme"),
        auth_credentials: r.get("auth_credentials"),
        ingress_token_hash: r.get("ingress_token_hash"),
        created_at: ts(r.get("created_at")),
        updated_at: ts(r.get("updated_at")),
    }
}

impl AgentStore {
    pub async fn new(pool: SqlitePool) -> Result<Self> {
        for s in SCHEMA {
            sqlx::query(*s).execute(&pool).await?;
        }
        Ok(Self { pool })
    }

    // ------------------------------------------------------- registrations

    pub async fn list(&self) -> Result<Vec<AgentRegistration>> {
        let rows = sqlx::query("SELECT config FROM agent_registrations ORDER BY name")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let c: String = r.get("config");
                match serde_json::from_str(&c) {
                    Ok(reg) => Some(reg),
                    Err(e) => {
                        tracing::warn!(error = %e, "skipping unreadable agent registration");
                        None
                    }
                }
            })
            .collect())
    }

    pub async fn get(&self, name: &str) -> Result<Option<AgentRegistration>> {
        let row = sqlx::query("SELECT config FROM agent_registrations WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.and_then(|r| serde_json::from_str(&r.get::<String, _>("config")).ok()))
    }

    /// Insert; returns false when the name already exists.
    pub async fn insert(&self, reg: &AgentRegistration) -> Result<bool> {
        let config = serde_json::to_string(reg).unwrap_or_default();
        let r = sqlx::query(
            "INSERT INTO agent_registrations (name, config, created_at, updated_at) VALUES (?, ?, ?, ?) ON CONFLICT(name) DO NOTHING",
        )
        .bind(&reg.name)
        .bind(config)
        .bind(reg.created_at.timestamp_millis())
        .bind(reg.updated_at.timestamp_millis())
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Insert or replace (config.json reconciliation).
    pub async fn upsert(&self, reg: &AgentRegistration) -> Result<()> {
        let config = serde_json::to_string(reg).unwrap_or_default();
        sqlx::query(
            "INSERT INTO agent_registrations (name, config, created_at, updated_at) VALUES (?, ?, ?, ?) \
             ON CONFLICT(name) DO UPDATE SET config = excluded.config, updated_at = excluded.updated_at",
        )
        .bind(&reg.name)
        .bind(config)
        .bind(reg.created_at.timestamp_millis())
        .bind(reg.updated_at.timestamp_millis())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update(&self, reg: &AgentRegistration) -> Result<bool> {
        let config = serde_json::to_string(reg).unwrap_or_default();
        let r =
            sqlx::query("UPDATE agent_registrations SET config = ?, updated_at = ? WHERE name = ?")
                .bind(config)
                .bind(reg.updated_at.timestamp_millis())
                .bind(&reg.name)
                .execute(&self.pool)
                .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Delete a registration with its push configs and pending deliveries.
    pub async fn delete(&self, name: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query("DELETE FROM agent_registrations WHERE name = ?")
            .bind(name)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM agent_push_configs WHERE agent_name = ?")
            .bind(name)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM agent_push_deliveries WHERE agent_name = ?")
            .bind(name)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(r.rows_affected() == 1)
    }

    // -------------------------------------------------------- push configs

    pub async fn put_push_config(&self, c: &PushConfig) -> Result<()> {
        sqlx::query(
            "INSERT INTO agent_push_configs (agent_name, task_id, config_id, tenant, url, token, auth_scheme, auth_credentials, ingress_token_hash, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(agent_name, task_id, config_id) DO UPDATE SET tenant = excluded.tenant, url = excluded.url, token = excluded.token, \
             auth_scheme = excluded.auth_scheme, auth_credentials = excluded.auth_credentials, ingress_token_hash = excluded.ingress_token_hash, updated_at = excluded.updated_at",
        )
        .bind(&c.agent_name)
        .bind(&c.task_id)
        .bind(&c.config_id)
        .bind(&c.tenant)
        .bind(&c.url)
        .bind(&c.token)
        .bind(&c.auth_scheme)
        .bind(&c.auth_credentials)
        .bind(&c.ingress_token_hash)
        .bind(c.created_at.timestamp_millis())
        .bind(c.updated_at.timestamp_millis())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_push_config(
        &self,
        agent: &str,
        task: &str,
        config: &str,
    ) -> Result<Option<PushConfig>> {
        let r = sqlx::query(
            "SELECT * FROM agent_push_configs WHERE agent_name = ? AND task_id = ? AND config_id = ?",
        )
        .bind(agent)
        .bind(task)
        .bind(config)
        .fetch_optional(&self.pool)
        .await?;
        Ok(r.as_ref().map(row_to_push))
    }

    pub async fn task_push_configs(&self, agent: &str, task: &str) -> Result<Vec<PushConfig>> {
        let rows = sqlx::query(
            "SELECT * FROM agent_push_configs WHERE agent_name = ? AND task_id = ? ORDER BY created_at, config_id",
        )
        .bind(agent)
        .bind(task)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_push).collect())
    }

    pub async fn delete_push_config(&self, agent: &str, task: &str, config: &str) -> Result<bool> {
        let r = sqlx::query(
            "DELETE FROM agent_push_configs WHERE agent_name = ? AND task_id = ? AND config_id = ?",
        )
        .bind(agent)
        .bind(task)
        .bind(config)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Filtered page of push configs plus the total count.
    pub async fn list_push_configs(&self, q: &PushConfigQuery) -> Result<(Vec<PushConfig>, i64)> {
        let mut count = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT COUNT(*)");
        let mut page = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT *");
        for b in [&mut count, &mut page] {
            b.push(" FROM agent_push_configs WHERE 1=1");
            if !q.agent_names.is_empty() {
                b.push(" AND agent_name IN (");
                let mut sep = b.separated(", ");
                for n in &q.agent_names {
                    sep.push_bind(n.clone());
                }
                b.push(")");
            }
            if !q.task_id.is_empty() {
                b.push(" AND task_id = ").push_bind(q.task_id.clone());
            }
            if !q.config_id.is_empty() {
                b.push(" AND config_id = ").push_bind(q.config_id.clone());
            }
            if !q.url.is_empty() {
                b.push(" AND url LIKE ").push_bind(format!("%{}%", q.url));
            }
        }
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;
        page.push(" ORDER BY updated_at DESC, agent_name, task_id, config_id LIMIT ")
            .push_bind(q.limit.max(1))
            .push(" OFFSET ")
            .push_bind(q.offset.max(0));
        let rows = page.build().fetch_all(&self.pool).await?;
        Ok((rows.iter().map(row_to_push).collect(), total))
    }

    pub async fn push_config_agent_names(&self) -> Result<Vec<String>> {
        let rows =
            sqlx::query("SELECT DISTINCT agent_name FROM agent_push_configs ORDER BY agent_name")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.iter().map(|r| r.get("agent_name")).collect())
    }

    // ------------------------------------------------------------ outbox

    /// Enqueue a delivery; returns false when the same event was already queued.
    pub async fn enqueue_delivery(&self, d: &PushDelivery) -> Result<bool> {
        let now = Utc::now().timestamp_millis();
        let r = sqlx::query(
            "INSERT INTO agent_push_deliveries (id, agent_name, task_id, config_id, payload, status, attempts, next_attempt_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?) ON CONFLICT(id) DO NOTHING",
        )
        .bind(&d.id)
        .bind(&d.agent_name)
        .bind(&d.task_id)
        .bind(&d.config_id)
        .bind(&d.payload)
        .bind(DELIVERY_PENDING)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Pending deliveries whose next attempt is due.
    pub async fn due_deliveries(&self, limit: i64) -> Result<Vec<PushDelivery>> {
        let rows = sqlx::query(
            "SELECT * FROM agent_push_deliveries WHERE status = ? AND next_attempt_at <= ? ORDER BY next_attempt_at LIMIT ?",
        )
        .bind(DELIVERY_PENDING)
        .bind(Utc::now().timestamp_millis())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| PushDelivery {
                id: r.get("id"),
                agent_name: r.get("agent_name"),
                task_id: r.get("task_id"),
                config_id: r.get("config_id"),
                payload: r.get("payload"),
                status: r.get("status"),
                attempts: r.get("attempts"),
            })
            .collect())
    }

    /// Record an attempt outcome.
    pub async fn record_attempt(
        &self,
        id: &str,
        status: &str,
        attempts: i64,
        next_attempt_at: DateTime<Utc>,
        last_error: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE agent_push_deliveries SET status = ?, attempts = ?, next_attempt_at = ?, last_error = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(attempts)
        .bind(next_attempt_at.timestamp_millis())
        .bind(last_error)
        .bind(Utc::now().timestamp_millis())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delivery_status(&self, id: &str) -> Result<Option<(String, i64)>> {
        let r = sqlx::query("SELECT status, attempts FROM agent_push_deliveries WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.map(|r| (r.get("status"), r.get("attempts"))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CreateRequest;

    async fn store() -> AgentStore {
        AgentStore::new(ogr_framework::db::open_memory().await.unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn registrations_crud() {
        let s = store().await;
        let reg = CreateRequest {
            name: "a1".into(),
            agent_card_url: "https://a.example/card".into(),
            ..Default::default()
        }
        .into_registration()
        .unwrap();
        assert!(s.insert(&reg).await.unwrap());
        assert!(!s.insert(&reg).await.unwrap());
        assert_eq!(s.get("a1").await.unwrap().unwrap(), reg);
        let mut r2 = reg.clone();
        r2.enabled = false;
        assert!(s.update(&r2).await.unwrap());
        assert!(!s.get("a1").await.unwrap().unwrap().enabled);
        assert_eq!(s.list().await.unwrap().len(), 1);
        assert!(s.delete("a1").await.unwrap());
        assert!(s.get("a1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn push_configs_and_outbox() {
        let s = store().await;
        let now = Utc::now();
        for (t, c) in [("t1", "c1"), ("t1", "c2"), ("t2", "c1")] {
            s.put_push_config(&PushConfig {
                agent_name: "a".into(),
                task_id: t.into(),
                config_id: c.into(),
                tenant: String::new(),
                url: format!("https://cb.example/{t}/{c}"),
                token: "tok".into(),
                auth_scheme: "Bearer".into(),
                auth_credentials: "secret".into(),
                ingress_token_hash: "h".into(),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        assert_eq!(s.task_push_configs("a", "t1").await.unwrap().len(), 2);
        let (page, total) = s
            .list_push_configs(&PushConfigQuery {
                agent_names: vec!["a".into()],
                url: "t1".into(),
                limit: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!((page.len(), total), (1, 2));
        assert_eq!(s.push_config_agent_names().await.unwrap(), ["a"]);
        assert!(s.delete_push_config("a", "t1", "c1").await.unwrap());

        let d = PushDelivery {
            id: "d1".into(),
            agent_name: "a".into(),
            task_id: "t1".into(),
            config_id: "c2".into(),
            payload: "{}".into(),
            status: DELIVERY_PENDING.into(),
            attempts: 0,
        };
        assert!(s.enqueue_delivery(&d).await.unwrap());
        assert!(!s.enqueue_delivery(&d).await.unwrap());
        assert_eq!(s.due_deliveries(10).await.unwrap().len(), 1);
        s.record_attempt("d1", DELIVERY_DELIVERED, 1, now, "")
            .await
            .unwrap();
        assert!(s.due_deliveries(10).await.unwrap().is_empty());
        assert_eq!(
            s.delivery_status("d1").await.unwrap(),
            Some((DELIVERY_DELIVERED.into(), 1))
        );
    }
}
