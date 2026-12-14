//! Persistence: relay configs (`relays` in the config database) and Relay
//! Logs (`relay_logs`, in `logs.db` when a log store is configured), with the
//! search, stats, histogram and filter-data queries behind the Relay Logs page
//! (Bifrost `framework/logstore/relaylogs.go`).

use std::collections::HashMap;

use chrono::{DateTime, TimeZone, Utc};
use ogr_framework::db::{
    SqlitePool,
    sqlx::{self, QueryBuilder, Row, Sqlite, sqlite::SqliteRow},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::RelayConfig;

pub type DbResult<T> = Result<T, sqlx::Error>;

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ================================================================ configs

pub async fn ensure_config_schema(db: &SqlitePool) -> DbResult<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS relays (
            name TEXT PRIMARY KEY,
            config TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub async fn list_relays(db: &SqlitePool) -> DbResult<Vec<RelayConfig>> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT config FROM relays ORDER BY name")
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(c,)| serde_json::from_str(&c).ok())
        .collect())
}

pub async fn insert_relay(db: &SqlitePool, cfg: &RelayConfig) -> DbResult<bool> {
    let now = now_rfc3339();
    let r = sqlx::query(
        "INSERT INTO relays (name, config, created_at, updated_at) VALUES (?, ?, ?, ?)
         ON CONFLICT(name) DO NOTHING",
    )
    .bind(&cfg.name)
    .bind(serde_json::to_string(cfg).unwrap_or_default())
    .bind(&now)
    .bind(&now)
    .execute(db)
    .await?;
    Ok(r.rows_affected() == 1)
}

pub async fn update_relay(db: &SqlitePool, cfg: &RelayConfig) -> DbResult<bool> {
    let r = sqlx::query("UPDATE relays SET config = ?, updated_at = ? WHERE name = ?")
        .bind(serde_json::to_string(cfg).unwrap_or_default())
        .bind(now_rfc3339())
        .bind(&cfg.name)
        .execute(db)
        .await?;
    Ok(r.rows_affected() == 1)
}

pub async fn delete_relay(db: &SqlitePool, name: &str) -> DbResult<bool> {
    let r = sqlx::query("DELETE FROM relays WHERE name = ?")
        .bind(name)
        .execute(db)
        .await?;
    Ok(r.rows_affected() == 1)
}

// =================================================================== logs

/// One relayed call (Bifrost `logstore.RelayLog`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RelayLog {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub relay_name: String,
    pub kind: String,
    pub method: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_path: Option<String>,
    pub status: String,
    pub status_code: i64,
    pub streamed: bool,
    pub billable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_latency: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overhead_latency: Option<f64>,
    pub bytes_out: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_per_request: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_per_unit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted_cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_units: Option<f64>,
    #[serde(skip_serializing_if = "is_zero")]
    pub input_tokens: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub output_tokens: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub total_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_key_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_key_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customer_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customer_name: Option<String>,
    /// The project the call was scoped to (Enterprise).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_correlation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_headers: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
    pub content_hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_details: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_logs: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub budget_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub rate_limit_ids: Vec<String>,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

pub const STATUS_SUCCESS: &str = "success";
pub const STATUS_ERROR: &str = "error";
pub const STATUS_CANCELLED: &str = "cancelled";

/// Filters shared by search, stats and histograms.
#[derive(Debug, Clone, Default)]
pub struct RelayLogFilters {
    pub relay_names: Vec<String>,
    pub methods: Vec<String>,
    pub statuses: Vec<String>,
    pub kinds: Vec<String>,
    pub virtual_key_ids: Vec<String>,
    pub user_ids: Vec<String>,
    pub team_ids: Vec<String>,
    pub customer_ids: Vec<String>,
    pub business_unit_ids: Vec<String>,
    pub project_ids: Vec<String>,
    pub apps: Vec<String>,
    pub billable: Option<bool>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub min_cost: Option<f64>,
    pub max_cost: Option<f64>,
    pub min_latency: Option<f64>,
    pub max_latency: Option<f64>,
    pub request_id: Option<String>,
    pub job_id: Option<String>,
    pub session_id: Option<String>,
    pub parent_request_id: Option<String>,
    pub agent_correlation_id: Option<String>,
    pub search: Option<String>,
    pub content_search: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pagination {
    pub limit: i64,
    pub offset: i64,
    pub sort_by: String,
    pub order: String,
    pub total_count: i64,
}

impl Default for Pagination {
    fn default() -> Self {
        Self {
            limit: 50,
            offset: 0,
            sort_by: "timestamp".into(),
            order: "desc".into(),
            total_count: 0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RelayLogStats {
    pub total_requests: i64,
    pub success_count: i64,
    pub error_count: i64,
    pub cancelled_count: i64,
    pub success_rate: f64,
    pub average_latency: f64,
    pub total_cost: f64,
    pub total_units: f64,
    pub total_bytes_out: i64,
}

const DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS relay_logs (
        id TEXT PRIMARY KEY,
        timestamp INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        relay_name TEXT NOT NULL,
        kind TEXT NOT NULL DEFAULT 'call',
        method TEXT NOT NULL DEFAULT '',
        path TEXT NOT NULL DEFAULT '',
        route_path TEXT,
        status TEXT NOT NULL,
        status_code INTEGER NOT NULL DEFAULT 0,
        streamed INTEGER NOT NULL DEFAULT 0,
        billable INTEGER NOT NULL DEFAULT 0,
        model TEXT,
        latency REAL,
        upstream_latency REAL,
        overhead_latency REAL,
        bytes_out INTEGER NOT NULL DEFAULT 0,
        cost REAL,
        cost_per_request REAL,
        cost_per_unit REAL,
        extracted_cost REAL,
        units REAL,
        billed_units REAL,
        input_tokens INTEGER NOT NULL DEFAULT 0,
        output_tokens INTEGER NOT NULL DEFAULT 0,
        total_tokens INTEGER NOT NULL DEFAULT 0,
        job_id TEXT,
        virtual_key_id TEXT,
        virtual_key_name TEXT,
        team_id TEXT,
        team_name TEXT,
        customer_id TEXT,
        customer_name TEXT,
        user_id TEXT,
        project_id TEXT,
        session_id TEXT,
        parent_request_id TEXT,
        agent_correlation_id TEXT,
        user_agent TEXT,
        client_ip TEXT,
        app TEXT,
        request_id TEXT NOT NULL,
        metadata TEXT,
        request_headers TEXT,
        request_body TEXT,
        response_body TEXT,
        content_hidden INTEGER NOT NULL DEFAULT 0,
        error_details TEXT,
        plugin_logs TEXT,
        budget_ids TEXT,
        rate_limit_ids TEXT
    )",
    "CREATE INDEX IF NOT EXISTS idx_relay_logs_timestamp ON relay_logs(timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_relay_logs_relay_name ON relay_logs(relay_name, timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_relay_logs_vk ON relay_logs(virtual_key_id, timestamp)",
    "CREATE INDEX IF NOT EXISTS idx_relay_logs_request_id ON relay_logs(request_id)",
];

fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

fn from_ms(v: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(v).single().unwrap_or_default()
}

/// The `relay_logs` table.
#[derive(Clone)]
pub struct RelayLogStore {
    pool: SqlitePool,
}

fn json_opt<T: Serialize>(v: &Option<T>) -> Option<String> {
    v.as_ref().and_then(|x| serde_json::to_string(x).ok())
}

fn json_vec(v: &[String]) -> Option<String> {
    (!v.is_empty()).then(|| serde_json::to_string(v).unwrap_or_default())
}

impl RelayLogStore {
    pub async fn new(pool: SqlitePool) -> DbResult<Self> {
        for s in DDL {
            sqlx::query(*s).execute(&pool).await?;
        }
        Ok(Self { pool })
    }

    pub async fn insert(&self, l: &RelayLog) -> DbResult<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO relay_logs (id, timestamp, created_at, relay_name, kind, method, path,
                route_path, status, status_code, streamed, billable, model, latency, upstream_latency,
                overhead_latency, bytes_out, cost, cost_per_request, cost_per_unit, extracted_cost,
                units, billed_units, input_tokens, output_tokens, total_tokens, virtual_key_id,
                virtual_key_name, team_id, team_name, customer_id, customer_name, project_id, session_id,
                parent_request_id, agent_correlation_id, user_agent, client_ip, app, request_id,
                metadata, request_headers, request_body, response_body, content_hidden,
                error_details, plugin_logs, budget_ids, rate_limit_ids)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&l.id)
        .bind(ms(l.timestamp))
        .bind(ms(l.created_at))
        .bind(&l.relay_name)
        .bind(&l.kind)
        .bind(&l.method)
        .bind(&l.path)
        .bind(&l.route_path)
        .bind(&l.status)
        .bind(l.status_code)
        .bind(l.streamed)
        .bind(l.billable)
        .bind(&l.model)
        .bind(l.latency)
        .bind(l.upstream_latency)
        .bind(l.overhead_latency)
        .bind(l.bytes_out)
        .bind(l.cost)
        .bind(l.cost_per_request)
        .bind(l.cost_per_unit)
        .bind(l.extracted_cost)
        .bind(l.units)
        .bind(l.billed_units)
        .bind(l.input_tokens)
        .bind(l.output_tokens)
        .bind(l.total_tokens)
        .bind(&l.virtual_key_id)
        .bind(&l.virtual_key_name)
        .bind(&l.team_id)
        .bind(&l.team_name)
        .bind(&l.customer_id)
        .bind(&l.customer_name)
        .bind(&l.project_id)
        .bind(&l.session_id)
        .bind(&l.parent_request_id)
        .bind(&l.agent_correlation_id)
        .bind(&l.user_agent)
        .bind(&l.client_ip)
        .bind(&l.app)
        .bind(&l.request_id)
        .bind(json_opt(&l.metadata))
        .bind(json_opt(&l.request_headers))
        .bind(&l.request_body)
        .bind(&l.response_body)
        .bind(l.content_hidden)
        .bind(json_opt(&l.error_details))
        .bind(&l.plugin_logs)
        .bind(json_vec(&l.budget_ids))
        .bind(json_vec(&l.rate_limit_ids))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn row(r: &SqliteRow) -> RelayLog {
        let s = |c: &str| r.try_get::<Option<String>, _>(c).ok().flatten();
        let f = |c: &str| r.try_get::<Option<f64>, _>(c).ok().flatten();
        let i = |c: &str| r.try_get::<i64, _>(c).unwrap_or(0);
        let b = |c: &str| r.try_get::<bool, _>(c).unwrap_or(false);
        let parse = |c: &str| s(c).and_then(|x| serde_json::from_str::<Value>(&x).ok());
        let list = |c: &str| {
            s(c).and_then(|x| serde_json::from_str::<Vec<String>>(&x).ok())
                .unwrap_or_default()
        };
        RelayLog {
            id: s("id").unwrap_or_default(),
            timestamp: from_ms(i("timestamp")),
            created_at: from_ms(i("created_at")),
            relay_name: s("relay_name").unwrap_or_default(),
            kind: s("kind").unwrap_or_else(|| "call".into()),
            method: s("method").unwrap_or_default(),
            path: s("path").unwrap_or_default(),
            route_path: s("route_path").filter(|x| !x.is_empty()),
            status: s("status").unwrap_or_default(),
            status_code: i("status_code"),
            streamed: b("streamed"),
            billable: b("billable"),
            model: s("model").filter(|x| !x.is_empty()),
            latency: f("latency"),
            upstream_latency: f("upstream_latency"),
            overhead_latency: f("overhead_latency"),
            bytes_out: i("bytes_out"),
            cost: f("cost"),
            cost_per_request: f("cost_per_request"),
            cost_per_unit: f("cost_per_unit"),
            extracted_cost: f("extracted_cost"),
            units: f("units"),
            billed_units: f("billed_units"),
            input_tokens: i("input_tokens"),
            output_tokens: i("output_tokens"),
            total_tokens: i("total_tokens"),
            virtual_key_id: s("virtual_key_id"),
            virtual_key_name: s("virtual_key_name"),
            team_id: s("team_id"),
            team_name: s("team_name"),
            customer_id: s("customer_id"),
            customer_name: s("customer_name"),
            project_id: s("project_id"),
            session_id: s("session_id"),
            parent_request_id: s("parent_request_id"),
            agent_correlation_id: s("agent_correlation_id"),
            user_agent: s("user_agent"),
            client_ip: s("client_ip"),
            app: s("app"),
            request_id: s("request_id").unwrap_or_default(),
            metadata: parse("metadata"),
            request_headers: s("request_headers").and_then(|x| serde_json::from_str(&x).ok()),
            request_body: s("request_body"),
            response_body: s("response_body"),
            content_hidden: b("content_hidden"),
            error_details: parse("error_details"),
            plugin_logs: s("plugin_logs"),
            budget_ids: list("budget_ids"),
            rate_limit_ids: list("rate_limit_ids"),
        }
    }

    fn apply_filters(qb: &mut QueryBuilder<Sqlite>, f: &RelayLogFilters) {
        let mut in_list = |col: &str, vals: &[String]| {
            if vals.is_empty() {
                return;
            }
            qb.push(format!(" AND {col} IN ("));
            let mut sep = qb.separated(", ");
            for v in vals {
                sep.push_bind(v.clone());
            }
            sep.push_unseparated(")");
        };
        in_list("relay_name", &f.relay_names);
        in_list("method", &f.methods);
        in_list("status", &f.statuses);
        in_list("kind", &f.kinds);
        in_list("virtual_key_id", &f.virtual_key_ids);
        in_list("user_id", &f.user_ids);
        in_list("team_id", &f.team_ids);
        in_list("customer_id", &f.customer_ids);
        in_list("project_id", &f.project_ids);
        in_list("app", &f.apps);
        if !f.business_unit_ids.is_empty() {
            // Business units are not tracked on relay rows: nothing matches.
            qb.push(" AND 0");
        }
        if let Some(b) = f.billable {
            qb.push(" AND billable = ").push_bind(b);
        }
        if let Some(t) = f.start_time {
            qb.push(" AND timestamp >= ").push_bind(ms(t));
        }
        if let Some(t) = f.end_time {
            qb.push(" AND timestamp <= ").push_bind(ms(t));
        }
        for (col, op, v) in [
            ("cost", ">=", f.min_cost),
            ("cost", "<=", f.max_cost),
            ("latency", ">=", f.min_latency),
            ("latency", "<=", f.max_latency),
        ] {
            if let Some(v) = v {
                qb.push(format!(" AND {col} {op} ")).push_bind(v);
            }
        }
        for (col, v) in [
            ("request_id", &f.request_id),
            ("job_id", &f.job_id),
            ("session_id", &f.session_id),
            ("parent_request_id", &f.parent_request_id),
            ("agent_correlation_id", &f.agent_correlation_id),
        ] {
            if let Some(v) = v.as_ref().filter(|v| !v.is_empty()) {
                qb.push(format!(" AND {col} = ")).push_bind(v.clone());
            }
        }
        if let Some(s) = f
            .search
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            let like = format!("%{}%", escape_like(s));
            qb.push(" AND (path LIKE ")
                .push_bind(like.clone())
                .push(" ESCAPE '\\' OR route_path LIKE ")
                .push_bind(like.clone())
                .push(" ESCAPE '\\' OR model LIKE ")
                .push_bind(like.clone())
                .push(" ESCAPE '\\' OR request_id LIKE ")
                .push_bind(like)
                .push(" ESCAPE '\\')");
        }
        if let Some(s) = f
            .content_search
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            let like = format!("%{}%", escape_like(s));
            qb.push(" AND (request_body LIKE ")
                .push_bind(like.clone())
                .push(" ESCAPE '\\' OR response_body LIKE ")
                .push_bind(like)
                .push(" ESCAPE '\\')");
        }
    }

    pub async fn get(&self, id: &str) -> DbResult<Option<RelayLog>> {
        let r = sqlx::query("SELECT * FROM relay_logs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.as_ref().map(Self::row))
    }

    pub async fn has_logs(&self) -> DbResult<bool> {
        let r: Option<(String,)> = sqlx::query_as("SELECT id FROM relay_logs LIMIT 1")
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.is_some())
    }

    pub async fn search(&self, f: &RelayLogFilters, p: &Pagination) -> DbResult<Value> {
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM relay_logs WHERE 1=1");
        Self::apply_filters(&mut qb, f);
        let (total,): (i64,) = qb.build_query_as().fetch_one(&self.pool).await?;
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
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM relay_logs WHERE 1=1");
        Self::apply_filters(&mut qb, f);
        qb.push(format!(" ORDER BY {col} {dir}, id {dir} LIMIT "))
            .push_bind(p.limit)
            .push(" OFFSET ")
            .push_bind(p.offset);
        let rows = qb.build().fetch_all(&self.pool).await?;
        let logs: Vec<RelayLog> = rows.iter().map(Self::row).collect();
        let has_logs = !logs.is_empty() || self.has_logs().await?;
        let mut page = p.clone();
        page.total_count = total;
        page.sort_by = col.into();
        page.order = dir.to_ascii_lowercase();
        Ok(json!({ "logs": logs, "pagination": page, "has_logs": has_logs }))
    }

    pub async fn stats(&self, f: &RelayLogFilters) -> DbResult<RelayLogStats> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN status IN ('success','error','cancelled') THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'success' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'cancelled' THEN 1 ELSE 0 END), 0),
                COALESCE(AVG(CASE WHEN status IN ('success','error','cancelled') THEN latency END), 0.0),
                COALESCE(SUM(cost), 0.0),
                COALESCE(SUM(billed_units), 0.0),
                COALESCE(SUM(bytes_out), 0)
             FROM relay_logs WHERE 1=1",
        );
        Self::apply_filters(&mut qb, f);
        let r: (i64, i64, i64, i64, i64, f64, f64, f64, i64) =
            qb.build_query_as().fetch_one(&self.pool).await?;
        Ok(RelayLogStats {
            total_requests: r.0,
            success_count: r.2,
            error_count: r.3,
            cancelled_count: r.4,
            success_rate: if r.1 > 0 {
                r.2 as f64 / r.1 as f64 * 100.0
            } else {
                0.0
            },
            average_latency: r.5,
            total_cost: r.6,
            total_units: r.7,
            total_bytes_out: r.8,
        })
    }

    /// Rows reduced to what the histograms need.
    async fn points(&self, f: &RelayLogFilters) -> DbResult<Vec<Point>> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT timestamp, status, latency, cost, billed_units, bytes_out, overhead_latency FROM relay_logs WHERE 1=1",
        );
        Self::apply_filters(&mut qb, f);
        let rows: Vec<PointRow> = qb.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|r| Point {
                ts: r.0,
                status: r.1,
                latency: r.2,
                cost: r.3.unwrap_or(0.0),
                units: r.4.unwrap_or(0.0),
                bytes_out: r.5,
                overhead: r.6,
            })
            .collect())
    }

    fn bucketize<'a>(
        pts: &'a [Point],
        f: &RelayLogFilters,
        size: i64,
    ) -> Vec<(i64, Vec<&'a Point>)> {
        let size_ms = size.max(1) * 1000;
        let key = |t: i64| t.div_euclid(size_ms) * size_ms;
        let mut map: std::collections::BTreeMap<i64, Vec<&Point>> = Default::default();
        if let (Some(s), Some(e)) = (f.start_time, f.end_time) {
            let (mut k, end) = (key(ms(s)), key(ms(e)));
            let mut n = 0;
            while k <= end && n < 10_000 {
                map.entry(k).or_default();
                k += size_ms;
                n += 1;
            }
        }
        for p in pts {
            map.entry(key(p.ts)).or_default().push(p);
        }
        map.into_iter().collect()
    }

    pub async fn histogram(&self, f: &RelayLogFilters, size: i64) -> DbResult<Value> {
        let pts = self.points(f).await?;
        let buckets: Vec<Value> = Self::bucketize(&pts, f, size)
            .into_iter()
            .map(|(k, ps)| {
                let count = |s: &str| ps.iter().filter(|p| p.status == s).count();
                let lats: Vec<f64> = ps.iter().filter_map(|p| p.latency).collect();
                json!({
                    "timestamp": from_ms(k).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "count": ps.len(),
                    "success": count(STATUS_SUCCESS),
                    "error": count(STATUS_ERROR),
                    "cancelled": count(STATUS_CANCELLED),
                    "cost": ps.iter().map(|p| p.cost).sum::<f64>(),
                    "avg_latency": avg(&lats),
                    "units": ps.iter().map(|p| p.units).sum::<f64>(),
                    "bytes_out": ps.iter().map(|p| p.bytes_out).sum::<i64>(),
                })
            })
            .collect();
        Ok(json!({ "buckets": buckets, "bucket_size_seconds": size }))
    }

    pub async fn latency_histogram(&self, f: &RelayLogFilters, size: i64) -> DbResult<Value> {
        let pts = self.points(f).await?;
        let buckets: Vec<Value> = Self::bucketize(&pts, f, size)
            .into_iter()
            .map(|(k, ps)| {
                let done: Vec<&&Point> = ps
                    .iter()
                    .filter(|p| p.status != "processing" && p.latency.is_some())
                    .collect();
                let mut lats: Vec<f64> = done.iter().filter_map(|p| p.latency).collect();
                let mut over: Vec<f64> = done.iter().filter_map(|p| p.overhead).collect();
                lats.sort_by(|a, b| a.total_cmp(b));
                over.sort_by(|a, b| a.total_cmp(b));
                json!({
                    "timestamp": from_ms(k).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "avg_latency": avg(&lats),
                    "p90_latency": percentile(&lats, 90.0),
                    "p95_latency": percentile(&lats, 95.0),
                    "p99_latency": percentile(&lats, 99.0),
                    "avg_overhead": avg(&over),
                    "p90_overhead": percentile(&over, 90.0),
                    "p95_overhead": percentile(&over, 95.0),
                    "p99_overhead": percentile(&over, 99.0),
                    "total_requests": done.len(),
                })
            })
            .collect();
        Ok(json!({ "buckets": buckets, "bucket_size_seconds": size }))
    }

    pub async fn top_endpoints(&self, f: &RelayLogFilters, limit: i64) -> DbResult<Value> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT relay_name, COUNT(*) AS count,
                COALESCE(SUM(CASE WHEN status = 'error' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(cost), 0.0),
                COALESCE(AVG(CASE WHEN status IN ('success','error','cancelled') THEN latency END), 0.0)
             FROM relay_logs WHERE 1=1",
        );
        Self::apply_filters(&mut qb, f);
        qb.push(" GROUP BY relay_name ORDER BY count DESC, relay_name ASC LIMIT ")
            .push_bind(limit);
        let rows: Vec<(String, i64, i64, f64, f64)> =
            qb.build_query_as().fetch_all(&self.pool).await?;
        let eps: Vec<Value> = rows
            .into_iter()
            .map(|r| {
                json!({"relay_name": r.0, "count": r.1, "error_count": r.2, "cost": r.3, "average_latency": r.4})
            })
            .collect();
        Ok(json!({ "endpoints": eps }))
    }

    /// Distinct values of the asked-for dimensions (all when none named).
    pub async fn filter_data(&self, dims: &[String], q: &str, limit: i64) -> DbResult<Value> {
        const ALL: &[&str] = &[
            "relay_names",
            "methods",
            "apps",
            "virtual_keys",
            "users",
            "teams",
            "customers",
            "business_units",
            "projects",
        ];
        let wanted: Vec<&str> = if dims.is_empty() {
            ALL.to_vec()
        } else {
            ALL.iter()
                .copied()
                .filter(|d| dims.iter().any(|x| x == d))
                .collect()
        };
        let like = format!("%{}%", escape_like(q.trim()));
        let mut out = serde_json::Map::new();
        for d in wanted {
            let (id_col, name_col) = match d {
                "relay_names" => ("relay_name", None),
                "methods" => ("method", None),
                "apps" => ("app", None),
                "virtual_keys" => ("virtual_key_id", Some("virtual_key_name")),
                "teams" => ("team_id", Some("team_name")),
                "customers" => ("customer_id", Some("customer_name")),
                "users" => ("user_id", Some("user_id")),
                "projects" => ("project_id", Some("project_id")),
                _ => {
                    out.insert(d.into(), json!([]));
                    continue;
                }
            };
            let search_col = name_col.unwrap_or(id_col);
            let sql = match name_col {
                None => format!(
                    "SELECT DISTINCT {id_col}, {id_col} FROM relay_logs WHERE {id_col} IS NOT NULL AND {id_col} != ''
                     AND {search_col} LIKE ? ESCAPE '\\' ORDER BY {id_col} LIMIT ?"
                ),
                Some(n) => format!(
                    "SELECT {id_col}, MAX(COALESCE({n}, {id_col})) FROM relay_logs WHERE {id_col} IS NOT NULL AND {id_col} != ''
                     AND (COALESCE({n}, {id_col}) LIKE ? ESCAPE '\\') GROUP BY {id_col} ORDER BY 2 LIMIT ?"
                ),
            };
            let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&like)
                .bind(limit)
                .fetch_all(&self.pool)
                .await?;
            let v = match name_col {
                None => json!(rows.into_iter().map(|r| r.0).collect::<Vec<_>>()),
                Some(_) => json!(
                    rows.into_iter()
                        .map(|(id, name)| json!({"id": id, "name": name}))
                        .collect::<Vec<_>>()
                ),
            };
            out.insert(d.into(), v);
        }
        Ok(Value::Object(out))
    }

    pub async fn delete(&self, ids: &[String]) -> DbResult<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut qb = QueryBuilder::<Sqlite>::new("DELETE FROM relay_logs WHERE id IN (");
        let mut sep = qb.separated(", ");
        for id in ids {
            sep.push_bind(id.clone());
        }
        sep.push_unseparated(")");
        Ok(qb.build().execute(&self.pool).await?.rows_affected())
    }

    pub async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> DbResult<u64> {
        Ok(sqlx::query("DELETE FROM relay_logs WHERE timestamp < ?")
            .bind(ms(cutoff))
            .execute(&self.pool)
            .await?
            .rows_affected())
    }
}

type PointRow = (
    i64,
    String,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    i64,
    Option<f64>,
);

struct Point {
    ts: i64,
    status: String,
    latency: Option<f64>,
    cost: f64,
    units: f64,
    bytes_out: i64,
    overhead: Option<f64>,
}

fn avg(v: &[f64]) -> f64 {
    if v.is_empty() {
        0.0
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(id: &str, relay: &str, status: &str, cost: f64, mins_ago: i64) -> RelayLog {
        let ts = Utc::now() - chrono::Duration::minutes(mins_ago);
        RelayLog {
            id: id.into(),
            timestamp: ts,
            created_at: ts,
            relay_name: relay.into(),
            kind: "call".into(),
            method: "POST".into(),
            path: "/search".into(),
            status: status.into(),
            status_code: if status == STATUS_SUCCESS { 200 } else { 500 },
            billable: true,
            latency: Some(10.0 * mins_ago as f64),
            cost: Some(cost),
            billed_units: Some(2.0),
            bytes_out: 100,
            request_id: format!("req-{id}"),
            virtual_key_id: Some("vk1".into()),
            virtual_key_name: Some("Key One".into()),
            request_body: Some("{\"q\":\"rust lang\"}".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn crud_search_stats_histogram() {
        let db = ogr_framework::db::open_memory().await.unwrap();
        let s = RelayLogStore::new(db).await.unwrap();
        s.insert(&log("a", "web", STATUS_SUCCESS, 0.01, 1))
            .await
            .unwrap();
        s.insert(&log("b", "web", STATUS_ERROR, 0.0, 2))
            .await
            .unwrap();
        s.insert(&log("c", "tts", STATUS_SUCCESS, 0.02, 3))
            .await
            .unwrap();
        let got = s.get("a").await.unwrap().unwrap();
        assert_eq!(got.relay_name, "web");
        assert_eq!(got.request_body.as_deref(), Some("{\"q\":\"rust lang\"}"));

        let all = s
            .search(&RelayLogFilters::default(), &Pagination::default())
            .await
            .unwrap();
        assert_eq!(all["pagination"]["total_count"], 3);
        assert_eq!(all["logs"][0]["id"], "a");
        assert_eq!(all["has_logs"], true);

        let f = RelayLogFilters {
            relay_names: vec!["web".into()],
            ..Default::default()
        };
        let st = s.stats(&f).await.unwrap();
        assert_eq!(st.total_requests, 2);
        assert_eq!(st.error_count, 1);
        assert!((st.success_rate - 50.0).abs() < 1e-9);
        assert!((st.total_units - 4.0).abs() < 1e-9);

        let f = RelayLogFilters {
            content_search: Some("rust".into()),
            min_cost: Some(0.015),
            ..Default::default()
        };
        let r = s.search(&f, &Pagination::default()).await.unwrap();
        assert_eq!(r["pagination"]["total_count"], 1);
        assert_eq!(r["logs"][0]["id"], "c");

        let f = RelayLogFilters {
            start_time: Some(Utc::now() - chrono::Duration::hours(1)),
            end_time: Some(Utc::now()),
            ..Default::default()
        };
        let h = s.histogram(&f, 60).await.unwrap();
        let total: i64 = h["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["count"].as_i64().unwrap())
            .sum();
        assert_eq!(total, 3);
        assert!(h["buckets"].as_array().unwrap().len() >= 60);
        let top = s
            .top_endpoints(&RelayLogFilters::default(), 10)
            .await
            .unwrap();
        assert_eq!(top["endpoints"][0]["relay_name"], "web");
        let fd = s.filter_data(&[], "", 100).await.unwrap();
        assert_eq!(fd["relay_names"], json!(["tts", "web"]));
        assert_eq!(fd["virtual_keys"][0]["name"], "Key One");
        assert_eq!(s.delete(&["a".into(), "b".into()]).await.unwrap(), 2);
    }
}
