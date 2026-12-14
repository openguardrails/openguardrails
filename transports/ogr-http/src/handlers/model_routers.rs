//! Model router management API (Bifrost `handlers/modelrouters.go`,
//! `modelrouterclassify.go`) under `/api/routing/model-routers`.
//!
//! A router's classifier, targets and routing are saved on separate endpoints,
//! so saving one never changes the others. Bodies are strict: an unknown field
//! is a 400. Phrase suggestions are not part of OpenGuardrails: `suggestions.enabled: true` is refused.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use futures::StreamExt;
use ogr_framework::configstore::governance::KIND_MODEL_ROUTER;
use ogr_governance::complexity::{self, TIERS};
use ogr_governance::modelrouter::{self, IDENTITY_FIELDS, ROUTING_FIELDS, known_fields};
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok};
use crate::state::{AppState, SharedState};

const MAX_INPUTS: usize = 100;
const MAX_TEXT_BYTES: usize = 32 * 1024;
const CONCURRENCY: usize = 8;

/// Serializes read-modify-write of router documents, so a routing save cannot
/// undo a config save (or take a priority taken meanwhile).
pub(crate) static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Doc = Map<String, Value>;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/routing/model-routers", get(list).post(create))
        .route("/api/routing/model-routers/defaults", get(defaults))
        .route("/api/routing/model-routers/presets", get(presets))
        .route(
            "/api/routing/model-routers/{router_id}",
            get(get_one).put(update).delete(delete_one),
        )
        .route("/api/routing/model-routers/{router_id}/reset", post(reset))
        .route(
            "/api/routing/model-routers/{router_id}/targets",
            put(set_targets),
        )
        .route(
            "/api/routing/model-routers/{router_id}/routing",
            put(set_routing),
        )
        .route("/api/routing/model-routers/{router_id}/status", get(status))
        .route(
            "/api/routing/model-routers/{router_id}/status/retry",
            post(retry),
        )
        .route(
            "/api/routing/model-routers/{router_id}/classify",
            post(classify),
        )
}

fn bad(m: String) -> ApiErr {
    err(400, m)
}

fn body_object(body: &Bytes) -> Result<Doc, ApiErr> {
    match serde_json::from_slice(body) {
        Ok(Value::Object(o)) => Ok(o),
        Ok(_) => Err(err(400, "Invalid request payload: expected a JSON object")),
        Err(e) => Err(err(400, format!("Invalid request payload: {e}"))),
    }
}

async fn all(state: &AppState) -> Result<Vec<Value>, ApiErr> {
    Ok(state.store.doc_list(KIND_MODEL_ROUTER).await?)
}

async fn load(state: &AppState, id: &str) -> Result<Doc, ApiErr> {
    state
        .store
        .doc_get(KIND_MODEL_ROUTER, id)
        .await?
        .ok_or_else(|| err(404, format!("model router {id:?} not found")))
}

async fn save(state: &AppState, doc: &Doc) -> Result<(), ApiErr> {
    let s = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("");
    state
        .store
        .doc_put(KIND_MODEL_ROUTER, s("id"), s("name"), doc)
        .await?;
    reload(state).await
}

async fn reload(state: &AppState) -> Result<(), ApiErr> {
    state
        .governance
        .reload()
        .await
        .map_err(|e| err(500, format!("saved, but failed to reload: {e}")))
}

/// Split a router body into its identity fields and the rest.
fn sends_config(doc: &Doc) -> bool {
    doc.keys().any(|k| !IDENTITY_FIELDS.contains(&k.as_str()))
}

/// Replace a router's classifier config.
fn set_config(doc: &mut Doc, from: &Doc) -> Result<(), ApiErr> {
    let cfg = modelrouter::config_of(from).map_err(bad)?;
    doc.retain(|k, _| IDENTITY_FIELDS.contains(&k.as_str()));
    doc.extend(cfg);
    Ok(())
}

/// A new router without a classifier uses the decision classifier, and a
/// decision classifier without a model uses the gateway's System-1 model.
fn system_one_defaults(state: &AppState, sent: &mut Doc) {
    let classifier = sent
        .get("classifier")
        .and_then(Value::as_str)
        .map(|c| c.trim().to_ascii_lowercase());
    if classifier.as_deref().is_none_or(str::is_empty) {
        sent.insert("classifier".into(), json!("decision"));
    } else if classifier.as_deref() != Some("decision") {
        return;
    }
    let dec = sent.entry("decision").or_insert_with(|| json!({}));
    if dec.is_null() {
        *dec = json!({});
    }
    let Some(d) = dec.as_object_mut() else { return };
    let set = |k: &str| {
        d.get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    if !set("provider") && !set("model") {
        let model = state.governance.system_one_model();
        if let Some((p, m)) = model.split_once('/') {
            d.insert("provider".into(), json!(p));
            d.insert("model".into(), json!(m));
        }
    }
}

/// A `signal` router must read an existing choice (or predicate) signal.
async fn check_signal(state: &AppState, doc: &Doc) -> Result<(), ApiErr> {
    if !modelrouter::keyed_by_signal(doc) {
        return Ok(());
    }
    let name = doc.get("signal").and_then(Value::as_str).unwrap_or("");
    let sig: Option<Value> = state
        .store
        .doc_get(
            ogr_framework::configstore::governance::KIND_ROUTING_SIGNAL,
            name,
        )
        .await?;
    let Some(sig) = sig else {
        return Err(err(
            400,
            format!("signal {name:?} does not exist; create it first"),
        ));
    };
    match sig["question"]["type"].as_str() {
        Some("choice" | "predicate") => Ok(()),
        t => Err(err(
            400,
            format!(
                "signal {name:?} is a {} question; a signal router reads a choice signal",
                t.unwrap_or("unknown")
            ),
        )),
    }
}

fn check_name(doc: &Doc, others: &[Value]) -> Result<(), ApiErr> {
    let taken = others
        .iter()
        .any(|o| o["id"] != doc["id"] && o["name"] == doc["name"]);
    match taken {
        true => Err(err(
            409,
            format!("a model router named {} already exists", doc["name"]),
        )),
        false => Ok(()),
    }
}

fn check_priority(id: &str, routing: &Doc, others: &[Value]) -> Result<(), ApiErr> {
    let key = |r: &Doc| {
        let s = |k: &str, d: &str| {
            r.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(d)
                .to_string()
        };
        let scope = s("scope", "global");
        let scope_id = match scope.as_str() {
            "global" => String::new(),
            _ => s("scope_id", ""),
        };
        let priority = r.get("priority").and_then(Value::as_i64).unwrap_or(0);
        (scope, scope_id, priority)
    };
    let mine = key(routing);
    let taken = others
        .iter()
        .any(|o| o["id"] != json!(id) && o["routing"].as_object().is_some_and(|r| key(r) == mine));
    if taken {
        let (scope, _, priority) = mine;
        return Err(err(
            409,
            format!(
                "model router with priority {priority} already exists for scope '{scope}'; use a different priority"
            ),
        ));
    }
    Ok(())
}

async fn check_scope_entity(state: &AppState, routing: &Doc) -> Result<(), ApiErr> {
    let scope = routing["scope"].as_str().unwrap_or("global");
    let id = routing
        .get("scope_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let g = state.store.load_governance().await?;
    let exists = match scope {
        "team" => g.teams.iter().any(|t| t.id == id),
        "customer" => g.customers.iter().any(|c| c.id == id),
        "virtual_key" => g.virtual_keys.iter().any(|v| v.id == id),
        _ => true,
    };
    match exists {
        true => Ok(()),
        false => Err(err(400, format!("{scope} {id:?} does not exist"))),
    }
}

async fn list(State(state): State<SharedState>) -> ApiResult {
    let routers = all(&state).await?;
    ok(json!({ "count": routers.len(), "routers": routers }))
}

async fn defaults() -> ApiResult {
    ok(json!({
        "config": complexity::default_config(),
        "decision_defaults": complexity::decision_defaults(),
        "llm_default_prompt": complexity::LLM_DEFAULT_PROMPT,
    }))
}

/// One-click routers (`POST /api/routing/model-routers` with `preset`). Each
/// is created off: its routing is disabled until the user turns it on.
async fn presets() -> ApiResult {
    ok(json!({ "presets": modelrouter::presets() }))
}

async fn get_one(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    ok(Value::Object(load(&state, &id).await?))
}

/// Targets are ignored here: they are set on their own endpoint. Without
/// routing a router starts off, global, after the other global routers.
async fn create(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let mut sent = body_object(&body)?;
    // A preset fills in what the body leaves out.
    if let Some(p) = sent.remove("preset").filter(|p| !p.is_null()) {
        let id = p.as_str().unwrap_or("");
        let mut doc = modelrouter::preset(id)
            .ok_or_else(|| err(400, format!("unknown model router preset {id:?}")))?;
        doc.extend(sent);
        sent = doc;
    }
    modelrouter::check_fields(&sent).map_err(bad)?;
    if sent
        .get("id")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        sent.insert("id".into(), json!(uuid::Uuid::new_v4().to_string()));
    }
    modelrouter::check_identity(&mut sent).map_err(bad)?;
    system_one_defaults(&state, &mut sent);
    let mut doc = sent.clone();
    doc.remove("targets");
    set_config(&mut doc, &sent)?;
    modelrouter::check_learning(&mut doc).map_err(bad)?;
    check_signal(&state, &doc).await?;
    // Candidates may come with the router (a preset's, or the caller's).
    if let Some(t) = sent.get("targets").filter(|t| !t.is_null())
        && modelrouter::shape_of(&doc) == modelrouter::Shape::Candidate
    {
        let t = modelrouter::check_targets_for(&doc, t).map_err(bad)?;
        doc.insert("targets".into(), Value::Array(t));
    }
    let _w = WRITES.lock().await;
    let others = all(&state).await?;
    if others.iter().any(|o| o["id"] == doc["id"]) {
        return Err(err(
            409,
            format!("model router {} already exists", doc["id"]),
        ));
    }
    check_name(&doc, &others)?;
    let routing = match sent.get("routing") {
        None | Some(Value::Null) => modelrouter::default_routing(&others),
        Some(Value::Object(r)) => {
            let r = modelrouter::check_routing(r).map_err(bad)?;
            check_scope_entity(&state, &r).await?;
            check_priority("", &r, &others)?;
            r
        }
        Some(_) => return Err(err(400, "routing must be an object")),
    };
    doc.insert("routing".into(), Value::Object(routing));
    save(&state, &doc).await?;
    ok(Value::Object(doc))
}

/// An omitted name or description is kept. A body with any classifier setting
/// replaces the whole config. Targets and routing are left as they are.
async fn update(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let sent = body_object(&body)?;
    modelrouter::check_fields(&sent).map_err(bad)?;
    let _w = WRITES.lock().await;
    let mut doc = load(&state, &id).await?;
    for k in ["name", "description", "learning"] {
        if let Some(v) = sent.get(k) {
            doc.insert(k.into(), v.clone());
        }
    }
    doc.insert("id".into(), json!(id));
    modelrouter::check_identity(&mut doc).map_err(bad)?;
    if sends_config(&sent) {
        let shape = modelrouter::shape_of(&doc);
        set_config(&mut doc, &sent)?;
        check_signal(&state, &doc).await?;
        // Targets keyed by tier do not fit a signal router, nor candidates
        // either, and the reverse.
        if shape != modelrouter::shape_of(&doc) {
            doc.remove("targets");
        }
    }
    modelrouter::check_learning(&mut doc).map_err(bad)?;
    check_name(&doc, &all(&state).await?)?;
    save(&state, &doc).await?;
    ok(Value::Object(doc))
}

async fn delete_one(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let _w = WRITES.lock().await;
    if !state.store.doc_delete(KIND_MODEL_ROUTER, &id).await? {
        return Err(err(404, format!("model router {id:?} not found")));
    }
    reload(&state).await?;
    ok(json!({ "message": "Model router deleted successfully" }))
}

/// Restore the built-in reference phrases; everything else stays.
async fn reset(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    let _w = WRITES.lock().await;
    let mut doc = load(&state, &id).await?;
    doc.insert(
        "keywords".into(),
        complexity::default_config()["keywords"].clone(),
    );
    save(&state, &doc).await?;
    ok(Value::Object(doc))
}

async fn set_targets(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let sent = body_object(&body)?;
    known_fields(&sent, &["targets"]).map_err(bad)?;
    let _w = WRITES.lock().await;
    let mut doc = load(&state, &id).await?;
    let targets = modelrouter::check_targets_for(&doc, sent.get("targets").unwrap_or(&Value::Null))
        .map_err(bad)?;
    doc.insert("targets".into(), Value::Array(targets));
    save(&state, &doc).await?;
    ok(Value::Object(doc))
}

/// Only the fields sent change, so turning a router on or off keeps its scope,
/// condition and priority. A condition sent without its builder state clears
/// the stored state, which described the old one.
async fn set_routing(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let sent = body_object(&body)?;
    known_fields(&sent, &ROUTING_FIELDS).map_err(bad)?;
    let given = |k: &str| sent.get(k).filter(|v| !v.is_null());
    let _w = WRITES.lock().await;
    let mut doc = load(&state, &id).await?;
    let mut routing = doc
        .get("routing")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if given("cel_expression").is_some() {
        routing.remove("query");
    }
    for k in ROUTING_FIELDS {
        if let Some(v) = given(k) {
            routing.insert(k.into(), v.clone());
        }
    }
    let routing = modelrouter::check_routing(&routing).map_err(bad)?;
    // An entity deleted since does not stop turning its router off.
    if given("scope").is_some() || given("scope_id").is_some() {
        check_scope_entity(&state, &routing).await?;
    }
    check_priority(&id, &routing, &all(&state).await?)?;
    doc.insert("routing".into(), Value::Object(routing));
    save(&state, &doc).await?;
    ok(Value::Object(doc))
}

/// The served router; one that is saved but could not be served is a 503.
async fn served(
    state: &AppState,
    id: &str,
) -> Result<Arc<ogr_governance::modelrouter::Router>, ApiErr> {
    if let Some(r) = state.governance.routers().get(id) {
        return Ok(r.clone());
    }
    load(state, id).await?;
    Err(err(
        503,
        format!("model router {id:?} is saved but not loaded; the gateway log says why"),
    ))
}

async fn status(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    ok(served(&state, &id).await?.classifier.status())
}

async fn retry(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Response, ApiErr> {
    let r = served(&state, &id).await?;
    if !r.classifier.retry() {
        return Err(err(
            409,
            "semantic complexity warmup can only be retried after a failure",
        ));
    }
    Ok((StatusCode::ACCEPTED, Json(r.classifier.status())).into_response())
}

struct Input {
    id: Option<String>,
    text: String,
    previous: Vec<String>,
    expected: Option<&'static str>,
}

fn parse_input(i: usize, v: &Value) -> Result<Input, ApiErr> {
    let fail = |m: &str| err(400, format!("input {i}: {m}"));
    let o = v.as_object().ok_or_else(|| fail("must be an object"))?;
    known_fields(
        o,
        &["id", "text", "previous_user_messages", "expected_tier"],
    )
    .map_err(|e| fail(&e))?;
    let string = |k: &str| match o.get(k) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(_) => Err(fail(&format!("{k} must be a string"))),
    };
    let text = string("text")?;
    if text.trim().is_empty() {
        return Err(fail("has no text"));
    }
    let previous: Vec<String> = match o.get("previous_user_messages") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|_| fail("previous_user_messages must be strings"))?,
    };
    if text.len() + previous.iter().map(String::len).sum::<usize>() > MAX_TEXT_BYTES {
        return Err(fail(&format!("is larger than {MAX_TEXT_BYTES} bytes")));
    }
    let expected = match string("expected_tier")?.trim().to_ascii_uppercase() {
        t if t.is_empty() => None,
        t => Some(
            TIERS
                .iter()
                .copied()
                .find(|x| *x == t)
                .ok_or_else(|| fail("expected_tier must be SIMPLE, MEDIUM, or COMPLEX"))?,
        ),
    };
    Ok(Input {
        id: Some(string("id")?.to_string()).filter(|s| !s.is_empty()),
        text: text.to_string(),
        previous,
        expected,
    })
}

/// Classify up to 100 statements with the router as served now, on or off.
/// Nothing is saved and no session is read or moved. A decision-model or LLM
/// router makes one model call per statement.
async fn classify(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let sent = body_object(&body)?;
    known_fields(&sent, &["inputs"]).map_err(bad)?;
    let inputs = sent
        .get("inputs")
        .and_then(Value::as_array)
        .filter(|a| (1..=MAX_INPUTS).contains(&a.len()))
        .ok_or_else(|| err(400, format!("send between 1 and {MAX_INPUTS} inputs")))?
        .iter()
        .enumerate()
        .map(|(i, v)| parse_input(i, v))
        .collect::<Result<Vec<_>, _>>()?;
    let router = served(&state, &id).await?;
    let calls: Vec<_> = inputs
        .iter()
        .map(|i| {
            let mut texts: Vec<String> = i
                .previous
                .iter()
                .filter(|t| !t.trim().is_empty())
                .cloned()
                .collect();
            texts.push(i.text.clone());
            let classifier = router.classifier.clone();
            async move { classifier.classify_statement(&texts).await }
        })
        .collect();
    let outcomes: Vec<complexity::Outcome> = futures::stream::iter(calls)
        .buffered(CONCURRENCY)
        .collect()
        .await;

    let mut tiers: BTreeMap<&str, usize> = TIERS.iter().map(|t| (*t, 0)).collect();
    tiers.insert("UNCLASSIFIED", 0);
    let mut confusion: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    let (mut labeled, mut correct) = (0usize, 0usize);
    let mut results = Vec::with_capacity(inputs.len());
    for (index, (input, out)) in inputs.iter().zip(&outcomes).enumerate() {
        let given = out
            .result
            .as_ref()
            .and_then(|c| TIERS.iter().copied().find(|t| *t == c.tier))
            .unwrap_or("UNCLASSIFIED");
        *tiers.entry(given).or_default() += 1;
        let mut v = json!({
            "index": index,
            "text": input.text,
            "mechanism": out.result.as_ref().map_or("skipped", |c| c.mechanism.as_str()),
            "trace": out.trail.iter().map(|m| json!({
                "engine": modelrouter::ENGINE, "level": "info", "message": m,
            })).collect::<Vec<_>>(),
        });
        if let Some(id) = &input.id {
            v["id"] = json!(id);
        }
        if let Some(c) = &out.result {
            v["tier"] = json!(c.tier);
            for (k, x) in [
                ("score", c.score.map(|s| json!(s))),
                ("confidence", c.confidence.map(|s| json!(s))),
                ("matched_exemplar", c.matched.as_ref().map(|s| json!(s))),
                ("model", c.model.as_ref().map(|s| json!(s))),
            ] {
                if let Some(x) = x {
                    v[k] = x;
                }
            }
        }
        if let Some(m) = &out.miss {
            v["semantic_miss"] = json!({
                "tier": m.tier, "score": m.score,
                "min_similarity": m.min_similarity, "matched_exemplar": m.matched,
            });
        }
        if let Some(expected) = input.expected {
            let hit = expected == given;
            labeled += 1;
            correct += usize::from(hit);
            *confusion
                .entry(expected)
                .or_default()
                .entry(given)
                .or_default() += 1;
            v["expected_tier"] = json!(expected);
            v["correct"] = json!(hit);
        }
        results.push(v);
    }
    let mut summary = json!({
        "total": results.len(), "tiers": tiers, "labeled": labeled, "correct": correct,
    });
    if labeled > 0 {
        summary["accuracy"] = json!(correct as f64 / labeled as f64);
        summary["confusion"] = json!(confusion);
    }
    ok(json!({
        "router_id": router.id,
        "router_name": router.name,
        "classifier": router.classifier.config()["classifier"],
        "results": results,
        "summary": summary,
    }))
}

#[cfg(test)]
#[path = "model_routers_tests.rs"]
mod tests;
