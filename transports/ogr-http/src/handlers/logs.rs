//! Logs and dashboard APIs (Bifrost `handlers/logging.go`): `/api/logs*` and
//! `/api/mcp-logs*`. Query parameters, paths and JSON shapes match what the
//! Console's `logsApi.ts` / `mcpLogsApi.ts` send and expect.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use ogr_framework::logstore::{
    LogStore, McpSearchFilters, Pagination, SearchFilters, default_bucket_size, resolve_period,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::util::mgmt_error;
use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/logs", get(list_logs).delete(delete_logs))
        .route("/api/logs/stats", get(stats))
        .route("/api/logs/histogram", get(histogram))
        .route("/api/logs/histogram/tokens", get(token_histogram))
        .route("/api/logs/histogram/cost", get(cost_histogram))
        .route("/api/logs/histogram/models", get(model_histogram))
        .route("/api/logs/histogram/latency", get(latency_histogram))
        .route("/api/logs/histogram/throughput", get(throughput_histogram))
        .route(
            "/api/logs/histogram/cost/by-provider",
            get(provider_cost_histogram),
        )
        .route(
            "/api/logs/histogram/tokens/by-provider",
            get(provider_token_histogram),
        )
        .route(
            "/api/logs/histogram/latency/by-provider",
            get(provider_latency_histogram),
        )
        .route(
            "/api/logs/histogram/throughput/by-provider",
            get(provider_throughput_histogram),
        )
        .route("/api/logs/rankings", get(model_rankings))
        .route("/api/logs/rankings/by-dimension", get(dimension_rankings))
        .route("/api/logs/dropped", get(dropped))
        .route("/api/logs/filterdata", get(filter_data))
        .route("/api/logs/recalculate-cost", post(recalculate_cost))
        .route("/api/logs/recalculate-cost/status", get(recalc_status))
        .route("/api/logs/recalculate-cost/cancel", post(recalc_status))
        .route("/api/logs/sessions/{session_id}", get(session_logs))
        .route(
            "/api/logs/sessions/{session_id}/summary",
            get(session_summary),
        )
        .route("/api/logs/{id}", get(get_log))
        .route("/api/mcp-logs", get(list_mcp_logs).delete(delete_mcp_logs))
        .route("/api/mcp-logs/stats", get(mcp_stats))
        .route("/api/mcp-logs/filterdata", get(mcp_filter_data))
        .route("/api/mcp-logs/histogram", get(mcp_histogram))
        .route("/api/mcp-logs/histogram/cost", get(mcp_cost_histogram))
        .route(
            "/api/mcp-logs/histogram/latency",
            get(mcp_latency_histogram),
        )
        .route("/api/mcp-logs/histogram/top-tools", get(mcp_top_tools))
        .route("/api/mcp-logs/{id}", get(get_mcp_log))
}

type ApiResult = Result<Response, ApiErr>;

/// Boxed error response (keeps `Result` small).
pub struct ApiErr(Box<Response>);

impl From<Response> for ApiErr {
    fn from(r: Response) -> Self {
        Self(Box::new(r))
    }
}

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        *self.0
    }
}
type Q = Query<Vec<(String, String)>>;

/// Query parameters (repeated keys preserved).
struct Params(Vec<(String, String)>);

impl Params {
    fn get(&self, k: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, v)| key == k && !v.is_empty())
            .map(|(_, v)| v.as_str())
    }

    fn csv(&self, k: &str) -> Vec<String> {
        self.get(k)
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// JSON array (`["a, b","c"]`) or comma-separated (Bifrost `parseStringArrayParam`).
    fn array(&self, k: &str) -> Vec<String> {
        match self.get(k) {
            Some(v) if v.trim_start().starts_with('[') => {
                serde_json::from_str::<Vec<String>>(v.trim()).unwrap_or_else(|_| self.csv(k))
            }
            _ => self.csv(k),
        }
    }

    fn f64(&self, k: &str) -> Option<f64> {
        self.get(k)?.parse().ok()
    }

    fn i64(&self, k: &str) -> Option<i64> {
        self.get(k)?.parse().ok()
    }

    fn bool(&self, k: &str) -> bool {
        matches!(self.get(k), Some("true" | "1" | "TRUE" | "True"))
    }

    fn time(&self, k: &str) -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(self.get(k)?)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    }

    /// `(start, end)` from `period` (wins) or `start_time` / `end_time`.
    fn window(&self) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        if let Some((s, e)) = self
            .get("period")
            .and_then(|p| resolve_period(p, Utc::now()))
        {
            return (Some(s), Some(e));
        }
        (self.time("start_time"), self.time("end_time"))
    }

    fn trimmed(&self, k: &str) -> Option<String> {
        self.get(k)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    }
}

fn log_filters(p: &Params) -> SearchFilters {
    let (start_time, end_time) = p.window();
    let mut metadata: Vec<(String, Vec<String>)> = Vec::new();
    for (k, v) in &p.0 {
        let Some(key) = k.strip_prefix("metadata_").filter(|k| !k.is_empty()) else {
            continue;
        };
        let vals: Vec<String> = if v.trim_start().starts_with('[') {
            serde_json::from_str(v.trim()).unwrap_or_else(|_| vec![v.clone()])
        } else {
            vec![v.clone()]
        };
        match metadata.iter_mut().find(|(mk, _)| mk == key) {
            Some((_, existing)) => existing.extend(vals),
            None => metadata.push((key.to_string(), vals)),
        }
    }
    SearchFilters {
        providers: p.csv("providers"),
        models: p.csv("models"),
        aliases: p.csv("aliases"),
        status: p.csv("status"),
        objects: p.csv("objects"),
        parent_request_id: p.trimmed("parent_request_id"),
        selected_key_ids: p.csv("selected_key_ids"),
        virtual_key_ids: p.csv("virtual_key_ids"),
        routing_rule_ids: p.csv("routing_rule_ids"),
        model_router_ids: p.csv("model_router_ids"),
        complexity_tiers: p.csv("complexity_tiers"),
        complexity_mechanisms: p.csv("complexity_mechanisms"),
        team_ids: p.csv("team_ids"),
        customer_ids: p.csv("customer_ids"),
        user_ids: p.csv("user_ids"),
        business_unit_ids: p.csv("business_unit_ids"),
        project_ids: p.csv("project_ids"),
        stop_reasons: p.csv("stop_reasons"),
        tool_call_names: p.array("tool_call_names"),
        apps: p.array("apps"),
        user_agents: p.array("user_agents"),
        session_id: p.trimmed("session_id"),
        start_time,
        end_time,
        min_latency: p.f64("min_latency"),
        max_latency: p.f64("max_latency"),
        min_tokens: p.i64("min_tokens"),
        max_tokens: p.i64("max_tokens"),
        min_cost: p.f64("min_cost"),
        max_cost: p.f64("max_cost"),
        missing_cost_only: p.bool("missing_cost_only"),
        guardrail_outcomes: p.csv("guardrail_outcomes"),
        content_search: p.trimmed("content_search"),
        request_id: p.trimmed("request_id"),
        // group_sessions needs roots_only and collapses further; we serve roots only.
        roots_only: p.bool("roots_only") || p.bool("group_sessions"),
        metadata,
    }
}

fn mcp_filters(p: &Params) -> McpSearchFilters {
    let (start_time, end_time) = p.window();
    McpSearchFilters {
        tool_names: p.csv("tool_names"),
        server_labels: p.csv("server_labels"),
        status: p.csv("status"),
        virtual_key_ids: p.csv("virtual_key_ids"),
        llm_request_ids: p.csv("llm_request_ids"),
        user_ids: p.csv("user_ids"),
        team_ids: p.csv("team_ids"),
        customer_ids: p.csv("customer_ids"),
        business_unit_ids: p.csv("business_unit_ids"),
        project_ids: p.csv("project_ids"),
        apps: p.array("apps"),
        user_agents: p.array("user_agents"),
        session_id: p.trimmed("session_id"),
        start_time,
        end_time,
        min_latency: p.f64("min_latency"),
        max_latency: p.f64("max_latency"),
        content_search: p.trimmed("content_search"),
    }
}

fn pagination(p: &Params, sorts: &[&str]) -> Result<Pagination, ApiErr> {
    let mut pg = Pagination::default();
    if let Some(l) = p.get("limit") {
        let l: i64 = l
            .parse()
            .map_err(|_| bad_request("limit must be an integer"))?;
        if l <= 0 {
            return Err(bad_request("limit must be greater than 0"));
        }
        if l > 1000 {
            return Err(bad_request("limit cannot exceed 1000"));
        }
        pg.limit = l;
    }
    if let Some(o) = p.i64("offset") {
        if o < 0 {
            return Err(bad_request("offset cannot be negative"));
        }
        pg.offset = o;
    }
    if let Some(s) = p.get("sort_by").filter(|s| sorts.contains(s)) {
        pg.sort_by = s.to_string();
    }
    if let Some(o) = p.get("order").filter(|o| *o == "asc" || *o == "desc") {
        pg.order = o.to_string();
    }
    Ok(pg)
}

fn bad_request(m: impl Into<String>) -> ApiErr {
    mgmt_error(StatusCode::BAD_REQUEST, m).into()
}

fn internal(e: impl std::fmt::Display) -> ApiErr {
    tracing::error!(error = %e, "log store query failed");
    mgmt_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("log query failed: {e}"),
    )
    .into()
}

fn store(state: &SharedState) -> Result<LogStore, ApiErr> {
    state
        .observability
        .get()
        .and_then(|o| o.store.clone())
        .ok_or_else(|| {
            mgmt_error(StatusCode::SERVICE_UNAVAILABLE, "log store is not enabled").into()
        })
}

fn ok(v: impl serde::Serialize) -> ApiResult {
    Ok(Json(v).into_response())
}

// ----------------------------------------------------------------- logs

async fn list_logs(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    let pg = pagination(&p, &["timestamp", "latency", "tokens", "cost"])?;
    let r = store(&s)?
        .search(&log_filters(&p), &pg)
        .await
        .map_err(internal)?;
    ok(r)
}

async fn get_log(State(s): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    match store(&s)?.get_log(&id).await.map_err(internal)? {
        Some(l) => ok(l),
        None => Err(mgmt_error(StatusCode::NOT_FOUND, "log not found").into()),
    }
}

#[derive(Deserialize)]
struct DeleteBody {
    #[serde(default)]
    ids: Vec<String>,
}

async fn delete_logs(State(s): State<SharedState>, body: Option<Json<DeleteBody>>) -> ApiResult {
    let ids = body.map(|b| b.0.ids).unwrap_or_default();
    if ids.is_empty() {
        return Err(bad_request("ids are required"));
    }
    store(&s)?.delete_logs(&ids).await.map_err(internal)?;
    ok(json!({"message": "logs deleted successfully"}))
}

async fn stats(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    let st = store(&s)?;
    let f = log_filters(&p);
    let cur = st.stats(&f).await.map_err(internal)?;
    let mut v = serde_json::to_value(&cur).unwrap_or_default();
    if p.bool("compare_to_previous") {
        match (f.start_time, f.end_time) {
            (Some(start), Some(end)) => {
                let len = end - start;
                let mut pf = f.clone();
                pf.start_time = Some(start - len);
                pf.end_time = Some(start - chrono::Duration::milliseconds(1));
                let prev = st.stats(&pf).await.map_err(internal)?;
                v["previous"] = serde_json::to_value(prev).unwrap_or_default();
                v["has_previous_period"] = json!(true);
            }
            _ => v["has_previous_period"] = json!(false),
        }
    }
    ok(v)
}

/// Shared shape of the histogram endpoints.
macro_rules! histogram_handler {
    ($name:ident, $method:ident) => {
        async fn $name(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
            let p = Params(q);
            let f = log_filters(&p);
            let size = default_bucket_size(f.start_time, f.end_time);
            ok(store(&s)?.$method(&f, size).await.map_err(internal)?)
        }
    };
}

histogram_handler!(histogram, histogram);
histogram_handler!(token_histogram, token_histogram);
histogram_handler!(model_histogram, model_histogram);
histogram_handler!(latency_histogram, latency_histogram);
histogram_handler!(throughput_histogram, throughput_histogram);
histogram_handler!(provider_cost_histogram, provider_cost_histogram);
histogram_handler!(provider_token_histogram, provider_token_histogram);
histogram_handler!(provider_latency_histogram, provider_latency_histogram);
histogram_handler!(provider_throughput_histogram, provider_throughput_histogram);

/// `bucket_size` (seconds) may override the derived width (Bifrost `parseBucketSizeOverride`).
async fn cost_histogram(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    let f = log_filters(&p);
    let size = match p.get("bucket_size") {
        Some(raw) => {
            let size: i64 = raw
                .parse()
                .ok()
                .filter(|v| (60..=31 * 24 * 3600).contains(v))
                .ok_or_else(|| {
                    bad_request(format!(
                        "invalid bucket_size: {raw}. Expected seconds between 60 and 2678400"
                    ))
                })?;
            if (size < 3600 && 3600 % size != 0) || (size >= 3600 && size % 3600 != 0) {
                return Err(bad_request(format!(
                    "invalid bucket_size: {size}. Below an hour it must divide 3600; otherwise it must be a whole number of hours"
                )));
            }
            if f.start_time.is_none() || f.end_time.is_none() {
                return Err(bad_request(
                    "bucket_size requires start_time and end_time, or period",
                ));
            }
            size
        }
        None => default_bucket_size(f.start_time, f.end_time),
    };
    ok(store(&s)?
        .cost_histogram(&f, size)
        .await
        .map_err(internal)?)
}

fn ranking_limit(p: &Params) -> Result<Option<usize>, ApiErr> {
    if p.bool("all") {
        return Ok(None);
    }
    match p.get("limit") {
        None => Ok(Some(100)),
        Some(l) => l
            .parse::<usize>()
            .ok()
            .filter(|v| *v >= 1)
            .map(Some)
            .ok_or_else(|| {
                bad_request(format!(
                    "Invalid limit: {l}. Expected a positive integer, or all=true for no limit"
                ))
            }),
    }
}

async fn model_rankings(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    let limit = ranking_limit(&p)?;
    ok(store(&s)?
        .model_rankings(&log_filters(&p), limit)
        .await
        .map_err(internal)?)
}

async fn dimension_rankings(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    let dim = p.get("dimension").unwrap_or("").to_string();
    let limit = ranking_limit(&p)?;
    match store(&s)?
        .dimension_rankings(&log_filters(&p), &dim, limit)
        .await
        .map_err(internal)?
    {
        Some(v) => ok(v),
        None => Err(bad_request(format!(
            "Invalid dimension: {dim}. Valid values: team, customer, business_unit, project, user, virtual_key, app, user_agent, model_router, complexity_tier"
        ))),
    }
}

async fn dropped(State(s): State<SharedState>) -> ApiResult {
    let n = s.observability.get().map(|o| o.dropped()).unwrap_or(0);
    ok(json!({ "dropped_requests": n }))
}

async fn filter_data(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    ok(store(&s)?
        .filter_data(&p.csv("dimensions"), p.get("q"))
        .await
        .map_err(internal)?)
}

/// Cost recalculation needs a pricing catalog, which this gateway does not
/// ship yet; the endpoints report an idle job so the Console stays usable.
fn idle_job(message: &str) -> Value {
    json!({"status": "idle", "total": 0, "processed": 0, "updated": 0, "skipped": 0, "message": message})
}

async fn recalculate_cost() -> ApiResult {
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "status": "completed", "total": 0, "processed": 0, "updated": 0, "skipped": 0,
            "message": "cost recalculation is not available: no pricing catalog configured",
            "started_at": Utc::now(), "updated_at": Utc::now(),
        })),
    )
        .into_response())
}

async fn recalc_status() -> ApiResult {
    ok(idle_job("no cost recalculation job"))
}

async fn session_logs(
    State(s): State<SharedState>,
    Path(session_id): Path<String>,
    Query(q): Q,
) -> ApiResult {
    let p = Params(q);
    let pg = pagination(&p, &["timestamp"])?;
    let order = p.get("order").unwrap_or("asc");
    let (logs, count) = store(&s)?
        .session_logs(&session_id, pg.limit, pg.offset, order)
        .await
        .map_err(internal)?;
    let returned = logs.len() as i64;
    ok(json!({
        "session_id": session_id,
        "logs": logs,
        "pagination": {"limit": pg.limit, "offset": pg.offset, "sort_by": "timestamp", "order": order, "total_count": count},
        "count": count,
        "returned_count": returned,
        "has_more": pg.offset + returned < count,
    }))
}

async fn session_summary(
    State(s): State<SharedState>,
    Path(session_id): Path<String>,
) -> ApiResult {
    let (count, cost, tokens, first, last) = store(&s)?
        .session_summary(&session_id)
        .await
        .map_err(internal)?;
    if count == 0 {
        return Err(mgmt_error(StatusCode::NOT_FOUND, "session not found").into());
    }
    let ts = |ms: Option<i64>| ms.and_then(DateTime::<Utc>::from_timestamp_millis);
    ok(json!({
        "session_id": session_id,
        "count": count,
        "total_cost": cost,
        "total_tokens": tokens,
        "started_at": ts(first),
        "latest_at": ts(last),
        "duration_ms": last.unwrap_or(0) - first.unwrap_or(0),
    }))
}

// ------------------------------------------------------------- MCP logs

async fn list_mcp_logs(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    let pg = pagination(&p, &["timestamp", "latency", "cost"])?;
    ok(store(&s)?
        .search_mcp(&mcp_filters(&p), &pg)
        .await
        .map_err(internal)?)
}

async fn get_mcp_log(State(s): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    match store(&s)?.get_mcp_log(&id).await.map_err(internal)? {
        Some(l) => ok(l),
        None => Err(mgmt_error(StatusCode::NOT_FOUND, "mcp log not found").into()),
    }
}

async fn delete_mcp_logs(
    State(s): State<SharedState>,
    body: Option<Json<DeleteBody>>,
) -> ApiResult {
    let ids = body.map(|b| b.0.ids).unwrap_or_default();
    if ids.is_empty() {
        return Err(bad_request("ids are required"));
    }
    store(&s)?.delete_mcp_logs(&ids).await.map_err(internal)?;
    ok(json!({"message": "mcp logs deleted successfully"}))
}

async fn mcp_stats(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    let st = store(&s)?;
    let f = mcp_filters(&p);
    let mut v = serde_json::to_value(st.mcp_stats(&f).await.map_err(internal)?).unwrap_or_default();
    if p.bool("compare_to_previous") {
        match (f.start_time, f.end_time) {
            (Some(start), Some(end)) => {
                let mut pf = f.clone();
                pf.start_time = Some(start - (end - start));
                pf.end_time = Some(start - chrono::Duration::milliseconds(1));
                v["previous"] = serde_json::to_value(st.mcp_stats(&pf).await.map_err(internal)?)
                    .unwrap_or_default();
                v["has_previous_period"] = json!(true);
            }
            _ => v["has_previous_period"] = json!(false),
        }
    }
    ok(v)
}

async fn mcp_filter_data(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    ok(store(&s)?
        .mcp_filter_data(&p.csv("dimensions"), p.get("q"))
        .await
        .map_err(internal)?)
}

macro_rules! mcp_histogram_handler {
    ($name:ident, $method:ident) => {
        async fn $name(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
            let p = Params(q);
            let f = mcp_filters(&p);
            let size = default_bucket_size(f.start_time, f.end_time);
            ok(store(&s)?.$method(&f, size).await.map_err(internal)?)
        }
    };
}

mcp_histogram_handler!(mcp_histogram, mcp_histogram);
mcp_histogram_handler!(mcp_cost_histogram, mcp_cost_histogram);
mcp_histogram_handler!(mcp_latency_histogram, mcp_latency_histogram);

async fn mcp_top_tools(State(s): State<SharedState>, Query(q): Q) -> ApiResult {
    let p = Params(q);
    let limit = p.i64("limit").filter(|l| *l > 0).unwrap_or(10);
    ok(store(&s)?
        .mcp_top_tools(&mcp_filters(&p), limit)
        .await
        .map_err(internal)?)
}

#[cfg(test)]
mod tests {

    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use ogr_framework::logstore::{Log, McpToolLog};
    use tower::ServiceExt;

    use super::*;
    use crate::state::test_state;

    async fn app() -> (Router, LogStore) {
        let store = LogStore::open_memory().await.unwrap();
        let now = Utc::now();
        let mk = |id: &str, provider: &str, status: &str, mins: i64| Log {
            id: id.into(),
            timestamp: now - chrono::Duration::minutes(mins),
            created_at: now,
            object: "chat_completion".into(),
            provider: provider.into(),
            model: "m".into(),
            status: status.into(),
            latency: Some(10.0 * mins as f64),
            token_usage: Some(
                json!({"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}),
            ),
            metadata: Some(json!({"env": "prod"})),
            content_summary: format!("text {id}"),
            ..Default::default()
        };
        store
            .write_batch(
                &[
                    mk("a", "openai", "success", 1),
                    mk("b", "anthropic", "error", 2),
                ],
                &[McpToolLog {
                    id: "m1".into(),
                    timestamp: now,
                    created_at: now,
                    tool_name: "search".into(),
                    server_label: "web".into(),
                    status: "success".into(),
                    latency: Some(5.0),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        let state = test_state(Some(store.clone())).await;
        (routes().with_state(state), store)
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn list_shape_and_filters() {
        let (app, _) = app().await;
        let (st, v) = call(
            &app,
            "GET",
            "/api/logs?limit=10&offset=0&sort_by=timestamp&order=desc",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["logs"].as_array().unwrap().len(), 2);
        assert_eq!(
            v["pagination"],
            json!({"limit":10,"offset":0,"sort_by":"timestamp","order":"desc","total_count":2})
        );
        assert_eq!(v["has_logs"], true);
        for k in [
            "total_requests",
            "success_rate",
            "user_facing_success_rate",
            "user_facing_total_requests",
            "average_latency",
            "total_tokens",
            "prompt_tokens",
            "completion_tokens",
            "total_cost",
        ] {
            assert!(v["stats"].get(k).is_some(), "stats.{k}");
        }
        let log = &v["logs"][0];
        for k in [
            "id",
            "timestamp",
            "object",
            "provider",
            "model",
            "status",
            "stream",
            "created_at",
            "fallback_index",
            "number_of_retries",
            "token_usage",
            "latency",
            "content_hidden",
        ] {
            assert!(log.get(k).is_some(), "log.{k}");
        }
        assert!(log.get("is_bifrost_error").is_none());

        let (_, v) = call(
            &app,
            "GET",
            "/api/logs?providers=anthropic&period=24h",
            None,
        )
        .await;
        assert_eq!(v["pagination"]["total_count"], 1);
        let (_, v) = call(
            &app,
            "GET",
            "/api/logs?metadata_env=%5B%22prod%22%5D&content_search=text%20a",
            None,
        )
        .await;
        assert_eq!(v["logs"][0]["id"], "a");
        let (st, _) = call(&app, "GET", "/api/logs?limit=5000", None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn detail_delete_and_stats() {
        let (app, _) = app().await;
        let (st, v) = call(&app, "GET", "/api/logs/a", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["id"], "a");
        let (st, v) = call(&app, "GET", "/api/logs/nope", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(v["error"]["message"], "log not found");

        let (_, v) = call(
            &app,
            "GET",
            "/api/logs/stats?period=1h&compare_to_previous=true",
            None,
        )
        .await;
        assert_eq!(v["total_requests"], 2);
        assert_eq!(v["success_rate"], 50.0);
        assert_eq!(v["has_previous_period"], true);
        assert_eq!(v["previous"]["total_requests"], 0);

        let (st, _) = call(&app, "DELETE", "/api/logs", Some(json!({"ids": ["a"]}))).await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = call(&app, "GET", "/api/logs/a", None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _) = call(&app, "DELETE", "/api/logs", Some(json!({"ids": []}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn dashboard_endpoints() {
        let (app, _) = app().await;
        for path in [
            "/api/logs/histogram",
            "/api/logs/histogram/tokens",
            "/api/logs/histogram/cost",
            "/api/logs/histogram/models",
            "/api/logs/histogram/latency",
            "/api/logs/histogram/throughput",
            "/api/logs/histogram/cost/by-provider",
            "/api/logs/histogram/tokens/by-provider",
            "/api/logs/histogram/latency/by-provider",
            "/api/logs/histogram/throughput/by-provider",
        ] {
            let (st, v) = call(&app, "GET", &format!("{path}?period=1h"), None).await;
            assert_eq!(st, StatusCode::OK, "{path}");
            assert_eq!(v["bucket_size_seconds"], 60, "{path}");
            assert!(v["buckets"].as_array().unwrap().len() >= 60, "{path}");
            assert!(v["buckets"][0]["timestamp"].is_string(), "{path}");
        }
        let (_, v) = call(
            &app,
            "GET",
            "/api/logs/histogram/cost/by-provider?period=1h",
            None,
        )
        .await;
        assert_eq!(v["providers"], json!(["anthropic", "openai"]));
        let (st, _) = call(
            &app,
            "GET",
            "/api/logs/histogram/cost?period=1h&bucket_size=7",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (_, v) = call(
            &app,
            "GET",
            "/api/logs/histogram/cost?period=24h&bucket_size=1800",
            None,
        )
        .await;
        assert_eq!(v["bucket_size_seconds"], 1800);

        let (_, v) = call(&app, "GET", "/api/logs/rankings?period=1h", None).await;
        assert_eq!(v["rankings"].as_array().unwrap().len(), 2);
        let (st, _) = call(
            &app,
            "GET",
            "/api/logs/rankings/by-dimension?dimension=planet",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (_, v) = call(
            &app,
            "GET",
            "/api/logs/rankings/by-dimension?dimension=team",
            None,
        )
        .await;
        assert_eq!(v["dimension"], "team");
        let (_, v) = call(&app, "GET", "/api/logs/filterdata?dimensions=models", None).await;
        assert_eq!(v, json!({"models": ["m"]}));
        let (_, v) = call(&app, "GET", "/api/logs/dropped", None).await;
        assert_eq!(v, json!({"dropped_requests": 0}));
        let (_, v) = call(&app, "GET", "/api/logs/recalculate-cost/status", None).await;
        assert_eq!(v["status"], "idle");
    }

    #[tokio::test]
    async fn mcp_endpoints() {
        let (app, _) = app().await;
        let (_, v) = call(&app, "GET", "/api/mcp-logs?limit=20&offset=0", None).await;
        assert_eq!(v["pagination"]["total_count"], 1);
        assert_eq!(v["has_logs"], true);
        assert_eq!(v["logs"][0]["tool_name"], "search");
        let (_, v) = call(&app, "GET", "/api/mcp-logs/m1", None).await;
        assert_eq!(v["server_label"], "web");
        let (_, v) = call(&app, "GET", "/api/mcp-logs/stats", None).await;
        assert_eq!(v["total_executions"], 1);
        let (_, v) = call(&app, "GET", "/api/mcp-logs/filterdata", None).await;
        assert_eq!(v["tool_names"], json!(["search"]));
        for path in [
            "/api/mcp-logs/histogram",
            "/api/mcp-logs/histogram/cost",
            "/api/mcp-logs/histogram/latency",
        ] {
            let (st, v) = call(&app, "GET", &format!("{path}?period=1h"), None).await;
            assert_eq!(st, StatusCode::OK);
            assert!(v["buckets"].is_array());
        }
        let (_, v) = call(&app, "GET", "/api/mcp-logs/histogram/top-tools", None).await;
        assert_eq!(
            v["tools"][0],
            json!({"tool_name": "search", "count": 1, "cost": 0.0})
        );
        let (st, _) = call(
            &app,
            "DELETE",
            "/api/mcp-logs",
            Some(json!({"ids": ["m1"]})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn disabled_store_is_503() {
        let state = test_state(None).await;
        let app = routes().with_state(state);
        let (st, _) = call(&app, "GET", "/api/logs", None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    }
}
