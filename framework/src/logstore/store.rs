//! SQLite log store: schema, writes, search and statistics
//! (Bifrost `framework/logstore/{sqlite,rdb}.go`).
//!
//! Timestamps are stored as integer unix milliseconds (indexed, cheap to bucket);
//! JSON payload columns are stored as TEXT. Column names follow Bifrost's
//! `logs` / `mcp_tool_logs` tables.

use std::path::Path;
use std::str::FromStr;

use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous,
};
use sqlx::{AssertSqlSafe, QueryBuilder, Row, Sqlite, SqlitePool};

use super::model::*;

pub type Result<T> = std::result::Result<T, sqlx::Error>;

/// Handle to the logs database (`<app_dir>/logs.db`). Cheap to clone.
#[derive(Clone, Debug)]
pub struct LogStore {
    pool: SqlitePool,
}

const SCHEMA: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS logs (
        id TEXT PRIMARY KEY,
        parent_request_id TEXT,
        timestamp INTEGER NOT NULL,
        object_type TEXT NOT NULL,
        provider TEXT NOT NULL DEFAULT '',
        model TEXT NOT NULL DEFAULT '',
        alias TEXT,
        number_of_retries INTEGER NOT NULL DEFAULT 0,
        fallback_index INTEGER NOT NULL DEFAULT 0,
        selected_key_id TEXT NOT NULL DEFAULT '',
        selected_key_name TEXT NOT NULL DEFAULT '',
        virtual_key_id TEXT,
        virtual_key_name TEXT,
        routing_rule_id TEXT,
        routing_rule_name TEXT,
        routing_engines_used TEXT,
        tool_call_names TEXT,
        session_id TEXT,
        user_id TEXT,
        user_name TEXT,
        team_id TEXT,
        team_name TEXT,
        customer_id TEXT,
        customer_name TEXT,
        business_unit_id TEXT,
        business_unit_name TEXT,
        project_id TEXT,
        project_name TEXT,
        user_agent TEXT,
        app TEXT,
        client_ip TEXT,
        input_history TEXT,
        output_message TEXT,
        embedding_input TEXT,
        embedding_output TEXT,
        params TEXT,
        tools TEXT,
        tool_calls TEXT,
        content_summary TEXT NOT NULL DEFAULT '',
        latency REAL,
        token_usage TEXT,
        prompt_tokens INTEGER NOT NULL DEFAULT 0,
        completion_tokens INTEGER NOT NULL DEFAULT 0,
        total_tokens INTEGER NOT NULL DEFAULT 0,
        cached_read_tokens INTEGER NOT NULL DEFAULT 0,
        cost REAL,
        cache_debug TEXT,
        guardrail_debug TEXT,
        status TEXT NOT NULL,
        stop_reason TEXT,
        error_details TEXT,
        stream INTEGER NOT NULL DEFAULT 0,
        raw_request TEXT NOT NULL DEFAULT '',
        raw_response TEXT NOT NULL DEFAULT '',
        metadata TEXT,
        is_large_payload_request INTEGER NOT NULL DEFAULT 0,
        is_large_payload_response INTEGER NOT NULL DEFAULT 0,
        content_hidden INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL
    )"#,
    "CREATE INDEX IF NOT EXISTS idx_logs_timestamp ON logs(timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_logs_ts_provider_status ON logs(timestamp, provider, status)",
    "CREATE INDEX IF NOT EXISTS idx_logs_model ON logs(model)",
    "CREATE INDEX IF NOT EXISTS idx_logs_status ON logs(status)",
    "CREATE INDEX IF NOT EXISTS idx_logs_parent_request_id ON logs(parent_request_id)",
    "CREATE INDEX IF NOT EXISTS idx_logs_vk_ts ON logs(virtual_key_id, timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_logs_team_ts ON logs(team_id, timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_logs_customer_ts ON logs(customer_id, timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_logs_user_ts ON logs(user_id, timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_logs_session_id ON logs(session_id) WHERE session_id IS NOT NULL",
    r#"CREATE TABLE IF NOT EXISTS mcp_tool_logs (
        id TEXT PRIMARY KEY,
        request_id TEXT NOT NULL DEFAULT '',
        llm_request_id TEXT,
        session_id TEXT,
        timestamp INTEGER NOT NULL,
        tool_name TEXT NOT NULL,
        server_label TEXT NOT NULL DEFAULT '',
        virtual_key_id TEXT,
        virtual_key_name TEXT,
        user_id TEXT,
        user_name TEXT,
        team_id TEXT,
        team_name TEXT,
        customer_id TEXT,
        customer_name TEXT,
        business_unit_id TEXT,
        project_id TEXT,
        project_name TEXT,
        user_agent TEXT,
        app TEXT,
        client_ip TEXT,
        arguments TEXT,
        result TEXT,
        error_details TEXT,
        latency REAL,
        cost REAL,
        status TEXT NOT NULL,
        metadata TEXT,
        created_at INTEGER NOT NULL
    )"#,
    "CREATE INDEX IF NOT EXISTS idx_mcp_logs_timestamp ON mcp_tool_logs(timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_mcp_logs_tool_name ON mcp_tool_logs(tool_name)",
    "CREATE INDEX IF NOT EXISTS idx_mcp_logs_server_label ON mcp_tool_logs(server_label)",
    "CREATE INDEX IF NOT EXISTS idx_mcp_logs_request_id ON mcp_tool_logs(request_id)",
    "CREATE INDEX IF NOT EXISTS idx_mcp_logs_llm_request_id ON mcp_tool_logs(llm_request_id)",
];

/// `logs` columns added after its first release.
const ADDED_COLUMNS: &[(&str, &str)] = &[
    ("model_router_id", "TEXT"),
    ("model_router_name", "TEXT"),
    ("complexity_tier", "TEXT"),
    ("complexity_mechanism", "TEXT"),
    ("complexity_score", "REAL"),
    ("routing_engine_logs", "TEXT"),
];

async fn add_columns(pool: &SqlitePool) -> Result<()> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT name FROM pragma_table_info('logs')")
        .fetch_all(pool)
        .await?;
    for (name, kind) in ADDED_COLUMNS {
        if rows.iter().all(|(n,)| n != name) {
            let sql = format!("ALTER TABLE logs ADD COLUMN {name} {kind}");
            if let Err(e) = sqlx::query(AssertSqlSafe(sql)).execute(pool).await
                // Another process opening the same file added it first.
                && !e.to_string().contains("duplicate column")
            {
                return Err(e);
            }
        }
    }
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_logs_model_router_id ON logs(model_router_id) WHERE model_router_id IS NOT NULL",
    )
    .execute(pool)
    .await?;
    Ok(())
}

const LOG_COLUMNS: &[&str] = &[
    "id",
    "parent_request_id",
    "timestamp",
    "object_type",
    "provider",
    "model",
    "alias",
    "number_of_retries",
    "fallback_index",
    "selected_key_id",
    "selected_key_name",
    "virtual_key_id",
    "virtual_key_name",
    "routing_rule_id",
    "routing_rule_name",
    "model_router_id",
    "model_router_name",
    "complexity_tier",
    "complexity_mechanism",
    "complexity_score",
    "routing_engine_logs",
    "routing_engines_used",
    "tool_call_names",
    "session_id",
    "user_id",
    "user_name",
    "team_id",
    "team_name",
    "customer_id",
    "customer_name",
    "business_unit_id",
    "business_unit_name",
    "project_id",
    "project_name",
    "user_agent",
    "app",
    "client_ip",
    "input_history",
    "output_message",
    "embedding_input",
    "embedding_output",
    "params",
    "tools",
    "tool_calls",
    "content_summary",
    "latency",
    "token_usage",
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "cached_read_tokens",
    "cost",
    "cache_debug",
    "guardrail_debug",
    "status",
    "stop_reason",
    "error_details",
    "stream",
    "raw_request",
    "raw_response",
    "metadata",
    "is_large_payload_request",
    "is_large_payload_response",
    "content_hidden",
    "created_at",
];

const MCP_COLUMNS: &[&str] = &[
    "id",
    "request_id",
    "llm_request_id",
    "session_id",
    "timestamp",
    "tool_name",
    "server_label",
    "virtual_key_id",
    "virtual_key_name",
    "user_id",
    "user_name",
    "team_id",
    "team_name",
    "customer_id",
    "customer_name",
    "business_unit_id",
    "project_id",
    "project_name",
    "user_agent",
    "app",
    "client_ip",
    "arguments",
    "result",
    "error_details",
    "latency",
    "cost",
    "status",
    "metadata",
    "created_at",
];

/// Statuses that count as finished for rates and averages.
const TERMINAL: &str = "('success','error','cancelled')";

pub(crate) fn ms(t: &DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

pub(crate) fn from_ms(v: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(v).single().unwrap_or_default()
}

fn json_text(v: &Option<Value>) -> Option<String> {
    v.as_ref().map(|v| v.to_string())
}

fn csv(v: &Option<Vec<String>>) -> Option<String> {
    v.as_ref().filter(|v| !v.is_empty()).map(|v| v.join(","))
}

fn get_json(row: &SqliteRow, col: &str) -> Option<Value> {
    row.try_get::<Option<String>, _>(col)
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn get_opt(row: &SqliteRow, col: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(col).ok().flatten()
}

fn get_str(row: &SqliteRow, col: &str) -> String {
    get_opt(row, col).unwrap_or_default()
}

fn get_i64(row: &SqliteRow, col: &str) -> i64 {
    row.try_get::<Option<i64>, _>(col)
        .ok()
        .flatten()
        .unwrap_or(0)
}

fn get_f64(row: &SqliteRow, col: &str) -> Option<f64> {
    row.try_get::<Option<f64>, _>(col).ok().flatten()
}

fn split_csv(s: Option<String>) -> Option<Vec<String>> {
    s.filter(|s| !s.is_empty())
        .map(|s| s.split(',').map(String::from).collect())
}

fn log_from_row(row: &SqliteRow) -> Log {
    Log {
        id: get_str(row, "id"),
        parent_request_id: get_opt(row, "parent_request_id"),
        timestamp: from_ms(get_i64(row, "timestamp")),
        object: get_str(row, "object_type"),
        provider: get_str(row, "provider"),
        model: get_str(row, "model"),
        alias: get_opt(row, "alias"),
        number_of_retries: get_i64(row, "number_of_retries"),
        fallback_index: get_i64(row, "fallback_index"),
        selected_key_id: get_str(row, "selected_key_id"),
        selected_key_name: get_str(row, "selected_key_name"),
        virtual_key_id: get_opt(row, "virtual_key_id"),
        virtual_key_name: get_opt(row, "virtual_key_name"),
        routing_rule_id: get_opt(row, "routing_rule_id"),
        routing_rule_name: get_opt(row, "routing_rule_name"),
        model_router_id: get_opt(row, "model_router_id"),
        model_router_name: get_opt(row, "model_router_name"),
        complexity_tier: get_opt(row, "complexity_tier"),
        complexity_mechanism: get_opt(row, "complexity_mechanism"),
        complexity_score: get_f64(row, "complexity_score"),
        routing_engine_logs: get_opt(row, "routing_engine_logs"),
        session_id: get_opt(row, "session_id"),
        user_id: get_opt(row, "user_id"),
        user_name: get_opt(row, "user_name"),
        team_id: get_opt(row, "team_id"),
        team_name: get_opt(row, "team_name"),
        customer_id: get_opt(row, "customer_id"),
        customer_name: get_opt(row, "customer_name"),
        business_unit_id: get_opt(row, "business_unit_id"),
        business_unit_name: get_opt(row, "business_unit_name"),
        project_id: get_opt(row, "project_id"),
        project_name: get_opt(row, "project_name"),
        user_agent: get_opt(row, "user_agent"),
        app: get_opt(row, "app"),
        client_ip: get_opt(row, "client_ip"),
        routing_engines_used: split_csv(get_opt(row, "routing_engines_used")),
        tool_call_names: split_csv(get_opt(row, "tool_call_names")),
        input_history: get_json(row, "input_history"),
        output_message: get_json(row, "output_message"),
        embedding_input: get_json(row, "embedding_input"),
        embedding_output: get_json(row, "embedding_output"),
        params: get_json(row, "params"),
        tools: get_json(row, "tools"),
        tool_calls: get_json(row, "tool_calls"),
        content_summary: get_str(row, "content_summary"),
        latency: get_f64(row, "latency"),
        token_usage: get_json(row, "token_usage"),
        cost: get_f64(row, "cost"),
        cache_debug: get_json(row, "cache_debug"),
        guardrail_debug: get_json(row, "guardrail_debug"),
        status: get_str(row, "status"),
        stop_reason: get_opt(row, "stop_reason"),
        error_details: get_json(row, "error_details"),
        stream: get_i64(row, "stream") != 0,
        raw_request: get_str(row, "raw_request"),
        raw_response: get_str(row, "raw_response"),
        metadata: get_json(row, "metadata"),
        is_large_payload_request: get_i64(row, "is_large_payload_request") != 0,
        is_large_payload_response: get_i64(row, "is_large_payload_response") != 0,
        content_hidden: get_i64(row, "content_hidden") != 0,
        created_at: from_ms(get_i64(row, "created_at")),
        ..Default::default()
    }
}

fn mcp_from_row(row: &SqliteRow) -> McpToolLog {
    McpToolLog {
        id: get_str(row, "id"),
        request_id: get_str(row, "request_id"),
        llm_request_id: get_opt(row, "llm_request_id"),
        session_id: get_opt(row, "session_id"),
        timestamp: from_ms(get_i64(row, "timestamp")),
        tool_name: get_str(row, "tool_name"),
        server_label: get_str(row, "server_label"),
        virtual_key_id: get_opt(row, "virtual_key_id"),
        virtual_key_name: get_opt(row, "virtual_key_name"),
        user_id: get_opt(row, "user_id"),
        user_name: get_opt(row, "user_name"),
        team_id: get_opt(row, "team_id"),
        team_name: get_opt(row, "team_name"),
        customer_id: get_opt(row, "customer_id"),
        customer_name: get_opt(row, "customer_name"),
        business_unit_id: get_opt(row, "business_unit_id"),
        project_id: get_opt(row, "project_id"),
        project_name: get_opt(row, "project_name"),
        user_agent: get_opt(row, "user_agent"),
        app: get_opt(row, "app"),
        client_ip: get_opt(row, "client_ip"),
        arguments: get_json(row, "arguments"),
        result: get_json(row, "result"),
        error_details: get_json(row, "error_details"),
        latency: get_f64(row, "latency"),
        cost: get_f64(row, "cost"),
        status: get_str(row, "status"),
        metadata: get_json(row, "metadata"),
        created_at: from_ms(get_i64(row, "created_at")),
    }
}

fn insert_sql(table: &str, cols: &[&str]) -> String {
    let placeholders = vec!["?"; cols.len()].join(",");
    format!(
        "INSERT OR REPLACE INTO {table} ({}) VALUES ({placeholders})",
        cols.join(",")
    )
}

// ------------------------------------------------------------ filter SQL

fn push_in(qb: &mut QueryBuilder<Sqlite>, col: &str, vals: &[String]) {
    if vals.is_empty() {
        return;
    }
    qb.push(format!(" AND {col} IN ("));
    let mut sep = qb.separated(",");
    for v in vals {
        sep.push_bind(v.clone());
    }
    qb.push(")");
}

pub(crate) fn push_log_filters(qb: &mut QueryBuilder<Sqlite>, f: &SearchFilters) {
    qb.push(" WHERE 1=1");
    if let Some(id) = &f.request_id {
        // Exact lookup on the primary key bypasses every other filter (Bifrost semantics).
        qb.push(" AND id = ").push_bind(id.clone());
        return;
    }
    push_in(qb, "provider", &f.providers);
    push_in(qb, "model", &f.models);
    push_in(qb, "alias", &f.aliases);
    push_in(qb, "status", &f.status);
    push_in(qb, "object_type", &f.objects);
    push_in(qb, "selected_key_id", &f.selected_key_ids);
    push_in(qb, "virtual_key_id", &f.virtual_key_ids);
    push_in(qb, "routing_rule_id", &f.routing_rule_ids);
    push_in(qb, "model_router_id", &f.model_router_ids);
    push_in(qb, "complexity_tier", &f.complexity_tiers);
    push_in(qb, "complexity_mechanism", &f.complexity_mechanisms);
    push_in(qb, "team_id", &f.team_ids);
    push_in(qb, "customer_id", &f.customer_ids);
    push_in(qb, "user_id", &f.user_ids);
    push_in(qb, "business_unit_id", &f.business_unit_ids);
    push_in(qb, "project_id", &f.project_ids);
    push_in(qb, "stop_reason", &f.stop_reasons);
    push_in(qb, "app", &f.apps);
    push_in(qb, "user_agent", &f.user_agents);
    if !f.tool_call_names.is_empty() {
        qb.push(" AND (");
        for (i, n) in f.tool_call_names.iter().enumerate() {
            if i > 0 {
                qb.push(" OR ");
            }
            qb.push("(',' || COALESCE(tool_call_names,'') || ',') LIKE ")
                .push_bind(format!("%,{n},%"));
        }
        qb.push(")");
    }
    if let Some(p) = &f.parent_request_id {
        qb.push(" AND parent_request_id = ").push_bind(p.clone());
    }
    if let Some(s) = &f.session_id {
        qb.push(" AND session_id = ").push_bind(s.clone());
    }
    if let Some(t) = &f.start_time {
        qb.push(" AND timestamp >= ").push_bind(ms(t));
    }
    if let Some(t) = &f.end_time {
        qb.push(" AND timestamp <= ").push_bind(ms(t));
    }
    if let Some(v) = f.min_latency {
        qb.push(" AND latency >= ").push_bind(v);
    }
    if let Some(v) = f.max_latency {
        qb.push(" AND latency <= ").push_bind(v);
    }
    if let Some(v) = f.min_tokens {
        qb.push(" AND total_tokens >= ").push_bind(v);
    }
    if let Some(v) = f.max_tokens {
        qb.push(" AND total_tokens <= ").push_bind(v);
    }
    if let Some(v) = f.min_cost {
        qb.push(" AND cost >= ").push_bind(v);
    }
    if let Some(v) = f.max_cost {
        qb.push(" AND cost <= ").push_bind(v);
    }
    if f.missing_cost_only {
        qb.push(" AND cost IS NULL AND status = 'success'");
    }
    if !f.guardrail_outcomes.is_empty() {
        qb.push(" AND (0");
        for o in &f.guardrail_outcomes {
            match o.as_str() {
                "blocked" => {
                    qb.push(
                        " OR COALESCE(json_array_length(guardrail_debug, '$.interventions'),0) > 0",
                    );
                }
                "detected" => {
                    qb.push(
                        " OR COALESCE(json_array_length(guardrail_debug, '$.detections'),0) > 0",
                    );
                }
                _ => {}
            }
        }
        qb.push(")");
    }
    if let Some(q) = &f.content_search {
        qb.push(" AND content_summary LIKE ")
            .push_bind(format!("%{}%", escape_like(q)))
            .push(" ESCAPE '\\'");
    }
    if f.roots_only {
        qb.push(" AND parent_request_id IS NULL");
    }
    for (key, vals) in &f.metadata {
        if vals.is_empty() {
            continue;
        }
        qb.push(" AND json_extract(metadata, ")
            .push_bind(format!("$.\"{}\"", key.replace('"', "")))
            .push(") IN (");
        let mut sep = qb.separated(",");
        for v in vals {
            sep.push_bind(v.clone());
        }
        qb.push(")");
    }
}

pub(crate) fn push_mcp_filters(qb: &mut QueryBuilder<Sqlite>, f: &McpSearchFilters) {
    qb.push(" WHERE 1=1");
    push_in(qb, "tool_name", &f.tool_names);
    push_in(qb, "server_label", &f.server_labels);
    push_in(qb, "status", &f.status);
    push_in(qb, "virtual_key_id", &f.virtual_key_ids);
    push_in(qb, "llm_request_id", &f.llm_request_ids);
    push_in(qb, "user_id", &f.user_ids);
    push_in(qb, "team_id", &f.team_ids);
    push_in(qb, "customer_id", &f.customer_ids);
    push_in(qb, "business_unit_id", &f.business_unit_ids);
    push_in(qb, "project_id", &f.project_ids);
    push_in(qb, "app", &f.apps);
    push_in(qb, "user_agent", &f.user_agents);
    if let Some(s) = &f.session_id {
        qb.push(" AND session_id = ").push_bind(s.clone());
    }
    if let Some(t) = &f.start_time {
        qb.push(" AND timestamp >= ").push_bind(ms(t));
    }
    if let Some(t) = &f.end_time {
        qb.push(" AND timestamp <= ").push_bind(ms(t));
    }
    if let Some(v) = f.min_latency {
        qb.push(" AND latency >= ").push_bind(v);
    }
    if let Some(v) = f.max_latency {
        qb.push(" AND latency <= ").push_bind(v);
    }
    if let Some(q) = &f.content_search {
        let pat = format!("%{}%", escape_like(q));
        qb.push(" AND (COALESCE(arguments,'') LIKE ")
            .push_bind(pat.clone())
            .push(" ESCAPE '\\' OR COALESCE(result,'') LIKE ")
            .push_bind(pat.clone())
            .push(" ESCAPE '\\' OR tool_name LIKE ")
            .push_bind(pat)
            .push(" ESCAPE '\\')");
    }
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn order_clause(p: &Pagination) -> String {
    let col = match p.sort_by.as_str() {
        "latency" => "latency",
        "tokens" => "total_tokens",
        "cost" => "cost",
        _ => "timestamp",
    };
    let dir = if p.order.eq_ignore_ascii_case("asc") {
        "ASC"
    } else {
        "DESC"
    };
    format!(" ORDER BY {col} {dir}, id {dir}")
}

impl LogStore {
    /// Open (creating if needed) the log database at `path`.
    pub async fn open(path: &Path) -> Result<Self> {
        let opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await?;
        Self::from_pool(pool).await
    }

    /// In-memory store for tests.
    pub async fn open_memory() -> Result<Self> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(opts)
            .await?;
        Self::from_pool(pool).await
    }

    pub async fn from_pool(pool: SqlitePool) -> Result<Self> {
        for stmt in SCHEMA {
            sqlx::query(*stmt).execute(&pool).await?;
        }
        add_columns(&pool).await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn ping(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.pool).await.is_ok()
    }

    // ------------------------------------------------------------ writes

    /// Insert (or replace) a batch of log rows and MCP tool log rows in one transaction.
    pub async fn write_batch(&self, logs: &[Log], mcp: &[McpToolLog]) -> Result<()> {
        if logs.is_empty() && mcp.is_empty() {
            return Ok(());
        }
        let log_sql = insert_sql("logs", LOG_COLUMNS);
        let mcp_sql = insert_sql("mcp_tool_logs", MCP_COLUMNS);
        let mut tx = self.pool.begin().await?;
        for l in logs {
            let tc = l.token_counts();
            sqlx::query(AssertSqlSafe(log_sql.as_str()))
                .bind(&l.id)
                .bind(&l.parent_request_id)
                .bind(ms(&l.timestamp))
                .bind(&l.object)
                .bind(&l.provider)
                .bind(&l.model)
                .bind(&l.alias)
                .bind(l.number_of_retries)
                .bind(l.fallback_index)
                .bind(&l.selected_key_id)
                .bind(&l.selected_key_name)
                .bind(&l.virtual_key_id)
                .bind(&l.virtual_key_name)
                .bind(&l.routing_rule_id)
                .bind(&l.routing_rule_name)
                .bind(&l.model_router_id)
                .bind(&l.model_router_name)
                .bind(&l.complexity_tier)
                .bind(&l.complexity_mechanism)
                .bind(l.complexity_score)
                .bind(&l.routing_engine_logs)
                .bind(csv(&l.routing_engines_used))
                .bind(csv(&l.tool_call_names))
                .bind(&l.session_id)
                .bind(&l.user_id)
                .bind(&l.user_name)
                .bind(&l.team_id)
                .bind(&l.team_name)
                .bind(&l.customer_id)
                .bind(&l.customer_name)
                .bind(&l.business_unit_id)
                .bind(&l.business_unit_name)
                .bind(&l.project_id)
                .bind(&l.project_name)
                .bind(&l.user_agent)
                .bind(&l.app)
                .bind(&l.client_ip)
                .bind(json_text(&l.input_history))
                .bind(json_text(&l.output_message))
                .bind(json_text(&l.embedding_input))
                .bind(json_text(&l.embedding_output))
                .bind(json_text(&l.params))
                .bind(json_text(&l.tools))
                .bind(json_text(&l.tool_calls))
                .bind(&l.content_summary)
                .bind(l.latency)
                .bind(json_text(&l.token_usage))
                .bind(tc.prompt)
                .bind(tc.completion)
                .bind(tc.total)
                .bind(tc.cached_read)
                .bind(l.cost)
                .bind(json_text(&l.cache_debug))
                .bind(json_text(&l.guardrail_debug))
                .bind(&l.status)
                .bind(&l.stop_reason)
                .bind(json_text(&l.error_details))
                .bind(l.stream as i64)
                .bind(&l.raw_request)
                .bind(&l.raw_response)
                .bind(json_text(&l.metadata))
                .bind(l.is_large_payload_request as i64)
                .bind(l.is_large_payload_response as i64)
                .bind(l.content_hidden as i64)
                .bind(ms(&l.created_at))
                .execute(&mut *tx)
                .await?;
        }
        for m in mcp {
            sqlx::query(AssertSqlSafe(mcp_sql.as_str()))
                .bind(&m.id)
                .bind(&m.request_id)
                .bind(&m.llm_request_id)
                .bind(&m.session_id)
                .bind(ms(&m.timestamp))
                .bind(&m.tool_name)
                .bind(&m.server_label)
                .bind(&m.virtual_key_id)
                .bind(&m.virtual_key_name)
                .bind(&m.user_id)
                .bind(&m.user_name)
                .bind(&m.team_id)
                .bind(&m.team_name)
                .bind(&m.customer_id)
                .bind(&m.customer_name)
                .bind(&m.business_unit_id)
                .bind(&m.project_id)
                .bind(&m.project_name)
                .bind(&m.user_agent)
                .bind(&m.app)
                .bind(&m.client_ip)
                .bind(json_text(&m.arguments))
                .bind(json_text(&m.result))
                .bind(json_text(&m.error_details))
                .bind(m.latency)
                .bind(m.cost)
                .bind(&m.status)
                .bind(json_text(&m.metadata))
                .bind(ms(&m.created_at))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await
    }

    pub async fn insert_log(&self, log: &Log) -> Result<()> {
        self.write_batch(std::slice::from_ref(log), &[]).await
    }

    pub async fn insert_mcp_log(&self, log: &McpToolLog) -> Result<()> {
        self.write_batch(&[], std::slice::from_ref(log)).await
    }

    pub async fn delete_logs(&self, ids: &[String]) -> Result<u64> {
        delete_ids(&self.pool, "logs", ids).await
    }

    pub async fn delete_mcp_logs(&self, ids: &[String]) -> Result<u64> {
        delete_ids(&self.pool, "mcp_tool_logs", ids).await
    }

    /// Retention: delete rows older than `cutoff` from both tables.
    pub async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> Result<u64> {
        let a = sqlx::query("DELETE FROM logs WHERE timestamp < ?")
            .bind(ms(&cutoff))
            .execute(&self.pool)
            .await?
            .rows_affected();
        let b = sqlx::query("DELETE FROM mcp_tool_logs WHERE timestamp < ?")
            .bind(ms(&cutoff))
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(a + b)
    }

    // ------------------------------------------------------------- reads

    pub async fn get_log(&self, id: &str) -> Result<Option<Log>> {
        let row = sqlx::query("SELECT * FROM logs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(log_from_row))
    }

    pub async fn get_mcp_log(&self, id: &str) -> Result<Option<McpToolLog>> {
        let row = sqlx::query("SELECT * FROM mcp_tool_logs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(mcp_from_row))
    }

    pub async fn has_logs(&self) -> Result<bool> {
        let (n,): (i64,) = sqlx::query_as("SELECT EXISTS(SELECT 1 FROM logs)")
            .fetch_one(&self.pool)
            .await?;
        Ok(n != 0)
    }

    pub async fn has_mcp_logs(&self) -> Result<bool> {
        let (n,): (i64,) = sqlx::query_as("SELECT EXISTS(SELECT 1 FROM mcp_tool_logs)")
            .fetch_one(&self.pool)
            .await?;
        Ok(n != 0)
    }

    /// Search logs: one page plus total count and window stats (Bifrost `SearchLogs`).
    pub async fn search(&self, f: &SearchFilters, p: &Pagination) -> Result<SearchResult> {
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM logs");
        push_log_filters(&mut qb, f);
        qb.push(order_clause(p));
        qb.push(" LIMIT ")
            .push_bind(p.limit)
            .push(" OFFSET ")
            .push_bind(p.offset);
        let rows = qb.build().fetch_all(&self.pool).await?;
        let mut logs: Vec<Log> = rows.iter().map(log_from_row).collect();

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM logs");
        push_log_filters(&mut qb, f);
        let total: i64 = qb.build_query_scalar().fetch_one(&self.pool).await?;

        if f.roots_only && !logs.is_empty() {
            self.attach_child_aggregates(&mut logs).await?;
        }

        let stats = self.stats(f).await?;
        let has_logs = total > 0 || self.has_logs().await?;
        Ok(SearchResult {
            logs,
            pagination: Pagination {
                total_count: total,
                ..p.clone()
            },
            stats,
            has_logs,
        })
    }

    async fn attach_child_aggregates(&self, logs: &mut [Log]) -> Result<()> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT parent_request_id, COUNT(*), TOTAL(cost), COALESCE(SUM(total_tokens),0) FROM logs WHERE parent_request_id IN (",
        );
        let mut sep = qb.separated(",");
        for l in logs.iter() {
            sep.push_bind(l.id.clone());
        }
        qb.push(") GROUP BY parent_request_id");
        let rows = qb.build().fetch_all(&self.pool).await?;
        for r in rows {
            let pid: String = r.try_get(0)?;
            if let Some(l) = logs.iter_mut().find(|l| l.id == pid) {
                l.child_count = r.try_get(1)?;
                l.children_cost = r.try_get(2)?;
                l.children_tokens = r.try_get(3)?;
            }
        }
        Ok(())
    }

    /// Aggregate stats over the filtered window (Bifrost `GetStats`).
    pub async fn stats(&self, f: &SearchFilters) -> Result<SearchStats> {
        let mut qb = QueryBuilder::<Sqlite>::new(format!(
            "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN status IN {TERMINAL} THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN status = 'success' THEN 1 ELSE 0 END),0),
                AVG(CASE WHEN status IN {TERMINAL} THEN latency END),
                COALESCE(SUM(CASE WHEN status IN {TERMINAL} THEN total_tokens ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN status IN {TERMINAL} THEN prompt_tokens ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN status IN {TERMINAL} THEN completion_tokens ELSE 0 END),0),
                TOTAL(CASE WHEN status IN {TERMINAL} THEN cost END),
                COALESCE(SUM(CASE WHEN status IN {TERMINAL} AND parent_request_id IS NULL THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN parent_request_id IS NULL AND (status = 'success'
                    OR id IN (SELECT parent_request_id FROM logs c WHERE c.parent_request_id IS NOT NULL AND c.status = 'success'))
                    THEN 1 ELSE 0 END),0)
             FROM logs"
        ));
        push_log_filters(&mut qb, f);
        let r = qb.build().fetch_one(&self.pool).await?;
        let total: i64 = r.try_get(0)?;
        let completed: i64 = r.try_get(1)?;
        let success: i64 = r.try_get(2)?;
        let avg_latency: Option<f64> = r.try_get(3)?;
        let roots: i64 = r.try_get(8)?;
        let root_success: i64 = r.try_get(9)?;
        let success_rate = if completed > 0 {
            success as f64 / completed as f64 * 100.0
        } else {
            0.0
        };
        Ok(SearchStats {
            total_requests: total,
            success_rate,
            user_facing_success_rate: if roots > 0 {
                (root_success.min(roots)) as f64 / roots as f64 * 100.0
            } else {
                success_rate
            },
            user_facing_total_requests: roots,
            average_latency: avg_latency.unwrap_or(0.0),
            total_tokens: r.try_get(4)?,
            prompt_tokens: r.try_get(5)?,
            completion_tokens: r.try_get(6)?,
            total_cost: r.try_get(7)?,
        })
    }

    /// Logs sharing a session id (oldest first unless `order` is `desc`).
    pub async fn session_logs(
        &self,
        session_id: &str,
        limit: i64,
        offset: i64,
        order: &str,
    ) -> Result<(Vec<Log>, i64)> {
        let dir = if order.eq_ignore_ascii_case("desc") {
            "DESC"
        } else {
            "ASC"
        };
        let sql = format!(
            "SELECT * FROM logs WHERE session_id = ? ORDER BY timestamp {dir}, id {dir} LIMIT ? OFFSET ?"
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(session_id)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await?;
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM logs WHERE session_id = ?")
            .bind(session_id)
            .fetch_one(&self.pool)
            .await?;
        Ok((rows.iter().map(log_from_row).collect(), count))
    }

    /// `(count, total_cost, total_tokens, first_ts_ms, last_ts_ms)` for a session.
    pub async fn session_summary(
        &self,
        session_id: &str,
    ) -> Result<(i64, f64, i64, Option<i64>, Option<i64>)> {
        let r = sqlx::query(
            "SELECT COUNT(*), TOTAL(cost), COALESCE(SUM(total_tokens),0), MIN(timestamp), MAX(timestamp)
             FROM logs WHERE session_id = ?",
        )
        .bind(session_id)
        .fetch_one(&self.pool)
        .await?;
        Ok((
            r.try_get(0)?,
            r.try_get(1)?,
            r.try_get(2)?,
            r.try_get(3)?,
            r.try_get(4)?,
        ))
    }

    // ------------------------------------------------------------ MCP logs

    pub async fn search_mcp(
        &self,
        f: &McpSearchFilters,
        p: &Pagination,
    ) -> Result<McpSearchResult> {
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM mcp_tool_logs");
        push_mcp_filters(&mut qb, f);
        let col = match p.sort_by.as_str() {
            "latency" => "latency",
            "cost" => "cost",
            _ => "timestamp",
        };
        let dir = if p.order.eq_ignore_ascii_case("asc") {
            "ASC"
        } else {
            "DESC"
        };
        qb.push(format!(" ORDER BY {col} {dir}, id {dir} LIMIT "))
            .push_bind(p.limit)
            .push(" OFFSET ")
            .push_bind(p.offset);
        let rows = qb.build().fetch_all(&self.pool).await?;
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM mcp_tool_logs");
        push_mcp_filters(&mut qb, f);
        let total: i64 = qb.build_query_scalar().fetch_one(&self.pool).await?;
        let has_logs = total > 0 || self.has_mcp_logs().await?;
        Ok(McpSearchResult {
            logs: rows.iter().map(mcp_from_row).collect(),
            pagination: Pagination {
                total_count: total,
                ..p.clone()
            },
            has_logs,
        })
    }

    pub async fn mcp_stats(&self, f: &McpSearchFilters) -> Result<McpStats> {
        let mut qb = QueryBuilder::<Sqlite>::new(format!(
            "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN status = 'success' THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN status = 'cancelled' THEN 1 ELSE 0 END),0),
                AVG(CASE WHEN status IN {TERMINAL} THEN latency END),
                TOTAL(cost)
             FROM mcp_tool_logs"
        ));
        push_mcp_filters(&mut qb, f);
        let r = qb.build().fetch_one(&self.pool).await?;
        let success: i64 = r.try_get(1)?;
        let error: i64 = r.try_get(2)?;
        let cancelled: i64 = r.try_get(3)?;
        let finished = success + error + cancelled;
        Ok(McpStats {
            total_executions: r.try_get(0)?,
            success_count: success,
            error_count: error,
            cancelled_count: cancelled,
            success_rate: if finished > 0 {
                success as f64 / finished as f64 * 100.0
            } else {
                0.0
            },
            average_latency: r.try_get::<Option<f64>, _>(4)?.unwrap_or(0.0),
            total_cost: r.try_get(5)?,
        })
    }
}

async fn delete_ids(pool: &SqlitePool, table: &str, ids: &[String]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut total = 0;
    for chunk in ids.chunks(500) {
        let mut qb = QueryBuilder::<Sqlite>::new(format!("DELETE FROM {table} WHERE id IN ("));
        let mut sep = qb.separated(",");
        for id in chunk {
            sep.push_bind(id.clone());
        }
        qb.push(")");
        total += qb.build().execute(pool).await?.rows_affected();
    }
    Ok(total)
}
