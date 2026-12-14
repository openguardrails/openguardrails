//! Guardrail tables in the shared config database. Seeded once from
//! `config.json` `guardrails_config`; the database is the live source after that.

use ogr_framework::db::{SqlitePool, sqlx};
use sqlx::Row;

use crate::config::{GuardrailsConfig, ProfileConfig, RuleConfig};
use crate::policy::Policy;

pub async fn ensure_schema(db: &SqlitePool) -> Result<(), sqlx::Error> {
    for stmt in [
        "CREATE TABLE IF NOT EXISTS guardrail_providers (
            id INTEGER PRIMARY KEY,
            provider_name TEXT NOT NULL,
            policy_name TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            data TEXT NOT NULL,
            created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        )",
        "CREATE TABLE IF NOT EXISTS guardrail_rules (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            target TEXT NOT NULL DEFAULT 'llm',
            data TEXT NOT NULL,
            created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        )",
        "CREATE TABLE IF NOT EXISTS guardrail_policies (
            name TEXT PRIMARY KEY,
            enabled INTEGER NOT NULL DEFAULT 1,
            data TEXT NOT NULL,
            created_at INTEGER NOT NULL DEFAULT (unixepoch()),
            updated_at INTEGER NOT NULL DEFAULT (unixepoch())
        )",
        "CREATE TABLE IF NOT EXISTS guardrail_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )",
    ] {
        sqlx::query(stmt).execute(db).await?;
    }
    Ok(())
}

pub async fn get_setting(db: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    let row = sqlx::query("SELECT value FROM guardrail_settings WHERE key = ?")
        .bind(key)
        .fetch_optional(db)
        .await?;
    Ok(row.map(|r| r.get::<String, _>(0)))
}

pub async fn set_setting(db: &SqlitePool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO guardrail_settings (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(db)
    .await?;
    Ok(())
}

/// Seed from `config.json` the first time only (so deleting everything in the
/// UI does not resurrect config.json entries on restart).
pub async fn seed_if_empty(db: &SqlitePool, cfg: &GuardrailsConfig) -> Result<bool, sqlx::Error> {
    if get_setting(db, "seeded").await?.is_some() {
        return Ok(false);
    }
    let has_rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM guardrail_providers) + (SELECT COUNT(*) FROM guardrail_rules)
            + (SELECT COUNT(*) FROM guardrail_policies)",
    )
    .fetch_one(db)
    .await?;
    if has_rows == 0 {
        for p in &cfg.policies {
            upsert_policy(db, p).await?;
        }
        for p in &cfg.guardrail_providers {
            upsert_profile(db, p).await?;
        }
        for r in &cfg.guardrail_rules {
            upsert_rule(db, r).await?;
        }
    }
    set_setting(db, "seeded", "1").await?;
    Ok(has_rows == 0)
}

pub async fn load(db: &SqlitePool) -> Result<GuardrailsConfig, sqlx::Error> {
    let mut cfg = GuardrailsConfig::default();
    for row in sqlx::query("SELECT data FROM guardrail_providers ORDER BY id")
        .fetch_all(db)
        .await?
    {
        let data: String = row.get(0);
        match serde_json::from_str::<ProfileConfig>(&data) {
            Ok(p) => cfg.guardrail_providers.push(p),
            Err(e) => tracing::warn!(error = %e, "skipping unreadable guardrail profile row"),
        }
    }
    for row in sqlx::query("SELECT data FROM guardrail_rules ORDER BY id")
        .fetch_all(db)
        .await?
    {
        let data: String = row.get(0);
        match serde_json::from_str::<RuleConfig>(&data) {
            Ok(r) => cfg.guardrail_rules.push(r),
            Err(e) => tracing::warn!(error = %e, "skipping unreadable guardrail rule row"),
        }
    }
    // In the order they were first written, the same on every node of a cluster.
    for row in sqlx::query("SELECT data FROM guardrail_policies ORDER BY created_at, name")
        .fetch_all(db)
        .await?
    {
        let data: String = row.get(0);
        match serde_json::from_str::<Policy>(&data) {
            Ok(p) => cfg.policies.push(p),
            Err(e) => tracing::warn!(error = %e, "skipping unreadable guardrail policy row"),
        }
    }
    Ok(cfg)
}

async fn next_id(db: &SqlitePool, table: &str) -> Result<i64, sqlx::Error> {
    let sql = match table {
        "guardrail_rules" => "SELECT MAX(id) FROM guardrail_rules",
        _ => "SELECT MAX(id) FROM guardrail_providers",
    };
    let max: Option<i64> = sqlx::query_scalar(sql).fetch_one(db).await?;
    Ok(max.unwrap_or(0) + 1)
}

/// Insert or replace a profile. Assigns an id when `id <= 0`.
pub async fn upsert_profile(
    db: &SqlitePool,
    p: &ProfileConfig,
) -> Result<ProfileConfig, sqlx::Error> {
    let mut p = p.clone();
    if p.id <= 0 {
        p.id = next_id(db, "guardrail_providers").await?;
    }
    let data = serde_json::to_string(&p).unwrap_or_default();
    sqlx::query(
        "INSERT INTO guardrail_providers (id, provider_name, policy_name, enabled, data)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET provider_name = excluded.provider_name,
           policy_name = excluded.policy_name, enabled = excluded.enabled,
           data = excluded.data, updated_at = unixepoch()",
    )
    .bind(p.id)
    .bind(&p.provider_name)
    .bind(&p.policy_name)
    .bind(p.enabled)
    .bind(data)
    .execute(db)
    .await?;
    Ok(p)
}

pub async fn delete_profile(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let r = sqlx::query("DELETE FROM guardrail_providers WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// Insert or replace a policy, by name.
pub async fn upsert_policy(db: &SqlitePool, p: &Policy) -> Result<(), sqlx::Error> {
    let data = serde_json::to_string(p).unwrap_or_default();
    sqlx::query(
        "INSERT INTO guardrail_policies (name, enabled, data) VALUES (?, ?, ?)
         ON CONFLICT(name) DO UPDATE SET enabled = excluded.enabled,
           data = excluded.data, updated_at = unixepoch()",
    )
    .bind(&p.name)
    .bind(p.enabled)
    .bind(data)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn rename_policy(
    db: &SqlitePool,
    original_name: &str,
    p: &Policy,
) -> Result<bool, sqlx::Error> {
    let data = serde_json::to_string(p).unwrap_or_default();
    let result = sqlx::query(
        "UPDATE guardrail_policies SET name = ?, enabled = ?, data = ?, updated_at = unixepoch()
         WHERE name = ?",
    )
    .bind(&p.name)
    .bind(p.enabled)
    .bind(data)
    .bind(original_name)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn delete_policy(db: &SqlitePool, name: &str) -> Result<bool, sqlx::Error> {
    let r = sqlx::query("DELETE FROM guardrail_policies WHERE name = ?")
        .bind(name)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// Insert or replace a rule. Assigns an id when `id <= 0`.
pub async fn upsert_rule(db: &SqlitePool, r: &RuleConfig) -> Result<RuleConfig, sqlx::Error> {
    let mut r = r.clone();
    if r.id <= 0 {
        r.id = next_id(db, "guardrail_rules").await?;
    }
    let data = serde_json::to_string(&r).unwrap_or_default();
    sqlx::query(
        "INSERT INTO guardrail_rules (id, name, enabled, target, data)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, enabled = excluded.enabled,
           target = excluded.target, data = excluded.data, updated_at = unixepoch()",
    )
    .bind(r.id)
    .bind(&r.name)
    .bind(r.enabled)
    .bind(r.target.as_str())
    .bind(data)
    .execute(db)
    .await?;
    Ok(r)
}

pub async fn delete_rule(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let r = sqlx::query("DELETE FROM guardrail_rules WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(r.rows_affected() > 0)
}
