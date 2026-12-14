//! Agent Logs: one `request` row per gateway operation plus one `event` row per
//! stream event / push notification, sharing the operation's `request_id`
//! (Bifrost `logstore.AgentLog`, `ListAgentLogHistory`, …).
//!
//! The table lives in the log database (`logs.db`) next to `logs` and
//! `mcp_tool_logs`. Timestamps are unix milliseconds; JSON bodies are TEXT.

use std::collections::HashMap;

use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::sqlite::SqliteRow;
use sqlx::{QueryBuilder, Row, Sqlite, SqlitePool};

pub type Result<T> = std::result::Result<T, sqlx::Error>;

/// Max list page size.
pub const MAX_LIMIT: i64 = 1000;
/// Characters of `request_body` returned as the list `input` preview.
const PREVIEW_CHARS: i64 = 1024;

const SCHEMA: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS agent_logs (
        id TEXT PRIMARY KEY,
        timestamp INTEGER NOT NULL,
        record_kind TEXT NOT NULL,
        operation TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL,
        agent_name TEXT NOT NULL,
        user_id TEXT, user_name TEXT,
        virtual_key_id TEXT, virtual_key_name TEXT,
        team_id TEXT, team_name TEXT,
        customer_id TEXT, customer_name TEXT,
        business_unit_id TEXT, business_unit_name TEXT,
        project_id TEXT, project_name TEXT,
        request_id TEXT NOT NULL,
        trace_id TEXT,
        task_id TEXT, context_id TEXT, message_id TEXT,
        request_message_id TEXT, response_message_id TEXT,
        artifact_id TEXT, push_config_id TEXT, delivery_id TEXT, attempt_id TEXT,
        event_sequence INTEGER, event_type TEXT, task_state TEXT,
        downstream_transport TEXT, upstream_transport TEXT,
        latency REAL, upstream_latency REAL, overhead_latency REAL,
        content_type TEXT,
        raw_request TEXT, raw_response TEXT,
        request_body TEXT, response_body TEXT, event_body TEXT,
        error_details TEXT, plugin_logs TEXT
    )"#,
    "CREATE INDEX IF NOT EXISTS idx_agent_logs_timestamp ON agent_logs(timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_agent_logs_request_id ON agent_logs(request_id)",
    "CREATE INDEX IF NOT EXISTS idx_agent_logs_context_id ON agent_logs(context_id)",
    "CREATE INDEX IF NOT EXISTS idx_agent_logs_task_id ON agent_logs(task_id)",
    "CREATE INDEX IF NOT EXISTS idx_agent_logs_agent_name ON agent_logs(agent_name)",
];

/// One `agent_logs` row (request or event).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentLog {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub record_kind: String,
    pub operation: String,
    pub status: String,
    pub agent_name: String,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub virtual_key_id: Option<String>,
    pub virtual_key_name: Option<String>,
    pub team_id: Option<String>,
    pub team_name: Option<String>,
    pub customer_id: Option<String>,
    pub customer_name: Option<String>,
    pub business_unit_id: Option<String>,
    pub business_unit_name: Option<String>,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub request_id: String,
    pub trace_id: Option<String>,
    pub task_id: Option<String>,
    pub context_id: Option<String>,
    pub message_id: Option<String>,
    pub request_message_id: Option<String>,
    pub response_message_id: Option<String>,
    pub artifact_id: Option<String>,
    pub push_config_id: Option<String>,
    pub delivery_id: Option<String>,
    pub attempt_id: Option<String>,
    pub event_sequence: Option<i64>,
    pub event_type: Option<String>,
    pub task_state: Option<String>,
    pub downstream_transport: Option<String>,
    pub upstream_transport: Option<String>,
    pub latency: Option<f64>,
    pub upstream_latency: Option<f64>,
    pub overhead_latency: Option<f64>,
    pub content_type: Option<String>,
    /// Base64 transport bytes (raw capture).
    pub raw_request: Option<String>,
    pub raw_response: Option<String>,
    pub request_body: Option<String>,
    pub response_body: Option<String>,
    pub event_body: Option<String>,
    /// `OgrError` JSON.
    pub error_details: Option<String>,
    pub plugin_logs: Option<String>,
}

pub const KIND_REQUEST: &str = "request";
pub const KIND_EVENT: &str = "event";
pub const STATUS_SUCCESS: &str = "success";
pub const STATUS_ERROR: &str = "error";

const COLUMNS: &[&str] = &[
    "id",
    "timestamp",
    "record_kind",
    "operation",
    "status",
    "agent_name",
    "user_id",
    "user_name",
    "virtual_key_id",
    "virtual_key_name",
    "team_id",
    "team_name",
    "customer_id",
    "customer_name",
    "business_unit_id",
    "business_unit_name",
    "project_id",
    "project_name",
    "request_id",
    "trace_id",
    "task_id",
    "context_id",
    "message_id",
    "request_message_id",
    "response_message_id",
    "artifact_id",
    "push_config_id",
    "delivery_id",
    "attempt_id",
    "event_sequence",
    "event_type",
    "task_state",
    "downstream_transport",
    "upstream_transport",
    "latency",
    "upstream_latency",
    "overhead_latency",
    "content_type",
    "raw_request",
    "raw_response",
    "request_body",
    "response_body",
    "event_body",
    "error_details",
    "plugin_logs",
];

/// Summary fields (no bodies) — the list endpoint adds `input`.
const SUMMARY_SKIP: &[&str] = &[
    "raw_request",
    "raw_response",
    "request_body",
    "response_body",
    "event_body",
    "plugin_logs",
];

fn ts(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

fn from_row(r: &SqliteRow) -> AgentLog {
    let s = |k: &str| r.try_get::<Option<String>, _>(k).ok().flatten();
    AgentLog {
        id: r.get("id"),
        timestamp: ts(r.get("timestamp")),
        record_kind: r.get("record_kind"),
        operation: r.get("operation"),
        status: r.get("status"),
        agent_name: r.get("agent_name"),
        user_id: s("user_id"),
        user_name: s("user_name"),
        virtual_key_id: s("virtual_key_id"),
        virtual_key_name: s("virtual_key_name"),
        team_id: s("team_id"),
        team_name: s("team_name"),
        customer_id: s("customer_id"),
        customer_name: s("customer_name"),
        business_unit_id: s("business_unit_id"),
        business_unit_name: s("business_unit_name"),
        project_id: s("project_id"),
        project_name: s("project_name"),
        request_id: r.get("request_id"),
        trace_id: s("trace_id"),
        task_id: s("task_id"),
        context_id: s("context_id"),
        message_id: s("message_id"),
        request_message_id: s("request_message_id"),
        response_message_id: s("response_message_id"),
        artifact_id: s("artifact_id"),
        push_config_id: s("push_config_id"),
        delivery_id: s("delivery_id"),
        attempt_id: s("attempt_id"),
        event_sequence: r.try_get::<Option<i64>, _>("event_sequence").ok().flatten(),
        event_type: s("event_type"),
        task_state: s("task_state"),
        downstream_transport: s("downstream_transport"),
        upstream_transport: s("upstream_transport"),
        latency: r.try_get::<Option<f64>, _>("latency").ok().flatten(),
        upstream_latency: r
            .try_get::<Option<f64>, _>("upstream_latency")
            .ok()
            .flatten(),
        overhead_latency: r
            .try_get::<Option<f64>, _>("overhead_latency")
            .ok()
            .flatten(),
        content_type: s("content_type"),
        raw_request: s("raw_request"),
        raw_response: s("raw_response"),
        request_body: s("request_body"),
        response_body: s("response_body"),
        event_body: s("event_body"),
        error_details: s("error_details"),
        plugin_logs: s("plugin_logs"),
    }
}

fn strip_nulls(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        o.retain(|_, x| !x.is_null());
    }
}

impl AgentLog {
    /// `AgentLogSummary` JSON (metadata only), with `input` preview when given.
    pub fn summary_json(&self, input: Option<String>) -> Value {
        let mut v = self.detail_json();
        if let Some(o) = v.as_object_mut() {
            for k in SUMMARY_SKIP {
                o.remove(*k);
            }
            o.remove("error_details");
            if let Some(i) = input {
                o.insert("input".into(), Value::String(i));
            }
        }
        v
    }

    /// `AgentLogDetail` JSON (bodies included, `error_details` parsed).
    pub fn detail_json(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        if let Some(e) = &self.error_details {
            v["error_details"] = serde_json::from_str(e).unwrap_or(Value::Null);
        }
        strip_nulls(&mut v);
        v
    }
}

/// Filters for every history query (Bifrost `AgentLogHistoryFilter`).
#[derive(Debug, Clone, Default)]
pub struct HistoryFilter {
    pub agent_name: Vec<String>,
    pub operation: Vec<String>,
    pub user_id: Vec<String>,
    pub virtual_key_id: Vec<String>,
    pub team_id: Vec<String>,
    pub customer_id: Vec<String>,
    pub business_unit_id: Vec<String>,
    pub project_id: Vec<String>,
    pub status: Vec<String>,
    pub record_kind: Vec<String>,
    pub event_type: Vec<String>,
    pub task_state: Vec<String>,
    pub request_id: String,
    pub trace_id: String,
    pub task_id: String,
    pub context_id: String,
    pub push_config_id: String,
    pub delivery_id: String,
    pub attempt_id: String,
    pub search: String,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub group_sessions: bool,
}

#[derive(Debug, Clone)]
pub struct Page {
    pub limit: i64,
    pub offset: i64,
    pub sort_by: String,
    pub order: String,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            limit: 50,
            offset: 0,
            sort_by: "timestamp".into(),
            order: "desc".into(),
        }
    }
}

const SEARCH_COLUMNS: &[&str] = &[
    "id",
    "agent_name",
    "operation",
    "task_id",
    "context_id",
    "request_id",
    "trace_id",
    "message_id",
    "request_message_id",
    "response_message_id",
    "artifact_id",
    "error_details",
];

fn push_in(qb: &mut QueryBuilder<Sqlite>, col: &str, values: &[String]) {
    qb.push(format!(" AND {col} IN ("));
    let mut sep = qb.separated(", ");
    for v in values {
        sep.push_bind(v.clone());
    }
    qb.push(")");
}

/// Append the shared WHERE clauses (after a `WHERE 1=1`).
fn apply_filters(qb: &mut QueryBuilder<Sqlite>, f: &HistoryFilter) {
    let requests_only = f.record_kind.iter().any(|k| k == KIND_REQUEST);
    for (col, v) in [
        ("request_id", &f.request_id),
        ("trace_id", &f.trace_id),
        ("task_id", &f.task_id),
        ("context_id", &f.context_id),
        ("push_config_id", &f.push_config_id),
        ("delivery_id", &f.delivery_id),
        ("attempt_id", &f.attempt_id),
    ] {
        if !v.is_empty() {
            qb.push(format!(" AND {col} = ")).push_bind(v.clone());
        }
    }
    for (col, v) in [
        ("agent_name", &f.agent_name),
        ("operation", &f.operation),
        ("user_id", &f.user_id),
        ("virtual_key_id", &f.virtual_key_id),
        ("team_id", &f.team_id),
        ("customer_id", &f.customer_id),
        ("business_unit_id", &f.business_unit_id),
        ("project_id", &f.project_id),
        ("status", &f.status),
        ("record_kind", &f.record_kind),
    ] {
        if !v.is_empty() {
            push_in(qb, col, v);
        }
    }
    if !f.event_type.is_empty() {
        if requests_only {
            // Request rows carry no event type: match their child events.
            qb.push(
                " AND request_id IN (SELECT request_id FROM agent_logs WHERE record_kind = 'event'",
            );
            push_in(qb, "event_type", &f.event_type);
            qb.push(")");
        } else {
            push_in(qb, "event_type", &f.event_type);
        }
    }
    if !f.task_state.is_empty() {
        if requests_only {
            // Latest state-bearing row of each operation (request or event).
            qb.push(
                " AND request_id IN (SELECT request_id FROM (SELECT request_id, task_state, \
                 ROW_NUMBER() OVER (PARTITION BY request_id ORDER BY COALESCE(event_sequence, -1) DESC, timestamp DESC, id DESC) AS rn \
                 FROM agent_logs WHERE task_state IS NOT NULL) WHERE rn = 1",
            );
            push_in(qb, "task_state", &f.task_state);
            qb.push(")");
        } else {
            push_in(qb, "task_state", &f.task_state);
        }
    }
    if let Some(s) = f.start_time {
        qb.push(" AND timestamp >= ")
            .push_bind(s.timestamp_millis());
    }
    if let Some(e) = f.end_time {
        qb.push(" AND timestamp <= ")
            .push_bind(e.timestamp_millis());
    }
    let search = f.search.trim().to_lowercase();
    if !search.is_empty() {
        let needle = format!("%{search}%");
        let pred = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push("(");
            for (i, c) in SEARCH_COLUMNS.iter().enumerate() {
                if i > 0 {
                    qb.push(" OR ");
                }
                qb.push(format!("LOWER({c}) LIKE "))
                    .push_bind(needle.clone());
            }
            qb.push(")");
        };
        qb.push(" AND (");
        pred(qb);
        if requests_only {
            qb.push(" OR request_id IN (SELECT request_id FROM agent_logs WHERE ");
            pred(qb);
            qb.push(")");
        }
        qb.push(")");
    }
}

/// Root-of-session restriction for grouped listing: keep the earliest
/// matching request per context (rows without a context stay independent).
fn apply_session_roots(qb: &mut QueryBuilder<Sqlite>, f: &HistoryFilter) {
    qb.push(
        " AND (context_id IS NULL OR context_id = '' OR id IN (SELECT id FROM (SELECT id, \
         ROW_NUMBER() OVER (PARTITION BY context_id ORDER BY timestamp ASC, id ASC) AS rn \
         FROM agent_logs WHERE context_id IS NOT NULL AND context_id <> ''",
    );
    apply_filters(qb, f);
    qb.push(") WHERE rn = 1))");
}

#[derive(Clone, Debug)]
pub struct AgentLogStore {
    pool: SqlitePool,
}

impl AgentLogStore {
    pub async fn new(pool: SqlitePool) -> Result<Self> {
        for s in SCHEMA {
            sqlx::query(*s).execute(&pool).await?;
        }
        Ok(Self { pool })
    }

    pub async fn open_memory() -> Result<Self> {
        Self::new(ogr_framework::db::open_memory().await?).await
    }

    pub async fn insert(&self, rows: &[AgentLog]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for chunk in rows.chunks(20) {
            let mut qb = QueryBuilder::<Sqlite>::new(format!(
                "INSERT OR IGNORE INTO agent_logs ({}) ",
                COLUMNS.join(", ")
            ));
            qb.push_values(chunk, |mut b, l| {
                b.push_bind(l.id.clone())
                    .push_bind(l.timestamp.timestamp_millis())
                    .push_bind(l.record_kind.clone())
                    .push_bind(l.operation.clone())
                    .push_bind(l.status.clone())
                    .push_bind(l.agent_name.clone())
                    .push_bind(l.user_id.clone())
                    .push_bind(l.user_name.clone())
                    .push_bind(l.virtual_key_id.clone())
                    .push_bind(l.virtual_key_name.clone())
                    .push_bind(l.team_id.clone())
                    .push_bind(l.team_name.clone())
                    .push_bind(l.customer_id.clone())
                    .push_bind(l.customer_name.clone())
                    .push_bind(l.business_unit_id.clone())
                    .push_bind(l.business_unit_name.clone())
                    .push_bind(l.project_id.clone())
                    .push_bind(l.project_name.clone())
                    .push_bind(l.request_id.clone())
                    .push_bind(l.trace_id.clone())
                    .push_bind(l.task_id.clone())
                    .push_bind(l.context_id.clone())
                    .push_bind(l.message_id.clone())
                    .push_bind(l.request_message_id.clone())
                    .push_bind(l.response_message_id.clone())
                    .push_bind(l.artifact_id.clone())
                    .push_bind(l.push_config_id.clone())
                    .push_bind(l.delivery_id.clone())
                    .push_bind(l.attempt_id.clone())
                    .push_bind(l.event_sequence)
                    .push_bind(l.event_type.clone())
                    .push_bind(l.task_state.clone())
                    .push_bind(l.downstream_transport.clone())
                    .push_bind(l.upstream_transport.clone())
                    .push_bind(l.latency)
                    .push_bind(l.upstream_latency)
                    .push_bind(l.overhead_latency)
                    .push_bind(l.content_type.clone())
                    .push_bind(l.raw_request.clone())
                    .push_bind(l.raw_response.clone())
                    .push_bind(l.request_body.clone())
                    .push_bind(l.response_body.clone())
                    .push_bind(l.event_body.clone())
                    .push_bind(l.error_details.clone())
                    .push_bind(l.plugin_logs.clone());
            });
            qb.build().execute(&mut *tx).await?;
        }
        tx.commit().await
    }

    pub async fn get(&self, id: &str) -> Result<Option<AgentLog>> {
        let r = sqlx::query("SELECT * FROM agent_logs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.as_ref().map(from_row))
    }

    /// Paged summaries plus pagination JSON (`{logs, pagination}`).
    pub async fn list(&self, filter: &HistoryFilter, page: &Page) -> Result<(Vec<Value>, Value)> {
        let mut f = filter.clone();
        if f.group_sessions {
            f.record_kind = vec![KIND_REQUEST.into()];
        }
        let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM agent_logs WHERE 1=1");
        apply_filters(&mut count, &f);
        if f.group_sessions {
            apply_session_roots(&mut count, &f);
        }
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;

        let cols: Vec<&str> = COLUMNS
            .iter()
            .copied()
            .filter(|c| !SUMMARY_SKIP.contains(c))
            .collect();
        let mut q = QueryBuilder::<Sqlite>::new(format!(
            "SELECT {}, substr(request_body, 1, {PREVIEW_CHARS}) AS input, NULL AS raw_request, NULL AS raw_response, \
             NULL AS request_body, NULL AS response_body, NULL AS event_body, NULL AS plugin_logs FROM agent_logs WHERE 1=1",
            cols.join(", ")
        ));
        apply_filters(&mut q, &f);
        if f.group_sessions {
            apply_session_roots(&mut q, &f);
        }
        let dir = if page.order == "asc" { "ASC" } else { "DESC" };
        if page.sort_by == "latency" {
            q.push(format!(
                " ORDER BY latency IS NULL, latency {dir}, id {dir}"
            ));
        } else {
            q.push(format!(" ORDER BY timestamp {dir}, id {dir}"));
        }
        q.push(" LIMIT ")
            .push_bind(page.limit)
            .push(" OFFSET ")
            .push_bind(page.offset);
        let rows = q.build().fetch_all(&self.pool).await?;
        let logs: Vec<AgentLog> = rows.iter().map(from_row).collect();
        let inputs: Vec<Option<String>> = rows
            .iter()
            .map(|r| r.try_get::<Option<String>, _>("input").ok().flatten())
            .collect();
        let mut out: Vec<Value> = logs
            .iter()
            .zip(inputs)
            .map(|(l, i)| l.summary_json(i))
            .collect();
        if f.group_sessions {
            let ctxs: Vec<String> = logs.iter().filter_map(|l| l.context_id.clone()).collect();
            if !ctxs.is_empty() {
                let mut cq = QueryBuilder::<Sqlite>::new(
                    "SELECT context_id, COUNT(*) AS n FROM agent_logs WHERE 1=1",
                );
                apply_filters(&mut cq, &f);
                push_in(&mut cq, "context_id", &ctxs);
                cq.push(" GROUP BY context_id");
                let counts: HashMap<String, i64> = cq
                    .build()
                    .fetch_all(&self.pool)
                    .await?
                    .iter()
                    .map(|r| (r.get::<String, _>("context_id"), r.get::<i64, _>("n")))
                    .collect();
                for (v, l) in out.iter_mut().zip(&logs) {
                    if let Some(c) = &l.context_id {
                        v["session_child_count"] = json!(counts.get(c).copied().unwrap_or(1) - 1);
                    }
                }
            }
        }
        let pagination = json!({
            "limit": page.limit,
            "offset": page.offset,
            "sort_by": page.sort_by,
            "order": page.order,
            "total_count": total,
        });
        Ok((out, pagination))
    }

    async fn rows_for_requests(&self, request_ids: &[String]) -> Result<Vec<AgentLog>> {
        if request_ids.is_empty() {
            return Ok(vec![]);
        }
        let mut q = QueryBuilder::<Sqlite>::new("SELECT * FROM agent_logs WHERE 1=1");
        push_in(&mut q, "request_id", request_ids);
        q.push(" ORDER BY timestamp ASC, COALESCE(event_sequence, -1) ASC, id ASC");
        Ok(q.build()
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(from_row)
            .collect())
    }

    fn operation_json(request: &AgentLog, rows: &[AgentLog]) -> Value {
        let mut v = request.detail_json();
        v["events"] = Value::Array(
            rows.iter()
                .filter(|r| r.record_kind == KIND_EVENT && r.request_id == request.request_id)
                .map(AgentLog::detail_json)
                .collect(),
        );
        v
    }

    /// Hydrated operations (`AgentLogOperationResponse`).
    pub async fn list_operations(
        &self,
        filter: &HistoryFilter,
        page: &Page,
    ) -> Result<(Vec<Value>, Value)> {
        let mut f = filter.clone();
        f.record_kind = vec![KIND_REQUEST.into()];
        let (summaries, pagination) = self.list(&f, page).await?;
        let ids: Vec<String> = summaries
            .iter()
            .filter_map(|s| s["request_id"].as_str().map(String::from))
            .collect();
        let rows = self.rows_for_requests(&ids).await?;
        let mut out = Vec::new();
        for s in &summaries {
            let id = s["id"].as_str().unwrap_or_default();
            if let Some(req) = rows.iter().find(|r| r.id == id) {
                let mut op = Self::operation_json(req, &rows);
                if let Some(c) = s.get("session_child_count") {
                    op["session_child_count"] = c.clone();
                }
                out.push(op);
            }
        }
        Ok((out, pagination))
    }

    /// The request operation containing row `id`, with its events.
    pub async fn operation(&self, id: &str) -> Result<Option<Value>> {
        let Some(entry) = self.get(id).await? else {
            return Ok(None);
        };
        let rows = self
            .rows_for_requests(std::slice::from_ref(&entry.request_id))
            .await?;
        Ok(rows
            .iter()
            .find(|r| r.record_kind == KIND_REQUEST)
            .map(|req| Self::operation_json(req, &rows)))
    }

    /// Delete rows and every row sharing their request IDs.
    pub async fn delete(&self, ids: &[String]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut q = QueryBuilder::<Sqlite>::new(
            "DELETE FROM agent_logs WHERE request_id IN (SELECT request_id FROM agent_logs WHERE 1=1",
        );
        push_in(&mut q, "id", ids);
        q.push(")");
        let mut n = q.build().execute(&self.pool).await?.rows_affected();
        let mut q = QueryBuilder::<Sqlite>::new("DELETE FROM agent_logs WHERE 1=1");
        push_in(&mut q, "id", ids);
        n += q.build().execute(&self.pool).await?.rows_affected();
        Ok(n)
    }

    pub async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM agent_logs WHERE timestamp < ?")
            .bind(cutoff.timestamp_millis())
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    pub async fn stats(&self, filter: &HistoryFilter) -> Result<Value> {
        let mut q = QueryBuilder::<Sqlite>::new(
            "SELECT COUNT(*) AS total, COALESCE(SUM(CASE WHEN status = 'success' THEN 1 ELSE 0 END), 0) AS ok, \
             COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END), 0) AS err, COALESCE(AVG(latency), 0.0) AS avg \
             FROM agent_logs WHERE 1=1",
        );
        apply_filters(&mut q, filter);
        let r = q.build().fetch_one(&self.pool).await?;
        let (total, ok, err): (i64, i64, i64) = (r.get("total"), r.get("ok"), r.get("err"));
        let avg: f64 = r.try_get("avg").unwrap_or(0.0);
        let rate = if ok + err > 0 {
            ok as f64 / (ok + err) as f64 * 100.0
        } else {
            0.0
        };
        Ok(json!({
            "total_entries": total,
            "success_count": ok,
            "error_count": err,
            "success_rate": rate,
            "average_latency": avg,
        }))
    }

    pub async fn top_agents(&self, filter: &HistoryFilter, limit: i64) -> Result<Value> {
        let mut f = filter.clone();
        f.record_kind = vec![KIND_REQUEST.into()];
        let mut q = QueryBuilder::<Sqlite>::new(
            "SELECT agent_name, COUNT(*) AS n, COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END), 0) AS err, \
             COALESCE(AVG(latency), 0.0) AS avg FROM agent_logs WHERE 1=1",
        );
        apply_filters(&mut q, &f);
        q.push(" GROUP BY agent_name ORDER BY n DESC, agent_name ASC LIMIT ")
            .push_bind(limit);
        let rows = q.build().fetch_all(&self.pool).await?;
        let agents: Vec<Value> = rows
            .iter()
            .map(|r| {
                json!({
                    "agent_name": r.get::<String, _>("agent_name"),
                    "count": r.get::<i64, _>("n"),
                    "error_count": r.get::<i64, _>("err"),
                    "average_latency": r.try_get::<f64, _>("avg").unwrap_or(0.0),
                })
            })
            .collect();
        Ok(json!({ "agents": agents }))
    }

    pub async fn histogram(&self, filter: &HistoryFilter, bucket_seconds: i64) -> Result<Value> {
        let size = bucket_seconds.max(1);
        let ms = size * 1000;
        let mut q = QueryBuilder::<Sqlite>::new(format!(
            "SELECT (timestamp / {ms}) * {size} AS b, COUNT(*) AS n, \
             COALESCE(SUM(CASE WHEN status = 'success' THEN 1 ELSE 0 END), 0) AS ok, \
             COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END), 0) AS err FROM agent_logs WHERE 1=1"
        ));
        apply_filters(&mut q, filter);
        q.push(" GROUP BY b ORDER BY b");
        let rows = q.build().fetch_all(&self.pool).await?;
        let found: HashMap<i64, (i64, i64, i64)> = rows
            .iter()
            .map(|r| {
                (
                    r.get::<i64, _>("b"),
                    (r.get("n"), r.get("ok"), r.get("err")),
                )
            })
            .collect();
        let bucket = |t: i64, (n, ok, err): (i64, i64, i64)| {
            json!({
                "timestamp": ts(t * 1000).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "count": n, "success": ok, "error": err,
            })
        };
        let buckets: Vec<Value> = match (filter.start_time, filter.end_time) {
            (Some(s), Some(e)) if e > s => {
                let first = s.timestamp() / size * size;
                let last = e.timestamp() / size * size;
                let mut out = Vec::new();
                let mut t = first;
                while t <= last && out.len() < 10_000 {
                    out.push(bucket(t, found.get(&t).copied().unwrap_or_default()));
                    t += size;
                }
                out
            }
            _ => {
                let mut keys: Vec<_> = found.keys().copied().collect();
                keys.sort();
                keys.into_iter().map(|k| bucket(k, found[&k])).collect()
            }
        };
        Ok(json!({ "buckets": buckets, "bucket_size_seconds": size }))
    }

    /// Distinct `{id, name}` pairs per governance dimension.
    pub async fn filter_data(&self, dimensions: &[String], q: &str, limit: i64) -> Result<Value> {
        const DIMS: &[(&str, &str, &str)] = &[
            ("users", "user_id", "user_name"),
            ("virtual_keys", "virtual_key_id", "virtual_key_name"),
            ("teams", "team_id", "team_name"),
            ("customers", "customer_id", "customer_name"),
            ("business_units", "business_unit_id", "business_unit_name"),
            ("projects", "project_id", "project_name"),
        ];
        let mut out = serde_json::Map::new();
        let needle = q.trim().to_lowercase();
        for (dim, idc, namec) in DIMS {
            if !dimensions.is_empty() && !dimensions.iter().any(|d| d == dim) {
                continue;
            }
            let mut qb = QueryBuilder::<Sqlite>::new(format!(
                "SELECT DISTINCT {idc} AS id, {namec} AS name FROM agent_logs WHERE {idc} IS NOT NULL AND {idc} <> '' \
                 AND {namec} IS NOT NULL AND {namec} <> ''"
            ));
            if !needle.is_empty() {
                qb.push(format!(" AND LOWER({namec}) LIKE "))
                    .push_bind(format!("%{needle}%"));
            }
            qb.push(" ORDER BY name LIMIT ").push_bind(limit);
            let rows = qb.build().fetch_all(&self.pool).await?;
            let pairs: Vec<Value> = rows
                .iter()
                .map(
                    |r| json!({"id": r.get::<String, _>("id"), "name": r.get::<String, _>("name")}),
                )
                .collect();
            out.insert((*dim).to_string(), Value::Array(pairs));
        }
        Ok(Value::Object(out))
    }

    /// Distinct context IDs recorded for the given agents in a window (for the
    /// LLM/MCP logs "Agents" filter).
    pub async fn context_ids_for_agents(
        &self,
        agents: &[String],
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
    ) -> Result<Vec<String>> {
        let f = HistoryFilter {
            agent_name: agents.to_vec(),
            start_time: start,
            end_time: end,
            ..Default::default()
        };
        let mut q = QueryBuilder::<Sqlite>::new(
            "SELECT DISTINCT context_id FROM agent_logs WHERE context_id IS NOT NULL AND context_id <> ''",
        );
        apply_filters(&mut q, &f);
        q.push(" LIMIT 5000");
        Ok(q.build()
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|r| r.get("context_id"))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn row(
        id: &str,
        req: &str,
        kind: &str,
        status: &str,
        ctx: Option<&str>,
        mins_ago: i64,
    ) -> AgentLog {
        AgentLog {
            id: id.into(),
            request_id: req.into(),
            timestamp: Utc::now() - Duration::minutes(mins_ago),
            record_kind: kind.into(),
            operation: "SendMessage".into(),
            status: status.into(),
            agent_name: if id.starts_with('b') { "beta" } else { "alpha" }.into(),
            context_id: ctx.map(String::from),
            latency: Some(10.0 + mins_ago as f64),
            request_body: Some(r#"{"message":{"parts":[{"text":"hello"}]}}"#.into()),
            virtual_key_id: Some("vk1".into()),
            virtual_key_name: Some("Key 1".into()),
            ..Default::default()
        }
    }

    async fn seeded() -> AgentLogStore {
        let s = AgentLogStore::open_memory().await.unwrap();
        let mut ev = row("a1-e1", "a1", KIND_EVENT, STATUS_SUCCESS, Some("c1"), 1);
        ev.event_type = Some("status_update".into());
        ev.task_state = Some("completed".into());
        ev.event_sequence = Some(1);
        s.insert(&[
            row("a1", "a1", KIND_REQUEST, STATUS_SUCCESS, Some("c1"), 2),
            ev,
            row("a2", "a2", KIND_REQUEST, STATUS_ERROR, Some("c1"), 1),
            row("b1", "b1", KIND_REQUEST, STATUS_SUCCESS, None, 3),
        ])
        .await
        .unwrap();
        s
    }

    #[tokio::test]
    async fn list_group_hydrate_delete() {
        let s = seeded().await;
        let all = HistoryFilter::default();
        let (logs, p) = s.list(&all, &Page::default()).await.unwrap();
        assert_eq!(p["total_count"], 4);
        assert!(logs[0]["input"].as_str().unwrap().len() > 5);
        assert!(logs[0].get("request_body").is_none());

        let reqs = HistoryFilter {
            record_kind: vec![KIND_REQUEST.into()],
            task_state: vec!["completed".into()],
            ..Default::default()
        };
        let (logs, _) = s.list(&reqs, &Page::default()).await.unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0]["id"], "a1");

        let grouped = HistoryFilter {
            group_sessions: true,
            ..Default::default()
        };
        let (logs, p) = s.list(&grouped, &Page::default()).await.unwrap();
        assert_eq!(p["total_count"], 2, "c1 collapses to its root, b1 stays");
        let root = logs.iter().find(|l| l["id"] == "a1").unwrap();
        assert_eq!(root["session_child_count"], 1);

        let (ops, _) = s.list_operations(&all, &Page::default()).await.unwrap();
        assert_eq!(ops.len(), 3);
        let a1 = ops.iter().find(|o| o["id"] == "a1").unwrap();
        assert_eq!(a1["events"].as_array().unwrap().len(), 1);
        let op = s.operation("a1-e1").await.unwrap().unwrap();
        assert_eq!(op["id"], "a1");

        let st = s.stats(&all).await.unwrap();
        assert_eq!(st["total_entries"], 4);
        assert_eq!(st["error_count"], 1);
        let top = s.top_agents(&all, 10).await.unwrap();
        assert_eq!(top["agents"][0]["agent_name"], "alpha");
        assert_eq!(top["agents"][0]["count"], 2);
        let now = Utc::now();
        let h = s
            .histogram(
                &HistoryFilter {
                    start_time: Some(now - Duration::hours(1)),
                    end_time: Some(now),
                    ..Default::default()
                },
                60,
            )
            .await
            .unwrap();
        let total: i64 = h["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["count"].as_i64().unwrap())
            .sum();
        assert_eq!(total, 4);
        let fd = s.filter_data(&[], "", 100).await.unwrap();
        assert_eq!(fd["virtual_keys"][0]["name"], "Key 1");
        assert!(fd["teams"].as_array().unwrap().is_empty());
        let search = HistoryFilter {
            search: "BETA".into(),
            ..Default::default()
        };
        assert_eq!(s.list(&search, &Page::default()).await.unwrap().0.len(), 1);
        assert_eq!(
            s.context_ids_for_agents(&["alpha".into()], None, None)
                .await
                .unwrap(),
            ["c1"]
        );

        assert_eq!(s.delete(&["a1".into()]).await.unwrap(), 2);
        assert!(s.get("a1-e1").await.unwrap().is_none());
    }
}
