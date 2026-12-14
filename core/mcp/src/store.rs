//! Persistence of MCP client configs and Virtual MCPs in the shared config database.
//!
//! One row per client; the full config is stored as JSON (secrets stay as
//! `env.*` references when given that way) so new fields need no migration.
//! Virtual MCPs are stored the same way, with integer ids (the Console and the
//! Bifrost API address them by number) and a separate assignment table to
//! virtual keys. A small key/value table holds OAuth state (pending flows,
//! tokens, per-user sessions).

use std::collections::BTreeMap;

use sqlx::{Row, SqlitePool};

use crate::config::McpClientConfig;
use crate::virtual_mcp::VirtualMcp;

#[derive(Clone)]
pub struct McpStore {
    pool: SqlitePool,
}

impl McpStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn ensure_schema(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ogr_mcp_clients (
                client_id  TEXT PRIMARY KEY,
                name       TEXT NOT NULL UNIQUE,
                config     TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
                updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ogr_mcp_virtual_mcps (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                name          TEXT NOT NULL UNIQUE,
                endpoint_slug TEXT NOT NULL UNIQUE,
                config        TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ogr_mcp_virtual_mcp_keys (
                virtual_mcp_id INTEGER NOT NULL,
                virtual_key_id TEXT NOT NULL,
                PRIMARY KEY (virtual_mcp_id, virtual_key_id)
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ogr_mcp_kv (
                k TEXT PRIMARY KEY,
                v TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn count(&self) -> Result<i64, sqlx::Error> {
        let row = sqlx::query("SELECT COUNT(*) AS n FROM ogr_mcp_clients")
            .fetch_one(&self.pool)
            .await?;
        row.try_get("n")
    }

    /// All clients in creation order.
    pub async fn list(&self) -> Result<Vec<McpClientConfig>, sqlx::Error> {
        let rows = sqlx::query("SELECT config FROM ogr_mcp_clients ORDER BY created_at, rowid")
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let raw: String = r.try_get("config")?;
            match serde_json::from_str::<McpClientConfig>(&raw) {
                Ok(c) => out.push(c),
                Err(e) => tracing::warn!(error = %e, "skipping unreadable mcp client row"),
            }
        }
        Ok(out)
    }

    pub async fn upsert(&self, cfg: &McpClientConfig) -> Result<(), sqlx::Error> {
        let raw = serde_json::to_string(cfg).expect("config serializes");
        sqlx::query(
            "INSERT INTO ogr_mcp_clients (client_id, name, config) VALUES (?1, ?2, ?3)
             ON CONFLICT(client_id) DO UPDATE SET name = excluded.name, config = excluded.config,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
        )
        .bind(&cfg.id)
        .bind(&cfg.name)
        .bind(raw)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete(&self, id: &str) -> Result<bool, sqlx::Error> {
        let r = sqlx::query("DELETE FROM ogr_mcp_clients WHERE client_id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    // ------------------------------------------------------------ virtual MCPs

    pub async fn list_virtual_mcps(&self) -> Result<Vec<VirtualMcp>, sqlx::Error> {
        let rows = sqlx::query("SELECT id, config FROM ogr_mcp_virtual_mcps ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let id: i64 = r.try_get("id")?;
            let raw: String = r.try_get("config")?;
            match serde_json::from_str::<VirtualMcp>(&raw) {
                Ok(mut v) => {
                    v.id = id;
                    out.push(v);
                }
                Err(e) => tracing::warn!(error = %e, id, "skipping unreadable virtual MCP row"),
            }
        }
        Ok(out)
    }

    /// Insert (id 0 = allocate) or replace. Returns the row id.
    pub async fn put_virtual_mcp(&self, v: &VirtualMcp) -> Result<i64, sqlx::Error> {
        let raw = serde_json::to_string(v).expect("virtual MCP serializes");
        if v.id > 0 {
            sqlx::query(
                "INSERT INTO ogr_mcp_virtual_mcps (id, name, endpoint_slug, config) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name,
                   endpoint_slug = excluded.endpoint_slug, config = excluded.config",
            )
            .bind(v.id)
            .bind(&v.name)
            .bind(&v.endpoint_slug)
            .bind(raw)
            .execute(&self.pool)
            .await?;
            return Ok(v.id);
        }
        let r = sqlx::query(
            "INSERT INTO ogr_mcp_virtual_mcps (name, endpoint_slug, config) VALUES (?1, ?2, ?3)",
        )
        .bind(&v.name)
        .bind(&v.endpoint_slug)
        .bind(raw)
        .execute(&self.pool)
        .await?;
        Ok(r.last_insert_rowid())
    }

    pub async fn delete_virtual_mcp(&self, id: i64) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM ogr_mcp_virtual_mcp_keys WHERE virtual_mcp_id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM ogr_mcp_virtual_mcps WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// virtual MCP id → attached virtual key ids.
    pub async fn virtual_mcp_assignments(&self) -> Result<BTreeMap<i64, Vec<String>>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT virtual_mcp_id, virtual_key_id FROM ogr_mcp_virtual_mcp_keys
             ORDER BY virtual_mcp_id, virtual_key_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out: BTreeMap<i64, Vec<String>> = BTreeMap::new();
        for r in rows {
            out.entry(r.try_get("virtual_mcp_id")?)
                .or_default()
                .push(r.try_get("virtual_key_id")?);
        }
        Ok(out)
    }

    pub async fn set_virtual_mcp_assignment(
        &self,
        id: i64,
        vk_id: &str,
        attached: bool,
    ) -> Result<(), sqlx::Error> {
        let q = if attached {
            "INSERT OR IGNORE INTO ogr_mcp_virtual_mcp_keys (virtual_mcp_id, virtual_key_id) VALUES (?1, ?2)"
        } else {
            "DELETE FROM ogr_mcp_virtual_mcp_keys WHERE virtual_mcp_id = ?1 AND virtual_key_id = ?2"
        };
        sqlx::query(q)
            .bind(id)
            .bind(vk_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------ small key/value state

    pub async fn kv_get(&self, k: &str) -> Result<Option<String>, sqlx::Error> {
        let row = sqlx::query("SELECT v FROM ogr_mcp_kv WHERE k = ?1")
            .bind(k)
            .fetch_optional(&self.pool)
            .await?;
        row.map(|r| r.try_get("v")).transpose()
    }

    pub async fn kv_put(&self, k: &str, v: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO ogr_mcp_kv (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
        )
        .bind(k)
        .bind(v)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn kv_delete(&self, k: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM ogr_mcp_kv WHERE k = ?1")
            .bind(k)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// All entries whose key starts with `prefix`.
    pub async fn kv_list(&self, prefix: &str) -> Result<Vec<(String, String)>, sqlx::Error> {
        let rows =
            sqlx::query("SELECT k, v FROM ogr_mcp_kv WHERE substr(k, 1, ?2) = ?1 ORDER BY k")
                .bind(prefix)
                .bind(prefix.len() as i64)
                .fetch_all(&self.pool)
                .await?;
        rows.into_iter()
            .map(|r| Ok((r.try_get("k")?, r.try_get("v")?)))
            .collect()
    }
}
