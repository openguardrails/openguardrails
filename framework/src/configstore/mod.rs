//! Config store (Bifrost `framework/configstore`): providers and keys, client
//! config, dashboard auth and sessions, and governance entities (virtual keys,
//! teams, customers, budgets, rate limits, model configs, routing rules,
//! pricing overrides).
//!
//! Lives in the shared SQLite database. Tables are created by [`ConfigStore::ensure_schema`].
//! Provider configs, keys and governance entities are stored as JSON documents
//! in the same shape the management API speaks, so unknown Bifrost fields
//! round-trip losslessly and the UI sees exactly what it wrote.

pub mod auth;
pub mod client;
pub mod governance;
pub mod identity;
pub mod identity_mapping;
pub mod org;
pub mod providers;
pub mod secret;
pub mod seed;

use std::sync::Arc;

use arc_swap::ArcSwap;
use serde_json::Value;
use sqlx::SqlitePool;

pub use auth::AuthConfig;
pub use governance::{
    Budget, Customer, GovernanceData, ModelConfig, RateLimit, Team, VirtualKey, VkOwner,
    VkProviderConfig,
};
pub use org::{
    AccessProfile, ApiKey, AuditEvent, BusinessUnit, Membership, OrgData, Permission, ProfileCopy,
    ProfilePolicy, Role, User,
};
pub use providers::{StoredKey, StoredProvider};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Invalid(String),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Handle to the config store. Cheap to share behind an `Arc`.
pub struct ConfigStore {
    pool: SqlitePool,
    /// Effective client config (defaults merged with the stored overrides).
    client: ArcSwap<Value>,
    /// Dashboard auth config (None = no admin account configured).
    auth: ArcSwap<Option<AuthConfig>>,
    /// Serializes read-modify-write management operations.
    pub write_lock: tokio::sync::Mutex<()>,
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl ConfigStore {
    /// Open the store on an existing pool, creating tables and loading caches.
    pub async fn new(pool: SqlitePool) -> Result<Arc<Self>> {
        Self::ensure_schema(&pool).await?;
        let store = Arc::new(Self {
            pool,
            client: ArcSwap::from_pointee(client::defaults()),
            auth: ArcSwap::from_pointee(None),
            write_lock: tokio::sync::Mutex::new(()),
        });
        store.refresh_caches().await?;
        Ok(store)
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn ensure_schema(pool: &SqlitePool) -> Result<()> {
        const DDL: &[&str] = &[
            "CREATE TABLE IF NOT EXISTS config_kv (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS config_providers (
                name TEXT PRIMARY KEY,
                config TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS config_keys (
                key_id TEXT PRIMARY KEY,
                provider TEXT NOT NULL REFERENCES config_providers(name) ON DELETE CASCADE,
                name TEXT NOT NULL UNIQUE,
                position INTEGER NOT NULL DEFAULT 0,
                data TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
            "CREATE INDEX IF NOT EXISTS idx_config_keys_provider ON config_keys(provider)",
            "CREATE TABLE IF NOT EXISTS config_sessions (
                token TEXT PRIMARY KEY,
                expires_at TEXT NOT NULL,
                created_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS governance_docs (
                kind TEXT NOT NULL,
                id TEXT NOT NULL,
                name TEXT NOT NULL DEFAULT '',
                data TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (kind, id)
            )",
        ];
        for stmt in DDL {
            sqlx::query(*stmt).execute(pool).await?;
        }
        // Columns added after the first release (constants: audited SQL).
        const ADDED: &[(&str, &str)] = &[
            ("user_id", "TEXT"),
            ("kind", "TEXT NOT NULL DEFAULT 'dashboard'"),
        ];
        let cols: Vec<(String,)> =
            sqlx::query_as("SELECT name FROM pragma_table_info('config_sessions')")
                .fetch_all(pool)
                .await?;
        for (col, ty) in ADDED {
            if cols.iter().all(|(n,)| n != col) {
                let sql = format!("ALTER TABLE config_sessions ADD COLUMN {col} {ty}");
                if let Err(e) = sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await
                    && !e.to_string().contains("duplicate column")
                {
                    return Err(e.into());
                }
            }
        }
        Ok(())
    }

    /// Reload the client-config and auth caches from the database.
    pub async fn refresh_caches(&self) -> Result<()> {
        let stored = self.kv_get("client_config").await?;
        self.client
            .store(Arc::new(client::merge_defaults(stored.as_ref())));
        let auth = self.load_auth_config().await?;
        self.auth.store(Arc::new(auth));
        Ok(())
    }

    /// Effective client config (cached).
    pub fn client_config(&self) -> Arc<Value> {
        self.client.load_full()
    }

    /// Dashboard auth config (cached).
    pub fn auth_config(&self) -> Option<AuthConfig> {
        self.auth.load().as_ref().clone()
    }

    // ------------------------------------------------------------- kv

    pub async fn kv_get(&self, key: &str) -> Result<Option<Value>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT value FROM config_kv WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some((v,)) => Some(serde_json::from_str(&v)?),
            None => None,
        })
    }

    pub async fn kv_set(&self, key: &str, value: &Value) -> Result<()> {
        sqlx::query(
            "INSERT INTO config_kv (key, value, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(key)
        .bind(serde_json::to_string(value)?)
        .bind(now_rfc3339())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn kv_delete(&self, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM config_kv WHERE key = ?")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// True when nothing has been configured yet (bootstrap seeds from config.json).
    pub async fn is_empty(&self) -> Result<bool> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM config_kv WHERE key IN ('client_config', 'auth_config', 'seeded'))
                  + (SELECT COUNT(*) FROM config_providers)
                  + (SELECT COUNT(*) FROM governance_docs)",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(n == 0)
    }
}

#[cfg(test)]
pub(crate) async fn test_store() -> Arc<ConfigStore> {
    let pool = crate::db::open_memory().await.unwrap();
    ConfigStore::new(pool).await.unwrap()
}
