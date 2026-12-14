//! `POST /api/routing/import/vllm-sr`: import a vLLM Semantic Router config
//! as signals, projections, routing rules and model routers
//! ([`ogr_governance::import_vllm_sr`]). `dry_run` returns the plan and the
//! loss report without writing anything.

use std::collections::BTreeMap;

use axum::{Router, body::Bytes, extract::State, routing::post};
use ogr_framework::configstore::governance::{
    KIND_MODEL_ROUTER, KIND_ROUTING_PROJECTION, KIND_ROUTING_RULE, KIND_ROUTING_SIGNAL,
};
use ogr_governance::{import_vllm_sr as imp, modelrouter, projections, signals};
use serde_json::{Map, Value, json};

use super::config::{ApiResult, err, ok, parse_object};
use super::governance::{now, reload, validate_rule};
use crate::state::SharedState;

/// Serializes imports.
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn routes() -> Router<SharedState> {
    Router::new().route("/api/routing/import/vllm-sr", post(import))
}

fn objects(docs: Vec<Value>) -> Vec<Map<String, Value>> {
    docs.into_iter()
        .filter_map(|d| d.as_object().cloned())
        .collect()
}

async fn import(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let b = parse_object(&body)?;
    let config = b
        .get("config")
        .and_then(Value::as_str)
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| err(400, "config is required: the config.yaml text"))?;
    let str_of = |k: &str| {
        b.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
    };
    let mut opts = imp::Options::default();
    if !str_of("name").is_empty() {
        opts.name = str_of("name").to_string();
    }
    if !str_of("scope").is_empty() {
        opts.scope = str_of("scope").to_string();
    }
    opts.scope_id = str_of("scope_id").to_string();
    if let Some(p) = b.get("priority_base").filter(|v| !v.is_null()) {
        opts.priority_base = p
            .as_i64()
            .ok_or_else(|| err(400, "priority_base must be an integer"))?;
    }
    if let Some(m) = b.get("model_map").filter(|v| !v.is_null()) {
        let m = m
            .as_object()
            .ok_or_else(|| err(400, "model_map must map model names to \"provider/model\""))?;
        let mut map = BTreeMap::new();
        for (k, v) in m {
            let v = v
                .as_str()
                .ok_or_else(|| err(400, "model_map must map model names to \"provider/model\""))?;
            map.insert(k.clone(), v.to_string());
        }
        opts.model_map = map;
    }
    let dry_run = b.get("dry_run").and_then(Value::as_bool).unwrap_or(false);

    let _w = WRITES.lock().await;
    let existing = imp::Existing {
        signals: objects(state.store.doc_list(KIND_ROUTING_SIGNAL).await?),
        projections: objects(state.store.doc_list(KIND_ROUTING_PROJECTION).await?),
        rules: objects(state.store.doc_list(KIND_ROUTING_RULE).await?),
        routers: objects(state.store.doc_list(KIND_MODEL_ROUTER).await?),
        providers: state.engine.providers().names(),
    };
    let plan = imp::plan(config, &opts, &existing).map_err(|m| err(400, m))?;

    // Everything the plan stores must validate before anything is written.
    let ts = now();
    let mut sigs = Vec::new();
    for s in &plan.signals {
        let mut d =
            signals::normalize(s).map_err(|m| err(400, format!("signal {}: {m}", s["name"])))?;
        d.insert("created_at".into(), json!(ts));
        d.insert("updated_at".into(), json!(ts));
        sigs.push(d);
    }
    let mut projs = Vec::new();
    for p in &plan.projections {
        let mut d = projections::normalize(p)
            .map_err(|m| err(400, format!("projection {}: {m}", p["name"])))?;
        d.insert("created_at".into(), json!(ts));
        d.insert("updated_at".into(), json!(ts));
        projs.push(d);
    }
    let mut all: Vec<Map<String, Value>> = existing
        .projections
        .iter()
        .filter(|d| !imp::owned_by(d, &opts.name))
        .cloned()
        .collect();
    all.extend(projs.iter().cloned());
    projections::check_set(&all).map_err(|m| err(409, m))?;
    let mut rules = Vec::new();
    for r in &plan.rules {
        let mut d = r.clone();
        d.entry("chain_rule").or_insert(json!(false));
        validate_rule(&d)?;
        d.insert("created_at".into(), json!(ts));
        d.insert("updated_at".into(), json!(ts));
        rules.push(d);
    }
    let mut routers = Vec::new();
    for r in &plan.routers {
        let fail = |m: String| err(400, format!("model router {}: {m}", r["id"]));
        let mut d = modelrouter::config_of(r).map_err(fail)?;
        for k in modelrouter::IDENTITY_FIELDS {
            if let Some(v) = r.get(k) {
                d.insert(k.into(), v.clone());
            }
        }
        modelrouter::check_identity(&mut d).map_err(fail)?;
        let t = modelrouter::check_targets_for(&d, &r["targets"]).map_err(fail)?;
        d.insert("targets".into(), Value::Array(t));
        let routing = r["routing"].as_object().cloned().unwrap_or_default();
        let routing = modelrouter::check_routing(&routing).map_err(fail)?;
        d.insert("routing".into(), Value::Object(routing));
        routers.push(d);
    }

    let mut out = json!({
        "plan": plan.to_json(),
        "report": plan.to_json()["report"],
        "text": plan.text(),
        "applied": false,
    });
    if dry_run {
        return ok(out);
    }
    for d in &sigs {
        let n = d["name"].as_str().unwrap_or_default();
        state.store.doc_put(KIND_ROUTING_SIGNAL, n, n, d).await?;
    }
    for d in &projs {
        let n = d["name"].as_str().unwrap_or_default();
        state
            .store
            .doc_put(KIND_ROUTING_PROJECTION, n, n, d)
            .await?;
    }
    for d in &rules {
        let id = d["id"].as_str().unwrap_or_default();
        let n = d["name"].as_str().unwrap_or_default();
        state.store.doc_put(KIND_ROUTING_RULE, id, n, d).await?;
    }
    for d in &routers {
        let id = d["id"].as_str().unwrap_or_default();
        let n = d["name"].as_str().unwrap_or_default();
        state.store.doc_put(KIND_MODEL_ROUTER, id, n, d).await?;
    }
    for id in &plan.remove_routers {
        state.store.doc_delete(KIND_MODEL_ROUTER, id).await?;
    }
    // Rules first: they read the signals and projections removed after them.
    for id in &plan.remove_rules {
        state.store.doc_delete(KIND_ROUTING_RULE, id).await?;
    }
    for n in &plan.remove_projections {
        state.store.doc_delete(KIND_ROUTING_PROJECTION, n).await?;
    }
    for n in &plan.remove_signals {
        state.store.doc_delete(KIND_ROUTING_SIGNAL, n).await?;
    }
    reload(&state).await;
    out["applied"] = json!(true);
    ok(out)
}
