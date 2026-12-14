//! Relays management API (`/api/relays`), Relay Logs (`/api/relay-logs`) and
//! the relay gateway (`/relay/{name}/{*path}`). Shapes follow Bifrost's
//! `handlers/relays.go` and `handlers/relaygateway.go`.

use std::collections::HashMap;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, RawQuery, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use chrono::{DateTime, Utc};
use ogr_framework::logstore::{default_bucket_size, resolve_period};
use ogr_relays::{
    Pagination, RelayBody, RelayCall, RelayConfig, RelayLogFilters, RelayLogStore, RelayStoreError,
    config::valid_relay_name, preview::UsagePreviewInput,
};
use ogr_schemas::RequestType;
use serde::Deserialize;
use serde_json::{Value, json};

use super::config::{ApiErr, err};
use super::util::{ApiError, context_from_headers};
use crate::state::SharedState;

const RELAYS_MAX_PAGE_SIZE: usize = 1000;
const RELAY_LOGS_MAX_LIMIT: i64 = 1000;
const SPEC_MAX_BYTES: usize = 10 * 1024 * 1024;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/relays", get(list).post(create))
        .route("/api/relays/usage-preview", post(preview))
        .route("/api/relays/openapi-spec", post(fetch_openapi_spec))
        .route(
            "/api/relays/{name}",
            get(get_one).put(update).delete(delete),
        )
        .route("/api/relay-logs", get(search_logs).delete(delete_logs))
        .route("/api/relay-logs/stats", get(log_stats))
        .route("/api/relay-logs/filterdata", get(log_filter_data))
        .route("/api/relay-logs/histogram", get(log_histogram))
        .route(
            "/api/relay-logs/histogram/latency",
            get(log_latency_histogram),
        )
        .route("/api/relay-logs/top-endpoints", get(top_endpoints))
        .route("/api/relay-logs/{id}", get(get_log))
        .route("/relay/{name}", any(relay_root))
        .route("/relay/{name}/{*path}", any(relay_path))
        .layer(DefaultBodyLimit::max(super::inference::MAX_BODY_BYTES))
}

/// Bootstrap slot 5: relay tables, relay logs, config.json relays, governance hook.
pub async fn bootstrap(state: &SharedState) -> anyhow::Result<()> {
    let obs = state.observability.get();
    let logs = obs.and_then(|o| o.store.as_ref()).map(|s| s.pool().clone());
    let content_logging = obs.is_none_or(|o| !o.config.disable_content_logging);
    state
        .relays
        .bootstrap(ogr_relays::RelayBootstrap {
            config: state.config.as_ref().map(|c| &c.raw),
            logs,
            content_logging,
            log_retention_days: obs.map(|o| o.config.log_retention_days),
        })
        .await?;
    state
        .relays
        .add_plugin(ogr_relays::governance::GovernanceRelayHook::new(
            state.governance.clone(),
            state.store.clone(),
        ));
    Ok(())
}

impl From<RelayStoreError> for ApiErr {
    fn from(e: RelayStoreError) -> Self {
        match e {
            RelayStoreError::NotFound => err(404, "relay not found"),
            RelayStoreError::Conflict(m) => err(409, m),
            RelayStoreError::Invalid(m) => err(400, m),
            RelayStoreError::Db(m) => {
                tracing::error!(error = %m, "relay store error");
                err(500, "failed to save relay")
            }
        }
    }
}

/// Dashboard auth is off or unconfigured (Bifrost `isAuthBypassed`).
fn auth_bypassed(state: &SharedState) -> bool {
    state.store.auth_config().filter(|a| a.is_enabled).is_none()
}

/// Changing where a relay sends its credential, or which secrets it
/// references, needs an authenticated admin (Bifrost `requireGenuineAuthForRelayChange`).
fn require_genuine_auth(
    state: &SharedState,
    old: Option<&RelayConfig>,
    next: &RelayConfig,
) -> Result<(), ApiErr> {
    if !auth_bypassed(state) {
        return Ok(());
    }
    let changed = RelayConfig::dial_changes(old, next);
    if changed.is_empty() {
        return Ok(());
    }
    Err(err(
        403,
        format!(
            "Changing where a relay sends its credential or which secrets it references ({}) requires an authenticated admin session; dashboard auth is currently disabled or unconfigured. Enable dashboard authentication first, or declare the relay in config.json.",
            changed.join(", ")
        ),
    ))
}

fn parse_relay(body: &Bytes) -> Result<RelayConfig, ApiErr> {
    serde_json::from_slice(body).map_err(|e| err(400, format!("invalid relay: {e}")))
}

// ---------------------------------------------------------------- CRUD

#[derive(Debug, Deserialize)]
struct ListQuery {
    search: Option<String>,
    limit: Option<String>,
    offset: Option<String>,
}

async fn list(
    State(state): State<SharedState>,
    axum::extract::Query(q): axum::extract::Query<ListQuery>,
) -> Result<Json<Value>, ApiErr> {
    let search = q.search.unwrap_or_default().trim().to_lowercase();
    let limit = match q.limit.as_deref().filter(|s| !s.is_empty()) {
        None => 0,
        Some(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=RELAYS_MAX_PAGE_SIZE).contains(n))
            .ok_or_else(|| {
                err(
                    400,
                    format!("invalid limit: must be between 1 and {RELAYS_MAX_PAGE_SIZE}"),
                )
            })?,
    };
    let offset = match q.offset.as_deref().filter(|s| !s.is_empty()) {
        None => 0,
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| err(400, "invalid offset: must be zero or more"))?,
    };
    let matches: Vec<Value> = state
        .relays
        .list()
        .await?
        .into_iter()
        .filter(|c| {
            search.is_empty()
                || c.name.to_lowercase().contains(&search)
                || c.description.to_lowercase().contains(&search)
        })
        .map(|c| c.to_api())
        .collect();
    let total = matches.len();
    let mut page: Vec<Value> = matches.into_iter().skip(offset).collect();
    if limit > 0 {
        page.truncate(limit);
    }
    Ok(Json(
        json!({ "relays": page, "count": page.len(), "total_count": total }),
    ))
}

async fn get_one(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    Ok(Json(state.relays.get(&name).await?.to_api()))
}

async fn create(State(state): State<SharedState>, body: Bytes) -> Result<Response, ApiErr> {
    let mut cfg = parse_relay(&body)?;
    cfg.name = cfg.name.trim().to_string();
    require_genuine_auth(&state, None, &cfg)?;
    let _w = state.relays.write_lock.lock().await;
    let stored = state.relays.create(cfg).await?;
    Ok((StatusCode::CREATED, Json(stored.to_api())).into_response())
}

async fn update(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiErr> {
    let _w = state.relays.write_lock.lock().await;
    let previous = state.relays.get(&name).await?;
    let mut cfg = parse_relay(&body)?;
    cfg.merge_redacted(&previous);
    require_genuine_auth(&state, Some(&previous), &cfg)?;
    Ok(Json(state.relays.update(&name, cfg).await?.to_api()))
}

async fn delete(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Response, ApiErr> {
    {
        let _w = state.relays.write_lock.lock().await;
        state.relays.delete(&name).await?;
    }
    revoke_grants(&state, &name).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Deleting a relay cascades its virtual-key grants.
async fn revoke_grants(state: &SharedState, name: &str) -> Result<(), ApiErr> {
    let changed = {
        let _w = state.store.write_lock.lock().await;
        let data = state.store.load_governance().await?;
        let mut changed = false;
        for mut vk in data.virtual_keys {
            let before = vk.relay_grants.len();
            vk.relay_grants
                .retain(|g| g.get("relay_name").and_then(Value::as_str) != Some(name));
            if vk.relay_grants.len() != before {
                state.store.put_virtual_key(&vk).await?;
                changed = true;
            }
        }
        changed
    };
    if changed && let Err(e) = state.governance.reload().await {
        tracing::warn!(error = %e, "governance reload after relay delete failed");
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct PreviewRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    config: Option<RelayConfig>,
    #[serde(default)]
    sample: UsagePreviewInput,
}

async fn preview(State(state): State<SharedState>, body: Bytes) -> Result<Json<Value>, ApiErr> {
    let req: PreviewRequest = serde_json::from_slice(&body)
        .map_err(|e| err(400, format!("invalid preview request: {e}")))?;
    let cfg = match req.config {
        Some(c) => c,
        None if req.name.is_empty() => {
            return Err(err(
                400,
                "config or the name of a saved endpoint is required",
            ));
        }
        None => state.relays.get(&req.name).await?,
    };
    let out = ogr_relays::preview::preview_usage(&cfg, &req.sample).map_err(|e| err(400, e))?;
    Ok(Json(serde_json::to_value(out).unwrap_or_default()))
}

#[derive(Debug, Deserialize)]
struct SpecRequest {
    #[serde(default)]
    spec_url: String,
}

/// Fetch an OpenAPI document for the route import (the browser cannot, CORS).
/// Public addresses only, at most 5 redirects, 10 MB.
async fn fetch_openapi_spec(body: Bytes) -> Result<Json<Value>, ApiErr> {
    let req: SpecRequest =
        serde_json::from_slice(&body).map_err(|e| err(400, format!("invalid request: {e}")))?;
    let mut current = url::Url::parse(req.spec_url.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
        .ok_or_else(|| err(400, "spec_url must be an absolute http(s) URL"))?;
    for _ in 0..=5 {
        let host = current.host_str().unwrap_or("").to_string();
        let port = current.port_or_known_default().unwrap_or(443);
        let addrs = ogr_webhooks::ssrf::resolve_checked(&host, port, false)
            .await
            .map_err(|e| err(400, format!("spec_url is not allowed: {e}")))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(20))
            .resolve(&host, addrs[0])
            .build()
            .map_err(|e| err(500, e.to_string()))?;
        let resp = client
            .get(current.clone())
            .header(
                "accept",
                "application/json, application/yaml, text/yaml, */*",
            )
            .send()
            .await
            .map_err(|e| {
                err(
                    502,
                    format!("fetching the OpenAPI document failed: {}", e.without_url()),
                )
            })?;
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| err(502, "redirect without a Location"))?;
            current = current
                .join(loc)
                .map_err(|_| err(502, "invalid redirect Location"))?;
            if !matches!(current.scheme(), "http" | "https") {
                return Err(err(502, "redirect to a non-http(s) URL"));
            }
            continue;
        }
        if !resp.status().is_success() {
            return Err(err(
                502,
                format!(
                    "the OpenAPI document URL answered {}",
                    resp.status().as_u16()
                ),
            ));
        }
        let mut data = Vec::new();
        let mut s = resp.bytes_stream();
        use futures::StreamExt;
        while let Some(c) = s.next().await {
            let c = c.map_err(|e| {
                err(
                    502,
                    format!("reading the OpenAPI document: {}", e.without_url()),
                )
            })?;
            if data.len() + c.len() > SPEC_MAX_BYTES {
                return Err(err(413, "the OpenAPI document is larger than 10 MB"));
            }
            data.extend_from_slice(&c);
        }
        return Ok(Json(json!({
            "spec": String::from_utf8_lossy(&data),
            "spec_url": current.to_string(),
        })));
    }
    Err(err(502, "too many redirects fetching the OpenAPI document"))
}

// ------------------------------------------------------------ relay logs

type Q = HashMap<String, Vec<String>>;

fn query_pairs(raw: Option<&str>) -> Q {
    let mut out: Q = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
        out.entry(k.into_owned()).or_default().push(v.into_owned());
    }
    out
}

fn first<'a>(q: &'a Q, k: &str) -> Option<&'a str> {
    q.get(k)
        .and_then(|v| v.first())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

/// Repeated params, each possibly comma-separated.
fn multi(q: &Q, k: &str) -> Vec<String> {
    q.get(k)
        .into_iter()
        .flatten()
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn time(q: &Q, k: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(first(q, k)?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn relay_filters(q: &Q) -> Result<RelayLogFilters, ApiErr> {
    let s = |k: &str| first(q, k).map(String::from);
    let f64q = |k: &str| first(q, k).and_then(|v| v.parse::<f64>().ok());
    let mut apps: Vec<String> = Vec::new();
    for raw in q.get("apps").into_iter().flatten() {
        match serde_json::from_str::<Vec<String>>(raw) {
            Ok(v) => apps.extend(v),
            Err(_) => apps.extend(raw.split(',').map(|x| x.trim().to_string())),
        }
    }
    apps.retain(|a| !a.is_empty());
    apps.dedup();
    let mut f = RelayLogFilters {
        relay_names: multi(q, "relay_names"),
        methods: multi(q, "methods"),
        statuses: multi(q, "status"),
        kinds: multi(q, "kinds"),
        virtual_key_ids: multi(q, "virtual_key_ids"),
        user_ids: multi(q, "user_ids"),
        team_ids: multi(q, "team_ids"),
        customer_ids: multi(q, "customer_ids"),
        business_unit_ids: multi(q, "business_unit_ids"),
        project_ids: multi(q, "project_ids"),
        apps,
        billable: first(q, "billable").and_then(|b| b.parse().ok()),
        start_time: time(q, "start_time"),
        end_time: time(q, "end_time"),
        min_cost: f64q("min_cost"),
        max_cost: f64q("max_cost"),
        min_latency: f64q("min_latency"),
        max_latency: f64q("max_latency"),
        request_id: s("request_id"),
        job_id: s("job_id"),
        session_id: s("session_id"),
        parent_request_id: s("parent_request_id"),
        agent_correlation_id: s("agent_correlation_id"),
        search: s("search"),
        content_search: s("content_search"),
    };
    if let Some(p) = first(q, "period") {
        let (start, end) = resolve_period(p, Utc::now()).ok_or_else(|| {
            err(
                400,
                "invalid period: must be one of 1h, 6h, 24h, 7d, 30d, today, this_week, this_month",
            )
        })?;
        f.start_time = Some(start);
        f.end_time = Some(end);
    }
    Ok(f)
}

fn logs_store(state: &SharedState) -> Result<&RelayLogStore, ApiErr> {
    state
        .relays
        .logs()
        .ok_or_else(|| err(503, "logs store is not available"))
}

fn db_err(what: &str) -> impl Fn(ogr_framework::db::sqlx::Error) -> ApiErr + '_ {
    move |e| {
        tracing::error!(error = %e, "relay logs: {what}");
        err(500, format!("failed to {what}"))
    }
}

async fn search_logs(
    State(state): State<SharedState>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiErr> {
    let q = query_pairs(raw.as_deref());
    let f = relay_filters(&q)?;
    let mut p = Pagination::default();
    if let Some(l) = first(&q, "limit").and_then(|v| v.parse::<i64>().ok()) {
        if l <= 0 || l > RELAY_LOGS_MAX_LIMIT {
            return Err(err(
                400,
                format!("invalid limit: must be between 1 and {RELAY_LOGS_MAX_LIMIT}"),
            ));
        }
        p.limit = l;
    }
    if let Some(o) = first(&q, "offset").and_then(|v| v.parse::<i64>().ok()) {
        if o < 0 {
            return Err(err(400, "invalid offset: must be a non-negative number"));
        }
        p.offset = o;
    }
    if let Some(s) = first(&q, "sort_by") {
        p.sort_by = s.to_string();
    }
    if let Some(o) = first(&q, "order") {
        p.order = o.to_string();
    }
    let v = logs_store(&state)?
        .search(&f, &p)
        .await
        .map_err(db_err("search relay logs"))?;
    Ok(Json(v))
}

async fn get_log(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    let log = logs_store(&state)?
        .get(&id)
        .await
        .map_err(db_err("read relay log"))?
        .ok_or_else(|| err(404, "relay log not found"))?;
    Ok(Json(serde_json::to_value(log).unwrap_or_default()))
}

#[derive(Debug, Deserialize)]
struct DeleteLogs {
    #[serde(default)]
    ids: Vec<String>,
}

async fn delete_logs(State(state): State<SharedState>, body: Bytes) -> Result<Json<Value>, ApiErr> {
    let req: DeleteLogs =
        serde_json::from_slice(&body).map_err(|_| err(400, "ids are required"))?;
    if req.ids.is_empty() {
        return Err(err(400, "ids are required"));
    }
    logs_store(&state)?
        .delete(&req.ids)
        .await
        .map_err(db_err("delete relay logs"))?;
    Ok(Json(
        json!({ "message": "Relay logs deleted successfully" }),
    ))
}

async fn log_stats(
    State(state): State<SharedState>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiErr> {
    let q = query_pairs(raw.as_deref());
    let f = relay_filters(&q)?;
    let store = logs_store(&state)?;
    let stats = store
        .stats(&f)
        .await
        .map_err(db_err("get relay log stats"))?;
    let mut v = serde_json::to_value(&stats).unwrap_or_default();
    v["has_previous_period"] = json!(false);
    let compare = first(&q, "compare_to_previous").is_some_and(|c| c == "true" || c == "1");
    if compare
        && f.request_id.is_none()
        && let (Some(s), Some(e)) = (f.start_time, f.end_time)
        && e > s
    {
        let mut prev = f.clone();
        prev.start_time = Some(s - (e - s));
        prev.end_time = Some(s - chrono::Duration::milliseconds(1));
        match store.stats(&prev).await {
            Ok(p) => {
                v["previous"] = serde_json::to_value(p).unwrap_or_default();
                v["has_previous_period"] = json!(true);
            }
            Err(e) => tracing::warn!(error = %e, "previous period relay stats failed"),
        }
    }
    Ok(Json(v))
}

fn bucket_size(q: &Q, f: &RelayLogFilters) -> Result<i64, ApiErr> {
    let raw = first(q, "bucket_size").or_else(|| first(q, "bucket_size_seconds"));
    let Some(raw) = raw else {
        return Ok(default_bucket_size(f.start_time, f.end_time));
    };
    let size: i64 = raw
        .parse()
        .ok()
        .filter(|v| (60..=31 * 24 * 3600).contains(v))
        .ok_or_else(|| {
            err(
                400,
                format!("invalid bucket_size: {raw}. Expected seconds between 60 and 2678400"),
            )
        })?;
    if (size < 3600 && 3600 % size != 0) || (size >= 3600 && size % 3600 != 0) {
        return Err(err(
            400,
            format!(
                "invalid bucket_size: {size}. Below an hour it must divide 3600; otherwise it must be a whole number of hours"
            ),
        ));
    }
    Ok(size)
}

async fn log_histogram(
    State(state): State<SharedState>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiErr> {
    let q = query_pairs(raw.as_deref());
    let f = relay_filters(&q)?;
    let size = bucket_size(&q, &f)?;
    Ok(Json(
        logs_store(&state)?
            .histogram(&f, size)
            .await
            .map_err(db_err("get relay log histogram"))?,
    ))
}

async fn log_latency_histogram(
    State(state): State<SharedState>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiErr> {
    let q = query_pairs(raw.as_deref());
    let f = relay_filters(&q)?;
    let size = bucket_size(&q, &f)?;
    Ok(Json(
        logs_store(&state)?
            .latency_histogram(&f, size)
            .await
            .map_err(db_err("get relay log latency histogram"))?,
    ))
}

async fn top_endpoints(
    State(state): State<SharedState>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiErr> {
    let q = query_pairs(raw.as_deref());
    let f = relay_filters(&q)?;
    let limit = match first(&q, "limit") {
        None => 10,
        Some(raw) => raw
            .parse::<i64>()
            .ok()
            .filter(|n| (1..=RELAY_LOGS_MAX_LIMIT).contains(n))
            .ok_or_else(|| {
                err(
                    400,
                    format!("invalid limit: must be between 1 and {RELAY_LOGS_MAX_LIMIT}"),
                )
            })?,
    };
    Ok(Json(
        logs_store(&state)?
            .top_endpoints(&f, limit)
            .await
            .map_err(db_err("rank relays"))?,
    ))
}

async fn log_filter_data(
    State(state): State<SharedState>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiErr> {
    let q = query_pairs(raw.as_deref());
    let dims = multi(&q, "dimensions");
    let search = first(&q, "q").unwrap_or("");
    Ok(Json(
        logs_store(&state)?
            .filter_data(&dims, search, 100)
            .await
            .map_err(db_err("load relay log filters"))?,
    ))
}

// ------------------------------------------------------------- gateway

async fn relay_root(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    serve(&state, name, "/".into(), method, uri, headers, body).await
}

async fn relay_path(
    State(state): State<SharedState>,
    Path((name, _path)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // The path is taken from the raw URI and decoded once, so `%2F` reads as `/`.
    let raw = uri.path();
    let rest = raw
        .split_once("/relay/")
        .map(|(_, r)| r)
        .and_then(|r| r.split_once('/'))
        .map(|(_, p)| p)
        .unwrap_or("");
    let decoded = ogr_relays::auth::decode_path(rest);
    serve(
        &state,
        name,
        format!("/{decoded}"),
        method,
        uri,
        headers,
        body,
    )
    .await
}

fn relay_error(status: u16, message: impl Into<String>) -> Response {
    ApiError(ogr_schemas::OgrError::gateway(
        status,
        if status == 404 {
            "not_found"
        } else {
            "invalid_request_error"
        },
        message,
    ))
    .into_response()
}

async fn serve(
    state: &SharedState,
    name: String,
    path: String,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !valid_relay_name(&name) {
        return relay_error(404, "no relay matches the request path");
    }
    if !matches!(
        method.as_str(),
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD"
    ) {
        return relay_error(405, format!("method {method} is not relayed"));
    }
    if let Err(e) = ogr_relays::auth::validate_path(&path) {
        return relay_error(400, e);
    }
    let ctx = context_from_headers(RequestType::ChatCompletion, &headers);
    let connection_tokens: Vec<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut fwd = HashMap::new();
    let mut gateway = HashMap::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (k, v) in &headers {
        let n = k.as_str().to_ascii_lowercase();
        let Ok(v) = v.to_str() else { continue };
        // Gateway headers (Bifrost's project headers too) are never forwarded.
        if n.starts_with("x-ogr-") || n.starts_with("x-bf-project-") {
            gateway.insert(n, v.to_string());
            continue;
        }
        if ogr_relays::auth::DROPPED_HEADERS.contains(&n.as_str())
            || connection_tokens.contains(&n)
            || ogr_relays::auth::is_sensitive_header(&n)
        {
            continue;
        }
        *seen.entry(n.clone()).or_default() += 1;
        fwd.entry(n)
            .and_modify(|e: &mut String| {
                e.push_str(", ");
                e.push_str(v);
            })
            .or_insert_with(|| v.to_string());
    }
    let client_ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_string())
        .or_else(|| {
            headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        });
    let call = RelayCall {
        relay: name,
        method: method.as_str().to_string(),
        path,
        raw_query: uri.query().unwrap_or("").to_string(),
        user_agent: fwd.get("user-agent").cloned(),
        headers: fwd,
        body,
        virtual_key: ctx.virtual_key.clone(),
        request_id: ctx.header("x-request-id").map(String::from),
        gateway_headers: gateway,
        client_ip,
    };
    let reply = match state.relays.serve(call).await {
        Ok(r) => r,
        Err(e) => return ApiError(e).into_response(),
    };
    let mut resp = match reply.body {
        RelayBody::Full(b) => Response::new(Body::from(b)),
        RelayBody::Stream(s) => Response::new(Body::from_stream(s)),
    };
    *resp.status_mut() = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let h = resp.headers_mut();
    for (k, v) in &reply.headers {
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            h.append(k, v);
        }
    }
    if reply.streamed {
        h.insert("cache-control", HeaderValue::from_static("no-cache"));
        h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    }
    if let Ok(v) = HeaderValue::from_str(&reply.request_id) {
        h.insert("x-ogr-request-id", v);
    }
    resp
}

#[cfg(test)]
#[path = "relays_tests.rs"]
mod tests;
