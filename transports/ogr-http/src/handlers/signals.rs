//! Signals management API (design note `docs/design/signals.md`) under
//! `/api/routing/signals`, and the routing rule test at
//! `POST /api/routing/rules/test`.
//!
//! A signal is a named System-1 question; routing rules read its answer as
//! `signals.<name>`. Signals are global, keyed by name (the CEL field name,
//! which never changes). Presets are ordinary signals created from a template.

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    routing::{get, post},
};
use ogr_framework::configstore::governance::{
    KIND_MODEL_ROUTER, KIND_ROUTING_PROJECTION, KIND_ROUTING_RULE, KIND_ROUTING_SIGNAL,
};
use ogr_governance::signals;
use ogr_schemas::{ChatMessage, ChatRequest, RequestType, Role};
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use super::governance::{new_id, now, reload};
use crate::state::{AppState, SharedState};

/// Serializes read-modify-write of signal documents.
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const MAX_TEST_BYTES: usize = 64 * 1024;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/routing/signals", get(list).post(create))
        .route("/api/routing/signals/presets", get(presets))
        .route("/api/routing/signals/test", post(test_unsaved))
        .route(
            "/api/routing/signals/{name}",
            get(get_one).put(update).delete(delete_one),
        )
        .route("/api/routing/signals/{name}/test", post(test_saved))
        .route("/api/routing/rules/test", post(test_rules))
}

fn bad(m: String) -> ApiErr {
    err(400, m)
}

async fn load(state: &AppState, name: &str) -> Result<Map<String, Value>, ApiErr> {
    state
        .store
        .doc_get(KIND_ROUTING_SIGNAL, name)
        .await?
        .ok_or_else(|| err(404, format!("signal {name:?} not found")))
}

async fn save(state: &AppState, doc: &Map<String, Value>) -> Result<(), ApiErr> {
    let name = doc["name"].as_str().unwrap_or_default();
    state
        .store
        .doc_put(KIND_ROUTING_SIGNAL, name, name, doc)
        .await?;
    reload(state).await;
    Ok(())
}

/// The gateway's System-1 model and whether its provider can be called.
pub(crate) fn system_one_info(state: &AppState) -> Value {
    let model = state.governance.system_one_model();
    let provider = model.split('/').next().unwrap_or("").to_string();
    let registry = state.engine.providers();
    let ready = registry.get(&provider).is_some_and(|e| {
        !e.provider.requires_key()
            || e.config
                .custom_provider_config
                .as_ref()
                .is_some_and(|c| c.is_key_less)
            || e.config
                .keys
                .iter()
                .any(|k| k.enabled && !k.value.trim().is_empty())
    });
    json!({
        "default_model": model,
        "provider": provider,
        "provider_ready": ready,
        "signup_url": "https://ngila.ai",
    })
}

async fn list(State(state): State<SharedState>) -> ApiResult {
    let mut docs: Vec<Value> = state.store.doc_list(KIND_ROUTING_SIGNAL).await?;
    docs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    ok(json!({
        "count": docs.len(),
        "signals": docs,
        "system_one": system_one_info(&state),
    }))
}

async fn presets(State(state): State<SharedState>) -> ApiResult {
    let model = state.governance.system_one_model();
    let list: Vec<Value> = signals::presets()
        .into_iter()
        .map(|p| {
            let id = p["id"].as_str().unwrap_or_default();
            let mut s = signals::preset_for(id, &model).unwrap_or_default();
            if let Ok(n) = signals::normalize(&s) {
                s = n;
            }
            let mut v = json!({"id": p["id"], "description": p["description"], "signal": s});
            if !p["upstream"].is_null() {
                v["upstream"] = p["upstream"].clone();
            }
            v
        })
        .collect();
    ok(json!({ "presets": list }))
}

async fn get_one(State(state): State<SharedState>, Path(name): Path<String>) -> ApiResult {
    ok(json!({ "signal": load(&state, &name).await? }))
}

/// A body names a preset (`{"preset": "domain", …overrides}`) or is a whole signal.
fn from_body(state: &AppState, body: Map<String, Value>) -> Result<Map<String, Value>, ApiErr> {
    let Some(id) = body
        .get("preset")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
    else {
        return Ok(body);
    };
    let mut doc =
        signals::preset_for(id, &state.governance.system_one_model()).ok_or_else(|| {
            let ids: Vec<String> = signals::presets()
                .iter()
                .filter_map(|p| p["id"].as_str().map(String::from))
                .collect();
            err(
                400,
                format!("unknown preset {id:?} (presets: {})", ids.join(", ")),
            )
        })?;
    for (k, v) in body {
        if !v.is_null() {
            doc.insert(k, v);
        }
    }
    Ok(doc)
}

async fn create(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let body = from_body(&state, parse_object(&body)?)?;
    let mut doc = signals::normalize(&body).map_err(bad)?;
    doc.insert("created_at".into(), json!(now()));
    doc.insert("updated_at".into(), json!(now()));
    let name = doc["name"].as_str().unwrap_or_default().to_string();
    let _w = WRITES.lock().await;
    if state
        .store
        .doc_get::<Value>(KIND_ROUTING_SIGNAL, &name)
        .await?
        .is_some()
    {
        return Err(err(409, format!("a signal named {name:?} already exists")));
    }
    save(&state, &doc).await?;
    ok(json!({ "message": "Signal created successfully", "signal": doc }))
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
            "a signal's name cannot change (it is the CEL field name): create a new signal instead",
        ));
    }
    let _w = WRITES.lock().await;
    let mut doc = load(&state, &name).await?;
    for (k, v) in sent {
        if matches!(k.as_str(), "created_at" | "updated_at") {
            continue;
        }
        doc.insert(k, v);
    }
    let mut doc = signals::normalize(&doc).map_err(bad)?;
    doc.insert("updated_at".into(), json!(now()));
    save(&state, &doc).await?;
    ok(json!({ "message": "Signal updated successfully", "signal": doc }))
}

/// Who reads a signal: routing rules, guardrail rules and model routers.
async fn users_of(state: &AppState, name: &str) -> Result<Vec<String>, ApiErr> {
    let mut out = Vec::new();
    let rules: Vec<Value> = state.store.doc_list(KIND_ROUTING_RULE).await?;
    for r in rules {
        let expr = r["cel_expression"].as_str().unwrap_or("");
        if signals::referenced(expr).iter().any(|n| n == name) {
            out.push(format!("routing rule {}", r["name"]));
        }
    }
    for r in state.guardrails.rules() {
        if signals::referenced(&r.cel_expression)
            .iter()
            .any(|n| n == name)
        {
            out.push(format!("guardrail rule {:?}", r.name));
        }
    }
    let routers: Vec<Value> = state.store.doc_list(KIND_MODEL_ROUTER).await?;
    for r in routers {
        let expr = r["routing"]["cel_expression"].as_str().unwrap_or("");
        if r["signal"] == json!(name) || signals::referenced(expr).iter().any(|n| n == name) {
            out.push(format!("model router {}", r["name"]));
        }
    }
    let projections: Vec<Value> = state.store.doc_list(KIND_ROUTING_PROJECTION).await?;
    for p in projections.iter().filter_map(Value::as_object) {
        let p = ogr_signals::projections::Projection::compile(p);
        let cel_reads = p
            .expressions()
            .into_iter()
            .any(|e| signals::referenced(e).iter().any(|n| n == name));
        if cel_reads || p.signals().contains(&name) {
            out.push(format!("projection {:?}", p.name));
        }
    }
    Ok(out)
}

async fn delete_one(State(state): State<SharedState>, Path(name): Path<String>) -> ApiResult {
    let _w = WRITES.lock().await;
    load(&state, &name).await?;
    let users = users_of(&state, &name).await?;
    if !users.is_empty() {
        return Err(err(
            409,
            format!(
                "signal {name:?} is used by {}; change them first",
                users.join(", ")
            ),
        ));
    }
    state.store.doc_delete(KIND_ROUTING_SIGNAL, &name).await?;
    reload(&state).await;
    ok(json!({ "message": "Signal deleted successfully" }))
}

/// A chat request from `{"text": …}` or `{"messages": [{role, content}]}`.
fn sample(body: &Map<String, Value>) -> Result<ChatRequest, ApiErr> {
    let mut messages = Vec::new();
    if let Some(list) = body.get("messages").filter(|v| !v.is_null()) {
        let list = list
            .as_array()
            .ok_or_else(|| err(400, "messages must be an array of {role, content}"))?;
        for (i, m) in list.iter().enumerate() {
            let m: ChatMessage = serde_json::from_value(m.clone())
                .map_err(|e| err(400, format!("messages[{i}]: {e}")))?;
            messages.push(m);
        }
    }
    if let Some(t) = body.get("text").and_then(Value::as_str) {
        messages.push(ChatMessage::text(Role::User, t));
    }
    if !messages.iter().any(|m| m.role == Role::User) {
        return Err(err(400, "send text, or messages with a user message"));
    }
    let size: usize = messages.iter().map(|m| m.text_content().len()).sum();
    if size > MAX_TEST_BYTES {
        return Err(err(
            400,
            format!("the sample is larger than {MAX_TEST_BYTES} bytes"),
        ));
    }
    Ok(ChatRequest {
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        messages,
        ..Default::default()
    })
}

async fn test_with(
    state: &AppState,
    doc: &Map<String, Value>,
    body: &Map<String, Value>,
) -> ApiResult {
    let doc = signals::normalize(doc).map_err(bad)?;
    let sig = signals::Signal::compile(&doc).map_err(bad)?;
    let req = sample(body)?;
    let answer = match body.get("answer") {
        None | Some(Value::Null) => None,
        Some(Value::String(a)) if a.len() <= MAX_TEST_BYTES => Some(a.as_str()),
        Some(Value::String(_)) => {
            return Err(err(
                400,
                format!("the answer is larger than {MAX_TEST_BYTES} bytes"),
            ));
        }
        Some(_) => return Err(err(400, "answer must be a string")),
    };
    if sig.response {
        let Some(answer) = answer else {
            return Err(err(
                400,
                "a response-stage signal is asked about an answer: send answer, the model's reply to judge",
            ));
        };
        return ok(state
            .governance
            .test_answer_signal(&sig, &req, answer)
            .await);
    }
    ok(state.governance.test_signal(&sig, &req).await)
}

/// Ask a saved signal about a sample; nothing is published or charged.
async fn test_saved(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult {
    let body = parse_object(&body)?;
    let doc = load(&state, &name).await?;
    test_with(&state, &doc, &body).await
}

/// Ask an unsaved signal (`{"signal": {…}, "text": …}`), e.g. from an editor.
async fn test_unsaved(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let body = parse_object(&body)?;
    let doc = body
        .get("signal")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| err(400, "signal is required: the signal to test"))?;
    let doc = from_body(&state, doc)?;
    test_with(&state, &doc, &body).await
}

/// Evaluate the routing rules on a sample request without sending it:
/// `{"model", "text" | "messages", "headers"?, "virtual_key"?}` → the route,
/// the matched rule, the signal answers and the trace. Signals are asked (not
/// charged); limits, model routers and the complexity classifier do not run.
async fn test_rules(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let body = parse_object(&body)?;
    let mut req = sample(&body)?;
    if req.model.is_empty() {
        return Err(err(
            400,
            "model is required: the model the sample request asks for",
        ));
    }
    let mut ctx = ogr_core::Context::new(RequestType::ChatCompletion);
    ctx.request_id = new_id();
    if let Some(h) = body.get("headers").filter(|v| !v.is_null()) {
        let h = h
            .as_object()
            .ok_or_else(|| err(400, "headers must be an object of strings"))?;
        for (k, v) in h {
            let v = v
                .as_str()
                .ok_or_else(|| err(400, "headers must be an object of strings"))?;
            ctx.headers.insert(k.to_ascii_lowercase(), v.to_string());
        }
    }
    ctx.virtual_key = body
        .get("virtual_key")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(String::from);
    let out = state
        .governance
        .test_routing(&mut ctx, &mut req)
        .await
        .map_err(|e| err(e.status(), e.error.message.clone()))?;
    ok(out)
}

#[cfg(test)]
#[path = "signals_tests.rs"]
mod tests;
