//! Ported from vLLM Semantic Router `pkg/responsestore` (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes: one SQLite table in the config store database with a TTL, the chain read in one recursive query, records owned by a hash of the caller's credential.
//!
//! The Responses store keeps what the gateway answered on `POST /v1/responses`
//! (when `client_config.responses_store.enabled` and the request does not send
//! `store: false`), so a later request can continue it with
//! `previous_response_id` on **any** provider or model: the gateway rebuilds
//! the conversation from the stored chain (each response's input items, then
//! its output items) and sends the full history upstream. Nothing provider-held
//! is needed, so routing may switch models between turns.
//!
//! Each record holds only its own request's input items and its output items,
//! with a link to the previous response; reading a chain follows the links in
//! one query. A record is visible only to the credential that created it
//! ([`owner_of`]); another caller, an expired record or a broken link reads as
//! not found. Expired records are purged by [`ResponseStore::purge_expired`]
//! (the server runs it hourly) and are never served before that.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

/// Default retention (upstream `DefaultTTL`, OpenAI's 30 days).
pub const DEFAULT_TTL_SECS: u64 = 30 * 24 * 3600;
/// Longest chain read for one request.
pub const MAX_CHAIN: usize = 1000;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The response, or a response its chain links to, is unknown, expired
    /// or belongs to another caller.
    #[error("previous response {0} was not found")]
    NotFound(String),
    #[error("the response chain is longer than {MAX_CHAIN} responses")]
    TooLong,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// One stored response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredResponse {
    /// The Responses object id (`resp_…`).
    pub id: String,
    /// [`owner_of`] the credential that created it.
    pub owner: String,
    pub previous_id: Option<String>,
    /// The model the client asked for.
    pub model: String,
    /// The `provider/model` that answered.
    pub route: String,
    /// This request's own input items (not the rebuilt history).
    pub input: Vec<Value>,
    /// The response's output items.
    pub output: Vec<Value>,
    /// The Responses object returned to the client (`GET /v1/responses/{id}`).
    pub response: Value,
    /// Unix seconds.
    pub created_at: i64,
    pub expires_at: i64,
}

/// The owner of records created with this credential: a hash of it, or `""`
/// for a caller that presented none.
pub fn owner_of(credential: Option<&str>) -> String {
    match credential.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => Sha256::digest(c.as_bytes())
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect(),
        None => String::new(),
    }
}

pub fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The history a request continuing `chain` (oldest first) starts with: each
/// response's input items, then its output items.
pub fn history(chain: &[StoredResponse]) -> Vec<Value> {
    chain
        .iter()
        .flat_map(|r| r.input.iter().chain(r.output.iter()).cloned())
        .collect()
}

/// Handle to the `responses` table (in the config store's database).
#[derive(Clone)]
pub struct ResponseStore {
    pool: SqlitePool,
}

type Row = (
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
);

fn from_row(r: Row) -> Result<StoredResponse> {
    Ok(StoredResponse {
        id: r.0,
        owner: r.1,
        previous_id: r.2,
        model: r.3,
        route: r.4,
        input: serde_json::from_str(&r.5)?,
        output: serde_json::from_str(&r.6)?,
        response: serde_json::from_str(&r.7)?,
        created_at: r.8,
        expires_at: r.9,
    })
}

const COLUMNS: &str =
    "id, owner, previous_id, model, route, input, output, response, created_at, expires_at";

impl ResponseStore {
    pub async fn new(pool: SqlitePool) -> Result<Self> {
        for stmt in [
            "CREATE TABLE IF NOT EXISTS responses (
                id TEXT PRIMARY KEY,
                owner TEXT NOT NULL,
                previous_id TEXT,
                model TEXT NOT NULL,
                route TEXT NOT NULL,
                input TEXT NOT NULL,
                output TEXT NOT NULL,
                response TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            )",
            "CREATE INDEX IF NOT EXISTS idx_responses_expires ON responses(expires_at)",
        ] {
            sqlx::query(stmt).execute(&pool).await?;
        }
        Ok(Self { pool })
    }

    /// Store a response (replacing one with the same id).
    pub async fn put(&self, r: &StoredResponse) -> Result<()> {
        sqlx::query(
            "INSERT OR REPLACE INTO responses
             (id, owner, previous_id, model, route, input, output, response, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&r.id)
        .bind(&r.owner)
        .bind(&r.previous_id)
        .bind(&r.model)
        .bind(&r.route)
        .bind(serde_json::to_string(&r.input)?)
        .bind(serde_json::to_string(&r.output)?)
        .bind(serde_json::to_string(&r.response)?)
        .bind(r.created_at)
        .bind(r.expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// A live response of `owner`.
    pub async fn get(&self, id: &str, owner: &str) -> Result<Option<StoredResponse>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM responses WHERE id = ? AND owner = ? AND expires_at > ?"
        );
        let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(owner)
            .bind(now_unix())
            .fetch_optional(&self.pool)
            .await?;
        row.map(from_row).transpose()
    }

    /// The chain ending at `id`, oldest first. Every link must be live and
    /// belong to `owner`; otherwise the first missing link is reported.
    pub async fn chain(&self, id: &str, owner: &str) -> Result<Vec<StoredResponse>> {
        let sql = format!(
            "WITH RECURSIVE chain(id, depth) AS (
                SELECT id, 0 FROM responses WHERE id = ?
                UNION ALL
                SELECT r.previous_id, c.depth + 1 FROM responses r JOIN chain c ON r.id = c.id
                WHERE r.previous_id IS NOT NULL AND c.depth < ?
            )
            SELECT {} FROM chain c JOIN responses r ON r.id = c.id ORDER BY c.depth DESC",
            COLUMNS
                .split(", ")
                .map(|c| format!("r.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(MAX_CHAIN as i64)
            .fetch_all(&self.pool)
            .await?;
        let chain = rows.into_iter().map(from_row).collect::<Result<Vec<_>>>()?;
        check_chain(&chain, id, owner, now_unix())?;
        Ok(chain)
    }

    /// Delete a response of `owner`; false when there was none.
    pub async fn delete(&self, id: &str, owner: &str) -> Result<bool> {
        let n = sqlx::query("DELETE FROM responses WHERE id = ? AND owner = ? AND expires_at > ?")
            .bind(id)
            .bind(owner)
            .bind(now_unix())
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(n > 0)
    }

    /// Delete every expired response; returns how many.
    pub async fn purge_expired(&self) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM responses WHERE expires_at <= ?")
            .bind(now_unix())
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    /// Delete every stored response; returns how many.
    pub async fn clear(&self) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM responses")
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    /// `(live, expired)` record counts.
    pub async fn counts(&self) -> Result<(i64, i64)> {
        let (live, expired): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(expires_at > ?1), 0), COALESCE(SUM(expires_at <= ?1), 0) FROM responses",
        )
        .bind(now_unix())
        .fetch_one(&self.pool)
        .await?;
        Ok((live, expired))
    }
}

/// A chain read for `id` (oldest first) is usable: it ends at `id`, starts
/// at a response without a previous one, has no gap, and every link is live
/// and `owner`'s. The error names the first link that is not.
pub fn check_chain(chain: &[StoredResponse], id: &str, owner: &str, now: i64) -> Result<()> {
    let Some(last) = chain.last() else {
        return Err(StoreError::NotFound(id.to_string()));
    };
    if last.id != id {
        return Err(StoreError::NotFound(id.to_string()));
    }
    if chain.len() > MAX_CHAIN {
        return Err(StoreError::TooLong);
    }
    for r in chain.iter().rev() {
        if r.owner != owner || r.expires_at <= now {
            return Err(StoreError::NotFound(r.id.clone()));
        }
    }
    if let Some(missing) = &chain[0].previous_id {
        return Err(if chain.len() >= MAX_CHAIN {
            StoreError::TooLong
        } else {
            StoreError::NotFound(missing.clone())
        });
    }
    for w in chain.windows(2) {
        if w[1].previous_id.as_deref() != Some(w[0].id.as_str()) {
            return Err(StoreError::NotFound(
                w[1].previous_id.clone().unwrap_or_default(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rec(id: &str, prev: Option<&str>, owner: &str, expires_in: i64) -> StoredResponse {
        StoredResponse {
            id: id.into(),
            owner: owner.into(),
            previous_id: prev.map(String::from),
            model: "gpt-4o".into(),
            route: "openai/gpt-4o".into(),
            input: vec![json!({"type": "message", "role": "user", "content": format!("q-{id}")})],
            output: vec![
                json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": format!("a-{id}")}]}),
            ],
            response: json!({"id": id, "object": "response"}),
            created_at: now_unix(),
            expires_at: now_unix() + expires_in,
        }
    }

    async fn store() -> ResponseStore {
        ResponseStore::new(crate::db::open_memory().await.unwrap())
            .await
            .unwrap()
    }

    #[test]
    fn owner_is_a_hash_or_empty() {
        assert_eq!(owner_of(None), "");
        assert_eq!(owner_of(Some("  ")), "");
        let a = owner_of(Some("sk-ogr-a"));
        assert_eq!(a.len(), 32);
        assert_ne!(a, owner_of(Some("sk-ogr-b")));
        assert_eq!(a, owner_of(Some(" sk-ogr-a ")));
    }

    #[tokio::test]
    async fn chain_rebuilds_history_oldest_first() {
        let s = store().await;
        let o = owner_of(Some("k"));
        s.put(&rec("r1", None, &o, 60)).await.unwrap();
        s.put(&rec("r2", Some("r1"), &o, 60)).await.unwrap();
        s.put(&rec("r3", Some("r2"), &o, 60)).await.unwrap();
        let chain = s.chain("r3", &o).await.unwrap();
        assert_eq!(
            chain.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["r1", "r2", "r3"]
        );
        let h = history(&chain);
        assert_eq!(h.len(), 6);
        assert_eq!(h[0]["content"], "q-r1");
        assert_eq!(h[5]["content"][0]["text"], "a-r3");
        // A middle link continues from there.
        assert_eq!(s.chain("r2", &o).await.unwrap().len(), 2);
    }

    // Upstream `ReadAuthorizedChain`: another caller reads nothing.
    #[tokio::test]
    async fn another_owner_expired_or_broken_links_are_not_found() {
        let s = store().await;
        let o = owner_of(Some("k"));
        s.put(&rec("r1", None, &o, 60)).await.unwrap();
        s.put(&rec("r2", Some("r1"), &o, 60)).await.unwrap();
        assert!(matches!(
            s.chain("r2", &owner_of(Some("other"))).await,
            Err(StoreError::NotFound(id)) if id == "r2"
        ));
        assert!(matches!(
            s.chain("nope", &o).await,
            Err(StoreError::NotFound(id)) if id == "nope"
        ));
        // An expired ancestor breaks the chain.
        s.put(&rec("r1", None, &o, -1)).await.unwrap();
        assert!(matches!(
            s.chain("r2", &o).await,
            Err(StoreError::NotFound(id)) if id == "r1"
        ));
        // A deleted ancestor too.
        s.put(&rec("r3", Some("gone"), &o, 60)).await.unwrap();
        assert!(matches!(
            s.chain("r3", &o).await,
            Err(StoreError::NotFound(id)) if id == "gone"
        ));
        assert!(s.get("r1", &o).await.unwrap().is_none());
        assert!(s.get("r2", &o).await.unwrap().is_some());
        assert!(s.get("r2", "").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_purge_and_counts() {
        let s = store().await;
        s.put(&rec("a", None, "", 60)).await.unwrap();
        s.put(&rec("b", None, "", -5)).await.unwrap();
        s.put(&rec("c", None, "x", 60)).await.unwrap();
        assert_eq!(s.counts().await.unwrap(), (2, 1));
        assert!(!s.delete("c", "").await.unwrap());
        assert!(s.delete("c", "x").await.unwrap());
        assert!(!s.delete("b", "").await.unwrap(), "expired reads as gone");
        assert_eq!(s.purge_expired().await.unwrap(), 1);
        assert_eq!(s.counts().await.unwrap(), (1, 0));
        assert_eq!(s.clear().await.unwrap(), 1);
    }

    #[test]
    fn a_chain_with_a_gap_is_refused() {
        let o = "";
        let a = rec("a", None, o, 60);
        let c = rec("c", Some("b"), o, 60);
        assert!(matches!(
            check_chain(&[a, c], "c", o, now_unix()),
            Err(StoreError::NotFound(id)) if id == "b"
        ));
    }
}
