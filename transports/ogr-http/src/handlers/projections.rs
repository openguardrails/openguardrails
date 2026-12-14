//! Routing projections API under `/api/routing/projections` (design note
//! `docs/design/vllm-sr-port.md`, P2).
//!
//! A projection combines signal answers, CEL values and other projections
//! into a score with named bands, or a partition's winner. Routing rules
//! read it as `projections.<name>`, `projections.<band>` and
//! `projections.<band>_p`. Projections are global, keyed by name.

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    routing::get,
};
use ogr_framework::configstore::governance::{KIND_ROUTING_PROJECTION, KIND_ROUTING_RULE};
use ogr_governance::projections;
use ogr_signals::projections::Projection;
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use super::governance::{now, reload};
use crate::state::{AppState, SharedState};

/// Serializes read-modify-write of projection documents.
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/routing/projections", get(list).post(create))
        .route(
            "/api/routing/projections/{name}",
            get(get_one).put(update).delete(delete_one),
        )
}

async fn all(state: &AppState) -> Result<Vec<Map<String, Value>>, ApiErr> {
    let docs: Vec<Value> = state.store.doc_list(KIND_ROUTING_PROJECTION).await?;
    Ok(docs
        .into_iter()
        .filter_map(|d| d.as_object().cloned())
        .collect())
}

async fn load(state: &AppState, name: &str) -> Result<Map<String, Value>, ApiErr> {
    state
        .store
        .doc_get(KIND_ROUTING_PROJECTION, name)
        .await?
        .ok_or_else(|| err(404, format!("projection {name:?} not found")))
}

/// Check the document against the others (unique CEL names, no cycle), then store it.
async fn save(state: &AppState, doc: &Map<String, Value>) -> Result<(), ApiErr> {
    let name = doc["name"].as_str().unwrap_or_default();
    let mut docs: Vec<Map<String, Value>> = all(state)
        .await?
        .into_iter()
        .filter(|d| d.get("name").and_then(Value::as_str) != Some(name))
        .collect();
    docs.push(doc.clone());
    projections::check_set(&docs).map_err(|m| err(409, m))?;
    state
        .store
        .doc_put(KIND_ROUTING_PROJECTION, name, name, doc)
        .await?;
    reload(state).await;
    Ok(())
}

fn with_cel(doc: Map<String, Value>) -> Value {
    let cel = projections::cel_names(&Projection::compile(&doc));
    let mut v = Value::Object(doc);
    v["cel"] = json!(cel);
    v
}

async fn list(State(state): State<SharedState>) -> ApiResult {
    let mut docs = all(&state).await?;
    docs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let list: Vec<Value> = docs.into_iter().map(with_cel).collect();
    ok(json!({"count": list.len(), "projections": list}))
}

async fn get_one(State(state): State<SharedState>, Path(name): Path<String>) -> ApiResult {
    ok(json!({ "projection": with_cel(load(&state, &name).await?) }))
}

async fn create(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let mut doc = projections::normalize(&parse_object(&body)?).map_err(|m| err(400, m))?;
    doc.insert("created_at".into(), json!(now()));
    doc.insert("updated_at".into(), json!(now()));
    let name = doc["name"].as_str().unwrap_or_default().to_string();
    let _w = WRITES.lock().await;
    if state
        .store
        .doc_get::<Value>(KIND_ROUTING_PROJECTION, &name)
        .await?
        .is_some()
    {
        return Err(err(
            409,
            format!("a projection named {name:?} already exists"),
        ));
    }
    save(&state, &doc).await?;
    ok(json!({ "message": "Projection created successfully", "projection": with_cel(doc) }))
}

/// Fields sent replace the stored ones; the name never changes.
async fn update(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult {
    let sent = parse_object(&body)?;
    if sent
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|n| n.trim() != name)
    {
        return Err(err(
            400,
            "a projection's name cannot change (rules read it): create a new projection instead",
        ));
    }
    let _w = WRITES.lock().await;
    let mut doc = load(&state, &name).await?;
    let created = doc.get("created_at").cloned();
    for (k, v) in sent {
        if matches!(k.as_str(), "created_at" | "updated_at" | "cel") {
            continue;
        }
        doc.insert(k, v);
    }
    let mut doc = projections::normalize(&doc).map_err(|m| err(400, m))?;
    if let Some(c) = created {
        doc.insert("created_at".into(), c);
    }
    doc.insert("updated_at".into(), json!(now()));
    save(&state, &doc).await?;
    ok(json!({ "message": "Projection updated successfully", "projection": with_cel(doc) }))
}

/// Who reads a projection: routing rules (any of its CEL names) and other projections.
async fn users_of(state: &AppState, doc: &Map<String, Value>) -> Result<Vec<String>, ApiErr> {
    let p = Projection::compile(doc);
    let names = projections::cel_names(&p);
    let mut out = Vec::new();
    let rules: Vec<Value> = state.store.doc_list(KIND_ROUTING_RULE).await?;
    for r in rules {
        let expr = r["cel_expression"].as_str().unwrap_or("");
        let read = ogr_core::facts::fields_referenced(expr, projections::VAR);
        if read.iter().any(|n| names.contains(n)) {
            out.push(format!("routing rule {}", r["name"]));
        }
    }
    for other in all(state).await? {
        let o = Projection::compile(&other);
        if o.name != p.name && o.reads().iter().any(|n| names.iter().any(|m| m == n)) {
            out.push(format!("projection {:?}", o.name));
        }
    }
    Ok(out)
}

async fn delete_one(State(state): State<SharedState>, Path(name): Path<String>) -> ApiResult {
    let _w = WRITES.lock().await;
    let doc = load(&state, &name).await?;
    let users = users_of(&state, &doc).await?;
    if !users.is_empty() {
        return Err(err(
            409,
            format!(
                "projection {name:?} is used by {}; change them first",
                users.join(", ")
            ),
        ));
    }
    state
        .store
        .doc_delete(KIND_ROUTING_PROJECTION, &name)
        .await?;
    reload(&state).await;
    ok(json!({ "message": "Projection deleted successfully" }))
}
