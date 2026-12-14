//! Findings in the gateway's database: what the guardrails flagged, kept for
//! a person to review. Each side (the local detectors, Ngila) is marked
//! `correct`, `false_positive` or `false_negative`. A mistake in the user's
//! own lists is theirs to fix.
//!
//! The engine hands each finding to [`FindingStore`] ([`FindingSink`]).
//! Reviewed findings are labelled data: `export` gives them as JSON lines.

use crate::service::Domain;
use async_trait::async_trait;

// Mixed historical findings retain both sides. New evaluations emit separate
// rows. Routine allows are visible only in the decisions API.
fn scope(domain: Domain) -> &'static str {
    match domain {
        Domain::Legacy => "kind <> 'routine'",
        Domain::Content => "kind IN ('content','mixed')",
        Domain::Permissions => "kind IN ('permission','routine','mixed')",
    }
}

use ogr_framework::db::{SqlitePool, sqlx};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
// Dynamic SQL below is fixed fragments and `?` placeholders; every value is bound.
use sqlx::{AssertSqlSafe, Row};

use ogr_guardrails::findings::{FindingSink, NewFinding};

/// Settings key: how many days findings are kept.
pub const RETENTION_KEY: &str = "findings_retention_days";
pub const DEFAULT_RETENTION_DAYS: i64 = 30;
/// Purge at most this often (ms).
const PURGE_EVERY_MS: i64 = 60 * 60 * 1000;

pub async fn ensure_schema(db: &SqlitePool) -> Result<(), sqlx::Error> {
    for stmt in [
        "CREATE TABLE IF NOT EXISTS guardrail_findings (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            created_at INTEGER NOT NULL,
            surface TEXT NOT NULL,
            session TEXT,
            point TEXT NOT NULL,
            decision TEXT NOT NULL,
            policies TEXT NOT NULL,
            data TEXT NOT NULL,
            local_verdict TEXT,
            ngila_verdict TEXT,
            note TEXT,
            reviewed_at INTEGER,
            handled_by TEXT NOT NULL DEFAULT ''
        )",
        "CREATE INDEX IF NOT EXISTS guardrail_findings_created ON guardrail_findings (created_at)",
    ] {
        sqlx::query(stmt).execute(db).await?;
    }
    // Tables from before these columns (unreleased builds).
    for stmt in [
        "ALTER TABLE guardrail_findings ADD COLUMN handled_by TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE guardrail_findings ADD COLUMN kind TEXT",
    ] {
        if let Err(e) = sqlx::query(stmt).execute(db).await
            && !e.to_string().contains("duplicate column")
        {
            return Err(e);
        }
    }
    // Use the recorded provider, never the current policy name or tool point.
    sqlx::query("UPDATE guardrail_findings SET kind=CASE
        WHEN NOT EXISTS (SELECT 1 FROM json_each(data, '$.local') WHERE json_extract(value,'$.provider')='agent-action') THEN 'content'
        WHEN EXISTS (SELECT 1 FROM json_each(data, '$.local') WHERE json_extract(value,'$.provider')!='agent-action')
          OR EXISTS (SELECT 1 FROM json_each(data,'$.ngila') WHERE json_extract(value,'$.escalation')=0) THEN 'mixed'
        ELSE 'permission' END WHERE kind IS NULL AND json_valid(data)").execute(db).await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS guardrail_findings_kind ON guardrail_findings(kind,created_at,id)").execute(db).await?;
    Ok(())
}

/// A reviewer's verdict on one side of a finding.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Correct,
    /// Flagged, blocked or asked about what was fine.
    FalsePositive,
    /// Let through what should have been caught.
    FalseNegative,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Self::Correct => "correct",
            Self::FalsePositive => "false_positive",
            Self::FalseNegative => "false_negative",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "correct" => Some(Self::Correct),
            "false_positive" => Some(Self::FalsePositive),
            "false_negative" => Some(Self::FalseNegative),
            _ => None,
        }
    }
}

/// The review of a finding.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Review {
    pub local: Option<Verdict>,
    pub ngila: Option<Verdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Unix ms; `None` until reviewed.
    pub reviewed_at: Option<i64>,
}

/// A stored finding.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub id: i64,
    /// Unix ms.
    pub created_at: i64,
    #[serde(flatten)]
    pub finding: NewFinding,
    pub review: Review,
}

/// Which findings to list.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FindingFilter {
    pub reviewed: Option<bool>,
    /// Comma-separated decisions (`hard_block,soft_block`).
    pub decision: Option<String>,
    pub policy: Option<String>,
    /// Comma-separated surfaces.
    pub surface: Option<String>,
    /// Comma-separated: `user_block`, `user_allow`, `user_ask`, `builtin`,
    /// `ngila` (any of them).
    pub handled_by: Option<String>,
    /// Unix ms, inclusive.
    pub from: Option<i64>,
    /// Unix ms, exclusive.
    pub to: Option<i64>,
    /// Text search over the content and results.
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

fn some<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// A batch review. A side left out stays as it is; `null` clears it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReviewRequest {
    pub ids: Vec<i64>,
    #[serde(default, deserialize_with = "some")]
    pub local: Option<Option<Verdict>>,
    #[serde(default, deserialize_with = "some")]
    pub ngila: Option<Option<Verdict>>,
    #[serde(default, deserialize_with = "some")]
    pub note: Option<Option<String>>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Stores findings and runs the queries on them.
pub struct FindingStore {
    db: SqlitePool,
    last_purge: std::sync::atomic::AtomicI64,
}

impl FindingStore {
    pub fn new(db: SqlitePool) -> Self {
        Self {
            db,
            last_purge: std::sync::atomic::AtomicI64::new(0),
        }
    }

    pub async fn retention_days(&self) -> i64 {
        crate::store::get_setting(&self.db, RETENTION_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_RETENTION_DAYS)
    }

    pub async fn set_retention_days(&self, days: i64) -> Result<(), sqlx::Error> {
        crate::store::set_setting(&self.db, RETENTION_KEY, &days.to_string()).await?;
        self.purge().await.map(|_| ())
    }

    /// Delete findings older than the retention. Returns how many.
    pub async fn purge(&self) -> Result<u64, sqlx::Error> {
        let days = self.retention_days().await;
        let now = now_ms();
        self.last_purge
            .store(now, std::sync::atomic::Ordering::Relaxed);
        if days <= 0 {
            return Ok(0);
        }
        let r = sqlx::query("DELETE FROM guardrail_findings WHERE created_at < ?")
            .bind(now - days * 86_400_000)
            .execute(&self.db)
            .await?;
        Ok(r.rows_affected())
    }

    pub async fn insert(&self, f: &NewFinding) -> Result<i64, sqlx::Error> {
        if now_ms() - self.last_purge.load(std::sync::atomic::Ordering::Relaxed) > PURGE_EVERY_MS {
            self.purge().await?;
        }
        let data = serde_json::to_string(f).unwrap_or_default();
        let policies = serde_json::to_string(&f.policies).unwrap_or_default();
        // `,user_block,ngila,`: matched with LIKE '%,x,%'.
        let handled_by = format!(
            ",{},",
            f.handled_by
                .iter()
                .map(|h| h.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        let r = sqlx::query(
            "INSERT INTO guardrail_findings (created_at, surface, session, point, decision, policies, data, handled_by,kind)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?,?)",
        )
        .bind(now_ms())
        .bind(&f.origin.surface)
        .bind(f.origin.session.clone())
        .bind(&f.point)
        .bind(f.decision.as_str())
        .bind(policies)
        .bind(data)
        .bind(handled_by)
        .bind(if f.routine {"routine"} else if f.permission {"permission"} else {"content"})
        .execute(&self.db)
        .await?;
        Ok(r.last_insert_rowid())
    }

    pub async fn list(&self, f: &FindingFilter) -> Result<(Vec<Finding>, i64), sqlx::Error> {
        self.list_in(Domain::Legacy, f).await
    }
    pub async fn list_in(
        &self,
        domain: Domain,
        f: &FindingFilter,
    ) -> Result<(Vec<Finding>, i64), sqlx::Error> {
        let (clause, binds) = where_clause(domain, f);
        let mut count = sqlx::query_scalar::<_, i64>(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM guardrail_findings{clause}"
        )));
        for b in &binds {
            count = match b {
                Bind::I(v) => count.bind(*v),
                Bind::S(v) => count.bind(v.clone()),
            };
        }
        let total = count.fetch_one(&self.db).await?;
        let limit = f.limit.unwrap_or(50).clamp(1, 1000);
        let offset = f.offset.unwrap_or(0).max(0);
        let sql = format!(
            "SELECT {COLUMNS} FROM guardrail_findings{clause} ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut q = sqlx::query(AssertSqlSafe(sql.as_str()));
        for b in &binds {
            q = match b {
                Bind::I(v) => q.bind(*v),
                Bind::S(v) => q.bind(v.clone()),
            };
        }
        let rows = q.bind(limit).bind(offset).fetch_all(&self.db).await?;
        Ok((rows.iter().filter_map(row_to_finding).collect(), total))
    }

    pub async fn get(&self, id: i64) -> Result<Option<Finding>, sqlx::Error> {
        self.get_in(Domain::Legacy, id).await
    }
    pub async fn get_in(&self, domain: Domain, id: i64) -> Result<Option<Finding>, sqlx::Error> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM guardrail_findings WHERE id = ? AND {}",
            scope(domain)
        )))
        .bind(id)
        .fetch_optional(&self.db)
        .await?;
        Ok(row.as_ref().and_then(row_to_finding))
    }

    /// Apply a review to every finding in `ids`. Returns how many changed.
    pub async fn review(&self, r: &ReviewRequest) -> Result<u64, sqlx::Error> {
        self.review_in(Domain::Legacy, r).await
    }
    pub async fn review_in(&self, domain: Domain, r: &ReviewRequest) -> Result<u64, sqlx::Error> {
        let filter = scope(domain);
        if r.ids.is_empty() {
            return Ok(0);
        }
        let mut sets = vec!["reviewed_at = ?".to_string()];
        let mut binds: Vec<Option<String>> = Vec::new();
        if let Some(v) = &r.local {
            sets.push("local_verdict = ?".into());
            binds.push(v.map(|v| v.as_str().to_string()));
        }
        if let Some(v) = &r.ngila {
            sets.push("ngila_verdict = ?".into());
            binds.push(v.map(|v| v.as_str().to_string()));
        }
        if let Some(n) = &r.note {
            sets.push("note = ?".into());
            binds.push(n.clone().filter(|n| !n.trim().is_empty()));
        }
        let marks = vec!["?"; r.ids.len()].join(",");
        let sql = format!(
            "UPDATE guardrail_findings SET {} WHERE {filter} AND id IN ({marks})",
            sets.join(", ")
        );
        let mut q = sqlx::query(AssertSqlSafe(sql.as_str())).bind(now_ms());
        for b in binds {
            q = q.bind(b);
        }
        for id in &r.ids {
            q = q.bind(*id);
        }
        let changed = q.execute(&self.db).await?.rows_affected();
        // Cleared on both sides and no note: not reviewed any more.
        let sql = format!(
            "UPDATE guardrail_findings SET reviewed_at = NULL WHERE {filter} AND id IN ({marks})
               AND local_verdict IS NULL AND ngila_verdict IS NULL AND note IS NULL"
        );
        let mut q = sqlx::query(AssertSqlSafe(sql.as_str()));
        for id in &r.ids {
            q = q.bind(*id);
        }
        q.execute(&self.db).await?;
        Ok(changed)
    }
}

#[async_trait]
impl FindingSink for FindingStore {
    fn include_routine_permissions(&self) -> bool {
        true
    }
    async fn record(&self, finding: NewFinding) {
        if let Err(e) = self.insert(&finding).await {
            tracing::warn!(error = %e, "could not store a guardrail finding");
        }
    }
}

const COLUMNS: &str = "id, created_at, data, local_verdict, ngila_verdict, note, reviewed_at";

fn row_to_finding(row: &sqlx::sqlite::SqliteRow) -> Option<Finding> {
    let data: String = row.get(2);
    let finding: NewFinding = match serde_json::from_str(&data) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(error = %e, "skipping unreadable guardrail finding");
            return None;
        }
    };
    let verdict = |i: usize| {
        row.get::<Option<String>, _>(i)
            .as_deref()
            .and_then(Verdict::parse)
    };
    Some(Finding {
        id: row.get(0),
        created_at: row.get(1),
        finding,
        review: Review {
            local: verdict(3),
            ngila: verdict(4),
            note: row.get(5),
            reviewed_at: row.get(6),
        },
    })
}

enum Bind {
    I(i64),
    S(String),
}

fn list_of(s: &Option<String>) -> Vec<String> {
    s.as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn where_clause(domain: Domain, f: &FindingFilter) -> (String, Vec<Bind>) {
    let mut parts: Vec<String> = vec![scope(domain).into()];
    let mut binds = Vec::new();
    match f.reviewed {
        Some(true) => parts.push("reviewed_at IS NOT NULL".into()),
        Some(false) => parts.push("reviewed_at IS NULL".into()),
        None => {}
    }
    for (col, vals) in [
        ("decision", list_of(&f.decision)),
        ("surface", list_of(&f.surface)),
    ] {
        if !vals.is_empty() {
            parts.push(format!("{col} IN ({})", vec!["?"; vals.len()].join(",")));
            binds.extend(vals.into_iter().map(Bind::S));
        }
    }
    let handled = list_of(&f.handled_by);
    if !handled.is_empty() {
        parts.push(format!(
            "({})",
            vec!["handled_by LIKE ?"; handled.len()].join(" OR ")
        ));
        binds.extend(handled.into_iter().map(|h| Bind::S(format!("%,{h},%"))));
    }
    if let Some(p) = f.policy.as_deref().filter(|p| !p.is_empty()) {
        // `policies` is a JSON array of names.
        parts.push("policies LIKE ?".into());
        binds.push(Bind::S(format!("%{}%", Value::String(p.into()))));
    }
    if let Some(from) = f.from {
        parts.push("created_at >= ?".into());
        binds.push(Bind::I(from));
    }
    if let Some(to) = f.to {
        parts.push("created_at < ?".into());
        binds.push(Bind::I(to));
    }
    if let Some(q) = f.q.as_deref().filter(|q| !q.is_empty()) {
        parts.push("(data LIKE ? OR note LIKE ?)".into());
        let pat = format!("%{q}%");
        binds.push(Bind::S(pat.clone()));
        binds.push(Bind::S(pat));
    }
    (format!(" WHERE {}", parts.join(" AND ")), binds)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn old_records_are_classified_by_provider_not_policy_name() {
        let db = ogr_framework::db::open_memory().await.unwrap();
        ensure_schema(&db).await.unwrap();
        for (id, providers) in [
            (1, vec!["agent-action"]),
            (2, vec!["regex"]),
            (3, vec!["regex", "agent-action"]),
        ] {
            let local = providers
                .iter()
                .map(|p| serde_json::json!({"provider":p}))
                .collect::<Vec<_>>();
            sqlx::query("INSERT INTO guardrail_findings (id,created_at,surface,point,decision,policies,data,note) VALUES (?,0,'sdk','tool_call','hard_block','[]',?,'keep')").bind(id).bind(serde_json::json!({"local":local}).to_string()).execute(&db).await.unwrap();
        }
        ensure_schema(&db).await.unwrap();
        ensure_schema(&db).await.unwrap();
        let kinds: Vec<String> =
            sqlx::query_scalar("SELECT kind FROM guardrail_findings WHERE note='keep' ORDER BY id")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(kinds, ["permission", "content", "mixed"]);
    }
}
