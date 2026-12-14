//! Router learning API (design note `docs/design/vllm-sr-port.md`, P4).
//!
//! - `POST /api/routing/outcomes`: the outcome of a request, against its log id:
//!   `{log_id, outcome: "success" | "failure"}` or `{log_id, score: 0..1}`, with an
//!   optional `reason` and `route` (which must be the route that served it). One outcome
//!   per log id: the same one again is answered `duplicate: true`, another one is 409.
//!   Request logs are node-local: a node that does not hold the log asks its peers,
//!   and the one that holds it records the outcome (the counts then replicate).
//! - `GET /api/routing/outcomes[?log_id=&subject=&limit=]` (this node's outcomes),
//!   `GET /api/routing/outcomes/{log_id}` (asks the peers when it is not here).
//! - `GET /api/routing/learning`: every rule (two or more targets) and `targets` /
//!   `multi_factor` router that can learn, with its mode and each candidate's counts.
//! - `GET /api/routing/learning/{subject}`: one, with its latest outcomes.
//! - `PUT /api/routing/learning/{subject}`: change its `learning` block (fields sent
//!   replace the stored ones), e.g. `{"mode": "enforce"}`.
//! - `DELETE /api/routing/learning/{subject}`: forget its counts (outcomes stay).
//!
//! Subjects are `rule:<id>` and `router:<id>`.

use axum::{
    Router,
    body::Bytes,
    extract::{OriginalUri, Path, Query, State},
    http::{HeaderMap, Method},
    response::{IntoResponse, Response},
    routing::get,
};
use ogr_framework::configstore::governance::{KIND_MODEL_ROUTER, KIND_ROUTING_RULE};
use ogr_governance::learning::{self, OutcomeInput, Recorded};
use ogr_governance::modelrouter;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use super::governance::{now, reload};
use crate::state::{AppState, SharedState};
use axum::Json;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/routing/outcomes",
            get(list_outcomes).post(post_outcome),
        )
        .route("/api/routing/outcomes/{log_id}", get(get_outcome))
        .route("/api/routing/learning", get(list_subjects))
        .route(
            "/api/routing/learning/{subject}",
            get(get_subject).put(put_subject).delete(reset_subject),
        )
}

const OUTCOME_FIELDS: &[&str] = &["log_id", "outcome", "score", "reason", "route"];

/// A checked outcome body: `(log_id, value, reason, route)`.
pub(crate) fn check_outcome(
    b: &Map<String, Value>,
) -> Result<(String, f64, Option<String>, Option<String>), String> {
    if let Some(k) = b.keys().find(|k| !OUTCOME_FIELDS.contains(&k.as_str())) {
        return Err(format!("unknown field {k:?}"));
    }
    let log_id = b
        .get("log_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or("log_id is required (the request's log id)")?
        .to_string();
    let outcome = b.get("outcome").filter(|v| !v.is_null());
    let score = b.get("score").filter(|v| !v.is_null());
    let value = match (outcome, score) {
        (Some(_), Some(_)) => return Err("send outcome or score, not both".into()),
        (None, None) => {
            return Err(
                "outcome (\"success\" or \"failure\") or score (0 to 1) is required".into(),
            );
        }
        (Some(o), None) => match o.as_str() {
            Some("success") => 1.0,
            Some("failure") => 0.0,
            _ => return Err("outcome must be \"success\" or \"failure\"".into()),
        },
        (None, Some(s)) => s
            .as_f64()
            .filter(|x| x.is_finite() && (0.0..=1.0).contains(x))
            .ok_or("score must be a number from 0 to 1")?,
    };
    let text = |k: &str, max: usize| -> Result<Option<String>, String> {
        match b.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.chars().count() <= max => {
                Ok(Some(s.trim().to_string()).filter(|s| !s.is_empty()))
            }
            Some(_) => Err(format!("{k} must be a string of at most {max} characters")),
        }
    };
    Ok((log_id, value, text("reason", 1000)?, text("route", 512)?))
}

fn outcome_json(o: &ogr_framework::learningstore::Outcome) -> Value {
    let mut v = serde_json::to_value(o).unwrap_or(Value::Null);
    v["created_at"] =
        json!(chrono::DateTime::from_timestamp_millis(o.created_at).map(|t| t.to_rfc3339()));
    v["outcome"] = json!(match o.value {
        x if x >= 1.0 => "success",
        x if x <= 0.0 => "failure",
        _ => "score",
    });
    v
}

fn learning_store(state: &AppState) -> Result<ogr_framework::learningstore::LearningStore, ApiErr> {
    state
        .governance
        .learning()
        .store()
        .cloned()
        .ok_or_else(|| err(503, "router learning has no store"))
}

/// Why a request about node-local data did not run here.
enum NotRun {
    /// An error to answer.
    Err(ApiErr),
    /// This node does not hold it (the answer if no peer does either).
    NotHere(ApiErr),
}

impl From<ApiErr> for NotRun {
    fn from(e: ApiErr) -> Self {
        Self::Err(e)
    }
}

/// The answer, or the request run on the peers when this node does not hold what it
/// is about (one node of a cluster: the 404).
async fn here_or_peers(
    state: &AppState,
    here: Result<Json<Value>, NotRun>,
    (method, uri, headers, body): (Method, OriginalUri, HeaderMap, &[u8]),
) -> Response {
    match here {
        Ok(v) => v.into_response(),
        Err(NotRun::Err(e)) => e.into_response(),
        Err(NotRun::NotHere(missing)) => {
            let uri = uri.0.path_and_query().map_or("/", |p| p.as_str());
            crate::cluster::forward::on_peers(state, &method, uri, &headers, body)
                .await
                .unwrap_or_else(|| missing.into_response())
        }
    }
}

async fn post_outcome(
    State(state): State<SharedState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let here = record_outcome(&state, &body).await;
    here_or_peers(&state, here, (method, uri, headers, &body)).await
}

/// Record an outcome against a log this node holds.
async fn record_outcome(state: &AppState, body: &Bytes) -> Result<Json<Value>, NotRun> {
    let b = parse_object(body)?;
    let (log_id, value, reason, route) = check_outcome(&b).map_err(|m| err(400, m))?;
    let st = learning_store(state)?;
    if let Some(existing) = st
        .outcome(&log_id)
        .await
        .map_err(|e| err(500, e.to_string()))?
    {
        return Ok(same_or_conflict(existing, value)?);
    }
    let not_here = || {
        NotRun::NotHere(err(
            404,
            format!(
                "request log {log_id:?} not found (logs are written a few seconds after a request ends)"
            ),
        ))
    };
    let Some(logs) = state.observability.get().and_then(|o| o.store.clone()) else {
        return Err(NotRun::NotHere(err(503, "log store is not enabled")));
    };
    let log = logs
        .get_log(&log_id)
        .await
        .map_err(|e| err(500, e.to_string()))?
        .ok_or_else(not_here)?;
    let meta = log
        .metadata
        .as_ref()
        .and_then(|m| m.get(learning::LOG_KEY))
        .cloned()
        .unwrap_or(Value::Null);
    let subject = meta["subject"]
        .as_str()
        .map(String::from)
        .or_else(|| log.model_router_id.as_deref().map(learning::router_subject))
        .or_else(|| log.routing_rule_id.as_deref().map(learning::rule_subject))
        .ok_or_else(|| {
            err(
                422,
                "the request was not routed by a routing rule or model router, so there is nothing to learn",
            )
        })?;
    let served = modelrouter::candidate_route(&log.provider, &log.model);
    if let Some(r) = route.filter(|r| *r != served) {
        return Err(err(
            409,
            format!("route {r:?} did not serve this request ({served:?} did)"),
        )
        .into());
    }
    let candidates = meta["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    let recorded = state
        .governance
        .learning()
        .record(OutcomeInput {
            log_id,
            subject,
            route: served,
            candidates,
            value,
            reason,
            source: learning::SOURCE_API.into(),
        })
        .await
        .map_err(|e| err(500, e.to_string()))?;
    Ok(match recorded {
        Recorded::New(o) => ok(json!({"outcome": outcome_json(&o), "duplicate": false})),
        Recorded::Duplicate(o) | Recorded::Conflict(o) => same_or_conflict(o, value),
    }?)
}

fn same_or_conflict(existing: ogr_framework::learningstore::Outcome, value: f64) -> ApiResult {
    if (existing.value - value).abs() < 1e-9 {
        ok(json!({"outcome": outcome_json(&existing), "duplicate": true}))
    } else {
        Err(err(
            409,
            format!(
                "request {} already has an outcome ({} from {}); one outcome per request",
                existing.log_id, existing.value, existing.source
            ),
        ))
    }
}

async fn list_outcomes(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let st = learning_store(&state)?;
    if let Some(id) = q.get("log_id").filter(|s| !s.is_empty()) {
        let o = st.outcome(id).await.map_err(|e| err(500, e.to_string()))?;
        let list: Vec<Value> = o.iter().map(outcome_json).collect();
        return ok(json!({"count": list.len(), "outcomes": list}));
    }
    let limit = match q.get("limit") {
        None => 100,
        Some(l) => l
            .parse::<i64>()
            .ok()
            .filter(|l| (1..=1000).contains(l))
            .ok_or_else(|| err(400, "limit must be from 1 to 1000"))?,
    };
    let list: Vec<Value> = st
        .outcomes(q.get("subject").map(String::as_str), limit)
        .await
        .map_err(|e| err(500, e.to_string()))?
        .iter()
        .map(outcome_json)
        .collect();
    ok(json!({"count": list.len(), "outcomes": list}))
}

async fn get_outcome(
    State(state): State<SharedState>,
    Path(log_id): Path<String>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
) -> Response {
    let here = async {
        let st = learning_store(&state)?;
        match st
            .outcome(&log_id)
            .await
            .map_err(|e| err(500, e.to_string()))?
        {
            Some(o) => Ok(Json(json!({"outcome": outcome_json(&o)}))),
            // The outcome is where the log is: perhaps another node.
            None => Err(NotRun::NotHere(err(
                404,
                format!("request {log_id:?} has no outcome"),
            ))),
        }
    }
    .await;
    here_or_peers(&state, here, (method, uri, headers, &[])).await
}

async fn list_subjects(State(state): State<SharedState>) -> ApiResult {
    let l = state.governance.learning();
    let subjects: Vec<Value> = l
        .subjects()
        .iter()
        .map(|s| learning::state_json(l, s))
        .collect();
    ok(json!({"live": l.live(), "count": subjects.len(), "subjects": subjects}))
}

fn subject_of(state: &AppState, subject: &str) -> Result<learning::Subject, ApiErr> {
    state.governance.learning().subject(subject).ok_or_else(|| {
        err(
            404,
            format!("{subject:?} is not a routing rule with two or more targets nor a targets / multi_factor model router with two or more candidates"),
        )
    })
}

async fn get_subject(State(state): State<SharedState>, Path(subject): Path<String>) -> ApiResult {
    let s = subject_of(&state, &subject)?;
    let l = state.governance.learning();
    let mut v = learning::state_json(l, &s);
    let recent: Vec<Value> = learning_store(&state)?
        .outcomes(Some(&subject), 20)
        .await
        .map_err(|e| err(500, e.to_string()))?
        .iter()
        .map(outcome_json)
        .collect();
    v["outcomes"] = json!(recent);
    ok(v)
}

async fn put_subject(
    State(state): State<SharedState>,
    Path(subject): Path<String>,
    body: Bytes,
) -> ApiResult {
    let sent = parse_object(&body)?;
    let s = subject_of(&state, &subject)?;
    let kind = if s.kind == "rule" {
        KIND_ROUTING_RULE
    } else {
        KIND_MODEL_ROUTER
    };
    let _w = super::model_routers::WRITES.lock().await;
    let mut doc: Map<String, Value> = state
        .store
        .doc_get(kind, &s.id)
        .await?
        .ok_or_else(|| err(404, format!("{subject} not found")))?;
    let mut block = doc
        .get("learning")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    block.extend(sent);
    let cfg = ogr_signals::learning::Config::parse(Some(&Value::Object(block)))
        .map_err(|m| err(400, m))?;
    doc.insert("learning".into(), cfg.to_value());
    if kind == KIND_MODEL_ROUTER {
        modelrouter::check_learning(&mut doc).map_err(|m| err(400, m))?;
    } else {
        doc.insert("updated_at".into(), json!(now()));
    }
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    state.store.doc_put(kind, &s.id, &name, &doc).await?;
    reload(&state).await;
    let l = state.governance.learning();
    let s = subject_of(&state, &subject)?;
    ok(learning::state_json(l, &s))
}

async fn reset_subject(State(state): State<SharedState>, Path(subject): Path<String>) -> ApiResult {
    let l = state.governance.learning();
    if l.subject(&subject).is_none() && l.arms(Some(&subject)).is_empty() {
        return Err(err(404, format!("{subject:?} has no learned counts")));
    }
    let n = l
        .reset(Some(&subject))
        .await
        .map_err(|e| err(500, e.to_string()))?;
    ok(json!({"message": "Learned counts forgotten", "subject": subject, "arms": n}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_bodies_are_checked() {
        let b = |v: Value| check_outcome(v.as_object().unwrap());
        assert_eq!(
            b(json!({"log_id": "l1", "outcome": "success"})).unwrap(),
            ("l1".into(), 1.0, None, None)
        );
        assert_eq!(
            b(json!({"log_id": "l1", "score": 0.25, "reason": " meh "}))
                .unwrap()
                .2,
            Some("meh".into())
        );
        for bad in [
            json!({"outcome": "success"}),
            json!({"log_id": "l1"}),
            json!({"log_id": "l1", "outcome": "ok"}),
            json!({"log_id": "l1", "score": 2}),
            json!({"log_id": "l1", "score": 0.5, "outcome": "failure"}),
            json!({"log_id": "l1", "outcome": "success", "verdict": "good_fit"}),
            json!({"log_id": "l1", "outcome": "success", "reason": 3}),
        ] {
            assert!(b(bad.clone()).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
#[path = "learning_tests.rs"]
mod api_tests;
