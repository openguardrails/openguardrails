//! Dashboard analytics: histograms, rankings and filter data
//! (Bifrost `GetHistogram`, `GetTokenHistogram`, …, `GetModelRankings`,
//! `GetDimensionRankings`, `GetAvailableFilterData`).
//!
//! Histograms read a compact projection of the matching rows and bucket in Rust
//! (percentiles need the row values anyway); rankings aggregate in SQL.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, QueryBuilder, Row, Sqlite};

use super::model::*;
use super::store::{LogStore, Result, from_ms, push_log_filters, push_mcp_filters};

/// Pick a histogram bucket width (seconds) for a time range (Bifrost `DefaultBucketSize`).
pub fn default_bucket_size(start: Option<DateTime<Utc>>, end: Option<DateTime<Utc>>) -> i64 {
    let (Some(s), Some(e)) = (start, end) else {
        return 3600;
    };
    let d = e - s;
    if d >= Duration::days(365) {
        30 * 24 * 3600
    } else if d >= Duration::days(90) {
        7 * 24 * 3600
    } else if d > Duration::days(31) {
        3 * 24 * 3600
    } else if d >= Duration::days(7) {
        24 * 3600
    } else if d >= Duration::days(3) {
        8 * 3600
    } else if d >= Duration::hours(24) {
        3600
    } else if d >= Duration::hours(2) {
        600
    } else {
        60
    }
}

/// All bucket start timestamps (unix seconds) from the aligned start through end.
fn bucket_timestamps(
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    size: i64,
) -> Vec<i64> {
    let (Some(s), Some(e)) = (start, end) else {
        return vec![];
    };
    if size <= 0 {
        return vec![];
    }
    let mut out = vec![];
    let mut ts = (s.timestamp() / size) * size;
    let end = e.timestamp();
    while ts <= end && out.len() < 10_000 {
        out.push(ts);
        ts += size;
    }
    out
}

fn ts_string(secs: i64) -> String {
    from_ms(secs * 1000).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A compact projection of one log row used for bucketing.
#[derive(Debug, Clone)]
struct Point {
    bucket: i64,
    provider: String,
    model: String,
    status: String,
    latency: Option<f64>,
    prompt: i64,
    completion: i64,
    total: i64,
    cached_read: i64,
    cost: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn avg(v: &[f64]) -> f64 {
    if v.is_empty() {
        0.0
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

#[derive(Debug, Clone, Default, Serialize)]
struct LatencyStats {
    avg_latency: f64,
    p90_latency: f64,
    p95_latency: f64,
    p99_latency: f64,
    total_requests: i64,
}

fn latency_stats(points: &[&Point]) -> LatencyStats {
    let mut lats: Vec<f64> = points
        .iter()
        .filter(|p| p.status != STATUS_PROCESSING)
        .filter_map(|p| p.latency)
        .collect();
    lats.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    LatencyStats {
        avg_latency: avg(&lats),
        p90_latency: percentile(&lats, 90.0),
        p95_latency: percentile(&lats, 95.0),
        p99_latency: percentile(&lats, 99.0),
        total_requests: points.len() as i64,
    }
}

/// tokens/sec over successful rows: completion tokens / generation seconds.
fn throughput(points: &[&Point]) -> (f64, i64, i64) {
    let mut toks = 0i64;
    let mut secs = 0f64;
    let mut n = 0i64;
    for p in points {
        if p.status == STATUS_SUCCESS
            && let Some(l) = p.latency
            && l > 0.0
        {
            toks += p.completion;
            secs += l / 1000.0;
            n += 1;
        }
    }
    let tps = if secs > 0.0 { toks as f64 / secs } else { 0.0 };
    (tps, toks, n)
}

/// Grouped points per bucket (ordered), filling empty buckets when the window is bounded.
struct Buckets<'a> {
    size: i64,
    groups: BTreeMap<i64, Vec<&'a Point>>,
}

impl<'a> Buckets<'a> {
    fn new(
        points: &'a [Point],
        f: (Option<DateTime<Utc>>, Option<DateTime<Utc>>),
        size: i64,
    ) -> Self {
        let mut groups: BTreeMap<i64, Vec<&Point>> = BTreeMap::new();
        for ts in bucket_timestamps(f.0, f.1, size) {
            groups.insert(ts, vec![]);
        }
        for p in points {
            groups.entry(p.bucket).or_default().push(p);
        }
        Self { size, groups }
    }

    fn map<T>(&self, f: impl Fn(&[&Point]) -> T) -> Vec<(String, T)> {
        self.groups
            .iter()
            .map(|(ts, pts)| (ts_string(*ts), f(pts)))
            .collect()
    }
}

fn sorted_keys<'a>(points: &'a [Point], key: impl Fn(&'a Point) -> &'a str) -> Vec<String> {
    let set: BTreeSet<&str> = points.iter().map(key).filter(|k| !k.is_empty()).collect();
    set.into_iter().map(String::from).collect()
}

/// Ranking dimension (`/api/logs/rankings/by-dimension?dimension=`).
pub fn dimension_columns(dim: &str) -> Option<(&'static str, Option<&'static str>)> {
    Some(match dim {
        "team" => ("team_id", Some("team_name")),
        "customer" => ("customer_id", Some("customer_name")),
        "business_unit" => ("business_unit_id", Some("business_unit_name")),
        "project" => ("project_id", Some("project_name")),
        "user" => ("user_id", Some("user_name")),
        "virtual_key" => ("virtual_key_id", Some("virtual_key_name")),
        "app" => ("app", None),
        "user_agent" => ("user_agent", None),
        "model_router" => ("model_router_id", Some("model_router_name")),
        "complexity_tier" => ("complexity_tier", None),
        _ => return None,
    })
}

fn pct_change(cur: f64, prev: f64) -> f64 {
    if prev == 0.0 {
        0.0
    } else {
        (cur - prev) / prev * 100.0
    }
}

fn opt_pct_change(cur: f64, prev: f64) -> Value {
    if prev == 0.0 {
        Value::Null
    } else {
        json!((cur - prev) / prev * 100.0)
    }
}

/// The preceding window of equal length, when the window is bounded.
fn previous_window(f: &SearchFilters) -> Option<SearchFilters> {
    let (s, e) = (f.start_time?, f.end_time?);
    let len = e - s;
    let mut prev = f.clone();
    prev.start_time = Some(s - len);
    prev.end_time = Some(s - Duration::milliseconds(1));
    Some(prev)
}

impl LogStore {
    async fn points(&self, f: &SearchFilters, bucket_secs: i64) -> Result<Vec<Point>> {
        let size_ms = bucket_secs.max(1) * 1000;
        let mut qb = QueryBuilder::<Sqlite>::new(format!(
            "SELECT (timestamp / {size_ms}) * {} AS bucket, provider, model, status, latency,
                prompt_tokens, completion_tokens, total_tokens, cached_read_tokens, COALESCE(cost,0.0)
             FROM logs",
            bucket_secs.max(1)
        ));
        push_log_filters(&mut qb, f);
        let rows = qb.build().fetch_all(self.pool()).await?;
        rows.iter()
            .map(|r| {
                Ok(Point {
                    bucket: r.try_get(0)?,
                    provider: r.try_get(1)?,
                    model: r.try_get(2)?,
                    status: r.try_get(3)?,
                    latency: r.try_get(4)?,
                    prompt: r.try_get(5)?,
                    completion: r.try_get(6)?,
                    total: r.try_get(7)?,
                    cached_read: r.try_get(8)?,
                    cost: r.try_get(9)?,
                })
            })
            .collect()
    }

    /// Request-count histogram: `{buckets:[{timestamp,count,success,error,cancelled}], bucket_size_seconds}`.
    pub async fn histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        let pts = self.points(f, size).await?;
        let b = Buckets::new(&pts, (f.start_time, f.end_time), size);
        let buckets: Vec<Value> = b
            .map(|ps| {
                let c = |s: &str| ps.iter().filter(|p| p.status == s).count();
                json!({"count": ps.len(), "success": c(STATUS_SUCCESS), "error": c(STATUS_ERROR), "cancelled": c(STATUS_CANCELLED)})
            })
            .into_iter()
            .map(with_ts)
            .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": b.size}))
    }

    pub async fn token_histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        let pts = self.points(f, size).await?;
        let b = Buckets::new(&pts, (f.start_time, f.end_time), size);
        let buckets: Vec<Value> = b
            .map(|ps| {
                json!({
                    "prompt_tokens": ps.iter().map(|p| p.prompt).sum::<i64>(),
                    "completion_tokens": ps.iter().map(|p| p.completion).sum::<i64>(),
                    "total_tokens": ps.iter().map(|p| p.total).sum::<i64>(),
                    "cached_read_tokens": ps.iter().map(|p| p.cached_read).sum::<i64>(),
                })
            })
            .into_iter()
            .map(with_ts)
            .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": b.size}))
    }

    pub async fn cost_histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        self.grouped_cost(f, size, "by_model", "models", |p| &p.model)
            .await
    }

    pub async fn provider_cost_histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        self.grouped_cost(f, size, "by_provider", "providers", |p| &p.provider)
            .await
    }

    async fn grouped_cost(
        &self,
        f: &SearchFilters,
        size: i64,
        by: &str,
        keys_name: &str,
        key: fn(&Point) -> &String,
    ) -> Result<Value> {
        let pts = self.points(f, size).await?;
        let keys = sorted_keys(&pts, |p| key(p).as_str());
        let b = Buckets::new(&pts, (f.start_time, f.end_time), size);
        let buckets: Vec<Value> = b
            .map(|ps| {
                let mut m = Map::new();
                for p in ps {
                    if key(p).is_empty() {
                        continue;
                    }
                    let e = m.entry(key(p).clone()).or_insert(json!(0.0));
                    *e = json!(e.as_f64().unwrap_or(0.0) + p.cost);
                }
                json!({"total_cost": ps.iter().map(|p| p.cost).sum::<f64>(), by: m})
            })
            .into_iter()
            .map(with_ts)
            .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": b.size, keys_name: keys}))
    }

    pub async fn model_histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        let pts = self.points(f, size).await?;
        let models = sorted_keys(&pts, |p| p.model.as_str());
        let b = Buckets::new(&pts, (f.start_time, f.end_time), size);
        let buckets: Vec<Value> = b
            .map(|ps| {
                let mut by: BTreeMap<&str, [i64; 4]> = BTreeMap::new();
                for p in ps {
                    let e = by.entry(p.model.as_str()).or_default();
                    e[0] += 1;
                    match p.status.as_str() {
                        STATUS_SUCCESS => e[1] += 1,
                        STATUS_ERROR => e[2] += 1,
                        STATUS_CANCELLED => e[3] += 1,
                        _ => {}
                    }
                }
                let m: Map<String, Value> = by
                    .into_iter()
                    .map(|(k, v)| {
                        (
                            k.to_string(),
                            json!({"total": v[0], "success": v[1], "error": v[2], "cancelled": v[3]}),
                        )
                    })
                    .collect();
                json!({"by_model": m})
            })
            .into_iter()
            .map(with_ts)
            .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": b.size, "models": models}))
    }

    pub async fn latency_histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        let pts = self.points(f, size).await?;
        let b = Buckets::new(&pts, (f.start_time, f.end_time), size);
        let buckets: Vec<Value> = b
            .map(|ps| {
                let s = latency_stats(ps);
                json!({
                    "avg_latency": s.avg_latency, "p90_latency": s.p90_latency,
                    "p95_latency": s.p95_latency, "p99_latency": s.p99_latency,
                    // Gateway overhead is not measured separately yet.
                    "avg_overhead": 0.0, "p90_overhead": 0.0, "p95_overhead": 0.0, "p99_overhead": 0.0,
                    "total_requests": s.total_requests,
                })
            })
            .into_iter()
            .map(with_ts)
            .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": b.size}))
    }

    pub async fn provider_token_histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        self.by_provider(f, size, |ps| {
            json!({
                "prompt_tokens": ps.iter().map(|p| p.prompt).sum::<i64>(),
                "completion_tokens": ps.iter().map(|p| p.completion).sum::<i64>(),
                "total_tokens": ps.iter().map(|p| p.total).sum::<i64>(),
            })
        })
        .await
    }

    pub async fn provider_latency_histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        self.by_provider(f, size, |ps| {
            serde_json::to_value(latency_stats(ps)).unwrap_or_default()
        })
        .await
    }

    pub async fn provider_throughput_histogram(
        &self,
        f: &SearchFilters,
        size: i64,
    ) -> Result<Value> {
        self.by_provider(f, size, |ps| {
            let (tps, toks, n) = throughput(ps);
            json!({"tokens_per_second": tps, "total_completion_tokens": toks, "total_requests": n})
        })
        .await
    }

    pub async fn throughput_histogram(&self, f: &SearchFilters, size: i64) -> Result<Value> {
        let pts = self.points(f, size).await?;
        let b = Buckets::new(&pts, (f.start_time, f.end_time), size);
        let buckets: Vec<Value> = b
            .map(|ps| {
                let (tps, toks, n) = throughput(ps);
                json!({"tokens_per_second": tps, "total_completion_tokens": toks, "total_requests": n})
            })
            .into_iter()
            .map(with_ts)
            .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": b.size}))
    }

    async fn by_provider(
        &self,
        f: &SearchFilters,
        size: i64,
        stat: impl Fn(&[&Point]) -> Value,
    ) -> Result<Value> {
        let pts = self.points(f, size).await?;
        let providers = sorted_keys(&pts, |p| p.provider.as_str());
        let b = Buckets::new(&pts, (f.start_time, f.end_time), size);
        let buckets: Vec<Value> = b
            .map(|ps| {
                let mut by: BTreeMap<&str, Vec<&Point>> = BTreeMap::new();
                for p in ps {
                    if !p.provider.is_empty() {
                        by.entry(p.provider.as_str()).or_default().push(p);
                    }
                }
                let m: Map<String, Value> = by
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), stat(&v)))
                    .collect();
                json!({"by_provider": m})
            })
            .into_iter()
            .map(with_ts)
            .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": b.size, "providers": providers}))
    }

    // ------------------------------------------------------------ rankings

    async fn model_aggregates(&self, f: &SearchFilters) -> Result<Vec<ModelAgg>> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT provider, model, COUNT(*),
                COALESCE(SUM(CASE WHEN status = 'success' THEN 1 ELSE 0 END),0),
                COALESCE(SUM(total_tokens),0), TOTAL(cost), AVG(latency),
                COALESCE(SUM(CASE WHEN status = 'success' AND latency > 0 THEN completion_tokens ELSE 0 END),0),
                TOTAL(CASE WHEN status = 'success' AND latency > 0 THEN latency END)
             FROM logs",
        );
        push_log_filters(&mut qb, f);
        qb.push(" GROUP BY provider, model ORDER BY COUNT(*) DESC");
        let rows = qb.build().fetch_all(self.pool()).await?;
        rows.iter()
            .map(|r| {
                let toks: i64 = r.try_get(7)?;
                let lat_ms: f64 = r.try_get(8)?;
                Ok(ModelAgg {
                    provider: r.try_get(0)?,
                    model: r.try_get(1)?,
                    requests: r.try_get(2)?,
                    success: r.try_get(3)?,
                    tokens: r.try_get(4)?,
                    cost: r.try_get(5)?,
                    avg_latency: r.try_get::<Option<f64>, _>(6)?.unwrap_or(0.0),
                    throughput: if lat_ms > 0.0 {
                        toks as f64 / (lat_ms / 1000.0)
                    } else {
                        0.0
                    },
                })
            })
            .collect()
    }

    /// `GET /api/logs/rankings`: models ranked by request count, with trends.
    pub async fn model_rankings(&self, f: &SearchFilters, limit: Option<usize>) -> Result<Value> {
        let cur = self.model_aggregates(f).await?;
        let prev: HashMap<(String, String), ModelAgg> = match previous_window(f) {
            Some(pf) => self
                .model_aggregates(&pf)
                .await?
                .into_iter()
                .map(|a| ((a.provider.clone(), a.model.clone()), a))
                .collect(),
            None => HashMap::new(),
        };
        let take = limit.unwrap_or(usize::MAX);
        let rankings: Vec<Value> = cur
            .into_iter()
            .take(take)
            .map(|a| {
                let p = prev.get(&(a.provider.clone(), a.model.clone()));
                let trend = match p {
                    Some(p) => json!({
                        "has_previous_period": true,
                        "requests_trend": pct_change(a.requests as f64, p.requests as f64),
                        "tokens_trend": opt_pct_change(a.tokens as f64, p.tokens as f64),
                        "cost_trend": opt_pct_change(a.cost, p.cost),
                        "latency_trend": pct_change(a.avg_latency, p.avg_latency),
                        "throughput_trend": pct_change(a.throughput, p.throughput),
                    }),
                    None => json!({
                        "has_previous_period": false, "requests_trend": 0.0, "tokens_trend": null,
                        "cost_trend": null, "latency_trend": 0.0, "throughput_trend": 0.0,
                    }),
                };
                json!({
                    "model": a.model, "provider": a.provider,
                    "total_requests": a.requests, "success_count": a.success,
                    "success_rate": if a.requests > 0 { a.success as f64 / a.requests as f64 * 100.0 } else { 0.0 },
                    "total_tokens": a.tokens, "total_cost": a.cost,
                    "input_cost": 0.0, "output_cost": 0.0, "additional_cost": 0.0,
                    "avg_latency": a.avg_latency, "throughput": a.throughput,
                    "trend": trend,
                })
            })
            .collect();
        Ok(json!({ "rankings": rankings }))
    }

    async fn dimension_aggregates(
        &self,
        f: &SearchFilters,
        id_col: &str,
        name_col: Option<&str>,
    ) -> Result<Vec<(String, Option<String>, i64, i64, f64)>> {
        let name = name_col
            .map(|c| format!("MAX({c})"))
            .unwrap_or_else(|| "NULL".into());
        let mut qb = QueryBuilder::<Sqlite>::new(format!(
            "SELECT {id_col}, {name}, COUNT(*), COALESCE(SUM(total_tokens),0), TOTAL(cost) FROM logs"
        ));
        push_log_filters(&mut qb, f);
        qb.push(format!(
            " AND {id_col} IS NOT NULL AND {id_col} != '' GROUP BY {id_col} ORDER BY COUNT(*) DESC"
        ));
        let rows = qb.build().fetch_all(self.pool()).await?;
        rows.iter()
            .map(|r| {
                Ok((
                    r.try_get(0)?,
                    r.try_get(1)?,
                    r.try_get(2)?,
                    r.try_get(3)?,
                    r.try_get(4)?,
                ))
            })
            .collect()
    }

    /// `GET /api/logs/rankings/by-dimension`. Returns `None` for an unknown dimension.
    pub async fn dimension_rankings(
        &self,
        f: &SearchFilters,
        dimension: &str,
        limit: Option<usize>,
    ) -> Result<Option<Value>> {
        let Some((id_col, name_col)) = dimension_columns(dimension) else {
            return Ok(None);
        };
        let cur = self.dimension_aggregates(f, id_col, name_col).await?;
        let prev: HashMap<String, (i64, i64, f64)> = match previous_window(f) {
            Some(pf) => self
                .dimension_aggregates(&pf, id_col, name_col)
                .await?
                .into_iter()
                .map(|(id, _, r, t, c)| (id, (r, t, c)))
                .collect(),
            None => HashMap::new(),
        };
        let total: i64 = cur.iter().map(|r| r.2).sum();
        let rankings: Vec<Value> = cur
            .into_iter()
            .take(limit.unwrap_or(usize::MAX))
            .map(|(id, name, req, tok, cost)| {
                let trend = match prev.get(&id) {
                    Some((pr, pt, pc)) => json!({
                        "has_previous_period": true,
                        "requests_trend": pct_change(req as f64, *pr as f64),
                        "tokens_trend": opt_pct_change(tok as f64, *pt as f64),
                        "cost_trend": opt_pct_change(cost, *pc),
                    }),
                    None => json!({"has_previous_period": false, "requests_trend": 0.0, "tokens_trend": null, "cost_trend": null}),
                };
                let mut v = json!({"id": id, "total_requests": req, "total_tokens": tok, "total_cost": cost, "trend": trend});
                if let Some(n) = name.filter(|n| !n.is_empty()) {
                    v["name"] = json!(n);
                }
                v
            })
            .collect();
        Ok(Some(json!({
            "rankings": rankings,
            "dimension": dimension,
            "total_actual_requests": total,
            "total_attributed_requests": total,
        })))
    }

    // ---------------------------------------------------------- filter data

    async fn distinct(&self, sql: &str, q: Option<&str>) -> Result<Vec<String>> {
        let rows: Vec<(Option<String>,)> = sqlx::query_as(AssertSqlSafe(sql.to_string()))
            .fetch_all(self.pool())
            .await?;
        let q = q.map(str::to_lowercase);
        Ok(rows
            .into_iter()
            .filter_map(|(v,)| v)
            .filter(|v| !v.is_empty())
            .filter(|v| q.as_ref().is_none_or(|q| v.to_lowercase().contains(q)))
            .collect())
    }

    async fn id_names(
        &self,
        table: &str,
        id: &str,
        name: &str,
        q: Option<&str>,
    ) -> Result<Vec<Value>> {
        let sql = format!(
            "SELECT {id}, MAX({name}) FROM {table} WHERE {id} IS NOT NULL AND {id} != '' GROUP BY {id} ORDER BY {id} LIMIT 1000"
        );
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(AssertSqlSafe(sql))
            .fetch_all(self.pool())
            .await?;
        let q = q.map(str::to_lowercase);
        Ok(rows
            .into_iter()
            .filter(|(i, n)| {
                q.as_ref().is_none_or(|q| {
                    i.to_lowercase().contains(q)
                        || n.as_deref().unwrap_or("").to_lowercase().contains(q)
                })
            })
            .map(|(i, n)| {
                let name = n.filter(|n| !n.is_empty()).unwrap_or_else(|| i.clone());
                json!({"id": i, "name": name})
            })
            .collect())
    }

    /// `GET /api/logs/filterdata`. `dims` limits which dropdowns are computed (empty = all).
    pub async fn filter_data(&self, dims: &[String], q: Option<&str>) -> Result<Value> {
        let want = |d: &str| dims.is_empty() || dims.iter().any(|x| x == d);
        let mut out = Map::new();
        let distinct = |col: &str| {
            format!(
                "SELECT DISTINCT {col} FROM logs WHERE {col} IS NOT NULL AND {col} != '' ORDER BY {col} LIMIT 1000"
            )
        };
        if want("models") {
            out.insert(
                "models".into(),
                json!(self.distinct(&distinct("model"), q).await?),
            );
        }
        if want("aliases") {
            out.insert(
                "aliases".into(),
                json!(self.distinct(&distinct("alias"), q).await?),
            );
        }
        if want("stop_reasons") {
            out.insert(
                "stop_reasons".into(),
                json!(self.distinct(&distinct("stop_reason"), q).await?),
            );
        }
        if want("apps") {
            out.insert(
                "apps".into(),
                json!(self.distinct(&distinct("app"), q).await?),
            );
        }
        if want("user_agents") {
            out.insert(
                "user_agents".into(),
                json!(self.distinct(&distinct("user_agent"), q).await?),
            );
        }
        if want("tool_call_names") {
            let raw = self.distinct(&distinct("tool_call_names"), None).await?;
            let names: BTreeSet<String> = raw
                .iter()
                .flat_map(|s| s.split(','))
                .filter(|s| !s.is_empty())
                .filter(|s| q.is_none_or(|q| s.to_lowercase().contains(&q.to_lowercase())))
                .map(String::from)
                .collect();
            out.insert("tool_call_names".into(), json!(names));
        }
        if want("routing_engines") {
            let raw = self
                .distinct(&distinct("routing_engines_used"), None)
                .await?;
            let names: BTreeSet<String> = raw
                .iter()
                .flat_map(|s| s.split(','))
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            out.insert("routing_engines".into(), json!(names));
        }
        if want("selected_keys") {
            out.insert(
                "selected_keys".into(),
                json!(
                    self.id_names("logs", "selected_key_id", "selected_key_name", q)
                        .await?
                ),
            );
        }
        if want("virtual_keys") {
            out.insert(
                "virtual_keys".into(),
                json!(
                    self.id_names("logs", "virtual_key_id", "virtual_key_name", q)
                        .await?
                ),
            );
        }
        if want("routing_rules") {
            out.insert(
                "routing_rules".into(),
                json!(
                    self.id_names("logs", "routing_rule_id", "routing_rule_name", q)
                        .await?
                ),
            );
        }
        for (key, id, name) in [
            ("teams", "team_id", "team_name"),
            ("customers", "customer_id", "customer_name"),
            ("users", "user_id", "user_name"),
            ("business_units", "business_unit_id", "business_unit_name"),
            ("projects", "project_id", "project_name"),
        ] {
            if want(key) {
                out.insert(key.into(), json!(self.id_names("logs", id, name, q).await?));
            }
        }
        if want("metadata_keys") {
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT DISTINCT j.key, CAST(j.value AS TEXT) FROM logs, json_each(logs.metadata) j
                 WHERE logs.metadata IS NOT NULL AND j.type IN ('text','integer','real','true','false')
                 LIMIT 5000",
            )
            .fetch_all(self.pool())
            .await?;
            let mut keys: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (k, v) in rows {
                let e = keys.entry(k).or_default();
                if let Some(v) = v {
                    e.insert(v);
                }
            }
            out.insert("metadata_keys".into(), json!(keys));
        }
        Ok(Value::Object(out))
    }

    // ------------------------------------------------------- MCP analytics

    async fn mcp_points(&self, f: &McpSearchFilters, size: i64) -> Result<Vec<McpPoint>> {
        let size = size.max(1);
        let mut qb = QueryBuilder::<Sqlite>::new(format!(
            "SELECT (timestamp / {}) * {size}, tool_name, status, latency, COALESCE(cost,0.0) FROM mcp_tool_logs",
            size * 1000
        ));
        push_mcp_filters(&mut qb, f);
        let rows = qb.build().fetch_all(self.pool()).await?;
        rows.iter()
            .map(|r| {
                Ok((
                    r.try_get(0)?,
                    r.try_get(1)?,
                    r.try_get(2)?,
                    r.try_get(3)?,
                    r.try_get(4)?,
                ))
            })
            .collect()
    }

    fn mcp_buckets<T>(
        rows: &[McpPoint],
        f: &McpSearchFilters,
        size: i64,
        stat: impl Fn(&[&McpPoint]) -> T,
    ) -> Vec<(String, T)> {
        let mut groups: BTreeMap<i64, Vec<&McpPoint>> = BTreeMap::new();
        for ts in bucket_timestamps(f.start_time, f.end_time, size) {
            groups.insert(ts, vec![]);
        }
        for r in rows {
            groups.entry(r.0).or_default().push(r);
        }
        groups
            .iter()
            .map(|(ts, v)| (ts_string(*ts), stat(v)))
            .collect()
    }

    pub async fn mcp_histogram(&self, f: &McpSearchFilters, size: i64) -> Result<Value> {
        let rows = self.mcp_points(f, size).await?;
        let buckets: Vec<Value> = Self::mcp_buckets(&rows, f, size, |v| {
            let c = |s: &str| v.iter().filter(|r| r.2 == s).count();
            json!({"count": v.len(), "success": c(STATUS_SUCCESS), "error": c(STATUS_ERROR), "cancelled": c(STATUS_CANCELLED)})
        })
        .into_iter()
        .map(with_ts)
        .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": size}))
    }

    pub async fn mcp_cost_histogram(&self, f: &McpSearchFilters, size: i64) -> Result<Value> {
        let rows = self.mcp_points(f, size).await?;
        let buckets: Vec<Value> = Self::mcp_buckets(
            &rows,
            f,
            size,
            |v| json!({"total_cost": v.iter().map(|r| r.4).sum::<f64>()}),
        )
        .into_iter()
        .map(with_ts)
        .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": size}))
    }

    pub async fn mcp_latency_histogram(&self, f: &McpSearchFilters, size: i64) -> Result<Value> {
        let rows = self.mcp_points(f, size).await?;
        let buckets: Vec<Value> = Self::mcp_buckets(&rows, f, size, |v| {
            let mut lats: Vec<f64> = v
                .iter()
                .filter(|r| r.2 != STATUS_PROCESSING)
                .filter_map(|r| r.3)
                .collect();
            lats.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            json!({
                "avg_latency": avg(&lats), "p90_latency": percentile(&lats, 90.0),
                "p95_latency": percentile(&lats, 95.0), "p99_latency": percentile(&lats, 99.0),
                "avg_overhead": 0.0, "p90_overhead": 0.0, "p95_overhead": 0.0, "p99_overhead": 0.0,
                "total_requests": v.len(),
            })
        })
        .into_iter()
        .map(with_ts)
        .collect();
        Ok(json!({"buckets": buckets, "bucket_size_seconds": size}))
    }

    pub async fn mcp_top_tools(&self, f: &McpSearchFilters, limit: i64) -> Result<Value> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT tool_name, COUNT(*), TOTAL(cost) FROM mcp_tool_logs",
        );
        push_mcp_filters(&mut qb, f);
        qb.push(" GROUP BY tool_name ORDER BY COUNT(*) DESC LIMIT ")
            .push_bind(limit);
        let rows = qb.build().fetch_all(self.pool()).await?;
        let tools: Vec<Value> = rows
            .iter()
            .map(|r| {
                Ok(json!({
                    "tool_name": r.try_get::<String, _>(0)?,
                    "count": r.try_get::<i64, _>(1)?,
                    "cost": r.try_get::<f64, _>(2)?,
                }))
            })
            .collect::<Result<_>>()?;
        Ok(json!({ "tools": tools }))
    }

    /// `GET /api/mcp-logs/filterdata`.
    pub async fn mcp_filter_data(&self, dims: &[String], q: Option<&str>) -> Result<Value> {
        let want = |d: &str| dims.is_empty() || dims.iter().any(|x| x == d);
        let distinct = |col: &str| {
            format!(
                "SELECT DISTINCT {col} FROM mcp_tool_logs WHERE {col} IS NOT NULL AND {col} != '' ORDER BY {col} LIMIT 1000"
            )
        };
        let mut out = Map::new();
        for (key, col) in [
            ("tool_names", "tool_name"),
            ("server_labels", "server_label"),
            ("apps", "app"),
            ("user_agents", "user_agent"),
        ] {
            if want(key) {
                out.insert(key.into(), json!(self.distinct(&distinct(col), q).await?));
            }
        }
        if want("virtual_keys") {
            out.insert(
                "virtual_keys".into(),
                json!(
                    self.id_names("mcp_tool_logs", "virtual_key_id", "virtual_key_name", q)
                        .await?
                ),
            );
        }
        for (key, id, name) in [
            ("users", "user_id", "user_name"),
            ("teams", "team_id", "team_name"),
            ("customers", "customer_id", "customer_name"),
            ("business_units", "business_unit_id", "business_unit_id"),
            ("projects", "project_id", "project_name"),
        ] {
            if want(key) {
                out.insert(
                    key.into(),
                    json!(self.id_names("mcp_tool_logs", id, name, q).await?),
                );
            }
        }
        Ok(Value::Object(out))
    }
}

fn with_ts((ts, mut v): (String, Value)) -> Value {
    if let Value::Object(m) = &mut v {
        m.insert("timestamp".into(), Value::String(ts));
    }
    v
}

/// `(bucket, tool_name, status, latency, cost)` for one MCP tool log row.
type McpPoint = (i64, String, String, Option<f64>, f64);

struct ModelAgg {
    provider: String,
    model: String,
    requests: i64,
    success: i64,
    tokens: i64,
    cost: f64,
    avg_latency: f64,
    throughput: f64,
}
