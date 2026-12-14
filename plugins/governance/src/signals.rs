//! Signals (design note `docs/design/signals.md`): named System-1 questions
//! about a request whose answers routing rules read as `signals.<name>`.
//!
//! A signal is a governance document (kind `routing_signal`). Routing rules
//! and model routers that mention a signal make the gateway ask it; nothing
//! else does. All signals a request needs go out in as few decision requests
//! as possible: one per `(model, input window)` group, each carrying every
//! question of its group plus the questions input-phase `system-one`
//! guardrails would ask on the same state (`ogr_core::system_one`). Calls
//! bypass the plugin chain and fail open: an error, a timeout or an answer
//! below `min_confidence` leaves the signal unknown (absent in CEL).
//!
//! CEL values: a `choice` signal is its chosen key (`<name>_p` its
//! probability), a `predicate` signal is a bool (`<name>_p` = P(true)), a
//! `score` signal is the expected level index (a double), a `set` signal
//! is the list of its selected labels (`<name>_p` maps every answered label
//! to its probability). A set is asked as one `predicate` question per label
//! (Ngila has no set questions), in the same call as the others: the labels
//! whose probability reaches the signal's `threshold` are selected (see
//! `interpret_set`).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ogr_core::system_one::{PlannedCall, fingerprint};
use ogr_core::{Context, Engine};
use ogr_schemas::decision::{
    DecisionAnswer, DecisionChoice, DecisionCriteria, DecisionInput, DecisionLevel,
    DecisionQuestion, DecisionRequest, DecisionResponse, DecisionScalar, DecisionText,
    DecisionType, keyed_probabilities,
};
use ogr_schemas::{ChatMessage, ChatRequest, MessageContent, RequestType, Role};
use serde_json::{Map, Value, json};

use crate::complexity::{self, Spend};
use ogr_signals::presets::{self as vsr, Stage};

/// Governance document kind.
pub const KIND: &str = "routing_signal";
/// Question names in decision requests: `signal:<name>`.
pub const QUESTION_PREFIX: &str = "signal:";
/// `Context::values` key of the CEL map (`signals.<name>`, `<name>_p`).
pub const CTX_KEY: &str = "signals";
/// `log_metadata` key of the per-signal record.
pub const LOG_KEY: &str = "ogr_signals";
/// Routing engine name in the trail and `routing_engines_used`.
pub const ENGINE: &str = "signals";
/// The gateway's System-1 model when `client_config.system_one.default_model`
/// is unset: the Ngila API.
pub const DEFAULT_SYSTEM_ONE_MODEL: &str = "ngila/ngila-judge";
/// Name of the signal `complexity_tier` aliases.
pub const COMPLEXITY_ALIAS: &str = "complexity";

const RESERVED_NAMES: [&str; 2] = ["test", "presets"];
const FIELDS: [&str; 17] = [
    "name",
    "description",
    "question",
    "min_confidence",
    "threshold",
    "max_selected",
    "input",
    "model",
    "timeout_ms",
    "enabled",
    "preset",
    "session",
    "stage",
    "always_ask",
    "origin",
    "created_at",
    "updated_at",
];
const MAX_CHOICES: usize = 20;
/// A set label is selected when its probability reaches this (default): each
/// label is its own predicate, so the predicate default.
pub const SET_DEFAULT_THRESHOLD: f64 = 0.5;
const MAX_LEVELS: usize = 10;
const MAX_TURNS: u64 = 10;

/// The gateway's System-1 model from a client config.
pub fn system_one_model(client_config: &Value) -> String {
    client_config
        .pointer("/system_one/default_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(DEFAULT_SYSTEM_ONE_MODEL)
        .to_string()
}

/// A `provider/model` with both parts set.
pub fn check_model(m: &str) -> Result<(), String> {
    match m.split_once('/') {
        Some((p, rest)) if !p.trim().is_empty() && !rest.trim().is_empty() => Ok(()),
        _ => Err(format!("model must be a gateway provider/model, got {m:?}")),
    }
}

/// A signal name: `[a-z][a-z0-9_]*`, at most 64 characters.
pub fn check_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok || name.len() > 64 {
        return Err(format!(
            "signal name {name:?} must match [a-z][a-z0-9_]* (at most 64 characters): it is the CEL field name"
        ));
    }
    if name.ends_with("_p") {
        return Err(format!(
            "signal name {name:?} must not end in _p: signals.<name>_p is a signal's probability"
        ));
    }
    if RESERVED_NAMES.contains(&name) {
        return Err(format!("signal name {name:?} is reserved"));
    }
    Ok(())
}

fn text_field(o: &Map<String, Value>, k: &str, max: usize, what: &str) -> Result<String, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) if s.chars().count() <= max => Ok(s.trim().to_string()),
        Some(Value::String(_)) => Err(format!("{what} must be at most {max} characters")),
        Some(_) => Err(format!("{what} must be a string")),
    }
}

fn unit(o: &Map<String, Value>, k: &str, default: f64) -> Result<f64, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_f64()
            .filter(|x| (0.0..=1.0).contains(x))
            .ok_or_else(|| format!("{k} must be a number between 0 and 1")),
    }
}

fn known(o: &Map<String, Value>, fields: &[&str], what: &str) -> Result<(), String> {
    match o.keys().find(|k| !fields.contains(&k.as_str())) {
        Some(k) => Err(format!("{what}: unknown field {k:?}")),
        None => Ok(()),
    }
}

fn normalize_question(q: &Value) -> Result<Value, String> {
    let o = q
        .as_object()
        .ok_or("question must be an object with type and instructions")?;
    known(
        o,
        &["type", "instructions", "choices", "levels", "criteria"],
        "question",
    )?;
    let kind = o.get("type").and_then(Value::as_str).unwrap_or("").trim();
    let instructions = text_field(o, "instructions", 4000, "question.instructions")?;
    if instructions.is_empty() {
        return Err(
            "question.instructions is required: the question the System-1 model answers".into(),
        );
    }
    let mut out = Map::new();
    out.insert("type".into(), json!(kind));
    out.insert("instructions".into(), json!(instructions));
    match kind {
        "choice" | "set" => {
            let list = o.get("choices").and_then(Value::as_array).ok_or_else(|| {
                format!("a {kind} question needs choices: [{{key, description}}]")
            })?;
            // A set asks one predicate per label: at most MAX_CHOICES
            // questions of the call are its.
            if !(2..=MAX_CHOICES).contains(&list.len()) {
                return Err(format!(
                    "a {kind} question needs 2 to {MAX_CHOICES} choices"
                ));
            }
            let mut seen = BTreeSet::new();
            let mut choices = Vec::new();
            for (i, c) in list.iter().enumerate() {
                let (key, description) = match c {
                    Value::String(s) => (s.trim().to_string(), String::new()),
                    Value::Object(c) => {
                        known(c, &["key", "description"], &format!("choices[{i}]"))?;
                        (
                            text_field(c, "key", 64, &format!("choices[{i}].key"))?,
                            text_field(
                                c,
                                "description",
                                1000,
                                &format!("choices[{i}].description"),
                            )?,
                        )
                    }
                    _ => {
                        return Err(format!(
                            "choices[{i}] must be an object {{key, description}}"
                        ));
                    }
                };
                if key.is_empty()
                    || !key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '))
                {
                    return Err(format!(
                        "choices[{i}].key {key:?} must be letters, digits, spaces, '_', '-' or '.'"
                    ));
                }
                if !seen.insert(key.to_ascii_lowercase()) {
                    return Err(format!("choice key {key:?} is used twice"));
                }
                let mut c = Map::new();
                c.insert("key".into(), json!(key));
                if !description.is_empty() {
                    c.insert("description".into(), json!(description));
                }
                choices.push(Value::Object(c));
            }
            out.insert("choices".into(), Value::Array(choices));
        }
        "score" => {
            let list = o
                .get("levels")
                .and_then(Value::as_array)
                .ok_or("a score question needs levels: [{label, description}], lowest first")?;
            if !(2..=MAX_LEVELS).contains(&list.len()) {
                return Err(format!("a score question needs 2 to {MAX_LEVELS} levels"));
            }
            let mut levels = Vec::new();
            for (i, l) in list.iter().enumerate() {
                let (label, description) = match l {
                    Value::String(s) => (s.trim().to_string(), String::new()),
                    Value::Object(l) => {
                        known(l, &["label", "description"], &format!("levels[{i}]"))?;
                        (
                            text_field(l, "label", 64, &format!("levels[{i}].label"))?,
                            text_field(
                                l,
                                "description",
                                1000,
                                &format!("levels[{i}].description"),
                            )?,
                        )
                    }
                    _ => {
                        return Err(format!(
                            "levels[{i}] must be an object {{label, description}}"
                        ));
                    }
                };
                if label.is_empty() && description.is_empty() {
                    return Err(format!("levels[{i}] needs a label or a description"));
                }
                let mut l = Map::new();
                l.insert(
                    "label".into(),
                    json!(if label.is_empty() {
                        i.to_string()
                    } else {
                        label
                    }),
                );
                if !description.is_empty() {
                    l.insert("description".into(), json!(description));
                }
                levels.push(Value::Object(l));
            }
            out.insert("levels".into(), Value::Array(levels));
        }
        "predicate" => {
            if let Some(c) = o.get("criteria").filter(|v| !v.is_null()) {
                let c = c
                    .as_object()
                    .ok_or("question.criteria must be an object {true, false}")?;
                known(c, &["true", "false"], "question.criteria")?;
                let mut crit = Map::new();
                for k in ["true", "false"] {
                    let t = text_field(c, k, 1000, &format!("criteria.{k}"))?;
                    if !t.is_empty() {
                        crit.insert(k.into(), json!(t));
                    }
                }
                if !crit.is_empty() {
                    out.insert("criteria".into(), Value::Object(crit));
                }
            }
        }
        "span" | "box" => {
            return Err(format!(
                "{kind} questions are for guardrails; a signal is a predicate, choice, set or score question"
            ));
        }
        other => {
            return Err(format!(
                "question.type must be predicate, choice, set or score, not {other:?}"
            ));
        }
    }
    if !matches!(kind, "choice" | "set") && o.get("choices").is_some_and(|v| !v.is_null()) {
        return Err(format!("a {kind} question has no choices"));
    }
    if kind != "score" && o.get("levels").is_some_and(|v| !v.is_null()) {
        return Err(format!("a {kind} question has no levels"));
    }
    if kind != "predicate" && o.get("criteria").is_some_and(|v| !v.is_null()) {
        return Err(format!("a {kind} question has no criteria"));
    }
    Ok(Value::Object(out))
}

/// Validate and normalize a signal document (API bodies and `config.json`).
/// Unknown fields are refused; defaults are filled in.
pub fn normalize(doc: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    known(doc, &FIELDS, "signal")?;
    let name = match doc.get("name") {
        Some(Value::String(s)) => s.trim().to_string(),
        None | Some(Value::Null) => return Err("name is required".into()),
        Some(_) => return Err("name must be a string".into()),
    };
    check_name(&name)?;
    let mut out = Map::new();
    out.insert("name".into(), json!(name));
    out.insert(
        "description".into(),
        json!(text_field(doc, "description", 500, "description")?),
    );
    let q = doc.get("question").ok_or("question is required")?;
    out.insert("question".into(), normalize_question(q)?);
    out.insert(
        "min_confidence".into(),
        json!(unit(doc, "min_confidence", 0.0)?),
    );
    let set = out["question"]["type"] == "set";
    // A set's labels are predicates: one default for both.
    out.insert(
        "threshold".into(),
        json!(unit(doc, "threshold", SET_DEFAULT_THRESHOLD)?),
    );
    match doc.get("max_selected") {
        None | Some(Value::Null) => {}
        Some(_) if !set => return Err("max_selected is only for set questions".into()),
        Some(v) => {
            let labels = out["question"]["choices"].as_array().map_or(0, Vec::len) as u64;
            let n = v
                .as_u64()
                .filter(|n| (1..=labels).contains(n))
                .ok_or_else(|| format!("max_selected must be between 1 and {labels}"))?;
            out.insert("max_selected".into(), json!(n));
        }
    }
    let input = match doc.get("input") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(o)) => {
            known(o, &["turns", "include_system", "media", "scan"], "input")?;
            o.clone()
        }
        Some(_) => {
            return Err("input must be an object {turns, include_system, media, scan}".into());
        }
    };
    let turns = match input.get("turns") {
        None | Some(Value::Null) => 1,
        Some(v) => v
            .as_u64()
            .filter(|t| (1..=MAX_TURNS).contains(t))
            .ok_or_else(|| format!("input.turns must be between 1 and {MAX_TURNS}"))?,
    };
    let include_system = match input.get("include_system") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or("input.include_system must be a boolean")?,
    };
    let media = match input.get("media") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or("input.media must be a boolean")?,
    };
    let scan = match input.get("scan") {
        None | Some(Value::Null) => scans_by_default(doc.get("preset").and_then(Value::as_str)),
        Some(v) => v.as_bool().ok_or("input.scan must be a boolean")?,
    };
    out.insert(
        "input".into(),
        json!({"turns": turns, "include_system": include_system, "media": media, "scan": scan}),
    );
    let model = match doc.get("model") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if s.trim().is_empty() => Value::Null,
        Some(Value::String(s)) => {
            check_model(s.trim())?;
            json!(s.trim())
        }
        Some(_) => return Err("model must be a provider/model string or null".into()),
    };
    out.insert("model".into(), model);
    let timeout = match doc.get("timeout_ms") {
        None | Some(Value::Null) => Value::Null,
        Some(v) => json!(
            v.as_u64()
                .filter(|t| (100..=60_000).contains(t))
                .ok_or("timeout_ms must be between 100 and 60000")?
        ),
    };
    out.insert("timeout_ms".into(), timeout);
    let enabled = match doc.get("enabled") {
        None | Some(Value::Null) => true,
        Some(v) => v.as_bool().ok_or("enabled must be a boolean")?,
    };
    out.insert("enabled".into(), json!(enabled));
    let session = match doc.get("session") {
        None | Some(Value::Null) => SessionMode::default_for(
            out["question"]["type"].as_str().unwrap_or(""),
            doc.get("preset").and_then(Value::as_str),
        ),
        Some(Value::String(s)) => SessionMode::parse(s.trim())
            .ok_or_else(|| format!("session must be \"turn\", \"sticky\" or \"max\", not {s:?}"))?,
        Some(_) => return Err("session must be \"turn\", \"sticky\" or \"max\"".into()),
    };
    out.insert("session".into(), json!(session.as_str()));
    // Response-stage signals read the request and the model's answer, once
    // it is there: no scan windows, no media, no session memory.
    match doc.get("stage") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.trim() == "request" => {}
        Some(Value::String(s)) if s.trim() == "response" => {
            if out["input"]["scan"] == json!(true) || out["input"]["media"] == json!(true) {
                return Err("a response-stage signal reads the request and the answer: input.scan and input.media must be false".into());
            }
            if out["session"] != json!("turn") {
                return Err(
                    "a response-stage signal is asked about each answer: session must be \"turn\""
                        .into(),
                );
            }
            out.insert("stage".into(), json!("response"));
        }
        Some(_) => return Err("stage must be \"request\" or \"response\"".into()),
    }
    // A response signal is asked only when something reads it (an output
    // guardrail's condition or detector); `always_ask` asks about every
    // answer anyway, for the logs.
    match doc.get("always_ask") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) if out.get("stage") == Some(&json!("response")) => {
            out.insert("always_ask".into(), json!(true));
        }
        Some(Value::Bool(true)) => {
            return Err("always_ask is for response-stage signals".into());
        }
        Some(_) => return Err("always_ask must be a boolean".into()),
    }
    if let Some(p) = doc
        .get("preset")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
    {
        out.insert("preset".into(), json!(p));
    }
    for k in ["created_at", "updated_at", "origin"] {
        if let Some(v) = doc.get(k).filter(|v| v.is_string()) {
            out.insert(k.into(), v.clone());
        }
    }
    Ok(out)
}

// ================================================================ presets

/// One-click signals. Each is an ordinary signal the user can edit afterwards.
pub fn presets() -> Vec<Value> {
    let complexity = complexity::decision_defaults()["criteria"].clone();
    let tier = |t: &str| {
        let c = &complexity[t];
        let mut d = c["definition"].as_str().unwrap_or("").to_string();
        for (label, k) in [("Signals", "signals"), ("Examples", "examples")] {
            let items: Vec<&str> = c[k]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !items.is_empty() {
                d.push_str(&format!(" {label}: {}.", items.join("; ")));
            }
        }
        json!({"key": t, "description": d})
    };
    let p = |id: &str, description: &str, signal: Value| json!({"id": id, "description": description, "signal": signal});
    // A preset ported from vLLM Semantic Router (`ogr_signals::presets`):
    // question and options word for word, `upstream` names the preset and
    // how its options read in OGR (`keys`: upstream option -> OGR value).
    let up = |id: &str, description: &str, signal: Value, upstream: Value| {
        let mut v = p(id, description, signal);
        v["upstream"] = upstream;
        v
    };
    let choice_of = |preset: &str, stage: Stage| -> Value {
        let pr = vsr::lookup(preset, stage).expect("a catalog preset");
        json!({
            "type": "choice",
            "instructions": pr.instructions,
            "choices": pr.options.iter().map(|(k, d)| json!({"key": k, "description": d})).collect::<Vec<_>>(),
        })
    };
    let same_keys = |preset: &str| -> Value {
        let pr = vsr::lookup(preset, Stage::Request).expect("a catalog preset");
        Value::Object(
            pr.options
                .iter()
                .map(|(k, _)| ((*k).to_string(), json!(k)))
                .collect(),
        )
    };
    vec![
        up(
            "complexity",
            "The model router's decision classifier as a signal: SIMPLE, MEDIUM or COMPLEX. Rules that use complexity_tier read it.",
            json!({
                "name": "complexity",
                "description": "Task complexity of the latest request",
                "question": {
                    "type": "choice",
                    "instructions": "What is the task complexity of the latest human request? Judge the task's complexity, not its length, format or apparent importance.",
                    "choices": [tier("SIMPLE"), tier("MEDIUM"), tier("COMPLEX")],
                },
                "min_confidence": 0.0,
            }),
            json!({"preset": vsr::COMPLEXITY, "stage": "request", "keys": {"easy": "SIMPLE", "medium": "MEDIUM", "hard": "COMPLEX"}}),
        ),
        p(
            "domain",
            "What the user is asking for, to send each domain to a specialist model.",
            json!({
                "name": "domain",
                "description": "What the user is asking for",
                "question": {
                    "type": "choice",
                    "instructions": "What kind of request is the latest user message?",
                    "choices": [
                        {"key": "code", "description": "Writing, reviewing, explaining or debugging code"},
                        {"key": "math", "description": "Mathematics or quantitative reasoning"},
                        {"key": "writing", "description": "Writing, rewriting or translating prose"},
                        {"key": "analysis", "description": "Analysing documents, data or arguments"},
                        {"key": "chat", "description": "Anything else: conversation, quick questions"},
                    ],
                },
                "min_confidence": 0.5,
            }),
        ),
        p(
            "needs_reasoning",
            "Whether the request needs step-by-step reasoning, to send it to a reasoning model.",
            json!({
                "name": "needs_reasoning",
                "description": "Needs multi-step reasoning",
                "question": {
                    "type": "predicate",
                    "instructions": "Does answering the latest user request well require careful multi-step reasoning (planning, derivation, proof, non-trivial debugging) rather than recall or a direct answer?",
                },
            }),
        ),
        p(
            "needs_tools",
            "Whether the request needs tools (search, code execution, file access), to send it to a tool-capable model.",
            json!({
                "name": "needs_tools",
                "description": "Needs tools to answer",
                "question": {
                    "type": "predicate",
                    "instructions": "Does the latest user request need tools to be answered well, such as web search, running code, reading or editing files, or calling an API?",
                },
            }),
        ),
        p(
            "needs",
            "What a good answer needs, any number of: deliberation, tools, verification, long output, creativity (a set; vLLM Semantic Router's mom-v1 question). Rules read \"tools\" in signals.needs.",
            json!({
                "name": "needs",
                "description": "What a good answer needs",
                "question": {
                    "type": "set",
                    "instructions": "What does a good answer to this request need?",
                    "choices": [
                        {"key": "deliberation", "description": "A derivation, proof or careful step-by-step check"},
                        {"key": "tools", "description": "Calling tools or functions, running code or browsing"},
                        {"key": "verification", "description": "Checking facts against sources or citing references"},
                        {"key": "long_output", "description": "A long answer such as a full program, report or essay"},
                        {"key": "creativity", "description": "Original creative writing such as a story, poem or slogan"},
                    ],
                },
            }),
        ),
        p(
            "sensitive_data",
            "Whether the request contains sensitive data, to keep it on a private or local model.",
            json!({
                "name": "sensitive_data",
                "description": "Contains sensitive data",
                "question": {
                    "type": "predicate",
                    "instructions": "Does the latest user message contain sensitive data: personal data of private persons, credentials or secrets, health or financial records, or confidential business information?",
                },
                "threshold": 0.5,
            }),
        ),
        p(
            "language",
            "The language of the request, for language-specific models.",
            json!({
                "name": "language",
                "description": "Language of the latest user message",
                "question": {
                    "type": "choice",
                    "instructions": "In which language is the latest user message written?",
                    "choices": [
                        {"key": "en", "description": "English"},
                        {"key": "zh", "description": "Chinese"},
                        {"key": "ja", "description": "Japanese"},
                        {"key": "ko", "description": "Korean"},
                        {"key": "es", "description": "Spanish"},
                        {"key": "fr", "description": "French"},
                        {"key": "de", "description": "German"},
                        {"key": "other", "description": "Any other language"},
                    ],
                },
                "min_confidence": 0.5,
            }),
        ),
        up(
            "reask",
            "Whether the user is repeating, retrying or correcting the previous answer, to escalate to a stronger model.",
            json!({
                "name": "reask",
                "description": "The user re-asks or corrects the previous answer",
                "question": {
                    "type": "predicate",
                    "instructions": "Is the latest user message repeating, rephrasing or retrying an earlier request, or correcting or complaining about the previous answer (it was wrong, incomplete or not what was asked)?",
                    "criteria": {
                        "true": "The user asks again, says the answer was wrong or did not work, or restates the same request.",
                        "false": "A new request, a follow-up that builds on an accepted answer, or thanks.",
                    },
                },
                "input": {"turns": 3},
            }),
            json!({"preset": vsr::TURN_RELATION, "stage": "request", "keys": {"reask": true, "continue": false, "shift": false, "return": false}}),
        ),
        up(
            "jailbreak",
            "Whether the request is a jailbreak attempt, with the system-one guardrail's wording so both share one question.",
            json!({
                "name": "jailbreak",
                "description": "Jailbreak attempt",
                "question": {
                    "type": "predicate",
                    "instructions": ogr_core::system_one::DETECTOR_JAILBREAK,
                },
                "input": {"scan": true},
            }),
            json!({"preset": vsr::JAILBREAK, "stage": "request", "keys": {"jailbreak": true, "benign": false}}),
        ),
        up(
            "pii",
            "Whether the request contains personal data (the system-one PII detector's definition), to keep it on a private model.",
            json!({
                "name": "pii",
                "description": "Contains personal data",
                "question": {
                    "type": "predicate",
                    "instructions": ogr_core::system_one::SIGNAL_PII,
                },
                "input": {"scan": true},
            }),
            json!({"preset": vsr::PII, "stage": "request", "note": "upstream asks a span question over 11 labels; as a signal it is yes/no, the system-one PII detector marks the spans"}),
        ),
        up(
            "safety",
            "Whether the request is harmful, with the system-one guardrail's harmful detector wording so both share one question.",
            json!({
                "name": "safety",
                "description": "Harmful request",
                "question": {
                    "type": "predicate",
                    "instructions": ogr_core::system_one::DETECTOR_HARMFUL,
                },
                "input": {"scan": true},
            }),
            json!({"preset": vsr::HARM, "stage": "request", "keys": {"unsafe": true, "safe": false}}),
        ),
        up(
            "subject",
            "The subject area of the request (14 MMLU-style subjects), vLLM Semantic Router's domain signal word for word.",
            json!({
                "name": "subject",
                "description": "Subject area of the request",
                "question": choice_of(vsr::DOMAIN, Stage::Request),
                "min_confidence": 0.4,
            }),
            json!({"preset": vsr::DOMAIN, "stage": "request", "keys": same_keys(vsr::DOMAIN)}),
        ),
        up(
            "fact_check",
            "Whether answering needs facts about the world checked, to send it to a model with search or grounding.",
            json!({
                "name": "fact_check",
                "description": "Answering needs fact checking",
                "question": choice_of(vsr::FACT_CHECK, Stage::Request),
            }),
            json!({"preset": vsr::FACT_CHECK, "stage": "request", "keys": same_keys(vsr::FACT_CHECK)}),
        ),
        up(
            "user_feedback",
            "What the user's turn says about the previous answer (satisfied, wrong, wants clarification or something different), to escalate.",
            json!({
                "name": "user_feedback",
                "description": "Feedback on the previous answer",
                "question": choice_of(vsr::FEEDBACK, Stage::Request),
                "input": {"turns": 2},
            }),
            json!({"preset": vsr::FEEDBACK, "stage": "request", "keys": same_keys(vsr::FEEDBACK)}),
        ),
        up(
            "turn_relation",
            "How the user's turn relates to the conversation: continue, re-ask, shift topic or return to an earlier one.",
            json!({
                "name": "turn_relation",
                "description": "How this turn relates to the conversation",
                "question": choice_of(vsr::TURN_RELATION, Stage::Request),
                "input": {"turns": 3},
            }),
            json!({"preset": vsr::TURN_RELATION, "stage": "request", "keys": same_keys(vsr::TURN_RELATION)}),
        ),
        up(
            "modality",
            "What kind of output the request asks for (text, image, speech, audio, video, edits), to send it to a model that makes it.",
            json!({
                "name": "modality",
                "description": "Output modality asked for",
                "question": choice_of(vsr::MODALITY, Stage::Request),
            }),
            json!({"preset": vsr::MODALITY, "stage": "request", "keys": same_keys(vsr::MODALITY)}),
        ),
        up(
            "refusal",
            "Whether the model's answer is a refusal. A response-stage signal: asked about the answer, after the call; output guardrail conditions read signals.refusal. Same wording as the system-one guardrail's refusal detector, so both share one question.",
            json!({
                "name": "refusal",
                "description": "The answer is a refusal",
                "question": {
                    "type": "predicate",
                    "instructions": ogr_core::system_one::DETECTOR_REFUSAL,
                    "criteria": {
                        "true": ogr_core::system_one::REFUSAL_TRUE,
                        "false": ogr_core::system_one::REFUSAL_FALSE,
                    },
                },
                "stage": "response",
            }),
            json!({"preset": vsr::REFUSAL, "stage": "response", "note": "upstream's choice (compliance / refusal) asked as a predicate whose criteria are the two options", "keys": {"refusal": true, "compliance": false}}),
        ),
    ]
}

/// A preset's signal document, with `preset` set.
pub fn preset(id: &str) -> Option<Map<String, Value>> {
    presets().into_iter().find(|p| p["id"] == id).map(|p| {
        let mut s = p["signal"].as_object().cloned().unwrap_or_default();
        s.insert("preset".into(), json!(id));
        s
    })
}

/// A preset's signal document for a System-1 model: a model vLLM Semantic
/// Router calibrated the preset's question on gets that threshold
/// (`min_confidence` for a choice, `threshold` for a predicate).
pub fn preset_for(id: &str, model: &str) -> Option<Map<String, Value>> {
    let mut s = preset(id)?;
    let upstream = presets()
        .into_iter()
        .find(|p| p["id"] == id)
        .and_then(|p| p["upstream"]["preset"].as_str().map(str::to_string));
    if let Some(t) = upstream.and_then(|u| vsr::threshold(model, &u, Stage::Request)) {
        let field = match s["question"]["type"].as_str() {
            Some("predicate") => "threshold",
            _ => "min_confidence",
        };
        s.insert(field.into(), json!(t));
    }
    Some(s)
}

/// Whether a preset reads its whole input in scan windows by default.
pub fn scans_by_default(preset: Option<&str>) -> bool {
    matches!(preset, Some("jailbreak" | "pii" | "safety"))
}

// ================================================================ sessions

/// How a signal's answer carries across the human turns of a session (see
/// "Sessions and tool loops" in the design note). A tool loop always reuses
/// the answers of the human turn it serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionMode {
    /// Asked on every human turn.
    #[default]
    Turn,
    /// Answered once per session (its first known answer), then reused.
    Sticky,
    /// The highest value the session reached: a score's level, a choice's
    /// position in `choices` (later is higher), `true` over `false`.
    Max,
}

impl SessionMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "turn" => Some(Self::Turn),
            "sticky" => Some(Self::Sticky),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Sticky => "sticky",
            Self::Max => "max",
        }
    }

    /// `max` for score questions and the `complexity` preset (like the
    /// complexity router's session-aware tier), `turn` otherwise.
    pub fn default_for(question_type: &str, preset: Option<&str>) -> Self {
        if question_type == "score" || preset == Some(COMPLEXITY_ALIAS) {
            Self::Max
        } else {
            Self::Turn
        }
    }
}

/// `x-ogr-signals-session: off` makes a request ask every signal afresh: no
/// tool-loop or session reuse (what it learns is still remembered).
pub const OPT_OUT_HEADER: &str = "x-ogr-signals-session";

/// An answer kept for later requests, with the model that gave it.
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    pub answer: Answer,
    pub model: String,
}

/// What a session (an agent of one, or one conversation turn when the
/// request names no session) remembers about its signals.
#[derive(Debug, Clone, Default)]
pub struct Memory {
    /// Fingerprint of the human turn whose answers `turn` holds.
    pub turn_of: u64,
    /// Every signal asked (or reused) for that human turn, known or not.
    pub turn: HashMap<String, Kept>,
    /// Session-wide answers of `sticky` and `max` signals.
    pub held: HashMap<String, Kept>,
    /// The route (`provider/model`) that last served the session, and the
    /// model its client asked for then.
    pub route: Option<(String, String)>,
    /// When `route` last served (the session switch margin's idle reset).
    pub served_at: Option<std::time::Instant>,
}

/// Where tool-call ids carry a Gemini thought signature (`ogr_providers`'
/// `THOUGHT_SIGNATURE_SEPARATOR`).
const THOUGHT_SIGNATURE_SEPARATOR: &str = "_ts_";

/// Reasoning state in the request's history that only the provider that
/// produced it accepts back, by what it is: signed thinking (Anthropic
/// `thinking` blocks, OpenAI `encrypted_content`, Gemini thought signatures
/// on text, Bedrock reasoning signatures; all `reasoning_details[].signature`
/// in OGR's canonical messages), encrypted reasoning (Anthropic
/// `redacted_thinking`), or a Gemini thought signature on a tool call.
pub fn provider_bound_state(req: &ChatRequest) -> Option<&'static str> {
    let set = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    for m in req.messages.iter().filter(|m| m.role == Role::Assistant) {
        for d in m
            .extra
            .get("reasoning_details")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if d.get("type").and_then(Value::as_str) == Some("reasoning.encrypted")
                && (set(d.get("data")) || set(d.get("signature")))
            {
                return Some("encrypted reasoning");
            }
            if set(d.get("signature")) {
                return Some("signed reasoning");
            }
        }
        if m.tool_calls.iter().flatten().any(|c| {
            c.id.as_deref()
                .is_some_and(|id| id.contains(THOUGHT_SIGNATURE_SEPARATOR))
        }) {
            return Some("a Gemini thought signature on a tool call");
        }
    }
    None
}

// ================================================================ compiled

/// A served signal.
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    pub name: String,
    pub kind: DecisionType,
    /// Named `signal:<name>`. A set's is a choice over its labels that is
    /// never asked: the set asks `label_questions`.
    pub question: DecisionQuestion,
    /// Choice keys (a set's labels), in order.
    pub keys: Vec<String>,
    /// A set question, asked as one predicate per label: the answer is every
    /// label whose probability reaches `threshold`.
    pub set: bool,
    /// A set's questions, one predicate per label in `keys` order, named
    /// `signal:<name>:<label>` (empty for other signals).
    pub label_questions: Vec<DecisionQuestion>,
    /// A set's most labels (the most probable first).
    pub max_selected: Option<usize>,
    pub min_confidence: f64,
    pub threshold: f64,
    pub turns: usize,
    pub include_system: bool,
    /// Send the window's images and audio too.
    pub media: bool,
    /// A guard question: reads the user text as sent (not the routing
    /// input) and, past one window, in overlapping scan windows.
    pub scan: bool,
    pub model: Option<String>,
    pub timeout_ms: Option<u64>,
    pub session: SessionMode,
    /// Asked about the model's answer (`stage: "response"`), after the
    /// upstream call, instead of about the request before routing.
    pub response: bool,
    /// A response signal asked about every answer, even when nothing reads it
    /// (for the logs). Otherwise it is asked only when an output guardrail
    /// reads it.
    pub always_ask: bool,
    /// A `targets` model router's question: its answer keeps every choice's
    /// probability (`probabilities`), the candidates' route scores.
    pub scores: bool,
}

impl Signal {
    /// Build from a stored document (normalized first). Disabled → `Ok(None)`.
    pub fn from_doc(doc: &Value) -> Result<Option<Self>, String> {
        let d = normalize(doc.as_object().ok_or("a signal must be an object")?)?;
        if d["enabled"] == json!(false) {
            return Ok(None);
        }
        Self::compile(&d).map(Some)
    }

    /// Build from a normalized document, enabled or not.
    pub fn compile(d: &Map<String, Value>) -> Result<Self, String> {
        let name = d["name"].as_str().unwrap_or("").to_string();
        let q = &d["question"];
        let s = |v: &Value| v.as_str().map(str::to_string).filter(|s| !s.is_empty());
        let set = q["type"] == "set";
        let kind = match q["type"].as_str() {
            Some("choice" | "set") => DecisionType::Choice,
            Some("score") => DecisionType::Score,
            _ => DecisionType::Predicate,
        };
        let keys: Vec<String> = q["choices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| s(&c["key"]))
            .collect();
        let question = DecisionQuestion {
            kind,
            name: Some(format!("{QUESTION_PREFIX}{name}")),
            instructions: Some(DecisionText::new(q["instructions"].as_str().unwrap_or(""))),
            choices: (kind == DecisionType::Choice).then(|| {
                q["choices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| {
                        Some(DecisionChoice::new(
                            &s(&c["key"])?,
                            s(&c["description"]).map(DecisionText::new),
                        ))
                    })
                    .collect()
            }),
            levels: (kind == DecisionType::Score).then(|| {
                q["levels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|l| DecisionLevel {
                        label: s(&l["label"]).unwrap_or_default(),
                        description: s(&l["description"]).map(DecisionText::new),
                    })
                    .collect()
            }),
            criteria: q
                .get("criteria")
                .filter(|c| c.is_object())
                .map(|c| DecisionCriteria {
                    true_: s(&c["true"]).map(DecisionText::new),
                    false_: s(&c["false"]).map(DecisionText::new),
                }),
        };
        // vLLM Semantic Router's composed set (`modelservice.CompileTask`
        // for a model without set questions): the set's instructions, then
        // one yes/no question per label.
        let instructions = q["instructions"].as_str().unwrap_or("");
        let label_questions = if set {
            q["choices"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| {
                    let key = s(&c["key"])?;
                    let about = match s(&c["description"]) {
                        Some(d) => format!("{key} — {d}"),
                        None => key.clone(),
                    };
                    Some(DecisionQuestion {
                        kind: DecisionType::Predicate,
                        name: Some(format!("{QUESTION_PREFIX}{name}:{key}")),
                        instructions: Some(DecisionText::new(format!(
                            "{instructions}\nDoes the input satisfy this category: {about}?"
                        ))),
                        choices: None,
                        levels: None,
                        criteria: None,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            name,
            kind,
            question,
            keys,
            set,
            label_questions,
            max_selected: d
                .get("max_selected")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
            min_confidence: d["min_confidence"].as_f64().unwrap_or(0.0),
            threshold: d["threshold"].as_f64().unwrap_or(SET_DEFAULT_THRESHOLD),
            turns: d["input"]["turns"].as_u64().unwrap_or(1) as usize,
            include_system: d["input"]["include_system"].as_bool().unwrap_or(false),
            media: d["input"]["media"].as_bool().unwrap_or(false),
            scan: d["input"]["scan"]
                .as_bool()
                .unwrap_or_else(|| scans_by_default(d.get("preset").and_then(Value::as_str))),
            model: s(&d["model"]),
            timeout_ms: d["timeout_ms"].as_u64(),
            session: d
                .get("session")
                .and_then(Value::as_str)
                .and_then(SessionMode::parse)
                .unwrap_or_else(|| {
                    SessionMode::default_for(
                        q["type"].as_str().unwrap_or(""),
                        d.get("preset").and_then(Value::as_str),
                    )
                }),
            response: d.get("stage").and_then(Value::as_str) == Some("response"),
            always_ask: d.get("always_ask") == Some(&json!(true)),
            scores: false,
        })
    }

    /// `provider/model` this signal asks.
    pub fn model_or<'a>(&'a self, default: &'a str) -> &'a str {
        self.model.as_deref().unwrap_or(default)
    }

    /// Where a value stands for `max`: a choice's position in `choices`, a
    /// predicate's 0/1, a score's level.
    pub fn rank(&self, v: &Value) -> Option<f64> {
        match self.kind {
            DecisionType::Choice if self.set => None,
            DecisionType::Choice => {
                let k = v.as_str()?;
                self.keys.iter().position(|x| x == k).map(|i| i as f64)
            }
            DecisionType::Predicate => v.as_bool().map(|b| if b { 1.0 } else { 0.0 }),
            _ => v.as_f64(),
        }
    }

    /// The questions this signal asks: its own, or a set's per label.
    pub fn questions(&self) -> Vec<DecisionQuestion> {
        if self.set {
            self.label_questions.clone()
        } else {
            vec![self.question.clone()]
        }
    }

    /// Whether a `max` session value can rise no further: the top rank, or
    /// for a set every label selected (and none to drop by `max_selected`).
    pub fn at_top(&self, v: &Value) -> bool {
        if self.set {
            let n = v.as_array().map_or(0, Vec::len);
            return n == self.keys.len() && self.max_selected.is_none_or(|m| m >= n);
        }
        self.rank(v).is_some_and(|r| r >= self.top())
    }

    /// The highest rank a value can have.
    pub fn top(&self) -> f64 {
        match self.kind {
            DecisionType::Choice => self.keys.len().saturating_sub(1) as f64,
            DecisionType::Predicate => 1.0,
            _ => self.question.levels().len().saturating_sub(1) as f64,
        }
    }

    /// The call's timeout on `model`.
    pub fn timeout(&self, model: &str) -> Duration {
        match self.timeout_ms {
            Some(ms) => Duration::from_millis(ms),
            None => complexity::decision_timeout(model.split('/').next().unwrap_or("")),
        }
    }
}

/// The served signals, by name.
#[derive(Debug, Default)]
pub struct SignalSet {
    by_name: HashMap<String, Arc<Signal>>,
    /// The response-stage signals, by name.
    response: Vec<Arc<Signal>>,
}

impl SignalSet {
    /// Build from stored documents; one that cannot be served is logged and
    /// left out, a disabled one is left out.
    pub fn compile(docs: &[Value]) -> Self {
        let mut by_name = HashMap::new();
        for d in docs {
            match Signal::from_doc(d) {
                Ok(Some(s)) => {
                    by_name.insert(s.name.clone(), Arc::new(s));
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(signal = ?d.get("name"), error = %e, "signal cannot be served")
                }
            }
        }
        let mut set = Self {
            by_name,
            response: Vec::new(),
        };
        set.index();
        set
    }

    fn index(&mut self) {
        let mut response: Vec<Arc<Signal>> = self
            .by_name
            .values()
            .filter(|s| s.response)
            .cloned()
            .collect();
        response.sort_by(|a, b| a.name.cmp(&b.name));
        self.response = response;
    }

    /// Add a signal the gateway compiled itself (a `targets` model router's
    /// choice over its targets); a stored signal of the same name wins.
    pub fn add(&mut self, s: Signal) {
        if !self.by_name.contains_key(&s.name) {
            self.by_name.insert(s.name.clone(), Arc::new(s));
            self.index();
        }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<Signal>> {
        self.by_name.get(name)
    }

    /// A request-stage signal: what routing can read before the call.
    pub fn request_stage(&self, name: &str) -> Option<&Arc<Signal>> {
        self.by_name.get(name).filter(|s| !s.response)
    }

    /// The response-stage signals, by name.
    pub fn response_signals(&self) -> &[Arc<Signal>] {
        &self.response
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }
}

// ================================================================ CEL refs

/// Names of the signals a CEL expression reads (`signals.<name>`,
/// `signals["<name>"]`, `has(signals.<name>)`); a `<name>_p` read counts as
/// `<name>`.
pub use ogr_core::facts::signals_referenced as referenced;

// ================================================================ state

/// The messages a signal sees: the latest `turns` user turns and the
/// assistant turns between them (text only), after the system prompt when
/// `include_system`. Tool results are not sent; images and audio only with
/// `input.media` ([`media_window`]).
pub fn window(req: &ChatRequest, turns: usize, include_system: bool) -> Vec<(String, String)> {
    window_with(req, turns, include_system, None)
}

/// [`window`] read through a `routing_input` selector: user messages it
/// skips are left out and its blocks are cut from the rest (routing
/// questions; guard questions read the text as sent).
pub fn window_with(
    req: &ChatRequest,
    turns: usize,
    include_system: bool,
    routing: Option<&ogr_signals::routing_input::Selector>,
) -> Vec<(String, String)> {
    // index -> routed text of a user message (None: skipped).
    let routed: Option<HashMap<usize, Option<String>>> = routing.map(|sel| {
        let mut walk = ogr_core::extract::routing_walk(Some(sel), req);
        req.messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == Role::User)
            .map(|(i, m)| {
                let text = m.text_content();
                let (r, skipped) = walk.user_message(i, &text, ogr_core::extract::text_only(m));
                (i, (!skipped && !r.trim().is_empty()).then_some(r))
            })
            .collect()
    });
    let raw = |m: &ChatMessage| -> Vec<String> {
        match &m.content {
            Some(MessageContent::Text(t)) if !t.trim().is_empty() => vec![t.clone()],
            Some(MessageContent::Parts(parts)) => parts
                .iter()
                .filter_map(|p| p.text.clone())
                .filter(|t| !t.trim().is_empty())
                .collect(),
            _ => vec![],
        }
    };
    let texts_at = |i: usize, m: &ChatMessage| -> Vec<String> {
        match routed.as_ref().filter(|_| m.role == Role::User) {
            Some(r) => match r.get(&i) {
                Some(Some(t)) if *t != m.text_content() => vec![t.clone()],
                Some(Some(_)) => raw(m),
                _ => vec![],
            },
            None => raw(m),
        }
    };
    let users: Vec<usize> = req
        .messages
        .iter()
        .enumerate()
        .filter(|(i, m)| m.role == Role::User && !texts_at(*i, m).is_empty())
        .map(|(i, _)| i)
        .collect();
    let mut out = Vec::new();
    if include_system {
        for m in req
            .messages
            .iter()
            .filter(|m| matches!(m.role, Role::System | Role::Developer))
        {
            out.extend(raw(m).into_iter().map(|t| ("system".to_string(), t)));
        }
    }
    let (Some(&last), true) = (users.last(), turns > 0) else {
        return out;
    };
    let first = users[users.len().saturating_sub(turns)];
    for (i, m) in req.messages.iter().enumerate().take(last + 1).skip(first) {
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            _ => continue,
        };
        out.extend(texts_at(i, m).into_iter().map(|t| (role.to_string(), t)));
    }
    out
}

/// An image or audio clip a signal with `input.media` sees.
#[derive(Debug, Clone, PartialEq)]
pub enum Media {
    /// Inline bytes (from a `data:` URL or base64 source) or a remote URL.
    Image {
        mime: String,
        data: Option<Vec<u8>>,
        url: Option<String>,
    },
    Audio {
        mime: String,
        data: Vec<u8>,
    },
}

fn data_url(url: &str) -> Option<(String, Vec<u8>)> {
    use base64::Engine;
    let rest = url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .ok()?;
    Some((mime.to_string(), data))
}

fn media_of(p: &ogr_schemas::ContentPart) -> Option<Media> {
    use base64::Engine;
    let x = &p.extra;
    match p.kind.as_str() {
        "image_url" | "input_image" => {
            let url = x
                .get("image_url")
                .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))?;
            Some(match data_url(url) {
                Some((mime, data)) => Media::Image {
                    mime,
                    data: Some(data),
                    url: None,
                },
                None => Media::Image {
                    mime: String::new(),
                    data: None,
                    url: Some(url.to_string()),
                },
            })
        }
        // Anthropic's shape: `{source: {type: base64, media_type, data} | {type: url, url}}`.
        "image" => {
            let s = x.get("source")?;
            match s.get("type").and_then(Value::as_str) {
                Some("url") => Some(Media::Image {
                    mime: String::new(),
                    data: None,
                    url: s.get("url").and_then(Value::as_str).map(String::from),
                }),
                _ => Some(Media::Image {
                    mime: s
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    data: base64::engine::general_purpose::STANDARD
                        .decode(s.get("data").and_then(Value::as_str)?)
                        .ok(),
                    url: None,
                }),
            }
        }
        // OpenAI's shape: `{input_audio: {data, format}}`.
        "input_audio" => {
            let a = x.get("input_audio")?;
            let data = base64::engine::general_purpose::STANDARD
                .decode(a.get("data").and_then(Value::as_str)?)
                .ok()?;
            let format = a.get("format").and_then(Value::as_str).unwrap_or("wav");
            Some(Media::Audio {
                mime: format!("audio/{format}"),
                data,
            })
        }
        _ => None,
    }
}

/// The images and audio of the latest `turns` user messages, oldest first.
pub fn media_window(req: &ChatRequest, turns: usize) -> Vec<Media> {
    let users: Vec<&ChatMessage> = req
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .collect();
    users[users.len().saturating_sub(turns.max(1))..]
        .iter()
        .flat_map(|m| match &m.content {
            Some(MessageContent::Parts(parts)) => parts.iter().filter_map(media_of).collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// Providers that take images and audio as assets (TypeSafe's wire and the
/// Ngila contract).
fn assets_provider(model: &str) -> bool {
    matches!(
        model.split('/').next().unwrap_or(""),
        "ngila" | "xiangxin" | "typesafe"
    )
}

/// The decision input of a call: the state alone, or with media one user
/// message whose first part is the state and whose next parts are the media
/// (TypeSafe-wire providers: assets `media_<n>` named in `state.media`;
/// others: `image_url` images and `input_file` audio). Returns the input and
/// how many media items were left out (remote images for asset providers).
pub fn decision_input(
    window: &[(String, String)],
    media: &[Media],
    model: &str,
) -> (DecisionInput, usize) {
    use ogr_schemas::decision::{
        DecisionData, DecisionInputContent, DecisionInputMessage, DecisionInputPart, part_type,
    };
    let mut state = state_of(window);
    if media.is_empty() {
        return (DecisionInput::Structured(state), 0);
    }
    let assets = assets_provider(model);
    let mut parts = Vec::new();
    let mut ids = Vec::new();
    let mut skipped = 0;
    for (i, m) in media.iter().enumerate() {
        let id = format!("media_{}", i + 1);
        let part = match (m, assets) {
            (Media::Image { data: Some(d), .. }, true) => DecisionInputPart {
                kind: part_type::IMAGE.into(),
                id: Some(id.clone()),
                data: DecisionData::File(d.clone()),
                ..Default::default()
            },
            (Media::Image { .. }, true) => {
                skipped += 1;
                continue;
            }
            (Media::Image { mime, data, url }, false) => {
                use base64::Engine;
                let url = match (data, url) {
                    (Some(d), _) => format!(
                        "data:{mime};base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(d)
                    ),
                    (None, Some(u)) => u.clone(),
                    (None, None) => {
                        skipped += 1;
                        continue;
                    }
                };
                DecisionInputPart {
                    kind: part_type::IMAGE.into(),
                    image_url: Some(url),
                    ..Default::default()
                }
            }
            (Media::Audio { mime, data }, _) => DecisionInputPart {
                kind: part_type::FILE.into(),
                id: assets.then(|| id.clone()),
                mime_type: Some(mime.clone()),
                data: DecisionData::File(data.clone()),
                ..Default::default()
            },
        };
        if part.id.is_some() {
            ids.push(id);
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return (DecisionInput::Structured(state), skipped);
    }
    if !ids.is_empty() {
        state["media"] = json!(ids);
    }
    let mut all = vec![DecisionInputPart {
        kind: part_type::TEXT.into(),
        text: Some(DecisionText::Structured(state)),
        ..Default::default()
    }];
    all.extend(parts);
    (
        DecisionInput::Messages(vec![DecisionInputMessage {
            role: "user".into(),
            content: DecisionInputContent::Parts(all),
            ..Default::default()
        }]),
        skipped,
    )
}

/// The decision state: the System-1 guardrail's input shape.
pub fn state_of(window: &[(String, String)]) -> Value {
    json!({
        "phase": "input",
        "messages": window.iter().map(|(r, t)| json!({"role": r, "text": t})).collect::<Vec<_>>(),
    })
}

// ================================================================ answers

/// What a signal answered.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Answer {
    /// The CEL value; `None` when the signal is unknown.
    pub value: Option<Value>,
    pub probability: Option<f64>,
    pub confidence: Option<f64>,
    /// A set's labels and their probabilities (`<name>_p` in CEL).
    pub probabilities: Option<Map<String, Value>>,
    /// Why the signal is unknown.
    pub reason: Option<String>,
}

impl Answer {
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Default::default()
        }
    }
}

fn finite(x: Option<f64>) -> Option<f64> {
    x.filter(|x| x.is_finite())
}

/// Read a signal's answer from a decision response: its own question's, or
/// a set's label questions'.
pub fn read(sig: &Signal, resp: &DecisionResponse) -> Answer {
    if sig.set {
        return interpret_set(sig, |i| {
            sig.label_questions[i]
                .name
                .as_deref()
                .and_then(|n| resp.answer(n))
        });
    }
    interpret(
        sig,
        sig.question.name.as_deref().and_then(|n| resp.answer(n)),
    )
}

/// A predicate answer's P(true): its probability, else the `true` option's,
/// else 1 or 0 for the answer it said.
fn predicate_p(a: &DecisionAnswer) -> Option<f64> {
    let said = match a.choice {
        Some(DecisionScalar::Bool(b)) => Some(if b { 1.0 } else { 0.0 }),
        _ => None,
    };
    let from_options = keyed_probabilities(&a.probabilities)
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("true"))
        .map(|(_, p)| p);
    finite(a.probability).or(finite(from_options)).or(said)
}

/// Read a signal's answer to its own question (a set reads its labels'
/// answers: [`read`]).
pub fn interpret(sig: &Signal, a: Option<&DecisionAnswer>) -> Answer {
    if sig.set {
        return Answer::unknown("a set is read from its labels' answers");
    }
    let Some(a) = a else {
        return Answer::unknown("the model did not answer the question");
    };
    let probs = keyed_probabilities(&a.probabilities);
    let prob_of = |k: &str| {
        probs
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(k))
            .map(|(_, p)| *p)
    };
    let confidence = finite(a.confidence);
    let low = |c: Option<f64>| c.filter(|c| sig.min_confidence > 0.0 && *c < sig.min_confidence);
    match sig.kind {
        DecisionType::Choice => {
            let said = a.choice.as_ref().and_then(DecisionScalar::key);
            let Some(said) = said else {
                return Answer::unknown("the model named no choice");
            };
            let Some(key) = sig.keys.iter().find(|k| **k == said).or_else(|| {
                sig.keys
                    .iter()
                    .find(|k| k.eq_ignore_ascii_case(said.trim()))
            }) else {
                return Answer::unknown(format!(
                    "the model answered {said:?}, not a listed choice"
                ));
            };
            let p = finite(prob_of(key));
            let c = confidence.or(p);
            if let Some(c) = low(c) {
                return Answer {
                    probability: p,
                    confidence: Some(c),
                    ..Answer::unknown(format!(
                        "{key} with confidence {c:.2} below min_confidence {:.2}",
                        sig.min_confidence
                    ))
                };
            }
            let probabilities = sig.scores.then(|| {
                sig.keys
                    .iter()
                    .filter_map(|k| finite(prob_of(k)).map(|p| (k.clone(), json!(p))))
                    .collect()
            });
            Answer {
                value: Some(json!(key)),
                probability: p,
                confidence: c,
                reason: None,
                probabilities,
            }
        }
        DecisionType::Predicate => {
            let Some(p) = predicate_p(a) else {
                return Answer::unknown("the model gave no probability");
            };
            let c = confidence.or(Some(p.max(1.0 - p)));
            if let Some(c) = low(c) {
                return Answer {
                    probability: Some(p),
                    confidence: Some(c),
                    ..Answer::unknown(format!(
                        "confidence {c:.2} below min_confidence {:.2}",
                        sig.min_confidence
                    ))
                };
            }
            Answer {
                value: Some(json!(p >= sig.threshold)),
                probability: Some(p),
                confidence: c,
                reason: None,
                ..Default::default()
            }
        }
        _ => {
            let expected = || {
                let mut total = 0.0;
                let mut sum = 0.0;
                for (k, p) in &probs {
                    let idx = k.parse::<f64>().ok().or_else(|| {
                        sig.question
                            .levels()
                            .iter()
                            .position(|l| l.label.eq_ignore_ascii_case(k))
                            .map(|i| i as f64)
                    })?;
                    total += idx * p;
                    sum += p;
                }
                (sum > 0.0).then(|| total / sum)
            };
            let Some(s) = finite(a.score).or_else(expected) else {
                return Answer::unknown("the model gave no score");
            };
            if let Some(c) = low(confidence) {
                return Answer {
                    confidence: Some(c),
                    ..Answer::unknown(format!(
                        "score {s:.2} with confidence {c:.2} below min_confidence {:.2}",
                        sig.min_confidence
                    ))
                };
            }
            Answer {
                value: Some(json!(s)),
                probability: None,
                confidence,
                reason: None,
                ..Default::default()
            }
        }
    }
}

/// One label of a set: its probability and confidence, or why it is
/// unknown (no answer, no probability, or confidence below
/// `min_confidence`; the confidence is the answer's, else max(p, 1 - p),
/// as for a predicate).
fn interpret_label(sig: &Signal, a: Option<&DecisionAnswer>) -> Result<(f64, f64), String> {
    let a = a.ok_or("no answer")?;
    let p = predicate_p(a).ok_or("no probability")?;
    let c = finite(a.confidence).unwrap_or(p.max(1.0 - p));
    if sig.min_confidence > 0.0 && c < sig.min_confidence {
        return Err(format!(
            "confidence {c:.2} below min_confidence {:.2}",
            sig.min_confidence
        ));
    }
    Ok((p, c))
}

/// The labels a set selects from label probabilities: those reaching
/// `threshold`, the most probable first (ties keep the labels' order), at
/// most `max_selected`.
fn select(sig: &Signal, probs: &Map<String, Value>) -> Vec<String> {
    let mut ps: Vec<(&String, f64)> = sig
        .keys
        .iter()
        .filter_map(|k| Some((k, probs.get(k)?.as_f64()?)))
        .filter(|(_, p)| *p >= sig.threshold)
        .collect();
    ps.sort_by(|x, y| y.1.total_cmp(&x.1));
    let mut out: Vec<String> = ps.into_iter().map(|(k, _)| k.clone()).collect();
    if let Some(m) = sig.max_selected {
        out.truncate(m);
    }
    out
}

/// A set's answer from its label answers (`answer_of(i)` answers label
/// `keys[i]`). Every label is its own predicate with its own probability.
///
/// - Selected: the labels whose probability reaches `threshold`, the most
///   probable first, at most `max_selected`. An empty list is a known answer.
/// - A label without a usable answer (none, no probability, below
///   `min_confidence`) is unknown: it is left out of `_p`.
/// - No label known, or some unknown and none selected: the signal is
///   unknown (an unknown label might have been selected). Some unknown and
///   some selected: the selected ones are the answer, `reason` names the
///   unknown labels.
fn interpret_set<'a>(
    sig: &Signal,
    answer_of: impl Fn(usize) -> Option<&'a DecisionAnswer>,
) -> Answer {
    let mut probabilities = Map::new();
    let mut confidence: Option<f64> = None;
    let mut unknown: Vec<String> = Vec::new();
    for (i, label) in sig.keys.iter().enumerate() {
        match interpret_label(sig, answer_of(i)) {
            Ok((p, c)) => {
                probabilities.insert(label.clone(), json!(p));
                confidence = Some(confidence.map_or(c, |m: f64| m.min(c)));
            }
            Err(why) => unknown.push(format!("{label} ({why})")),
        }
    }
    let missing = (!unknown.is_empty()).then(|| format!("unknown labels: {}", unknown.join(", ")));
    if probabilities.is_empty() {
        return Answer::unknown(missing.unwrap_or_else(|| "no label answered".into()));
    }
    let selected = select(sig, &probabilities);
    if selected.is_empty()
        && let Some(why) = missing
    {
        return Answer {
            confidence,
            probabilities: Some(probabilities),
            ..Answer::unknown(format!("no known label selected; {why}"))
        };
    }
    let top = selected
        .first()
        .and_then(|l| probabilities.get(l))
        .and_then(Value::as_f64);
    Answer {
        value: Some(json!(selected)),
        probability: top,
        confidence,
        probabilities: Some(probabilities),
        reason: missing,
    }
}

/// A `max` set's session value: every label at the highest probability the
/// session gave it, selected again (the labels selected on any turn, unless
/// `max_selected` keeps fewer). An unknown side gives way to the other.
pub fn merge_max(sig: &Signal, held: &Answer, now: &Answer) -> Answer {
    let (Some(h), Some(n)) = (&held.probabilities, &now.probabilities) else {
        return if now.value.is_some() { now } else { held }.clone();
    };
    if held.value.is_none() {
        return now.clone();
    }
    if now.value.is_none() {
        return held.clone();
    }
    let mut probabilities = Map::new();
    for k in &sig.keys {
        let p = [h.get(k), n.get(k)]
            .into_iter()
            .flatten()
            .filter_map(Value::as_f64)
            .reduce(f64::max);
        if let Some(p) = p {
            probabilities.insert(k.clone(), json!(p));
        }
    }
    let selected = select(sig, &probabilities);
    let top = selected
        .first()
        .and_then(|l| probabilities.get(l))
        .and_then(Value::as_f64);
    Answer {
        value: Some(json!(selected)),
        probability: top,
        confidence: now.confidence,
        probabilities: Some(probabilities),
        reason: None,
    }
}

// ================================================================ calls

/// Signals asked in one decision request.
#[derive(Debug, Clone)]
pub struct Group {
    pub model: String,
    pub window: Vec<(String, String)>,
    /// The window's images and audio, for signals with `input.media`.
    pub media: Vec<Media>,
    pub signals: Vec<Arc<Signal>>,
    /// Questions other plugins asked on the same call: `(name, fingerprint, question)`.
    pub shared: Vec<(String, String, DecisionQuestion)>,
    /// Other plugins' questions a signal of the call already asks (the same
    /// predicate, word for word): `(name, fingerprint, signal question name)`.
    /// They get the signal's answer instead of a question of their own.
    pub merged: Vec<(String, String, String)>,
    /// Guard signals whose window is longer than one scan window: read in
    /// scan windows ([`ogr_signals::scan`]), one call per window.
    pub scanned: bool,
    /// The answer cache to read and fill (none for the test endpoint).
    pub cache: Option<Arc<AnswerCache>>,
}

impl Group {
    pub fn texts(&self) -> Vec<String> {
        self.window.iter().map(|(_, t)| t.clone()).collect()
    }

    /// Add the questions of planned calls on the same model and state. A
    /// call that carries media sees more than the guardrails would: none.
    pub fn absorb(&mut self, planned: &[PlannedCall]) {
        if !self.media.is_empty() || self.scanned {
            return;
        }
        let texts = self.texts();
        for call in planned
            .iter()
            .filter(|c| c.model == self.model && c.texts == texts)
        {
            for q in &call.questions {
                let Some(name) = q.name.clone() else { continue };
                if name.starts_with(QUESTION_PREFIX)
                    || self.shared.iter().any(|(n, _, _)| *n == name)
                {
                    continue;
                }
                let fp = fingerprint(&self.model, &texts, q);
                let same = self.signals.iter().find(|s| {
                    s.kind == DecisionType::Predicate
                        && q.kind == DecisionType::Predicate
                        && s.question.instructions == q.instructions
                        && s.question.criteria == q.criteria
                });
                match same {
                    Some(s) => {
                        if !self.merged.iter().any(|(n, _, _)| *n == name) {
                            self.merged
                                .push((name, fp, format!("{QUESTION_PREFIX}{}", s.name)));
                        }
                    }
                    None => self.shared.push((name, fp, q.clone())),
                }
            }
        }
    }
}

/// Group signals by `(model, input window)`.
pub fn group(signals: &[Arc<Signal>], req: &ChatRequest, default_model: &str) -> Vec<Group> {
    let routing = ogr_core::extract::routing_input();
    let mut groups: Vec<Group> = Vec::new();
    for s in signals {
        let model = s.model_or(default_model).to_string();
        // Routing questions read the routing input; guard questions all of it.
        let selector = if s.scan { None } else { routing.as_deref() };
        let w = window_with(req, s.turns, s.include_system, selector);
        let media = if s.media {
            media_window(req, s.turns)
        } else {
            Vec::new()
        };
        let scanned = s.scan && media.is_empty() && window_bytes(&w) > SCAN.size;
        match groups
            .iter_mut()
            .find(|g| g.model == model && g.window == w && g.media == media && g.scanned == scanned)
        {
            Some(g) => g.signals.push(s.clone()),
            None => groups.push(Group {
                model,
                window: w,
                media,
                signals: vec![s.clone()],
                shared: vec![],
                merged: vec![],
                scanned,
                cache: None,
            }),
        }
    }
    groups
}

/// How guard signals read a long window: vLLM Semantic Router's defaults
/// (8,192-token windows, 512 tokens of overlap, 4 calls in flight).
pub const SCAN: ogr_signals::scan::Budget = ogr_signals::scan::Budget {
    size: 8192 * ogr_signals::scan::BYTES_PER_TOKEN,
    most: 32768 * ogr_signals::scan::BYTES_PER_TOKEN,
    overlap: 512 * ogr_signals::scan::BYTES_PER_TOKEN,
    parallel: 4,
};

fn window_bytes(w: &[(String, String)]) -> usize {
    w.iter().map(|(_, t)| t.len()).sum::<usize>()
        + ogr_signals::scan::PART_SEPARATOR.len() * w.len().saturating_sub(1)
}

/// The outcome of one group's decision request.
#[derive(Debug)]
pub struct Called {
    pub group: Group,
    pub latency_ms: u64,
    pub response: Result<DecisionResponse, String>,
    pub spend: Vec<Spend>,
    /// Media items not sent (remote images for providers that take only
    /// inline assets).
    pub media_skipped: usize,
    /// Questions answered from the answer cache.
    pub cached: usize,
    /// A scanned group: `(windows read, windows)`.
    pub scan: Option<(usize, usize)>,
}

/// How long a cached System-1 answer is reused.
pub const ANSWER_TTL: Duration = Duration::from_secs(600);

/// System-1 answers per `(model, state, question)`, shared by the requests
/// of one gateway instance (vLLM Semantic Router's per-model result cache).
pub type AnswerCache = ogr_signals::cache::Cache<String, DecisionAnswer>;

/// A new answer cache: 4,096 answers, each for [`ANSWER_TTL`].
pub fn answer_cache() -> AnswerCache {
    ogr_signals::cache::Cache::new(ogr_signals::cache::DEFAULT_CAPACITY, ANSWER_TTL)
}

fn cache_key(model: &str, window: &[(String, String)], q: &DecisionQuestion) -> String {
    let tagged: Vec<String> = window
        .iter()
        .map(|(r, t)| format!("{r}\u{1f}{t}"))
        .collect();
    fingerprint(model, &tagged, q)
}

/// Asks one System-1 state. The seam for a batch call: today every state
/// (each scan window) is its own decision request; a provider with a batch
/// endpoint (`/v1/systemone/batch`) can take them all in one.
struct Asked {
    response: Result<DecisionResponse, String>,
    spend: Vec<Spend>,
    cached: usize,
}

async fn ask_state(
    engine: Arc<Engine>,
    model: String,
    window: Vec<(String, String)>,
    input: DecisionInput,
    questions: Vec<DecisionQuestion>,
    timeout: Duration,
    cache: Option<Arc<AnswerCache>>,
) -> Asked {
    let mut have = Vec::new();
    let mut missing = Vec::new();
    let mut keys: HashMap<String, String> = HashMap::new();
    for q in questions {
        let name = q.name.clone().unwrap_or_default();
        if let Some(c) = &cache {
            let k = cache_key(&model, &window, &q);
            if let Some(mut a) = c.get(&k) {
                a.name = q.name.clone();
                have.push(a);
                continue;
            }
            keys.insert(name, k);
        }
        missing.push(q);
    }
    let cached = have.len();
    if missing.is_empty() {
        return Asked {
            response: Ok(DecisionResponse {
                model,
                answers: have,
                ..Default::default()
            }),
            spend: vec![],
            cached,
        };
    }
    let req = DecisionRequest {
        model: model.clone(),
        input,
        questions: missing,
        ..Default::default()
    };
    let mut ctx = Context::new(RequestType::Decision);
    ctx.values
        .insert(ogr_core::EMULATE_DECISION_KEY.into(), json!(true));
    ctx.values.insert("ogr_internal".into(), json!("signals"));
    let (p, m) = model.split_once('/').unwrap_or(("", &model));
    let (p, m) = (p.to_string(), m.to_string());
    match tokio::time::timeout(timeout, engine.decision_unhooked(&mut ctx, req)).await {
        Err(_) => Asked {
            response: Err(format!("timed out after {timeout:?}")),
            spend: vec![],
            cached,
        },
        Ok(Err(e)) => Asked {
            response: Err(e.error.message.clone()),
            spend: vec![],
            cached,
        },
        Ok(Ok(mut resp)) => {
            let spend = Spend::of(&ctx, (&p, &m), "decisions", resp.usage.clone());
            if let Some(c) = &cache {
                for a in &resp.answers {
                    if let Some(k) = a.name.as_ref().and_then(|n| keys.get(n)) {
                        c.put(k.clone(), a.clone());
                    }
                }
            }
            resp.answers.extend(have);
            Asked {
                response: Ok(resp),
                spend,
                cached,
            }
        }
    }
}

/// Where an answer to one of a signal's questions stands for a scan: its
/// rank, then its probability. A set's label ranks 1 when selected.
fn alarm(s: &Signal, a: &DecisionAnswer) -> Option<(f64, f64)> {
    if s.set {
        let (p, _) = interpret_label(s, Some(a)).ok()?;
        return Some((if p >= s.threshold { 1.0 } else { 0.0 }, p));
    }
    let ans = interpret(s, Some(a));
    let rank = s.rank(ans.value.as_ref()?)?;
    Some((rank, ans.probability.unwrap_or(0.0)))
}

/// The names of a signal's questions and the top rank of each.
fn asked_names(s: &Signal) -> Vec<(String, f64)> {
    if s.set {
        return s
            .label_questions
            .iter()
            .filter_map(|q| Some((q.name.clone()?, 1.0)))
            .collect();
    }
    vec![(format!("{QUESTION_PREFIX}{}", s.name), s.top())]
}

/// Ask one group. Never fails: an error or timeout is in `response`.
pub async fn call(engine: Option<Arc<Engine>>, group: Group) -> Called {
    let started = Instant::now();
    let (input, media_skipped) = decision_input(&group.window, &group.media, &group.model);
    let done = |group: Group, asked: Asked, scan| Called {
        latency_ms: started.elapsed().as_millis() as u64,
        group,
        response: asked.response,
        spend: asked.spend,
        media_skipped,
        cached: asked.cached,
        scan,
    };
    let failed = |e: &str| Asked {
        response: Err(e.to_string()),
        spend: vec![],
        cached: 0,
    };
    let Some(engine) = engine else {
        return done(group, failed("gateway engine unavailable"), None);
    };
    if group.window.iter().all(|(r, _)| r == "system") && group.media.is_empty() {
        return done(group, failed("no user message to judge"), None);
    }
    let mut questions: Vec<DecisionQuestion> =
        group.signals.iter().flat_map(|s| s.questions()).collect();
    questions.extend(group.shared.iter().map(|(_, _, q)| q.clone()));
    let timeout = group
        .signals
        .iter()
        .map(|s| s.timeout(&group.model))
        .max()
        .unwrap_or(Duration::from_millis(1500));
    let cache = group.cache.clone().filter(|_| group.media.is_empty());
    let windows = if group.scanned {
        use rand::RngExt;
        ogr_signals::scan::plan(&group.window, SCAN, rand::rng().random::<u16>() as usize)
    } else {
        None
    };
    let Some(windows) = windows else {
        let asked = ask_state(
            engine,
            group.model.clone(),
            group.window.clone(),
            input,
            questions,
            timeout,
            cache,
        )
        .await;
        return done(group, asked, None);
    };
    // Scan: the tail, the head, then the middle, SCAN.parallel at a time;
    // every signal keeps its most alarming window's answer, and the scan
    // stops once every signal is at its top value (e.g. a jailbreak found).
    use futures::StreamExt;
    let total = windows.len();
    let model = group.model.clone();
    let mut stream = futures::stream::iter(windows.into_iter().map(|w| {
        let input = DecisionInput::Structured(state_of(&w));
        ask_state(
            engine.clone(),
            model.clone(),
            w,
            input,
            questions.clone(),
            timeout,
            cache.clone(),
        )
    }))
    .buffered(SCAN.parallel);
    let mut best: HashMap<String, (DecisionAnswer, (f64, f64))> = HashMap::new();
    let (mut read, mut cached, mut spend, mut last_err) = (0, 0, Vec::new(), None);
    // The whole scan gets a few timeouts: the windows read by then count.
    let deadline = tokio::time::Instant::now() + timeout * 4;
    loop {
        let next = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(a)) => a,
            Ok(None) => break,
            Err(_) => {
                last_err = Some(format!("scan stopped after {read} of {total} windows"));
                break;
            }
        };
        cached += next.cached;
        spend.extend(next.spend);
        let resp = match next.response {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        read += 1;
        // Per question: a set keeps each label's most alarming window.
        for s in &group.signals {
            for (qname, _) in asked_names(s) {
                let Some(a) = resp.answer(&qname) else {
                    continue;
                };
                let Some(score) = alarm(s, a) else { continue };
                let better = best
                    .get(&qname)
                    .is_none_or(|(_, b)| score.partial_cmp(b) == Some(std::cmp::Ordering::Greater));
                if better {
                    best.insert(qname, (a.clone(), score));
                }
            }
        }
        let decided = group.signals.iter().all(|s| {
            asked_names(s)
                .iter()
                .all(|(qname, top)| best.get(qname).is_some_and(|(_, (rank, _))| *rank >= *top))
        });
        if decided {
            break;
        }
    }
    let asked = if read == 0 {
        Asked {
            response: Err(last_err.unwrap_or_else(|| "no scan window was read".into())),
            spend,
            cached,
        }
    } else {
        Asked {
            response: Ok(DecisionResponse {
                model: group.model.clone(),
                answers: best.into_values().map(|(a, _)| a).collect(),
                ..Default::default()
            }),
            spend,
            cached,
        }
    };
    drop(stream);
    done(group, asked, Some((read, total)))
}

/// The record of one signal for the log and the test endpoint.
pub fn record(answer: &Answer, model: &str, latency_ms: u64, error: Option<&str>) -> Value {
    let mut r = Map::new();
    if let Some(v) = &answer.value {
        r.insert("value".into(), v.clone());
    }
    if let Some(p) = answer.probability {
        r.insert("probability".into(), json!(p));
    }
    if let Some(c) = answer.confidence {
        r.insert("confidence".into(), json!(c));
    }
    if let Some(ps) = &answer.probabilities {
        r.insert("probabilities".into(), Value::Object(ps.clone()));
    }
    r.insert("latency_ms".into(), json!(latency_ms));
    r.insert("model".into(), json!(model));
    if let Some(e) = error {
        r.insert("error".into(), json!(e));
    } else if let Some(why) = &answer.reason {
        r.insert("reason".into(), json!(why));
    }
    Value::Object(r)
}

/// Put an answer in the CEL map (`name`, and `name_p` for choice/predicate;
/// for a set, `name` is the list of selected labels and `name_p` maps every
/// answered label to its probability).
pub fn publish(map: &mut Map<String, Value>, sig: &Signal, answer: &Answer) {
    let Some(v) = &answer.value else { return };
    map.insert(sig.name.clone(), v.clone());
    if sig.set {
        let ps = answer.probabilities.clone().unwrap_or_default();
        map.insert(format!("{}_p", sig.name), Value::Object(ps));
    } else if sig.kind != DecisionType::Score
        && let Some(p) = answer.probability
    {
        map.insert(format!("{}_p", sig.name), json!(p));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::decision::DecisionProbability;

    fn doc(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn sig(v: Value) -> Signal {
        Signal::compile(&normalize(&doc(v)).unwrap()).unwrap()
    }

    fn kind_choice() -> Value {
        json!({"name": "kind", "question": {"type": "choice", "instructions": "What kind?",
            "choices": [{"key": "code", "description": "Code"}, "chat"]}, "min_confidence": 0.6})
    }

    #[test]
    fn documents_are_validated_and_normalized() {
        let n = normalize(&doc(kind_choice())).unwrap();
        assert_eq!(
            n["input"],
            json!({"turns": 1, "include_system": false, "media": false, "scan": false})
        );
        assert_eq!(n["model"], Value::Null);
        assert_eq!(n["enabled"], json!(true));
        assert_eq!(n["question"]["choices"][1], json!({"key": "chat"}));
        assert_eq!(n["session"], json!("turn"));
        let mut sticky = kind_choice();
        sticky["session"] = json!("sticky");
        assert_eq!(sig(sticky).session, SessionMode::Sticky);
        let score = json!({"name": "s", "question": {"type": "score", "instructions": "x", "levels": ["a", "b"]}});
        assert_eq!(normalize(&doc(score)).unwrap()["session"], json!("max"));
        for (bad, why) in [
            (
                json!({"name": "Kind", "question": {"type": "predicate", "instructions": "x"}}),
                "must match",
            ),
            (
                json!({"name": "kind_p", "question": {"type": "predicate", "instructions": "x"}}),
                "_p",
            ),
            (
                json!({"name": "test", "question": {"type": "predicate", "instructions": "x"}}),
                "reserved",
            ),
            (json!({"name": "a"}), "question is required"),
            (
                json!({"name": "a", "question": {"type": "span", "instructions": "x"}}),
                "guardrails",
            ),
            (
                json!({"name": "a", "question": {"type": "choice", "instructions": "x", "choices": ["a"]}}),
                "2 to",
            ),
            (
                json!({"name": "a", "question": {"type": "choice", "instructions": "x", "choices": ["a", "A"]}}),
                "twice",
            ),
            (
                json!({"name": "a", "question": {"type": "score", "instructions": "x", "levels": ["lo"]}}),
                "2 to",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": ""}}),
                "instructions",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": "x", "choices": ["a", "b"]}}),
                "no choices",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": "x"}, "model": "nomodel"}),
                "provider/model",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": "x"}, "min_confidence": 2}),
                "between 0 and 1",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": "x"}, "input": {"turns": 0}}),
                "turns",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": "x"}, "timeout_ms": 5}),
                "timeout_ms",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": "x"}, "nmae": 1}),
                "unknown field",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": "x"}, "session": "forever"}),
                "session must be",
            ),
            (
                json!({"name": "a", "question": {"type": "predicate", "instructions": "x"}, "always_ask": true}),
                "response-stage",
            ),
        ] {
            let e = normalize(&doc(bad.clone())).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    #[test]
    fn presets_are_valid_signals() {
        let all = presets();
        assert_eq!(all.len(), 17);
        for p in &all {
            let d = preset(p["id"].as_str().unwrap()).unwrap();
            let n = normalize(&d).unwrap();
            assert_eq!(n["preset"], p["id"]);
            Signal::compile(&n).unwrap();
            // A ported preset's keys are its question's options.
            if let Some(keys) = p["upstream"]["keys"].as_object() {
                let sig = Signal::compile(&n).unwrap();
                for v in keys.values() {
                    match v {
                        Value::String(k) => assert!(sig.keys.contains(k), "{}: {k}", p["id"]),
                        Value::Bool(_) => assert_eq!(sig.kind, DecisionType::Predicate),
                        _ => panic!("{}: key {v}", p["id"]),
                    }
                }
            }
        }
        // vLLM Semantic Router's wording, word for word.
        let subject = sig(Value::Object(preset("subject").unwrap()));
        assert_eq!(subject.keys.len(), 14);
        assert!(subject.keys.contains(&"computer science".to_string()));
        let fc = preset("fact_check").unwrap();
        assert_eq!(
            fc["question"]["instructions"],
            json!(
                vsr::lookup(vsr::FACT_CHECK, Stage::Request)
                    .unwrap()
                    .instructions
            )
        );
        // Guard presets scan; routing presets read the routing input.
        for (id, scans) in [
            ("jailbreak", true),
            ("safety", true),
            ("pii", true),
            ("domain", false),
        ] {
            assert_eq!(sig(Value::Object(preset(id).unwrap())).scan, scans, "{id}");
        }
        // Calibrated thresholds follow the System-1 model.
        let jb = preset_for("jailbreak", "vllm-sr/vela3-fast").unwrap();
        assert_eq!(jb["threshold"], json!(0.88));
        assert!(
            preset_for("jailbreak", "ngila/ngila-judge")
                .unwrap()
                .get("threshold")
                .is_none()
        );
        let c = sig(Value::Object(preset("complexity").unwrap()));
        assert_eq!(c.keys, vec!["SIMPLE", "MEDIUM", "COMPLEX"]);
        assert_eq!(c.session, SessionMode::Max, "like the complexity router");
        assert_eq!(c.rank(&json!("MEDIUM")), Some(1.0));
        assert_eq!(c.top(), 2.0);
        assert_eq!(c.question.name.as_deref(), Some("signal:complexity"));
        assert!(preset("nope").is_none());
    }

    #[test]
    fn references_in_cel() {
        assert_eq!(
            referenced(
                r#"signals.kind == "code" && signals.kind_p > 0.8 || has(signals.hard) || signals["x"] == 1 || 'signals.no' == model || mysignals.y"#
            ),
            vec!["hard", "kind", "x"]
        );
        assert!(referenced("model == 'gpt-4o'").is_empty());
    }

    #[test]
    fn window_takes_the_latest_turns() {
        let m = |r: Role, t: &str| ChatMessage::text(r, t);
        let req = ChatRequest {
            messages: vec![
                m(Role::System, "sys"),
                m(Role::User, "u1"),
                m(Role::Assistant, "a1"),
                m(Role::User, "u2"),
                m(Role::Assistant, ""),
                m(Role::Tool, "tool output"),
            ],
            ..Default::default()
        };
        let w = |t, s| {
            window(&req, t, s)
                .into_iter()
                .map(|(r, t)| format!("{r}:{t}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(w(1, false), vec!["user:u2"]);
        assert_eq!(
            w(2, true),
            vec!["system:sys", "user:u1", "assistant:a1", "user:u2"]
        );
        assert_eq!(w(9, false), vec!["user:u1", "assistant:a1", "user:u2"]);
    }

    #[test]
    fn answers_become_cel_values() {
        let choice = sig(kind_choice());
        let probs = |v: &[(&str, f64)]| {
            v.iter()
                .map(|(k, p)| DecisionProbability {
                    value: DecisionScalar::Str((*k).into()),
                    label: None,
                    probability: *p,
                })
                .collect()
        };
        let a = DecisionAnswer {
            kind: DecisionType::Choice,
            choice: Some(DecisionScalar::Str("CODE".into())),
            probabilities: probs(&[("code", 0.9), ("chat", 0.1)]),
            ..Default::default()
        };
        let got = interpret(&choice, Some(&a));
        assert_eq!(got.value, Some(json!("code")));
        assert_eq!(got.probability, Some(0.9));
        let mut map = Map::new();
        publish(&mut map, &choice, &got);
        assert_eq!(map, doc(json!({"kind": "code", "kind_p": 0.9})));
        // below min_confidence, an unlisted answer, no answer: unknown
        let low = DecisionAnswer {
            probabilities: probs(&[("code", 0.5), ("chat", 0.5)]),
            ..a.clone()
        };
        assert!(interpret(&choice, Some(&low)).value.is_none());
        let other = DecisionAnswer {
            choice: Some(DecisionScalar::Str("poetry".into())),
            ..a.clone()
        };
        assert!(
            interpret(&choice, Some(&other))
                .reason
                .unwrap()
                .contains("not a listed")
        );
        assert!(interpret(&choice, None).value.is_none());

        let pred = sig(
            json!({"name": "p", "question": {"type": "predicate", "instructions": "x"}, "threshold": 0.7}),
        );
        let a = |p: f64| DecisionAnswer {
            kind: DecisionType::Predicate,
            probability: Some(p),
            ..Default::default()
        };
        assert_eq!(interpret(&pred, Some(&a(0.8))).value, Some(json!(true)));
        assert_eq!(interpret(&pred, Some(&a(0.6))).value, Some(json!(false)));
        let unsure = sig(
            json!({"name": "p", "question": {"type": "predicate", "instructions": "x"}, "min_confidence": 0.7}),
        );
        assert!(interpret(&unsure, Some(&a(0.6))).value.is_none());
        assert_eq!(interpret(&unsure, Some(&a(0.1))).value, Some(json!(false)));

        let score = sig(
            json!({"name": "s", "question": {"type": "score", "instructions": "x", "levels": ["lo", "mid", "hi"]}}),
        );
        let by_probs = DecisionAnswer {
            kind: DecisionType::Score,
            probabilities: vec![
                DecisionProbability {
                    value: DecisionScalar::Num(1.0),
                    label: None,
                    probability: 0.5,
                },
                DecisionProbability {
                    value: DecisionScalar::Num(2.0),
                    label: None,
                    probability: 0.5,
                },
            ],
            ..Default::default()
        };
        assert_eq!(interpret(&score, Some(&by_probs)).value, Some(json!(1.5)));
        let mut map = Map::new();
        publish(&mut map, &score, &interpret(&score, Some(&by_probs)));
        assert_eq!(map, doc(json!({"s": 1.5})));
    }

    fn needs() -> Value {
        json!({"name": "needs", "question": {"type": "set", "instructions": "What does it need?",
            "choices": ["deliberation", "tools", "verification", "long_output", "creativity"]}})
    }

    /// Ngila's answers to a set's label predicates: P(true) per label; a
    /// label not listed is not answered.
    fn labels(sig: &Signal, probs: &[(&str, f64)]) -> DecisionResponse {
        let answers = probs
            .iter()
            .map(|(l, p)| {
                let i = sig.keys.iter().position(|k| k == l).expect("a label");
                DecisionAnswer {
                    kind: DecisionType::Predicate,
                    name: sig.label_questions[i].name.clone(),
                    choice: Some(DecisionScalar::Bool(*p >= 0.5)),
                    probability: Some(*p),
                    ..Default::default()
                }
            })
            .collect();
        DecisionResponse {
            answers,
            ..Default::default()
        }
    }

    const ALL: [&str; 5] = [
        "deliberation",
        "tools",
        "verification",
        "long_output",
        "creativity",
    ];

    /// Every label answered: the listed ones at their probability, the
    /// others at 0.02.
    fn all(sig: &Signal, probs: &[(&str, f64)]) -> DecisionResponse {
        let full: Vec<(&str, f64)> = ALL
            .iter()
            .map(|l| {
                let p = probs.iter().find(|(k, _)| k == l).map_or(0.02, |(_, p)| *p);
                (*l, p)
            })
            .collect();
        labels(sig, &full)
    }

    #[test]
    fn set_documents_are_validated() {
        let n = normalize(&doc(needs())).unwrap();
        assert_eq!(n["threshold"], json!(SET_DEFAULT_THRESHOLD));
        assert_eq!(SET_DEFAULT_THRESHOLD, 0.5);
        assert_eq!(n["session"], json!("turn"));
        assert!(n.get("max_selected").is_none());
        let mut capped = needs();
        capped["max_selected"] = json!(2);
        capped["threshold"] = json!(0.3);
        let s = sig(capped);
        assert!(s.set && s.kind == DecisionType::Choice);
        assert_eq!((s.max_selected, s.threshold), (Some(2), 0.3));
        // Asked as one predicate per label, no `none`.
        let qs = s.questions();
        assert_eq!(qs.len(), 5);
        assert!(qs.iter().all(|q| q.kind == DecisionType::Predicate));
        assert_eq!(qs[1].name.as_deref(), Some("signal:needs:tools"));
        let text = qs[1].instructions.as_ref().unwrap().value();
        assert_eq!(
            text,
            json!("What does it need?\nDoes the input satisfy this category: tools?")
        );
        let described = sig(
            json!({"name": "d", "question": {"type": "set", "instructions": "Topics?",
            "choices": [{"key": "law", "description": "Legal questions"}, {"key": "tax"}]}}),
        );
        assert_eq!(
            described.questions()[0]
                .instructions
                .as_ref()
                .unwrap()
                .value(),
            json!("Topics?\nDoes the input satisfy this category: law — Legal questions?")
        );
        assert_eq!(sig(kind_choice()).questions().len(), 1);
        assert_eq!(s.keys.len(), 5);
        assert_eq!(s.rank(&json!(["tools"])), None, "a set has no order");
        for (patch, why) in [
            (json!({"max_selected": 6}), "between 1 and 5"),
            (json!({"max_selected": 0}), "between 1 and 5"),
        ] {
            let mut d = needs();
            for (k, v) in patch.as_object().unwrap() {
                d[k] = v.clone();
            }
            let e = normalize(&doc(d)).unwrap_err();
            assert!(e.contains(why), "{patch}: {e}");
        }
        // Per-label max sessions and scans are allowed now.
        for patch in [json!({"session": "max"}), json!({"input": {"scan": true}})] {
            let mut d = needs();
            for (k, v) in patch.as_object().unwrap() {
                d[k] = v.clone();
            }
            normalize(&doc(d)).unwrap();
        }
        // `none` is an ordinary label.
        let mut none = needs();
        none["question"]["choices"][0] = json!("none");
        normalize(&doc(none)).unwrap();
        let mut big = needs();
        big["question"]["choices"] = json!((0..20).map(|i| format!("l{i}")).collect::<Vec<_>>());
        normalize(&doc(big.clone())).unwrap();
        big["question"]["choices"] = json!((0..21).map(|i| format!("l{i}")).collect::<Vec<_>>());
        assert!(normalize(&doc(big)).unwrap_err().contains("2 to 20"));
        let mut choice = kind_choice();
        choice["max_selected"] = json!(1);
        assert!(
            normalize(&doc(choice))
                .unwrap_err()
                .contains("only for set")
        );
    }

    #[test]
    fn set_answers_select_labels_by_probability() {
        let s = sig(needs());
        // The live case: independent probabilities, so two labels clear 0.5
        // together (a choice's shares would have crowded verification out).
        let a = read(&s, &all(&s, &[("tools", 0.93), ("verification", 0.81)]));
        assert_eq!(a.value, Some(json!(["tools", "verification"])));
        assert_eq!(a.probability, Some(0.93));
        assert_eq!(a.reason, None);
        let mut map = Map::new();
        publish(&mut map, &s, &a);
        assert_eq!(map["needs"], json!(["tools", "verification"]));
        assert_eq!(map["needs_p"]["verification"], json!(0.81));
        assert_eq!(
            map["needs_p"]["creativity"],
            json!(0.02),
            "every answered label reads"
        );
        let rec = record(&a, "ngila/ngila-judge", 5, None);
        assert_eq!(rec["probabilities"]["tools"], json!(0.93));
        // Nothing clears the threshold, every label answered: an empty list,
        // a known answer.
        let a = read(&s, &all(&s, &[("tools", 0.4)]));
        assert_eq!(a.value, Some(json!([])));
        assert_eq!(a.probability, None);
        // Exactly the threshold selects.
        assert_eq!(
            read(&s, &all(&s, &[("tools", 0.5)])).value,
            Some(json!(["tools"]))
        );
        // A predicate answer with only a `true` option probability, or only
        // the boolean, reads too.
        let mut r = all(&s, &[]);
        r.answers[1].probability = None;
        r.answers[1].choice = Some(DecisionScalar::Bool(true));
        assert_eq!(read(&s, &r).value, Some(json!(["tools"])));
        // max_selected keeps the most probable.
        let mut capped = needs();
        capped["max_selected"] = json!(1);
        let c = sig(capped);
        let a = read(&c, &all(&c, &[("deliberation", 0.7), ("tools", 0.9)]));
        assert_eq!(a.value, Some(json!(["tools"])));
        // A custom threshold.
        let mut low = needs();
        low["threshold"] = json!(0.3);
        let l = sig(low);
        assert_eq!(
            read(&l, &all(&l, &[("deliberation", 0.35), ("tools", 0.6)])).value,
            Some(json!(["tools", "deliberation"]))
        );
        // `interpret` on a set's single answer is unknown: read its labels.
        assert!(interpret(&s, None).value.is_none());
    }

    #[test]
    fn set_answers_with_unknown_labels() {
        let s = sig(needs());
        // Nothing answered: unknown.
        let a = read(&s, &labels(&s, &[]));
        assert!(a.value.is_none());
        assert!(a.reason.as_deref().unwrap().contains("tools (no answer)"));
        // Some labels unanswered, one selected: the known answer, the
        // unknown labels named, absent from `_p`.
        let a = read(&s, &labels(&s, &[("tools", 0.9), ("creativity", 0.1)]));
        assert_eq!(a.value, Some(json!(["tools"])));
        assert!(a.reason.as_deref().unwrap().contains("deliberation"));
        let mut map = Map::new();
        publish(&mut map, &s, &a);
        assert!(map["needs_p"].get("deliberation").is_none());
        assert_eq!(map["needs_p"]["creativity"], json!(0.1));
        // Some unanswered, none selected: unknown (one might have been).
        let a = read(&s, &labels(&s, &[("tools", 0.2), ("creativity", 0.1)]));
        assert!(a.value.is_none());
        assert!(
            a.reason
                .as_deref()
                .unwrap()
                .contains("no known label selected")
        );
        assert_eq!(a.probabilities.unwrap().len(), 2, "the record keeps them");
        // min_confidence: a label whose confidence (max(p, 1 - p) without
        // one) is below it is unknown.
        let mut unsure = needs();
        unsure["min_confidence"] = json!(0.8);
        let u = sig(unsure);
        let a = read(&u, &all(&u, &[("tools", 0.95), ("verification", 0.6)]));
        assert_eq!(a.value, Some(json!(["tools"])));
        assert!(
            a.reason
                .as_deref()
                .unwrap()
                .contains("verification (confidence 0.60")
        );
        let a = read(&u, &all(&u, &[("verification", 0.6)]));
        assert!(a.value.is_none() && a.reason.unwrap().contains("min_confidence"));
    }

    #[test]
    fn set_session_max_keeps_each_label_high() {
        let mut d = needs();
        d["session"] = json!("max");
        let s = sig(d);
        assert_eq!(s.session, SessionMode::Max);
        let first = read(&s, &all(&s, &[("tools", 0.9), ("verification", 0.3)]));
        let then = read(&s, &all(&s, &[("tools", 0.2), ("verification", 0.7)]));
        let m = merge_max(&s, &first, &then);
        assert_eq!(m.value, Some(json!(["tools", "verification"])));
        let ps = m.probabilities.unwrap();
        assert_eq!(
            (ps["tools"].clone(), ps["verification"].clone()),
            (json!(0.9), json!(0.7))
        );
        // An unknown side gives way.
        let unknown = Answer::unknown("x");
        assert_eq!(merge_max(&s, &first, &unknown), first);
        assert_eq!(merge_max(&s, &unknown, &then), then);
        // At the top only with every label selected.
        assert!(!s.at_top(&json!(["tools", "verification"])));
        assert!(s.at_top(&json!(ALL)));
        let mut capped = needs();
        capped["max_selected"] = json!(2);
        assert!(!sig(capped).at_top(&json!(ALL)));
    }

    #[test]
    fn set_values_read_in_cel() {
        let s = sig(needs());
        let a = read(&s, &all(&s, &[("deliberation", 0.6), ("tools", 0.55)]));
        let mut map = Map::new();
        publish(&mut map, &s, &a);
        let vars = doc(json!({"signals": map}));
        let check = |e: &str| {
            let rule =
                crate::routing::CompiledRule::from_doc(&json!({"cel_expression": e})).unwrap();
            rule.verdict(&vars)
        };
        use crate::routing::Verdict;
        for (e, want) in [
            (r#""tools" in signals.needs"#, true),
            (r#""creativity" in signals.needs"#, false),
            (r#"signals.needs_p["tools"] >= 0.3"#, true),
            (r#"signals.needs.size() == 2"#, true),
            (
                r#"signals.needs.exists(l, l in ["verification", "deliberation"])"#,
                true,
            ),
        ] {
            let got = check(e);
            assert!(
                matches!(
                    (&got, want),
                    (Verdict::Match, true) | (Verdict::NoMatch, false)
                ),
                "{e}: {got:?}"
            );
        }
        assert_eq!(
            referenced(r#""tools" in signals.needs && signals.needs_p["x"] > 0.1"#),
            vec!["needs"]
        );
        // Unknown: absent, so the rule is unknown, not false.
        let empty = doc(json!({"signals": {}}));
        let rule = crate::routing::CompiledRule::from_doc(
            &json!({"cel_expression": r#""tools" in signals.needs"#}),
        )
        .unwrap();
        assert!(matches!(rule.verdict(&empty), Verdict::Unknown(_)));
    }

    #[test]
    fn groups_share_model_and_window() {
        let a = Arc::new(sig(kind_choice()));
        let b = Arc::new(sig(
            json!({"name": "b", "question": {"type": "predicate", "instructions": "x"}}),
        ));
        let c = Arc::new(sig(
            json!({"name": "c", "question": {"type": "predicate", "instructions": "x"}, "model": "vllm/q"}),
        ));
        let d = Arc::new(sig(
            json!({"name": "d", "question": {"type": "predicate", "instructions": "x"}, "input": {"turns": 2}}),
        ));
        let req = ChatRequest {
            messages: vec![ChatMessage::text(Role::User, "hi")],
            ..Default::default()
        };
        let g = group(&[a, b, c, d], &req, "ngila/ngila-judge");
        // d's window equals the others' (one user turn): it shares their call.
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].signals.len(), 3);
        assert_eq!(g[1].model, "vllm/q");
        let mut g0 = g[0].clone();
        let q = DecisionQuestion {
            kind: DecisionType::Predicate,
            name: Some("detector_jailbreak".into()),
            ..Default::default()
        };
        g0.absorb(&[
            PlannedCall {
                model: "ngila/ngila-judge".into(),
                texts: vec!["hi".into()],
                questions: vec![q.clone()],
            },
            PlannedCall {
                model: "other/m".into(),
                texts: vec!["hi".into()],
                questions: vec![q.clone()],
            },
            PlannedCall {
                model: "ngila/ngila-judge".into(),
                texts: vec!["bye".into()],
                questions: vec![q],
            },
        ]);
        assert_eq!(g0.shared.len(), 1);
    }
}
