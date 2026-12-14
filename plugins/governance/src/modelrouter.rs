//! Model routers (Bifrost `plugins/routing/modelrouters.go`): named classifiers
//! that each take the requests their routing matches, after the routing rules,
//! and send every complexity tier to its own model. A router with the
//! `signal` classifier reads a named choice signal instead and sends each of
//! its keys to a model (targets keyed by `key` instead of `tier`).
//!
//! Three classifiers choose among **candidates** instead (targets without a
//! tier or key: `{provider, model, key_id, description, quality,
//! fallbacks}`), after vLLM Semantic Router's selectors (design note
//! `docs/design/vllm-sr-port.md`, P3a):
//!
//! - `targets`: the System-1 model picks one, from one choice question over
//!   the candidates' descriptions (upstream's `systemone` selector). The
//!   question is a signal the gateway compiles itself (`router_<id>`), so it
//!   rides on the request's signals call, its cache and its tool-loop lock.
//! - `multi_factor`: the best weighted score of the user-set `quality`, the
//!   catalog cost of the request, the adaptive-routing latency and the
//!   router's own in-flight load ([`ogr_signals::selection`]); no model call.
//! - `escalate`: the first candidate answers (as listed, or cheapest first);
//!   the System-1 model checks the answer and the next candidate answers when
//!   the check fails (the `ogr-looper` plugin). Off by default: the
//!   `escalate` preset creates a router whose routing is disabled.
//!
//! Routers are walked in the rules' scope order and by priority within a scope.
//! The first enabled one whose condition holds takes the request; no other is
//! tried. A request it cannot classify, or whose tier has no model, keeps the
//! model it had. A router is stored as one document: its classifier config with
//! `id`, `name`, `description`, `targets` and `routing` beside it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Weak};

use ogr_core::Engine;
use serde_json::{Map, Value, json};

use crate::complexity::{self, Complexity, TIERS};
use crate::routing::{self, Fallback, RuleSet, Target};

/// Routing engine name in `routing_engines_used` and the routing trail.
pub const ENGINE: &str = "model-router";
pub const SCOPES: [&str; 5] = ["global", "team", "customer", "virtual_key", "user"];
/// Fields of a router besides its classifier config. `origin` marks a router
/// an import created (`vllm-sr:<name>@<hash>`); saving the config keeps it.
/// `learning` is router learning's block (`ogr_signals::learning::Config`).
pub const IDENTITY_FIELDS: [&str; 7] = [
    "id",
    "name",
    "description",
    "targets",
    "routing",
    "origin",
    "learning",
];
const CONFIG_FIELDS: [&str; 11] = [
    "classifier",
    "signal",
    "tier_boundaries",
    "keywords",
    "semantic",
    "decision",
    "llm",
    "session",
    "system_one",
    "multi_factor",
    "escalate",
];
/// Classifiers whose targets are candidates (no tier, no key, no weight).
pub const CANDIDATE_CLASSIFIERS: [&str; 3] = ["targets", "multi_factor", "escalate"];
/// The most candidates a router has (a choice question's options).
pub const MAX_CANDIDATES: usize = 20;
/// `ctx.values` key of the escalation a router planned (read by `ogr-looper`).
pub const ESCALATE_KEY: &str = "escalate_plan";
/// Default instructions of a `targets` router's question.
pub const TARGETS_INSTRUCTIONS: &str = "Which model should answer this request? Choose the model whose description fits the request best.";
/// Expected answer tokens when a `multi_factor` router prices a request.
pub const DEFAULT_EXPECTED_OUTPUT_TOKENS: u64 = 256;
/// Fields of each config block. A misspelled setting is refused, not dropped.
const BLOCK_FIELDS: [(&str, &[&str]); 9] = [
    (
        "system_one",
        &["model", "instructions", "min_confidence", "timeout_ms"],
    ),
    (
        "multi_factor",
        &[
            "weights",
            "slo",
            "quality_min",
            "on_no_candidates",
            "expected_output_tokens",
        ],
    ),
    (
        "escalate",
        &["accept", "order", "on_error", "model", "timeout_ms"],
    ),
    ("tier_boundaries", &["simple_medium", "medium_complex"]),
    (
        "keywords",
        &["simple_keywords", "medium_keywords", "complex_keywords"],
    ),
    (
        "semantic",
        &[
            "provider",
            "embedding_model",
            "timeout",
            "min_similarity",
            "message_history_count",
            "count_toward_budgets",
            "vector_store",
            "fallback",
        ],
    ),
    (
        "decision",
        &[
            "provider",
            "model",
            "previous_message_count",
            "timeout",
            "min_confidence",
            "criteria",
        ],
    ),
    (
        "llm",
        &[
            "provider",
            "model",
            "timeout",
            "prompt",
            "message_history_count",
            "count_toward_budgets",
        ],
    ),
    ("session", &["enabled"]),
];

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim()
}

/// Refuse fields outside `known`.
pub fn known_fields(o: &Map<String, Value>, known: &[&str]) -> Result<(), String> {
    match o.keys().find(|k| !known.contains(&k.as_str())) {
        Some(k) => Err(format!("unknown field {k:?}")),
        None => Ok(()),
    }
}

/// Check a router body's fields: the identity and config ones, and those of
/// each config block.
pub fn check_fields(doc: &Map<String, Value>) -> Result<(), String> {
    if doc
        .get("suggestions")
        .is_some_and(|s| s.get("enabled").and_then(Value::as_bool) == Some(true))
    {
        return Err("phrase suggestions are not supported by this gateway".into());
    }
    let mut known = IDENTITY_FIELDS.to_vec();
    known.extend(CONFIG_FIELDS);
    known.push("suggestions");
    known_fields(doc, &known)?;
    for (block, fields) in BLOCK_FIELDS {
        match doc.get(block) {
            None | Some(Value::Null) => {}
            Some(Value::Object(o)) => {
                known_fields(o, fields).map_err(|e| format!("{block}: {e}"))?
            }
            Some(_) => return Err(format!("{block} must be an object")),
        }
    }
    Ok(())
}

/// Trim and check a router's id, name and description in place.
pub fn check_identity(doc: &mut Map<String, Value>) -> Result<(), String> {
    for k in ["id", "name", "description"] {
        match doc.get(k) {
            None | Some(Value::Null) => {
                doc.insert(k.into(), json!(""));
            }
            Some(Value::String(s)) => {
                let s = s.trim().to_string();
                doc.insert(k.into(), json!(s));
            }
            Some(_) => return Err(format!("{k} must be a string")),
        }
    }
    let (id, name) = (doc["id"].as_str().unwrap(), doc["name"].as_str().unwrap());
    if id.is_empty() {
        return Err("model router id is required".into());
    }
    if id.len() > 64 {
        return Err("model router id must be at most 64 characters".into());
    }
    if id == "defaults" {
        return Err("model router id \"defaults\" is reserved".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "model router id {id:?} may contain only letters, digits, '-' and '_'"
        ));
    }
    if name.is_empty() {
        return Err(format!("model router {id:?} requires a name"));
    }
    if name.chars().count() > 255 {
        return Err("model router name must be at most 255 characters".into());
    }
    Ok(())
}

/// The classifier config in a router document, validated and normalized.
pub fn config_of(doc: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut cfg: Map<String, Value> = CONFIG_FIELDS
        .iter()
        .filter_map(|k| {
            let v = doc.get(*k).filter(|v| !v.is_null())?;
            Some((k.to_string(), v.clone()))
        })
        .collect();
    let classifier = match cfg.get("classifier") {
        None => "semantic".to_string(),
        Some(Value::String(s)) => match s.trim().to_lowercase() {
            s if s.is_empty() => "semantic".into(),
            s => s,
        },
        Some(_) => return Err("classifier must be a string".into()),
    };
    if classifier == "semantic"
        && cfg
            .get("session")
            .is_some_and(|s| s.get("enabled").and_then(Value::as_bool) == Some(true))
        && !cfg.contains_key("semantic")
    {
        return Err("session routing requires a semantic config block".into());
    }
    if cfg.get("semantic").map(|s| text(s, "fallback")) == Some("llm") && !cfg.contains_key("llm") {
        return Err("semantic fallback \"llm\" requires an llm config block".into());
    }
    if classifier == "semantic"
        && let Some(sem) = cfg.get("semantic")
        && (text(sem, "provider").is_empty() || text(sem, "embedding_model").is_empty())
    {
        return Err("semantic.provider and semantic.embedding_model are required".into());
    }
    if classifier == "signal" {
        let name = cfg
            .get("signal")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return Err(
                "classifier \"signal\" requires signal: the name of a choice signal".into(),
            );
        }
        crate::signals::check_name(&name)?;
        cfg.insert("signal".into(), json!(name));
    } else if cfg.get("signal").is_some_and(|v| !v.is_null()) {
        return Err("signal is only used with classifier \"signal\"".into());
    }
    for (block, owner) in [
        ("system_one", "targets"),
        ("multi_factor", "multi_factor"),
        ("escalate", "escalate"),
    ] {
        if cfg.contains_key(block) && classifier != owner {
            return Err(format!("{block} is only used with classifier \"{owner}\""));
        }
    }
    match classifier.as_str() {
        "targets" => {
            let b = normalize_system_one(cfg.get("system_one").unwrap_or(&Value::Null))?;
            cfg.insert("system_one".into(), b);
        }
        "multi_factor" => {
            let b = normalize_multi_factor(cfg.get("multi_factor").unwrap_or(&Value::Null))?;
            cfg.insert("multi_factor".into(), b);
        }
        "escalate" => {
            let b = ogr_signals::escalate::normalize(cfg.get("escalate").unwrap_or(&Value::Null))?;
            cfg.insert("escalate".into(), b);
        }
        _ => {}
    }
    cfg.insert("classifier".into(), json!(classifier));
    match complexity::normalize(Value::Object(cfg))? {
        Value::Object(o) => Ok(o),
        _ => Err("config must be a JSON object".into()),
    }
}

fn block_of<'a>(v: &'a Value, name: &str) -> Result<Option<&'a Map<String, Value>>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Object(o) => Ok(Some(o)),
        _ => Err(format!("{name} must be an object")),
    }
}

fn unit_in(o: &Map<String, Value>, k: &str, what: &str) -> Result<Option<f64>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|x| (0.0..=1.0).contains(x))
            .map(Some)
            .ok_or_else(|| format!("{what}.{k} must be a number between 0 and 1")),
    }
}

fn positive_in(o: &Map<String, Value>, k: &str, what: &str) -> Result<Option<f64>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|x| x.is_finite() && *x >= 0.0)
            .map(Some)
            .ok_or_else(|| format!("{what}.{k} must be a number of 0 or more")),
    }
}

/// The `system_one` block of a `targets` router: the System-1 `model`
/// (default the gateway's), the question's `instructions`, `min_confidence`
/// (below it the choice is unknown and the router keeps the model) and
/// `timeout_ms`.
fn normalize_system_one(v: &Value) -> Result<Value, String> {
    let mut out = Map::new();
    let Some(o) = block_of(v, "system_one")? else {
        return Ok(Value::Object(out));
    };
    known_fields(
        o,
        &["model", "instructions", "min_confidence", "timeout_ms"],
    )
    .map_err(|e| format!("system_one: {e}"))?;
    match o.get("model") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.trim().is_empty() => {}
        Some(Value::String(s)) => {
            crate::signals::check_model(s.trim()).map_err(|e| format!("system_one.{e}"))?;
            out.insert("model".into(), json!(s.trim()));
        }
        Some(_) => return Err("system_one.model must be a provider/model string".into()),
    }
    match o.get("instructions") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.chars().count() > 4000 => {
            return Err("system_one.instructions must be at most 4000 characters".into());
        }
        Some(Value::String(s)) if s.trim().is_empty() => {}
        Some(Value::String(s)) => {
            out.insert("instructions".into(), json!(s.trim()));
        }
        Some(_) => return Err("system_one.instructions must be a string".into()),
    }
    if let Some(c) = unit_in(o, "min_confidence", "system_one")? {
        out.insert("min_confidence".into(), json!(c));
    }
    match o.get("timeout_ms") {
        None | Some(Value::Null) => {}
        Some(t) => {
            let t = t
                .as_u64()
                .filter(|t| (100..=60_000).contains(t))
                .ok_or("system_one.timeout_ms must be between 100 and 60000")?;
            out.insert("timeout_ms".into(), json!(t));
        }
    }
    Ok(Value::Object(out))
}

/// The `multi_factor` block: `weights` `{quality, latency, cost, load}` (0 or
/// more, rescaled to sum to 1; default equal), `slo` ceilings
/// `{max_latency_ms, max_cost, max_inflight}`, `quality_min` (0–1),
/// `on_no_candidates` (`cheapest` | `first` | `fail`) and
/// `expected_output_tokens` (to price a request, default 256).
fn normalize_multi_factor(v: &Value) -> Result<Value, String> {
    let empty = Map::new();
    let o = block_of(v, "multi_factor")?.unwrap_or(&empty);
    known_fields(
        o,
        &[
            "weights",
            "slo",
            "quality_min",
            "on_no_candidates",
            "expected_output_tokens",
        ],
    )
    .map_err(|e| format!("multi_factor: {e}"))?;
    let mut out = Map::new();
    let mut weights = Map::new();
    if let Some(w) = block_of(
        o.get("weights").unwrap_or(&Value::Null),
        "multi_factor.weights",
    )? {
        known_fields(w, &["quality", "latency", "cost", "load"])
            .map_err(|e| format!("multi_factor.weights: {e}"))?;
        for k in ["quality", "latency", "cost", "load"] {
            if let Some(x) = positive_in(w, k, "multi_factor.weights")? {
                weights.insert(k.into(), json!(x));
            }
        }
    }
    if weights.is_empty() {
        for k in ["quality", "latency", "cost", "load"] {
            weights.insert(k.into(), json!(0.25));
        }
    }
    out.insert("weights".into(), Value::Object(weights));
    if let Some(s) = block_of(o.get("slo").unwrap_or(&Value::Null), "multi_factor.slo")? {
        known_fields(s, &["max_latency_ms", "max_cost", "max_inflight"])
            .map_err(|e| format!("multi_factor.slo: {e}"))?;
        let mut slo = Map::new();
        for k in ["max_latency_ms", "max_cost", "max_inflight"] {
            if let Some(x) = positive_in(s, k, "multi_factor.slo")?.filter(|x| *x > 0.0) {
                slo.insert(k.into(), json!(x));
            }
        }
        if !slo.is_empty() {
            out.insert("slo".into(), Value::Object(slo));
        }
    }
    if let Some(q) = unit_in(o, "quality_min", "multi_factor")? {
        out.insert("quality_min".into(), json!(q));
    }
    let policy = match o.get("on_no_candidates") {
        None | Some(Value::Null) => "cheapest",
        Some(Value::String(s)) => ogr_signals::selection::OnNoCandidates::parse(s.trim())
            .ok_or("multi_factor.on_no_candidates must be cheapest, first or fail")?
            .as_str(),
        Some(_) => return Err("multi_factor.on_no_candidates must be a string".into()),
    };
    out.insert("on_no_candidates".into(), json!(policy));
    let tokens = match o.get("expected_output_tokens") {
        None | Some(Value::Null) => DEFAULT_EXPECTED_OUTPUT_TOKENS,
        Some(t) => t
            .as_u64()
            .filter(|t| (1..=1_000_000).contains(t))
            .ok_or("multi_factor.expected_output_tokens must be between 1 and 1000000")?,
    };
    out.insert("expected_output_tokens".into(), json!(tokens));
    Ok(Value::Object(out))
}

/// The selector settings of a normalized `multi_factor` block.
pub fn multi_factor_config(b: &Value) -> ogr_signals::selection::Config {
    use ogr_signals::selection::{Config, OnNoCandidates, Slo, Weights};
    let f = |p: &str| b.pointer(p).and_then(Value::as_f64);
    Config {
        weights: Weights {
            quality: f("/weights/quality").unwrap_or(0.0),
            latency: f("/weights/latency").unwrap_or(0.0),
            cost: f("/weights/cost").unwrap_or(0.0),
            load: f("/weights/load").unwrap_or(0.0),
        },
        slo: Slo {
            max_latency_ms: f("/slo/max_latency_ms"),
            max_cost: f("/slo/max_cost"),
            max_inflight: f("/slo/max_inflight"),
        },
        quality_min: f("/quality_min"),
        on_no_candidates: b
            .get("on_no_candidates")
            .and_then(Value::as_str)
            .and_then(OnNoCandidates::parse)
            .unwrap_or_default(),
    }
}

/// How a router's targets are keyed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// By complexity tier (`semantic`, `decision`, `llm`).
    Tier,
    /// By a signal's choice key (`signal`).
    Key,
    /// Candidates (`targets`, `multi_factor`, `escalate`).
    Candidate,
}

/// The shape of a router document's targets.
pub fn shape_of(doc: &Map<String, Value>) -> Shape {
    match doc.get("classifier").and_then(Value::as_str) {
        Some("signal") => Shape::Key,
        Some(c) if CANDIDATE_CLASSIFIERS.contains(&c) => Shape::Candidate,
        _ => Shape::Tier,
    }
}

/// Validate and normalize a router's targets for its classifier.
pub fn check_targets_for(doc: &Map<String, Value>, targets: &Value) -> Result<Vec<Value>, String> {
    match shape_of(doc) {
        Shape::Candidate => check_candidates(targets),
        s => check_targets(targets, s == Shape::Key),
    }
}

/// The route a candidate names: `provider/model`, or the model alone (the
/// request's provider), or the provider alone (the request's model).
pub fn candidate_route(provider: &str, model: &str) -> String {
    match (provider.is_empty(), model.is_empty()) {
        (false, false) => format!("{provider}/{model}"),
        (true, _) => model.to_string(),
        (false, true) => format!("{provider}/"),
    }
}

/// Validate and normalize candidates (`targets`, `multi_factor`, `escalate`
/// routers): `{provider, model, key_id, description, quality, fallbacks}`,
/// each route once, 1 to 20 of them, in the order given.
pub fn check_candidates(targets: &Value) -> Result<Vec<Value>, String> {
    let list = targets
        .as_array()
        .ok_or("targets must be an array; send [] to clear them")?;
    if list.len() > MAX_CANDIDATES {
        return Err(format!("a router has at most {MAX_CANDIDATES} candidates"));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(list.len());
    for (i, t) in list.iter().enumerate() {
        let fail = |m: String| format!("targets[{i}]: {m}");
        let o = t
            .as_object()
            .ok_or_else(|| fail("must be an object".into()))?;
        known_fields(
            o,
            &[
                "provider",
                "model",
                "key_id",
                "description",
                "quality",
                "fallbacks",
            ],
        )
        .map_err(fail)?;
        let (provider, model, key) = (text(t, "provider"), text(t, "model"), text(t, "key_id"));
        if model.is_empty() {
            return Err(fail("a candidate must set a model".into()));
        }
        if !key.is_empty() && provider.is_empty() {
            return Err(fail("key_id requires provider to be set".into()));
        }
        let route = candidate_route(provider, model);
        if !seen.insert(route.to_lowercase()) {
            return Err(fail(format!("candidate {route:?} is listed twice")));
        }
        let description = match t.get("description") {
            None | Some(Value::Null) => "",
            Some(Value::String(s)) if s.chars().count() <= 1000 => s.trim(),
            Some(_) => {
                return Err(fail(
                    "description must be a string of at most 1000 characters".into(),
                ));
            }
        };
        let quality = unit_in(o, "quality", &format!("targets[{i}]"))?;
        let fallbacks = match t.get("fallbacks") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err(fail("fallbacks must be an array".into())),
        };
        if fallbacks.iter().any(|f| Fallback::parse(f).is_none()) {
            return Err(fail(
                "fallbacks must be \"provider/model\" strings or {provider, model, key_id} objects"
                    .into(),
            ));
        }
        let mut row = Map::new();
        for (k, v) in [
            ("provider", provider),
            ("model", model),
            ("key_id", key),
            ("description", description),
        ] {
            if !v.is_empty() {
                row.insert(k.into(), json!(v));
            }
        }
        if let Some(q) = quality {
            row.insert("quality".into(), json!(q));
        }
        if !fallbacks.is_empty() {
            row.insert("fallbacks".into(), Value::Array(fallbacks));
        }
        out.push(Value::Object(row));
    }
    Ok(out)
}

/// Validate and normalize a router's targets: keyed by complexity tier, or by
/// a signal's choice key when `by_key` (a `signal` router).
pub fn check_targets(targets: &Value, by_key: bool) -> Result<Vec<Value>, String> {
    let list = targets
        .as_array()
        .ok_or("targets must be an array; send [] to clear them")?;
    let mut seen = HashSet::new();
    let mut totals: std::collections::BTreeMap<String, f64> = Default::default();
    let mut out = Vec::with_capacity(list.len());
    for (i, t) in list.iter().enumerate() {
        let fail = |m: String| format!("targets[{i}]: {m}");
        let o = t
            .as_object()
            .ok_or_else(|| fail("must be an object".into()))?;
        known_fields(
            o,
            &[
                "tier",
                "key",
                "provider",
                "model",
                "key_id",
                "weight",
                "fallbacks",
            ],
        )
        .map_err(fail)?;
        let tier: String = if by_key {
            let k = match text(t, "key") {
                "" => text(t, "tier"),
                k => k,
            };
            if k.is_empty() || k.len() > 64 {
                return Err(fail("key is required: the signal's choice key".into()));
            }
            k.to_string()
        } else {
            let tier = text(t, "tier").to_ascii_uppercase();
            TIERS
                .iter()
                .copied()
                .find(|x| *x == tier)
                .ok_or_else(|| {
                    fail(format!(
                        "tier must be SIMPLE, MEDIUM or COMPLEX, got {tier:?}"
                    ))
                })?
                .to_string()
        };
        let tier = tier.as_str();
        let label = if by_key { "key" } else { "tier" };
        let (provider, model, key) = (text(t, "provider"), text(t, "model"), text(t, "key_id"));
        if provider.is_empty() && model.is_empty() {
            return Err(fail("a target must set a provider, a model or both".into()));
        }
        if !key.is_empty() && provider.is_empty() {
            return Err(fail("key_id requires provider to be set".into()));
        }
        let weight = match t.get("weight") {
            None => 0.0,
            Some(w) => w
                .as_f64()
                .ok_or_else(|| fail("weight must be a number".into()))?,
        };
        if weight <= 0.0 {
            return Err(fail(format!("weight must be greater than 0, got {weight}")));
        }
        let fallbacks = match t.get("fallbacks") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err(fail("fallbacks must be an array".into())),
        };
        if fallbacks.iter().any(|f| Fallback::parse(f).is_none()) {
            return Err(fail(
                "fallbacks must be \"provider/model\" strings or {provider, model, key_id} objects"
                    .into(),
            ));
        }
        if !seen.insert((
            tier.to_string(),
            provider.to_lowercase(),
            model.to_lowercase(),
            key.to_string(),
        )) {
            return Err(fail(format!(
                "duplicate target for {label} {tier}: provider={provider:?} model={model:?} key_id={key:?}"
            )));
        }
        *totals.entry(tier.to_string()).or_default() += weight;
        let mut row = Map::new();
        row.insert(label.into(), json!(tier));
        for (k, v) in [("provider", provider), ("model", model), ("key_id", key)] {
            if !v.is_empty() {
                row.insert(k.into(), json!(v));
            }
        }
        row.insert("weight".into(), json!(weight));
        if !fallbacks.is_empty() {
            row.insert("fallbacks".into(), Value::Array(fallbacks));
        }
        out.push(Value::Object(row));
    }
    let label = if by_key { "key" } else { "tier" };
    for (tier, t) in &totals {
        if (t - 1.0).abs() > 0.001 {
            return Err(format!(
                "target weights for {label} {tier} must sum to 1, got {t:.4}"
            ));
        }
    }
    Ok(out)
}

pub const ROUTING_FIELDS: [&str; 6] = [
    "enabled",
    "scope",
    "scope_id",
    "cel_expression",
    "query",
    "priority",
];

/// Validate and normalize a router's routing. Whether the scope's entity
/// exists, and whether the priority is free, are the caller's checks.
pub fn check_routing(routing: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    known_fields(routing, &ROUTING_FIELDS)?;
    let v = |k: &str| routing.get(k).filter(|v| !v.is_null());
    let string = |k: &str| match v(k) {
        None => Ok(""),
        Some(Value::String(s)) => Ok(s.trim()),
        Some(_) => Err(format!("{k} must be a string")),
    };
    let enabled = match v("enabled") {
        None => false,
        Some(b) => b.as_bool().ok_or("enabled must be a boolean")?,
    };
    let scope = match string("scope")? {
        "" => "global",
        s => s,
    };
    if !SCOPES.contains(&scope) {
        return Err(format!(
            "invalid scope {scope:?}: must be one of: {}",
            SCOPES.join(", ")
        ));
    }
    let scope_id = string("scope_id")?;
    let expr = string("cel_expression")?;
    check_condition(expr)?;
    let priority = match v("priority") {
        None => 0,
        Some(p) => p.as_i64().ok_or("priority must be an integer")?,
    };
    if priority < 0 {
        return Err(format!("priority must be 0 or greater, got {priority}"));
    }
    let mut out = Map::new();
    out.insert("enabled".into(), json!(enabled));
    out.insert("scope".into(), json!(scope));
    if scope != "global" {
        if scope_id.is_empty() {
            return Err("scope_id is required when scope is not global".into());
        }
        out.insert("scope_id".into(), json!(scope_id));
    }
    if !expr.is_empty() {
        out.insert("cel_expression".into(), json!(expr));
    }
    match v("query") {
        None => {}
        Some(q @ Value::Object(_)) => {
            out.insert("query".into(), q.clone());
        }
        Some(_) => return Err("query must be an object".into()),
    }
    out.insert("priority".into(), json!(priority));
    Ok(out)
}

/// A router's condition compiles like a rule's and cannot use `complexity_tier`,
/// which the router decides only once it has taken the request.
fn check_condition(expr: &str) -> Result<(), String> {
    routing::validate_expression(expr)?;
    if routing::references_identifier(expr, "complexity_tier") {
        return Err("a model router's condition cannot use complexity_tier: the router decides the tier once it takes the request".into());
    }
    Ok(())
}

/// One-click routers. Each is created with its routing disabled (a new
/// router's default): escalation spends a check on every answer, so it is
/// off until the user adds candidates and turns it on.
pub fn presets() -> Vec<Value> {
    vec![
        json!({
            "id": "escalate",
            "name": "Escalate on a failed answer check",
            "description": "A cheap model answers first; the System-1 model checks the answer and the next model answers when the check fails. Add the candidates, cheapest first, then enable the routing.",
            "classifier": "escalate",
            "escalate": {"accept": {"answer_check": {"gte": ogr_signals::escalate::DEFAULT_GTE}}, "order": "listed", "on_error": "last_attempt"},
        }),
        json!({
            "id": "targets",
            "name": "Pick a model by its description",
            "description": "The System-1 model reads the request and picks the candidate whose description fits it best.",
            "classifier": "targets",
            "system_one": {},
        }),
        json!({
            "id": "multi_factor",
            "name": "Best quality for the price and latency",
            "description": "Scores each candidate on its quality (set per candidate), the request's cost, its latency and its load.",
            "classifier": "multi_factor",
            "multi_factor": {"weights": {"quality": 0.4, "cost": 0.3, "latency": 0.2, "load": 0.1}},
        }),
    ]
}

/// A preset as a router to create (`name`, `description`, classifier and
/// its block; no id, targets or routing).
pub fn preset(id: &str) -> Option<Map<String, Value>> {
    let mut p = presets()
        .into_iter()
        .find(|p| p["id"] == id)?
        .as_object()?
        .clone();
    p.remove("id");
    Some(p)
}

/// The routing a router gets without any: off, global, after every other
/// global router.
pub fn default_routing(others: &[Value]) -> Map<String, Value> {
    let last = others
        .iter()
        .filter_map(|r| r.get("routing"))
        .filter(|r| matches!(text(r, "scope"), "" | "global"))
        .map(|r| r.get("priority").and_then(Value::as_i64).unwrap_or(0))
        .max();
    let mut out = Map::new();
    out.insert("enabled".into(), json!(false));
    out.insert("scope".into(), json!("global"));
    out.insert("priority".into(), json!(last.map_or(0, |p| p + 1)));
    out
}

pub struct TierTarget {
    /// A tier, or a signal's choice key.
    tier: String,
    target: Target,
    pub fallbacks: Vec<Fallback>,
}

/// A candidate of a `targets`, `multi_factor` or `escalate` router.
pub struct Candidate {
    /// Its key: the route with `/` as `.` (a `targets` router's choice key,
    /// the tier its target is found by).
    pub key: String,
    /// Its route (`provider/model`, or the model alone), for logs.
    pub route: String,
    pub target: Target,
    pub fallbacks: Vec<Fallback>,
    pub description: String,
    /// The user-set quality (0–1) `multi_factor` weighs.
    pub quality: Option<f64>,
    /// Requests this router sent here that have not ended (`multi_factor`'s
    /// load).
    pub inflight: Arc<AtomicI64>,
}

/// How a router chooses.
#[derive(Debug, Clone, PartialEq)]
pub enum Selector {
    /// A complexity tier (`semantic`, `decision`, `llm`).
    Complexity,
    /// A choice signal's key (`signal`).
    Signal,
    /// The System-1 model's choice among the candidates (`targets`), asked
    /// as the router's own signal.
    Targets,
    /// `multi_factor`, with the tokens a request is priced at.
    MultiFactor {
        config: ogr_signals::selection::Config,
        expected_output_tokens: u64,
    },
    /// `escalate`: the first candidate answers, the others on failed checks.
    Escalate {
        config: ogr_signals::escalate::Config,
        /// The normalized block (the plan's `accept`, `model`, `timeout_ms`).
        block: Value,
    },
}

/// One served router.
pub struct Router {
    pub id: String,
    pub name: String,
    pub classifier: Arc<Complexity>,
    /// The signal a `signal` router reads (instead of its classifier), or a
    /// `targets` router's own choice signal.
    pub signal: Option<String>,
    targets: Vec<TierTarget>,
    pub selector: Selector,
    /// Candidates, in the order given (`targets`, `multi_factor`, `escalate`).
    pub candidates: Vec<Candidate>,
    /// Router learning over the candidates (`targets`, `multi_factor`).
    pub learning: ogr_signals::learning::Config,
}

/// Check and normalize a router document's `learning` block in place: only `targets`
/// and `multi_factor` routers learn (their candidates are what learning picks among).
pub fn check_learning(doc: &mut Map<String, Value>) -> Result<(), String> {
    let Some(v) = doc.get("learning").filter(|v| !v.is_null()) else {
        doc.remove("learning");
        return Ok(());
    };
    let c = ogr_signals::learning::Config::parse(Some(v))?;
    let classifier = doc.get("classifier").and_then(Value::as_str).unwrap_or("");
    if c.mode != ogr_signals::learning::Mode::Off
        && !matches!(classifier, "targets" | "multi_factor")
    {
        return Err(format!(
            "learning is for \"targets\" and \"multi_factor\" routers, not {classifier:?}"
        ));
    }
    doc.insert("learning".into(), c.to_value());
    Ok(())
}

/// Name of the signal a `targets` router asks: `router_<id>` (lowercase,
/// `-` as `_`).
pub fn targets_signal_name(id: &str) -> String {
    let mut s = String::from("router_");
    for c in id.chars() {
        s.push(match c {
            '-' => '_',
            c => c.to_ascii_lowercase(),
        });
    }
    s.truncate(64);
    if s.ends_with("_p") {
        s.push('_');
    }
    s
}

/// The choice signal of a `targets` router: one question over its
/// candidates' descriptions (a candidate without one is described by its
/// route, as upstream falls back to the model name).
pub fn targets_signal(
    id: &str,
    system_one: &Value,
    candidates: &[Candidate],
) -> Result<crate::signals::Signal, String> {
    let choices: Vec<Value> = candidates
        .iter()
        .map(|c| {
            let d = if c.description.is_empty() {
                c.route.clone()
            } else {
                c.description.clone()
            };
            json!({"key": c.key, "description": d})
        })
        .collect();
    let doc = json!({
        "name": targets_signal_name(id),
        "question": {
            "type": "choice",
            "instructions": system_one.get("instructions").and_then(Value::as_str).unwrap_or(TARGETS_INSTRUCTIONS),
            "choices": choices,
        },
        "min_confidence": system_one.get("min_confidence").and_then(Value::as_f64).unwrap_or(0.0),
        "input": {"turns": 1, "include_system": false, "media": false, "scan": false},
        "model": system_one.get("model").cloned().unwrap_or(Value::Null),
        "timeout_ms": system_one.get("timeout_ms").cloned().unwrap_or(Value::Null),
        "session": "turn",
    });
    let doc = crate::signals::normalize(doc.as_object().expect("an object"))?;
    let mut s = crate::signals::Signal::compile(&doc)?;
    s.scores = true;
    Ok(s)
}

impl Router {
    /// The candidate with this key.
    pub fn candidate(&self, key: &str) -> Option<&Candidate> {
        self.candidates.iter().find(|c| c.key == key)
    }

    /// A model for `tier`, by weight.
    pub fn target(&self, tier: &str) -> Option<(&Target, &[Fallback])> {
        let of_tier: Vec<&TierTarget> = self.targets.iter().filter(|t| t.tier == tier).collect();
        let targets: Vec<Target> = of_tier.iter().map(|t| t.target.clone()).collect();
        let picked = routing::select_target(&targets)?;
        let i = targets.iter().position(|t| std::ptr::eq(t, picked))?;
        Some((&of_tier[i].target, &of_tier[i].fallbacks))
    }
}

/// Whether a router document's targets are keyed by a signal's choices.
pub fn keyed_by_signal(doc: &Map<String, Value>) -> bool {
    doc.get("classifier").and_then(Value::as_str) == Some("signal")
}

fn candidates_of(doc: &Map<String, Value>) -> Result<Vec<Candidate>, String> {
    if shape_of(doc) != Shape::Candidate {
        return Ok(Vec::new());
    }
    let Some(v) = doc.get("targets").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let mut seen = HashSet::new();
    Ok(check_candidates(v)?
        .iter()
        .map(|t| {
            let s = |k: &str| Some(text(t, k).to_string()).filter(|s| !s.is_empty());
            let route = candidate_route(text(t, "provider"), text(t, "model"));
            Candidate {
                key: choice_key(&route, &mut seen),
                route,
                target: Target {
                    provider: s("provider"),
                    model: s("model"),
                    key_id: s("key_id"),
                    weight: 1.0,
                },
                fallbacks: t
                    .get("fallbacks")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Fallback::parse)
                    .collect(),
                description: text(t, "description").to_string(),
                quality: t.get("quality").and_then(Value::as_f64),
                inflight: Arc::new(AtomicI64::new(0)),
            }
        })
        .collect())
}

/// A choice key for a route: letters, digits, `_`, `-`, `.` and spaces (`/`
/// as `.`, anything else as `_`), unique in its router.
pub fn choice_key(route: &str, seen: &mut HashSet<String>) -> String {
    let base: String = route
        .chars()
        .map(|c| match c {
            '/' => '.',
            c if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ' ') => c,
            _ => '_',
        })
        .collect();
    let mut key = base.clone();
    let mut n = 2;
    while !seen.insert(key.to_ascii_lowercase()) {
        key = format!("{base}_{n}");
        n += 1;
    }
    key
}

fn targets_of(doc: &Map<String, Value>) -> Result<Vec<TierTarget>, String> {
    if shape_of(doc) == Shape::Candidate {
        return Ok(candidates_of(doc)?
            .into_iter()
            .map(|c| TierTarget {
                tier: c.key,
                target: c.target,
                fallbacks: c.fallbacks,
            })
            .collect());
    }
    let Some(v) = doc.get("targets").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let by_key = keyed_by_signal(doc);
    Ok(check_targets(v, by_key)?
        .iter()
        .map(|t| {
            let s = |k: &str| Some(text(t, k).to_string()).filter(|s| !s.is_empty());
            TierTarget {
                tier: text(t, if by_key { "key" } else { "tier" }).to_string(),
                target: Target {
                    provider: s("provider"),
                    model: s("model"),
                    key_id: s("key_id"),
                    weight: t["weight"].as_f64().unwrap_or(1.0),
                },
                fallbacks: t
                    .get("fallbacks")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Fallback::parse)
                    .collect(),
            }
        })
        .collect())
}

/// Every served router, and which of them take requests.
#[derive(Default)]
pub struct Routers {
    by_id: HashMap<String, Arc<Router>>,
    pub routes: RuleSet,
    /// Whether a router's condition reads signals or a router is a `signal`
    /// or `targets` router.
    pub references_signals: bool,
    /// The choice signals of `targets` routers, added to the served signals.
    pub signals: Vec<crate::signals::Signal>,
}

impl Routers {
    pub fn get(&self, id: &str) -> Option<&Arc<Router>> {
        self.by_id.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Router>> {
        self.by_id.values()
    }

    /// Build from the stored documents. A router keeps its classifier (warm
    /// vectors and session tiers) while its id stays. One that cannot be served
    /// is logged and left out; one whose condition no longer compiles takes no
    /// requests.
    pub fn load(docs: &[Value], current: &Routers, engine: Option<&Weak<Engine>>) -> Self {
        let mut by_id = HashMap::new();
        let mut routes = Vec::new();
        let mut signals = Vec::new();
        for doc in docs.iter().filter_map(Value::as_object) {
            let s = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let (id, name) = (s("id"), s("name"));
            let built = config_of(doc)
                .and_then(|c| Ok((Value::Object(c), targets_of(doc)?, candidates_of(doc)?)));
            let (cfg, targets, candidates) = match built {
                Ok(x) => x,
                Err(e) => {
                    tracing::warn!(router = %id, error = %e, "model router cannot be served");
                    continue;
                }
            };
            let mut signal = (cfg["classifier"] == "signal")
                .then(|| cfg["signal"].as_str().map(String::from))
                .flatten();
            let selector = match cfg["classifier"].as_str() {
                Some("signal") => Selector::Signal,
                Some("targets") => Selector::Targets,
                Some("multi_factor") => Selector::MultiFactor {
                    config: multi_factor_config(&cfg["multi_factor"]),
                    expected_output_tokens: cfg["multi_factor"]["expected_output_tokens"]
                        .as_u64()
                        .unwrap_or(DEFAULT_EXPECTED_OUTPUT_TOKENS),
                },
                Some("escalate") => Selector::Escalate {
                    config: ogr_signals::escalate::Config::of(&cfg["escalate"]),
                    block: cfg["escalate"].clone(),
                },
                _ => Selector::Complexity,
            };
            if selector == Selector::Targets && !candidates.is_empty() {
                match targets_signal(&id, &cfg["system_one"], &candidates) {
                    Ok(s) => {
                        signal = Some(s.name.clone());
                        signals.push(s);
                    }
                    Err(e) => {
                        tracing::warn!(router = %id, error = %e, "model router cannot be served");
                        continue;
                    }
                }
            }
            let classifier = match current.get(&id) {
                Some(r) => r.classifier.clone(),
                None => {
                    let c = Arc::new(Complexity::default());
                    if let Some(e) = engine {
                        c.set_engine(e.clone());
                    }
                    c
                }
            };
            if *classifier.config() != cfg {
                classifier.set_config(cfg);
            }
            let empty = Map::new();
            let r = doc
                .get("routing")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            match check_routing(r) {
                Ok(mut r) => {
                    r.insert("id".into(), json!(id));
                    r.insert("name".into(), json!(name));
                    routes.push(Value::Object(r));
                }
                Err(e) => {
                    tracing::warn!(router = %id, error = %e, "model router takes no requests: its routing is invalid")
                }
            }
            let learning = ogr_signals::learning::Config::parse(doc.get("learning"))
                .unwrap_or_else(|e| {
                    tracing::warn!(router = %id, error = %e, "model router learning is invalid; it is off");
                    Default::default()
                });
            by_id.insert(
                id.clone(),
                Arc::new(Router {
                    id,
                    name,
                    classifier,
                    signal,
                    targets,
                    selector,
                    candidates,
                    learning,
                }),
            );
        }
        let routes = RuleSet::compile(&routes);
        let references_signals =
            routes.references_signals || by_id.values().any(|r| r.signal.is_some());
        Self {
            by_id,
            routes,
            references_signals,
            signals,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_validated_per_tier() {
        let ok = check_targets(
            &json!([
            {"tier": "simple", "model": "a", "weight": 0.5},
            {"tier": "SIMPLE", "provider": "p", "weight": 0.5, "fallbacks": ["openai/"]},
            ]),
            false,
        )
        .unwrap();
        assert_eq!(
            ok[0],
            json!({"tier": "SIMPLE", "model": "a", "weight": 0.5})
        );
        for (bad, why) in [
            (
                json!([{"tier": "HARD", "model": "a", "weight": 1}]),
                "tier must",
            ),
            (json!([{"tier": "SIMPLE", "weight": 1}]), "must set"),
            (
                json!([{"tier": "SIMPLE", "model": "a", "key_id": "k", "weight": 1}]),
                "key_id",
            ),
            (
                json!([{"tier": "SIMPLE", "model": "a", "weight": 0.4}]),
                "sum to 1",
            ),
            (json!([{"tier": "SIMPLE", "model": "a"}]), "greater than 0"),
            (
                json!([{"tier": "SIMPLE", "model": "a", "weight": 1, "wieght": 1}]),
                "unknown",
            ),
            (
                json!([{"tier": "SIMPLE", "model": "a", "weight": 0.5}, {"tier": "SIMPLE", "model": "A", "weight": 0.5}]),
                "duplicate",
            ),
            (json!(null), "must be an array"),
        ] {
            let e = check_targets(&bad, false).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn signal_routers_key_targets_by_choice() {
        let ok = check_targets(
            &json!([
                {"key": "code", "model": "coder", "weight": 1},
                {"tier": "chat", "model": "small", "weight": 1},
            ]),
            true,
        )
        .unwrap();
        assert_eq!(
            ok[0],
            json!({"key": "code", "model": "coder", "weight": 1.0})
        );
        assert_eq!(ok[1]["key"], json!("chat"));
        assert!(check_targets(&json!([{"model": "m", "weight": 1}]), true).is_err());
        let c = |v: Value| config_of(v.as_object().unwrap());
        let cfg = c(json!({"classifier": "signal", "signal": "domain"})).unwrap();
        assert_eq!(cfg["signal"], json!("domain"));
        assert!(c(json!({"classifier": "signal"})).is_err());
        assert!(c(json!({"classifier": "signal", "signal": "Bad Name"})).is_err());
        assert!(c(json!({"classifier": "decision", "signal": "domain"})).is_err());
    }

    #[test]
    fn routing_is_validated() {
        let r = |v: Value| check_routing(v.as_object().unwrap());
        assert_eq!(
            Value::Object(r(json!({"scope_id": "x", "priority": 2})).unwrap()),
            json!({"enabled": false, "scope": "global", "priority": 2})
        );
        assert!(
            r(json!({"scope": "team"}))
                .unwrap_err()
                .contains("scope_id")
        );
        assert!(
            r(json!({"scope": "org"}))
                .unwrap_err()
                .contains("invalid scope")
        );
        assert!(r(json!({"priority": -1})).is_err());
        assert!(
            r(json!({"cel_expression": "complexity_tier == 'SIMPLE'"}))
                .unwrap_err()
                .contains("complexity_tier")
        );
        assert!(r(json!({"cel_expression": "model =="})).is_err());
    }

    #[test]
    fn default_routing_follows_the_last_global_router() {
        assert_eq!(default_routing(&[])["priority"], json!(0));
        let others = [
            json!({"routing": {"scope": "global", "priority": 3}}),
            json!({"routing": {"scope": "team", "scope_id": "t", "priority": 9}}),
        ];
        assert_eq!(default_routing(&others)["priority"], json!(4));
    }

    #[test]
    fn config_is_strict() {
        let f = |v: Value| check_fields(v.as_object().unwrap());
        assert!(f(json!({"decision": {"modell": "x"}})).is_err());
        assert!(f(json!({"nmae": "x"})).is_err());
        assert!(
            f(json!({"name": "x", "classifier": "decision", "suggestions": {"enabled": false}}))
                .is_ok()
        );
        assert!(f(json!({"suggestions": {"enabled": true}})).is_err());
        let c = |v: Value| config_of(v.as_object().unwrap());
        assert!(c(json!({"classifier": "llm"})).is_err());
        assert!(c(json!({"session": {"enabled": true}})).is_err());
        let d = c(json!({"classifier": " Decision "})).unwrap();
        assert_eq!(d["classifier"], json!("decision"));
        assert!(!d.contains_key("name"));
    }
}
