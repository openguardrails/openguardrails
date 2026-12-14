//! `ogr import vllm-sr`: imports a vLLM Semantic Router config
//! (`config.yaml`, schema v0.5 at 42578dd5b, Apache-2.0) as OGR signals,
//! projections and routing rules, with a loss report listing what did not
//! import and why. OGR imports vLLM Semantic Router configs; it is not a
//! drop-in replacement (design note `docs/design/vllm-sr-port.md` §10).
//!
//! | vLLM Semantic Router | OGR |
//! | --- | --- |
//! | `signals.systemone` choice / noul / score / set | a choice / predicate / score / set signal (a set is asked as one predicate per label; a leaf on a label reads `"<label>" in signals.<name>`, with a `predicate` floor `signals.<name>_p["<label>"]`) |
//! | `domains`, `user_feedbacks`, `fact_check`, `modality`, `turn_relation`, `complexity` | the matching preset's choice signal, one per preset, read with `in [labels]` |
//! | `jailbreak`, `pii`, `safety` | the matching preset's predicate signal, read as `signals.<preset>_p >= gte`; with `stage: response` a response-stage copy (`<preset>_response`) |
//! | `refusal`, `systemone` with `stage: response` | a response-stage signal (the `refusal` preset), for output guardrail conditions |
//! | `hallucination` | not a signal: the system-one guardrail's `hallucination` detector (reported) |
//! | `keywords`, `context`, `conversation`, `input_modality`, `language` | CEL over content facts (`last_user_text.matches`, `bm25`, `ngram`, `keyword_count`, `input_tokens`, `assistant_turns`, `flow_tool_result`, …) |
//! | `projections` (scores, mappings) | projections with bands |
//! | a decision | a routing rule: `rules` → `cel_expression`, `rules.on_unknown` → `on_unknown`, first `modelRefs` → target, the rest → fallbacks, plugins → actions |
//! | `algorithm` `multi_factor`, `systemone`, `escalate` | also a model router (`multi_factor`, `targets`, `escalate`) whose candidates are the decision's models and whose condition is `routing_rule == "<rule id>"`: it refines the rule's choice |
//! | `response_guard` plugin | reported, with the CEL of each guard rule for an output guardrail |
//! | `entrypoints[].model_names` | a guard on every rule of the recipe: the model the request asks for |
//! | `providers.defaults.model` | a last rule of the recipe that routes every other request there |
//!
//! Decisions become rules in upstream's selection order (tier, real match
//! before catch-all, priority descending, name), numbered from
//! `priority_base` in the import's scope, so first match agrees with
//! upstream's priority strategy. Imported objects (signals, projections,
//! rules, model routers) carry
//! `origin: "vllm-sr:<name>@<hash>"`; importing again under the same name
//! replaces what the previous import created.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use serde_yaml::Value as Y;

#[cfg(test)]
mod tests;

/// The source's origin prefix: `vllm-sr:<name>@`.
pub const ORIGIN_PREFIX: &str = "vllm-sr:";
const MAX_CHOICES: usize = 20;
const MAX_LEVELS: usize = 10;
/// How a response-stage signal reads in OGR.
const RESPONSE_STAGE: &str = "a response-stage signal, asked about the answer: output guardrail conditions read it (signals.<name>), routing rules cannot; the import creates no guardrail";
/// Decision algorithms that import as a model router refining the rule.
const ROUTER_ALGORITHMS: [&str; 3] = ["multi_factor", "systemone", "escalate"];

/// A router id from its rule's id: `[A-Za-z0-9_-]`, at most 64 characters
/// (a long one ends in a hash of the whole).
fn router_id(rule_id: &str) -> String {
    let id: String = rule_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if id.len() <= 64 {
        return id;
    }
    format!("{}-{:08x}", &id[..55], fnv(rule_id.as_bytes()) as u32)
}

/// How bad a loss is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Nothing changes for routing (e.g. a deployment name, a replay plugin).
    Info,
    /// Imported with different behaviour (approximated).
    Warning,
    /// Not imported: a rule is disabled or an object is left out.
    Error,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// One thing that did not import as it was.
#[derive(Debug, Clone, PartialEq)]
pub struct Loss {
    /// Where in the source (`recipes[default].decisions[code].algorithm`).
    pub path: String,
    /// What (`algorithm multi_factor`).
    pub item: String,
    pub reason: String,
    pub severity: Severity,
}

impl Loss {
    pub fn to_json(&self) -> Value {
        json!({"path": self.path, "item": self.item, "reason": self.reason, "severity": self.severity.as_str()})
    }
}

/// Import options.
#[derive(Debug, Clone)]
pub struct Options {
    /// The import's name: re-importing under it replaces what it created.
    pub name: String,
    pub scope: String,
    pub scope_id: String,
    /// vLLM Semantic Router model name → OGR `provider/model`.
    pub model_map: BTreeMap<String, String>,
    /// The first rule's priority.
    pub priority_base: i64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            name: "default".into(),
            scope: "global".into(),
            scope_id: String::new(),
            model_map: BTreeMap::new(),
            priority_base: 1000,
        }
    }
}

/// What the gateway already has.
#[derive(Debug, Clone, Default)]
pub struct Existing {
    pub signals: Vec<Map<String, Value>>,
    pub projections: Vec<Map<String, Value>>,
    pub rules: Vec<Map<String, Value>>,
    /// Model routers.
    pub routers: Vec<Map<String, Value>>,
    /// Provider names.
    pub providers: Vec<String>,
}

/// A numeric predicate (`gte`, `gt`, `lte`, `lt`): CEL comparisons.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pred(pub Vec<(&'static str, f64)>);

impl Pred {
    fn parse(v: Option<&Y>) -> Option<Self> {
        let v = v?;
        let mut out = Vec::new();
        for (k, op) in [("gte", ">="), ("gt", ">"), ("lte", "<="), ("lt", "<")] {
            if let Some(x) = v.get(k).and_then(num) {
                out.push((op, x));
            }
        }
        (!out.is_empty()).then_some(Self(out))
    }

    fn cel(&self, lhs: &str) -> String {
        self.0
            .iter()
            .map(|(op, x)| format!("{lhs} {op} {}", float(*x)))
            .collect::<Vec<_>>()
            .join(" && ")
    }

    /// The lowest value that satisfies it (for probe stubs).
    pub fn satisfying(&self) -> f64 {
        let mut lo = f64::NEG_INFINITY;
        for (op, x) in &self.0 {
            match *op {
                ">=" => lo = lo.max(*x),
                ">" => lo = lo.max(*x + 1e-6),
                _ => {}
            }
        }
        if lo.is_finite() { lo } else { 0.0 }
    }
}

/// How an upstream signal (type, name) reads in OGR.
#[derive(Debug, Clone, PartialEq)]
pub enum Realized {
    /// A choice signal; a leaf without a label matches any of `labels`
    /// (any answer when empty).
    Choice {
        signal: String,
        labels: Vec<String>,
        pred: Option<Pred>,
    },
    /// A predicate signal; `pred` compares its probability (`<name>_p`)
    /// instead of the signal's own threshold.
    Predicate { signal: String, pred: Option<Pred> },
    /// A score signal compared with `pred`.
    Score { signal: String, pred: Option<Pred> },
    /// A set signal (a list of selected labels, each label its own
    /// predicate). A leaf without a label matches when one of `counted` is
    /// selected (any of `labels` when empty); with `pred` (upstream's
    /// per-label probability floor) a label matches when its probability
    /// (`<name>_p[label]`) satisfies it, as upstream reads it.
    Set {
        signal: String,
        labels: Vec<String>,
        counted: Vec<String>,
        pred: Option<Pred>,
    },
    /// CEL over content facts.
    Cel(String),
    /// A projection output (`projections.<name>`).
    Projection(String),
    /// Not imported.
    Lost(String),
}

/// The import: documents to store, what to remove, and the losses.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub origin: String,
    pub signals: Vec<Map<String, Value>>,
    pub projections: Vec<Map<String, Value>>,
    pub rules: Vec<Map<String, Value>>,
    /// Model routers that refine a rule's choice (a decision's selection
    /// algorithm): each takes the requests its rule routed
    /// (`routing_rule == "<rule id>"`).
    pub routers: Vec<Map<String, Value>>,
    /// Signals, projections (by name), rules and routers (by id) of an
    /// earlier import under the same name that this one does not keep.
    pub remove_signals: Vec<String>,
    pub remove_projections: Vec<String>,
    pub remove_rules: Vec<String>,
    pub remove_routers: Vec<String>,
    pub losses: Vec<Loss>,
    /// Upstream `(leaf type, name)` → how it reads (for probes and the report).
    /// Keyed by (recipe, leaf type, name): recipes are isolated upstream.
    pub realized: BTreeMap<(String, String, String), Realized>,
    /// Upstream `recipe/decision` → OGR rule name.
    pub rule_names: BTreeMap<String, String>,
}

impl Plan {
    pub fn to_json(&self) -> Value {
        let count = |s: Severity| self.losses.iter().filter(|l| l.severity == s).count();
        json!({
            "origin": self.origin,
            "signals": self.signals,
            "projections": self.projections,
            "rules": self.rules,
            "routers": self.routers,
            "remove": {
                "signals": self.remove_signals,
                "projections": self.remove_projections,
                "rules": self.remove_rules,
                "routers": self.remove_routers,
            },
            "report": {
                "losses": self.losses.iter().map(Loss::to_json).collect::<Vec<_>>(),
                "errors": count(Severity::Error),
                "warnings": count(Severity::Warning),
                "infos": count(Severity::Info),
            },
        })
    }

    /// A human report.
    pub fn text(&self) -> String {
        let mut out = format!(
            "vLLM Semantic Router import {}: {} signal(s), {} projection(s), {} rule(s), {} model router(s)",
            self.origin,
            self.signals.len(),
            self.projections.len(),
            self.rules.len(),
            self.routers.len()
        );
        let removed = self.remove_signals.len()
            + self.remove_projections.len()
            + self.remove_rules.len()
            + self.remove_routers.len();
        if removed > 0 {
            out.push_str(&format!(
                "; {removed} object(s) of the previous import removed"
            ));
        }
        out.push('\n');
        for r in &self.rules {
            out.push_str(&format!(
                "  rule {:>5} {}{} → {}\n",
                r["priority"],
                r["name"].as_str().unwrap_or(""),
                if r["enabled"] == json!(false) {
                    " (disabled)"
                } else {
                    ""
                },
                r["targets"]
                    .as_array()
                    .and_then(|t| t.first())
                    .map(|t| {
                        let p = t["provider"].as_str().unwrap_or("");
                        let m = t["model"].as_str().unwrap_or("");
                        if p.is_empty() {
                            m.to_string()
                        } else {
                            format!("{p}/{m}")
                        }
                    })
                    .unwrap_or_else(|| "(keeps the route)".into())
            ));
        }
        for r in &self.routers {
            out.push_str(&format!(
                "  router {} {}{}: {} candidate(s)\n",
                r["classifier"].as_str().unwrap_or(""),
                r["name"].as_str().unwrap_or(""),
                if r["routing"]["enabled"] == json!(false) {
                    " (disabled)"
                } else {
                    ""
                },
                r["targets"].as_array().map_or(0, Vec::len)
            ));
        }
        if self.losses.is_empty() {
            out.push_str("Nothing was lost.\n");
            return out;
        }
        out.push_str(&format!("{} loss(es):\n", self.losses.len()));
        let mut losses: Vec<&Loss> = self.losses.iter().collect();
        losses.sort_by_key(|l| std::cmp::Reverse(l.severity));
        for l in losses {
            out.push_str(&format!(
                "  [{}] {}: {}: {}\n",
                l.severity.as_str(),
                l.path,
                l.item,
                l.reason
            ));
        }
        out
    }
}

// ================================================================ helpers

fn num(v: &Y) -> Option<f64> {
    v.as_f64().or_else(|| v.as_i64().map(|i| i as f64))
}

/// A label's key: a string, or `{key, description}`.
fn label_key(v: &Y) -> &str {
    v.as_str().unwrap_or_else(|| s(v, "key"))
}

fn s<'a>(v: &'a Y, k: &str) -> &'a str {
    v.get(k).and_then(Y::as_str).unwrap_or("")
}

fn seq<'a>(v: &'a Y, k: &str) -> &'a [Y] {
    v.get(k)
        .and_then(Y::as_sequence)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn strings(v: &Y, k: &str) -> Vec<String> {
    seq(v, k)
        .iter()
        .filter_map(|x| match x {
            Y::String(s) => Some(s.clone()),
            Y::Number(n) => Some(n.to_string()),
            Y::Bool(b) => Some(b.to_string()),
            _ => None,
        })
        .collect()
}

fn to_json(v: &Y) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn float(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{x:.1}")
    } else {
        format!("{x}")
    }
}

/// A CEL string literal.
fn lit(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn list_lit(items: &[String]) -> String {
    format!(
        "[{}]",
        items.iter().map(|i| lit(i)).collect::<Vec<_>>().join(", ")
    )
}

/// FNV-1a, for a stable content hash.
fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// `[a-z][a-z0-9_]*`, at most 64 characters, not ending in `_p`.
pub fn sanitize(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let mut out = out.trim_matches('_').to_string();
    if !out.starts_with(|c: char| c.is_ascii_lowercase()) {
        out = format!("s_{out}");
    }
    out.truncate(60);
    let mut out = out.trim_end_matches('_').to_string();
    if out.ends_with("_p") {
        out.push_str("_x");
    }
    out
}

/// Token counts like `16K`, `1M`, `200000`.
fn tokens(v: Option<&Y>) -> Option<f64> {
    let v = v?;
    if let Some(n) = num(v) {
        return Some(n);
    }
    let t = v.as_str()?.trim().to_ascii_uppercase();
    let (n, mult) = if let Some(n) = t.strip_suffix('K') {
        (n, 1e3)
    } else if let Some(n) = t.strip_suffix('M') {
        (n, 1e6)
    } else {
        (t.as_str(), 1.0)
    };
    n.trim().parse::<f64>().ok().map(|n| n * mult)
}

/// A literal keyword as a regex (upstream quotes it and asks for word
/// boundaries around word-like ends).
fn literal_regex(k: &str) -> String {
    let mut out = String::new();
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    if word(k.chars().next()) {
        out.push_str(r"\b");
    }
    for c in k.chars() {
        if r"\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    if word(k.chars().next_back()) {
        out.push_str(r"\b");
    }
    out
}

// ================================================================ importer

struct Importer<'a> {
    opts: &'a Options,
    existing: &'a Existing,
    origin: String,
    plan: Plan,
    /// Signal names in use (by others, or allocated here).
    signal_names: BTreeSet<String>,
    projection_names: BTreeSet<String>,
    /// Preset id → the signal that serves it.
    presets: BTreeMap<String, String>,
    multi: bool,
    /// The recipe being imported.
    recipe: String,
    /// `providers.models[]` name → description (a candidate's description).
    model_descriptions: BTreeMap<String, String>,
    /// `global.router.learning` is on (`enabled: true`, adaptation not disabled).
    learning_on: bool,
}

/// Upstream's decision adaptation mode (`DecisionAdaptationsConfig.AdaptationMode`):
/// `adaptations.mode` (default `apply`; `bypass` wins), narrowed by
/// `adaptations.adaptation.mode` (an `apply` under `observe` stays `observe`).
fn adaptation_mode(ad: Option<&Y>) -> &str {
    let Some(ad) = ad else { return "apply" };
    let decision = match s(ad, "mode") {
        "" => "apply",
        m => m,
    };
    if decision == "bypass" {
        return decision;
    }
    match ad.get("adaptation").map(|a| s(a, "mode")).unwrap_or("") {
        "" => decision,
        "apply" if decision == "observe" => decision,
        m => m,
    }
}

/// Whether a stored object belongs to the import named `name`.
pub fn owned_by(doc: &Map<String, Value>, name: &str) -> bool {
    doc.get("origin")
        .and_then(Value::as_str)
        .is_some_and(|o| o.starts_with(&format!("{ORIGIN_PREFIX}{name}@")))
}

/// Plan the import of a config (YAML text).
pub fn plan(yaml: &str, opts: &Options, existing: &Existing) -> Result<Plan, String> {
    let root: Y = serde_yaml::from_str(yaml).map_err(|e| format!("invalid YAML: {e}"))?;
    if !root.is_mapping() {
        return Err("a vLLM Semantic Router config is a YAML mapping".into());
    }
    if root.get("recipes").and_then(Y::as_sequence).is_none() {
        return Err("no recipes: this does not look like a vLLM Semantic Router v0.5 config (recipes[].signals / decisions)".into());
    }
    let name = opts.name.trim();
    if name.is_empty() || name.len() > 64 || name.contains('@') {
        return Err("name must be 1 to 64 characters without '@'".into());
    }
    let origin = format!("{ORIGIN_PREFIX}{name}@{:08x}", fnv(yaml.as_bytes()) as u32);
    let mut imp = Importer {
        opts,
        existing,
        origin: origin.clone(),
        plan: Plan {
            origin,
            ..Default::default()
        },
        signal_names: existing
            .signals
            .iter()
            .filter(|d| !owned_by(d, name))
            .filter_map(|d| d.get("name").and_then(Value::as_str).map(String::from))
            .collect(),
        projection_names: BTreeSet::new(),
        presets: BTreeMap::new(),
        multi: false,
        recipe: String::new(),
        model_descriptions: BTreeMap::new(),
        learning_on: false,
    };
    // Projections share one CEL namespace with their bands.
    for d in existing.projections.iter().filter(|d| !owned_by(d, name)) {
        let p = ogr_signals::projections::Projection::compile(d);
        imp.projection_names
            .extend(crate::projections::cel_names(&p));
    }
    // Presets the gateway already serves are reused.
    for d in existing.signals.iter().filter(|d| !owned_by(d, name)) {
        if let (Some(p), Some(n)) = (
            d.get("preset").and_then(Value::as_str),
            d.get("name").and_then(Value::as_str),
        ) && d.get("enabled").and_then(Value::as_bool) != Some(false)
        {
            // A request-stage preset asked on the answer serves only that.
            let on_answer = d.get("stage") == Some(&json!("response"))
                && crate::signals::preset(p)
                    .is_some_and(|d| d.get("stage") != Some(&json!("response")));
            let key = if on_answer {
                format!("{p}:response")
            } else {
                p.to_string()
            };
            imp.presets.entry(key).or_insert(n.to_string());
        }
    }
    imp.run(&root);
    let mut plan = imp.plan;
    let keep_signals: BTreeSet<&str> = plan
        .signals
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    let keep_projections: BTreeSet<&str> = plan
        .projections
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    let keep_rules: BTreeSet<&str> = plan.rules.iter().filter_map(|d| d["id"].as_str()).collect();
    let keep_routers: BTreeSet<&str> = plan
        .routers
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    let old = |docs: &[Map<String, Value>], key: &str, keep: &BTreeSet<&str>| -> Vec<String> {
        docs.iter()
            .filter(|d| owned_by(d, name))
            .filter_map(|d| d.get(key).and_then(Value::as_str))
            .filter(|k| !keep.contains(k))
            .map(String::from)
            .collect()
    };
    plan.remove_signals = old(&existing.signals, "name", &keep_signals);
    plan.remove_projections = old(&existing.projections, "name", &keep_projections);
    plan.remove_rules = old(&existing.rules, "id", &keep_rules);
    plan.remove_routers = old(&existing.routers, "id", &keep_routers);
    Ok(plan)
}

impl Importer<'_> {
    fn got(&self, leaf: &str, name: &str) -> Option<Realized> {
        self.plan
            .realized
            .get(&(self.recipe.clone(), leaf.to_string(), name.to_string()))
            .cloned()
    }

    fn put(&mut self, leaf: &str, name: &str, r: Realized) {
        self.plan
            .realized
            .insert((self.recipe.clone(), leaf.to_string(), name.to_string()), r);
    }

    fn loss(
        &mut self,
        path: impl Into<String>,
        item: impl Into<String>,
        reason: impl Into<String>,
        severity: Severity,
    ) {
        self.plan.losses.push(Loss {
            path: path.into(),
            item: item.into(),
            reason: reason.into(),
            severity,
        });
    }

    fn signal_name(&mut self, wanted: &str) -> String {
        let base = sanitize(wanted);
        let mut name = base.clone();
        let mut i = 2;
        while self.signal_names.contains(&name) {
            name = format!("{base}_{i}");
            i += 1;
        }
        self.signal_names.insert(name.clone());
        name
    }

    fn projection_name(&mut self, wanted: &str) -> String {
        let base = sanitize(wanted);
        let mut name = base.clone();
        let mut i = 2;
        while self.projection_names.contains(&name) {
            name = format!("{base}_{i}");
            i += 1;
        }
        self.projection_names.insert(name.clone());
        name
    }

    fn run(&mut self, root: &Y) {
        let recipes = seq(root, "recipes");
        self.multi = recipes.len() > 1;
        // Entrypoints: recipe → model names.
        let mut entry: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (i, e) in seq(root, "entrypoints").iter().enumerate() {
            let r = s(e, "recipe");
            let r = if r.is_empty() { "default" } else { r };
            entry
                .entry(r.to_string())
                .or_default()
                .extend(strings(e, "model_names"));
            for k in ["review_model", "memory_model", "allow_lossy_translation"] {
                if e.get(k).is_some() {
                    self.loss(
                        format!("entrypoints[{i}]"),
                        k,
                        "OGR has no per-entrypoint review or memory model",
                        Severity::Info,
                    );
                }
            }
        }
        self.global(root);
        for m in root
            .get("providers")
            .map(|p| seq(p, "models"))
            .unwrap_or(&[])
        {
            let d = s(m, "description");
            if !s(m, "name").is_empty() && !d.is_empty() {
                self.model_descriptions
                    .insert(s(m, "name").to_string(), d.to_string());
            }
        }
        let defaults = root.get("providers").and_then(|p| p.get("defaults"));
        let mut rules = Vec::new();
        for r in recipes {
            rules.extend(self.recipe(r, entry.get(s(r, "name")).cloned(), defaults));
        }
        // Number the rules in order from the base, skipping priorities others hold.
        let scope = self.opts.scope.clone();
        let taken: BTreeSet<i64> = self
            .existing
            .rules
            .iter()
            .filter(|d| !owned_by(d, self.opts.name.trim()))
            .filter(|d| {
                let sc = d
                    .get("scope")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("global");
                sc == scope
                    && d.get("scope_id").and_then(Value::as_str).unwrap_or("") == self.opts.scope_id
            })
            .filter_map(|d| d.get("priority").and_then(Value::as_i64))
            .collect();
        let mut p = self.opts.priority_base;
        for mut r in rules {
            while taken.contains(&p) {
                p += 1;
            }
            r.insert("priority".into(), json!(p));
            p += 1;
            self.plan.rules.push(r);
        }
        // Routers, in their rules' order. Each takes only the requests its
        // rule routed, so the order among them does not matter; a
        // priority must still be free in the scope.
        let taken: BTreeSet<i64> = self
            .existing
            .routers
            .iter()
            .filter(|d| !owned_by(d, self.opts.name.trim()))
            .filter_map(|d| d.get("routing").and_then(Value::as_object))
            .filter(|r| {
                let sc = r
                    .get("scope")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("global");
                sc == scope
                    && (sc == "global"
                        || r.get("scope_id").and_then(Value::as_str).unwrap_or("")
                            == self.opts.scope_id)
            })
            .filter_map(|r| r.get("priority").and_then(Value::as_i64))
            .collect();
        let mut p = self.opts.priority_base.max(0);
        for r in &mut self.plan.routers {
            while taken.contains(&p) {
                p += 1;
            }
            r["routing"]["priority"] = json!(p);
            p += 1;
        }
    }

    fn global(&mut self, root: &Y) {
        let Some(g) = root.get("global") else { return };
        for (i, p) in seq(g, "plugins").iter().enumerate() {
            let t = s(p, "type");
            if t == "router_replay" {
                self.loss(format!("global.plugins[{i}]"), "router_replay", "OGR records the decision trace in every request log (log_metadata.ogr_decision)", Severity::Info);
            } else {
                self.loss(
                    format!("global.plugins[{i}]"),
                    t,
                    "global plugins are not imported; add the actions to the rules that need them",
                    Severity::Warning,
                );
            }
        }
        if let Some(l) = g.get("router").and_then(|r| r.get("learning")) {
            let on = |v: Option<&Y>| v.and_then(|v| v.get("enabled")).and_then(Y::as_bool);
            // Upstream: learning runs when `enabled: true` and the adaptation is not
            // `enabled: false`.
            let ad = l.get("adaptation");
            self.learning_on = on(Some(l)) == Some(true) && on(ad) != Some(false);
            if self.learning_on {
                self.loss(
                    "global.router.learning.adaptation",
                    "adaptation",
                    "router learning maps to learning.mode on the model routers of multi_factor and systemone decisions (its candidates are the decision's models; apply → enforce, observe → observe, bypass → off); decisions imported as plain rules (one target) or escalate routers do not learn. Priors, sample minimum and forgetting are OGR's defaults (upstream has no settings for them)",
                    Severity::Info,
                );
                let strategy = ad.map(|a| s(a, "strategy")).unwrap_or("");
                if !strategy.is_empty() && strategy != "routing_sampling" {
                    self.loss(
                        "global.router.learning.adaptation.strategy",
                        strategy,
                        "only routing_sampling (Beta/Thompson over outcomes) is ported: the routers learn with it",
                        Severity::Warning,
                    );
                }
                let set = ad.map(|a| s(a, "candidate_set")).unwrap_or("");
                if matches!(set, "tier" | "global") {
                    self.loss(
                        "global.router.learning.adaptation.candidate_set",
                        set,
                        "OGR learns among a router's candidates (the decision's models) only: there is no tier or deployment-wide candidate set",
                        Severity::Warning,
                    );
                }
            }
            if l.get("state_store").is_some_and(|v| !v.is_null()) {
                self.loss(
                    "global.router.learning.state_store",
                    "state_store",
                    "OGR keeps learning counts per node and shares them over the cluster (topic routing_learning): there is no Redis state store",
                    Severity::Info,
                );
            }
            if l.get("protection")
                .and_then(|p| p.get("release"))
                .is_some_and(|r| !r.is_null() && on(Some(r)) != Some(false))
            {
                self.loss(
                    "global.router.learning.protection.release",
                    "release",
                    "protection release (a request header asking for a fresh decision) is not ported: OGR's session routing releases a pin after its idle timeout",
                    Severity::Info,
                );
            }
            if let Some(p) = l.get("protection").filter(|p| on(Some(p)) != Some(false)) {
                let t = p.get("tuning").cloned().unwrap_or(Y::Null);
                let mut sr = Map::new();
                sr.insert("enabled".into(), json!(true));
                if let Some(x) = t.get("switch_margin").and_then(num) {
                    sr.insert("switch_margin".into(), json!(x.clamp(0.0, 1.0)));
                }
                if let Some(x) = t.get("idle_timeout_seconds").and_then(Y::as_u64) {
                    sr.insert("idle_timeout_seconds".into(), json!(x.min(86_400)));
                }
                self.loss(
                    "global.router.learning.protection",
                    "protection",
                    format!(
                        "session protection is gateway-wide in OGR and the import does not change the gateway config: set client_config.session_routing to {} (stability_weight, min_turns_before_switch, progress gates and cache economics are not ported)",
                        Value::Object(sr)
                    ),
                    Severity::Info,
                );
            }
        }
    }

    fn recipe(
        &mut self,
        r: &Y,
        models: Option<Vec<String>>,
        defaults: Option<&Y>,
    ) -> Vec<Map<String, Value>> {
        let recipe = s(r, "name").to_string();
        let recipe = if recipe.is_empty() {
            "default".to_string()
        } else {
            recipe
        };
        let path = format!("recipes[{recipe}]");
        self.recipe = recipe.clone();
        if s(r, "strategy") == "confidence" {
            self.loss(
                format!("{path}.strategy"),
                "confidence",
                "imported as priority order: OGR evaluates rules first match by priority",
                Severity::Warning,
            );
        }
        if let Some(req) = r.get("candidate_requirements") {
            if s(req, "context") == "known_limits" {
                self.loss(
                    format!("{path}.candidate_requirements.context"),
                    "known_limits",
                    "OGR's context-window admission is gateway-wide and the import does not change the gateway config: set client_config.context_admission to {\"enabled\": true} (a route without a known window is admitted, not left out)",
                    Severity::Info,
                );
            }
            if !s(req, "capabilities").is_empty() {
                self.loss(
                    format!("{path}.candidate_requirements.capabilities"),
                    s(req, "capabilities"),
                    "not imported: OGR does not filter candidates by declared capabilities",
                    Severity::Info,
                );
            }
        }
        for k in ["model_bindings", "fallback"] {
            if r.get(k).is_some() {
                self.loss(
                    format!("{path}.{k}"),
                    k,
                    "not imported: OGR has no recipe-level equivalent",
                    Severity::Info,
                );
            }
        }
        let models = models.unwrap_or_default();
        let reachable = !models.is_empty();
        if !reachable {
            self.loss(
                &path,
                "entrypoints",
                "no entrypoint names this recipe; its rules are imported disabled",
                Severity::Warning,
            );
        }
        let prefix = if self.multi {
            format!("{recipe}_")
        } else {
            String::new()
        };
        if let Some(sig) = r.get("signals") {
            self.signals(&path, sig, &prefix);
        }
        if let Some(p) = r.get("projections") {
            self.projections(&path, p, &prefix);
        }
        let guard = if models.is_empty() {
            None
        } else {
            Some(format!(
                "(provider == \"\" ? model : provider + \"/\" + model) in {}",
                list_lit(&models)
            ))
        };
        let recipe_plugins: Vec<Y> = seq(r, "plugins").to_vec();
        for (i, p) in recipe_plugins.iter().enumerate() {
            if s(p, "type") == "router_replay" {
                self.loss(
                    format!("{path}.plugins[{i}]"),
                    "router_replay",
                    "OGR records the decision trace in every request log",
                    Severity::Info,
                );
            } else {
                self.loss(
                    format!("{path}.plugins[{i}]"),
                    s(p, "type"),
                    "recipe plugins are not imported",
                    Severity::Warning,
                );
            }
        }
        // Upstream's selection order.
        let mut ds: Vec<&Y> = seq(r, "decisions").iter().collect();
        let catch_all = |d: &Y| match d.get("rules") {
            None | Some(Y::Null) => true,
            Some(n) => {
                n.get("operator").is_some()
                    && seq(n, "conditions").is_empty()
                    && s(n, "operator").eq_ignore_ascii_case("AND")
            }
        };
        ds.sort_by(|a, b| {
            let tier = |d: &Y| d.get("tier").and_then(Y::as_i64).unwrap_or(0);
            let prio = |d: &Y| d.get("priority").and_then(num).unwrap_or(0.0);
            tier(a)
                .cmp(&tier(b))
                .then(catch_all(a).cmp(&catch_all(b)))
                .then(
                    prio(b)
                        .partial_cmp(&prio(a))
                        .unwrap_or(std::cmp::Ordering::Equal),
                )
                .then(s(a, "name").cmp(s(b, "name")))
        });
        let mut out = Vec::new();
        for d in ds {
            if let Some(rule) =
                self.decision(&recipe, &path, d, guard.as_deref(), reachable, defaults)
            {
                out.push(rule);
            }
        }
        if let Some(model) = defaults.map(|d| s(d, "model")).filter(|m| !m.is_empty()) {
            let dpath = "providers.defaults".to_string();
            let mut rule = Map::new();
            let name = format!(
                "{}defaults",
                if self.multi {
                    format!("{recipe}:")
                } else {
                    String::new()
                }
            );
            self.base_rule(
                &mut rule,
                &recipe,
                "__defaults",
                &name,
                "The recipe's default model: every request no decision matched.",
            );
            rule.insert(
                "cel_expression".into(),
                json!(guard.clone().unwrap_or_default()),
            );
            let (targets, _) = self.targets(&dpath, &[model.to_string()], &[]);
            rule.insert("targets".into(), json!(targets));
            let effort = defaults.map(|d| s(d, "reasoning_effort")).unwrap_or("");
            if !effort.is_empty() {
                rule.insert(
                    "actions".into(),
                    json!([{"type": "request_params", "set": {"reasoning_effort": effort}}]),
                );
            }
            rule.insert("enabled".into(), json!(reachable));
            out.push(rule);
        }
        out
    }

    fn base_rule(
        &mut self,
        rule: &mut Map<String, Value>,
        recipe: &str,
        decision: &str,
        name: &str,
        description: &str,
    ) {
        let id = format!(
            "vllm-sr.{}.{}.{}",
            sanitize(&self.opts.name),
            sanitize(recipe),
            sanitize(decision)
        );
        rule.insert("id".into(), json!(id));
        rule.insert("name".into(), json!(name));
        let mut description: String = description.chars().take(500).collect();
        if description.is_empty() {
            description = format!("Imported from vLLM Semantic Router recipe {recipe}.");
        }
        rule.insert("description".into(), json!(description));
        rule.insert("scope".into(), json!(self.opts.scope));
        if !self.opts.scope_id.is_empty() {
            rule.insert("scope_id".into(), json!(self.opts.scope_id));
        }
        rule.insert("origin".into(), json!(self.origin));
        self.plan
            .rule_names
            .insert(format!("{recipe}/{decision}"), name.to_string());
    }

    // ------------------------------------------------------------ models

    fn resolve(&mut self, path: &str, model: &str) -> (String, String) {
        if let Some(m) = self.opts.model_map.get(model) {
            return match m.split_once('/') {
                Some((p, m)) => (p.to_string(), m.to_string()),
                None => (String::new(), m.clone()),
            };
        }
        if let Some((p, m)) = model.split_once('/')
            && self.existing.providers.iter().any(|x| x == p)
        {
            return (p.to_string(), m.to_string());
        }
        if !self
            .plan
            .losses
            .iter()
            .any(|l| l.item == format!("model {model}"))
        {
            self.loss(path, format!("model {model}"), "no provider of this gateway serves it: the rule asks for the model name as is; map it with --map NAME=provider/model", Severity::Warning);
        }
        (String::new(), model.to_string())
    }

    fn targets(
        &mut self,
        path: &str,
        models: &[String],
        weights: &[Option<f64>],
    ) -> (Vec<Value>, Vec<String>) {
        let weighted = weights.iter().any(Option::is_some);
        let mut targets = Vec::new();
        let mut fallbacks = Vec::new();
        for (i, m) in models.iter().enumerate() {
            let (p, m) = self.resolve(path, m);
            if i == 0 || weighted {
                let w = weights.get(i).copied().flatten().unwrap_or(1.0);
                targets.push(json!({"provider": p, "model": m, "weight": w}));
            } else {
                fallbacks.push(if p.is_empty() { m } else { format!("{p}/{m}") });
            }
        }
        (targets, fallbacks)
    }

    // ------------------------------------------------------------ decisions

    #[allow(clippy::too_many_arguments)]
    fn decision(
        &mut self,
        recipe: &str,
        rpath: &str,
        d: &Y,
        guard: Option<&str>,
        reachable: bool,
        defaults: Option<&Y>,
    ) -> Option<Map<String, Value>> {
        let dname = s(d, "name").to_string();
        let path = format!("{rpath}.decisions[{dname}]");
        let name = if self.multi {
            format!("{recipe}:{dname}")
        } else {
            dname.clone()
        };
        let mut rule = Map::new();
        self.base_rule(&mut rule, recipe, &dname, &name, s(d, "description"));
        let mut enabled = reachable;
        // Condition.
        let mut lost = Vec::new();
        let tree = match d.get("rules") {
            None | Some(Y::Null) => None,
            Some(n) => self.node(n, &mut lost),
        };
        if !lost.is_empty() {
            enabled = false;
            self.loss(
                format!("{path}.rules"),
                lost.join(", "),
                "conditions that did not import; the rule is imported disabled",
                Severity::Error,
            );
        }
        let expr = match (guard, tree) {
            (Some(g), Some(t)) => format!("{g} && {t}"),
            (Some(g), None) => g.to_string(),
            (None, Some(t)) => t,
            (None, None) => String::new(),
        };
        rule.insert("cel_expression".into(), json!(expr));
        if let Some(u) = d
            .get("rules")
            .map(|n| s(n, "on_unknown"))
            .filter(|u| !u.is_empty())
        {
            let u = match u {
                "fail_request" => "reject",
                other => other,
            };
            rule.insert("on_unknown".into(), json!(u));
            if u == "reject" {
                self.loss(format!("{path}.rules.on_unknown"), "fail_request", "OGR rejects when the rule is reached in priority order, not when any decision is unknown", Severity::Info);
            }
        }
        // Targets.
        let refs = seq(d, "modelRefs");
        let mut models: Vec<String> = refs
            .iter()
            .map(|m| s(m, "model").to_string())
            .filter(|m| !m.is_empty())
            .collect();
        let mut weights: Vec<Option<f64>> =
            refs.iter().map(|m| m.get("weight").and_then(num)).collect();
        if let Some(a) = d.get("action") {
            if s(a, "type") == "route" && !s(a, "destination").is_empty() {
                models = vec![s(a, "destination").to_string()];
                weights = vec![None];
            } else {
                self.loss(
                    format!("{path}.action"),
                    s(a, "type"),
                    "not imported",
                    Severity::Warning,
                );
            }
        }
        let alg = d.get("algorithm").map(|a| s(a, "type")).unwrap_or("static");
        match alg {
            "" | "static" => {}
            "random" => weights = models.iter().map(|_| Some(1.0)).collect(),
            // A model router refines the rule's choice (below).
            a if ROUTER_ALGORITHMS.contains(&a) => {}
            other => self.loss(format!("{path}.algorithm"), other, "multi-call executors (fusion, workflows, remom, ratings) are not ported: the first model is the target and the others are fallbacks", Severity::Warning),
        }
        let (targets, fallbacks) = self.targets(&path, &models, &weights);
        rule.insert("targets".into(), json!(targets));
        if !fallbacks.is_empty() {
            rule.insert("fallbacks".into(), json!(fallbacks));
        }
        let learning = self.learning_mode(&path, d, alg);
        if let Some(p) = d.get("adaptations").and_then(|ad| ad.get("protection"))
            && (p.get("switch_margin").is_some() || p.get("stability_weight").is_some())
        {
            self.loss(
                format!("{path}.adaptations.protection"),
                "protection",
                format!(
                    "OGR's session switch margin is gateway-wide (client_config.session_routing.switch_margin{}), not per decision",
                    p.get("switch_margin")
                        .and_then(num)
                        .map(|x| format!(" = {}", float(x)))
                        .unwrap_or_default()
                ),
                Severity::Info,
            );
        }
        for k in [
            "retention",
            "output",
            "fallback",
            "reliability",
            "candidateIterations",
            "output_contract",
            "output_contract_spec",
            "annotations",
        ] {
            if d.get(k).is_some() {
                let (why, sev) = match k {
                    "fallback" | "reliability" => (
                        "retries come from the provider's network config and the rule's fallbacks",
                        Severity::Info,
                    ),
                    "annotations" => ("not imported", Severity::Info),
                    "output" => (
                        "generation outputs (images) are not routed by rules",
                        Severity::Warning,
                    ),
                    _ => ("not imported", Severity::Warning),
                };
                self.loss(format!("{path}.{k}"), k, why, sev);
            }
        }
        // Actions.
        let mut actions: Vec<Value> = Vec::new();
        for (i, p) in seq(d, "plugins").iter().enumerate() {
            if let Some(a) = self.plugin(&format!("{path}.plugins[{i}]"), p) {
                actions.push(a);
            }
        }
        // Reasoning effort of the first model.
        if let Some(first) = refs.first()
            && first.get("use_reasoning").and_then(Y::as_bool) == Some(true)
        {
            let effort = Some(s(first, "reasoning_effort"))
                .filter(|e| !e.is_empty())
                .or_else(|| {
                    defaults
                        .map(|d| s(d, "reasoning_effort"))
                        .filter(|e| !e.is_empty())
                });
            if let Some(effort) = effort {
                if let Some(rp) = actions.iter_mut().find(|a| a["type"] == "request_params") {
                    rp["set"]["reasoning_effort"] = json!(effort);
                } else {
                    actions.push(
                        json!({"type": "request_params", "set": {"reasoning_effort": effort}}),
                    );
                }
            }
        }
        if !actions.is_empty() {
            if let Err(e) = crate::actions::validate(Some(&Value::Array(actions.clone()))) {
                self.loss(
                    format!("{path}.plugins"),
                    "actions",
                    format!("not imported: {e}"),
                    Severity::Error,
                );
            } else {
                rule.insert("actions".into(), Value::Array(actions));
            }
        }
        rule.insert("enabled".into(), json!(enabled));
        if let Err(e) = crate::routing::validate_expression(&expr) {
            self.loss(
                &path,
                "rules",
                format!("the generated CEL does not compile ({e}); the rule is imported disabled"),
                Severity::Error,
            );
            rule.insert("enabled".into(), json!(false));
        }
        if ROUTER_ALGORITHMS.contains(&alg) {
            self.router(&path, d, &rule, &models, learning);
        }
        Some(rule)
    }

    /// The `learning.mode` of the model router a decision imports as (algorithm `alg`):
    /// upstream's adaptation mode when `global.router.learning` is on (`apply` →
    /// enforce, `observe` → observe, `bypass` → off), else off. Reports what does not
    /// map: a decision that does not import as a learning router, a tier or global
    /// candidate set.
    fn learning_mode(&mut self, path: &str, d: &Y, alg: &str) -> ogr_signals::learning::Mode {
        use ogr_signals::learning::Mode;
        let ad = d.get("adaptations").filter(|a| !a.is_null());
        let mode = adaptation_mode(ad);
        let learns = matches!(alg, "multi_factor" | "systemone");
        let apath = format!("{path}.adaptations");
        // A decision that asks for a mode it does not get (no mode: the global note says it).
        let explicit = ad.is_some_and(|a| {
            !s(a, "mode").is_empty()
                || a.get("adaptation")
                    .is_some_and(|x| !s(x, "mode").is_empty())
        });
        if explicit && mode != "bypass" {
            if !self.learning_on {
                self.loss(
                    &apath,
                    "adaptation",
                    "global.router.learning (or its adaptation) is off: this decision does not learn",
                    Severity::Info,
                );
            } else if !learns {
                self.loss(
                    &apath,
                    "adaptation",
                    "the decision imports as a plain rule (one target, the other models fallbacks) or an escalate router, which do not learn: its adaptation is not applied",
                    Severity::Info,
                );
            }
        }
        if !self.learning_on || !learns {
            return Mode::Off;
        }
        // A candidate set the decision inherits is reported once, globally.
        let set = ad
            .and_then(|a| a.get("adaptation"))
            .map(|a| s(a, "candidate_set"))
            .unwrap_or("");
        if mode != "bypass" && matches!(set, "tier" | "global") {
            self.loss(
                format!("{apath}.adaptation.candidate_set"),
                set,
                "OGR learns among the router's candidates (the decision's models) only: there is no tier or deployment-wide candidate set",
                Severity::Warning,
            );
        }
        match mode {
            "apply" => Mode::Enforce,
            "observe" => Mode::Observe,
            "bypass" => Mode::Off,
            other => {
                self.loss(
                    &apath,
                    format!("mode {other}"),
                    "not an adaptation mode (apply, observe, bypass): learning is off",
                    Severity::Warning,
                );
                Mode::Off
            }
        }
    }

    // ------------------------------------------------------------ selection

    /// A model router for a decision's selection algorithm (`multi_factor`,
    /// `systemone`, `escalate`): its candidates are the decision's models,
    /// and it takes the requests the decision's rule routed. The rule keeps
    /// the first model as its target and the others as fallbacks, so the
    /// route stands where the router does not choose.
    fn router(
        &mut self,
        path: &str,
        d: &Y,
        rule: &Map<String, Value>,
        models: &[String],
        learning: ogr_signals::learning::Mode,
    ) {
        let a = d.get("algorithm").cloned().unwrap_or(Y::Null);
        let alg = s(&a, "type");
        let apath = format!("{path}.algorithm");
        let rule_id = rule["id"].as_str().unwrap_or("").to_string();
        let rule_name = rule["name"].as_str().unwrap_or("").to_string();
        let block = a.get(alg).cloned().unwrap_or(Y::Null);
        let (classifier, block_name, block) = match alg {
            "multi_factor" => (
                "multi_factor",
                "multi_factor",
                self.multi_factor_block(&apath, &block),
            ),
            "systemone" => ("targets", "system_one", self.targets_block(&apath, &block)),
            _ => match self.escalate_block(&apath, &a, &block) {
                Some(b) => ("escalate", "escalate", b),
                None => return,
            },
        };
        if a.get("on_error").is_some() && alg != "escalate" {
            self.loss(
                &apath,
                "on_error",
                "not imported: a router that cannot choose keeps the rule's model",
                Severity::Info,
            );
        }
        // Candidates: the decision's models, as the rule resolved them.
        let named: BTreeMap<String, String> = a
            .get(alg)
            .and_then(|b| b.get("candidates"))
            .and_then(Y::as_mapping)
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.as_str()?.to_string(), v.as_str()?.to_string())))
            .collect();
        let mut targets = Vec::new();
        let mut seen = BTreeSet::new();
        for m in models {
            let (p, model) = self.resolve(path, m);
            let route = crate::modelrouter::candidate_route(&p, &model).to_lowercase();
            if !seen.insert(route) {
                continue;
            }
            if targets.len() == crate::modelrouter::MAX_CANDIDATES {
                self.loss(
                    &apath,
                    format!("model {m}"),
                    format!(
                        "a router has at most {} candidates: left out",
                        crate::modelrouter::MAX_CANDIDATES
                    ),
                    Severity::Warning,
                );
                continue;
            }
            let mut t = Map::new();
            if !p.is_empty() {
                t.insert("provider".into(), json!(p));
            }
            t.insert("model".into(), json!(model));
            let desc = named
                .get(m)
                .or_else(|| self.model_descriptions.get(m))
                .map(|d| d.chars().take(1000).collect::<String>());
            if let Some(desc) = desc.filter(|d| !d.trim().is_empty()) {
                t.insert("description".into(), json!(desc));
            }
            targets.push(Value::Object(t));
        }
        let minimum = a.get("minimum_candidates").and_then(Y::as_u64).unwrap_or(0);
        if !targets.is_empty() && (targets.len() as u64) < minimum {
            self.loss(
                &apath,
                "minimum_candidates",
                format!(
                    "the router has {} candidate(s), fewer than the {minimum} upstream requires; it chooses among them anyway",
                    targets.len()
                ),
                Severity::Info,
            );
        }
        if targets.is_empty() {
            self.loss(
                &apath,
                format!("{alg} candidates"),
                "the decision names no models (upstream binds them from its model catalog): the router is created without candidates; add them, or map the catalog's models",
                Severity::Warning,
            );
        }
        let mut doc = Map::new();
        doc.insert("id".into(), json!(router_id(&rule_id)));
        doc.insert(
            "name".into(),
            json!(format!("vllm-sr:{}/{rule_name}", self.opts.name.trim())),
        );
        doc.insert(
            "description".into(),
            json!(format!(
                "Chooses among the models of the vLLM Semantic Router decision {rule_name} ({alg}): takes the requests routing rule {rule_id} routed."
            )),
        );
        doc.insert("classifier".into(), json!(classifier));
        doc.insert(block_name.into(), block);
        // Escalation changes what the gateway does with every answer (extra
        // model calls, held streams), so an imported escalate router starts
        // off like one created in the console; the user turns it on.
        let mut router_enabled = rule["enabled"].clone();
        if alg == "escalate" && router_enabled == json!(true) {
            router_enabled = json!(false);
            self.loss(
                &apath,
                "escalate router enabled".to_string(),
                "the escalate router is imported switched off, as escalation is off by default in OGR: until it is enabled, the rule's first model answers unchecked. Turn it on in the console (Model routers, the router's switch) or with `ogr model-routers routing <id>` and routing.enabled true",
                Severity::Info,
            );
        }
        let mut routing = Map::new();
        routing.insert("enabled".into(), router_enabled);
        routing.insert("scope".into(), json!(self.opts.scope));
        if self.opts.scope != "global" {
            routing.insert("scope_id".into(), json!(self.opts.scope_id));
        }
        routing.insert(
            "cel_expression".into(),
            json!(format!("routing_rule == {}", lit(&rule_id))),
        );
        routing.insert("priority".into(), json!(0));
        let built = (|| -> Result<Map<String, Value>, String> {
            let mut out = Map::new();
            crate::modelrouter::check_fields(&doc)?;
            for k in ["id", "name", "description"] {
                out.insert(k.into(), doc[k].clone());
            }
            crate::modelrouter::check_identity(&mut out)?;
            out.extend(crate::modelrouter::config_of(&doc)?);
            if learning != ogr_signals::learning::Mode::Off {
                let c = ogr_signals::learning::Config {
                    mode: learning,
                    ..Default::default()
                };
                out.insert("learning".into(), c.to_value());
                crate::modelrouter::check_learning(&mut out)?;
            }
            // The complexity classifier's defaults do not apply to
            // candidates (the API fills them in again when it stores).
            out.remove("keywords");
            out.remove("tier_boundaries");
            let t = crate::modelrouter::check_targets_for(&out, &Value::Array(targets))?;
            out.insert("targets".into(), Value::Array(t));
            out.insert(
                "routing".into(),
                Value::Object(crate::modelrouter::check_routing(&routing)?),
            );
            out.insert("origin".into(), json!(self.origin));
            Ok(out)
        })();
        match built {
            Ok(r) => self.plan.routers.push(r),
            Err(e) => self.loss(
                &apath,
                alg,
                format!("the model router does not validate ({e}): the rule keeps its first model"),
                Severity::Error,
            ),
        }
    }

    /// `algorithm.multi_factor` as a `multi_factor` router block.
    fn multi_factor_block(&mut self, path: &str, m: &Y) -> Value {
        const FACTORS: [&str; 4] = ["quality", "latency", "cost", "load"];
        let mut out = Map::new();
        let mut weights = Map::new();
        let objective = m.get("objective").cloned().unwrap_or(Y::Null);
        match s(&objective, "strategy") {
            "" | "weighted" => {}
            "lexicographic" => {
                let order: Vec<&str> = seq(&objective, "priorities")
                    .iter()
                    .map(|p| s(p, "factor"))
                    .filter(|f| FACTORS.contains(f))
                    .collect();
                let n = order.len() as i32;
                let total: f64 = (0..n).map(|i| 2f64.powi(i)).sum();
                for (i, f) in order.iter().enumerate() {
                    let w = 2f64.powi(n - 1 - i as i32) / total;
                    weights.insert((*f).into(), json!((w * 1e4).round() / 1e4));
                }
                if !order.is_empty() {
                    self.loss(
                        path,
                        "objective lexicographic",
                        format!(
                            "imported as weights in priority order ({}), each twice the next; OGR weighs the factors together, so tolerances do not apply",
                            order.join(" > ")
                        ),
                        Severity::Warning,
                    );
                }
            }
            other => self.loss(
                path,
                format!("objective {other}"),
                "not ported: the router weighs the factors (weights)",
                Severity::Warning,
            ),
        }
        if weights.is_empty()
            && let Some(w) = m.get("weights")
        {
            for f in FACTORS {
                if let Some(x) = w.get(f).and_then(num).filter(|x| *x >= 0.0) {
                    weights.insert(f.into(), json!(x));
                }
            }
        }
        if !weights.is_empty() {
            out.insert("weights".into(), Value::Object(weights.clone()));
        }
        if let Some(slo) = m.get("slo") {
            let mut o = Map::new();
            if let Some(x) = slo.get("max_ttft_ms").and_then(num).filter(|x| *x > 0.0) {
                o.insert("max_latency_ms".into(), json!(x));
                self.loss(
                    path,
                    "slo.max_ttft_ms",
                    "imported as max_latency_ms: OGR measures a request's latency, not its time to first token",
                    Severity::Warning,
                );
            }
            if let Some(x) = slo.get("max_inflight").and_then(num).filter(|x| *x > 0.0) {
                o.insert("max_inflight".into(), json!(x));
            }
            for (k, why) in [
                (
                    "max_tpot_ms",
                    "OGR measures a request's latency, not the time per output token",
                ),
                (
                    "max_cost_per_1m",
                    "OGR's cost ceiling (slo.max_cost) is the estimated cost of the request, not a price per million tokens",
                ),
                ("max_estimated_cost", "candidate estimates are not ported"),
            ] {
                if slo.get(k).and_then(num).is_some_and(|x| x > 0.0) {
                    self.loss(
                        path,
                        format!("slo.{k}"),
                        format!("not imported: {why}"),
                        Severity::Warning,
                    );
                }
            }
            if !o.is_empty() {
                out.insert("slo".into(), Value::Object(o));
            }
        }
        if let Some(q) = m.get("quality") {
            if let Some(x) = q.get("min_score").and_then(num) {
                out.insert("quality_min".into(), json!(x.clamp(0.0, 1.0)));
            }
            let weighs_quality = weights
                .get("quality")
                .and_then(Value::as_f64)
                .is_none_or(|w| w > 0.0);
            if !s(q, "index").is_empty() && weighs_quality {
                self.loss(
                    path,
                    format!("quality.index {}", s(q, "index")),
                    "OGR does not import upstream's benchmark catalog (nor its on_missing, min_coverage): the router weighs the quality set on each candidate; set them",
                    Severity::Warning,
                );
            }
            for k in ["on_missing", "min_coverage"] {
                if q.get(k).is_some() && s(q, "index").is_empty() {
                    self.loss(
                        path,
                        format!("quality.{k}"),
                        "not imported: a candidate without a quality is left out of the quality factor (quality_min removes it)",
                        Severity::Info,
                    );
                }
            }
        }
        if m.get("estimates").is_some() {
            self.loss(
                path,
                "estimates",
                "candidate estimates (candidate_success, output_length) are not ported",
                Severity::Warning,
            );
        }
        if let Some(t) = m
            .get("expected_output_tokens")
            .and_then(Y::as_u64)
            .filter(|t| (1..=1_000_000).contains(t))
        {
            out.insert("expected_output_tokens".into(), json!(t));
        }
        if m.get("latency_metric").is_some() || m.get("latency_percentile").is_some() {
            self.loss(
                path,
                "latency_metric",
                "OGR weighs the adaptive router's latency average per model, not a percentile of TTFT or TPOT",
                Severity::Info,
            );
        }
        match s(m, "on_no_candidates") {
            "" => {}
            p @ ("cheapest" | "first" | "fail") => {
                out.insert("on_no_candidates".into(), json!(p));
            }
            other => self.loss(
                path,
                format!("on_no_candidates {other}"),
                "not an OGR policy (cheapest, first, fail): cheapest",
                Severity::Warning,
            ),
        }
        Value::Object(out)
    }

    /// `algorithm.systemone` as a `targets` router's `system_one` block.
    fn targets_block(&mut self, path: &str, b: &Y) -> Value {
        let mut out = Map::new();
        if !s(b, "instructions").trim().is_empty() {
            out.insert(
                "instructions".into(),
                json!(s(b, "instructions").chars().take(4000).collect::<String>()),
            );
        }
        if let Some(t) = b.get("timeout_ms").and_then(Y::as_u64) {
            out.insert("timeout_ms".into(), json!(t.clamp(100, 60_000)));
        }
        if b.get("deployment").is_some() {
            self.loss(
                path,
                "deployment",
                "the router asks the gateway's System-1 model (set system_one.model for another)",
                Severity::Info,
            );
        }
        Value::Object(out)
    }

    /// `algorithm.escalate` (and the algorithm's `on_error`) as an
    /// `escalate` router block; `None` for a System One staged escalation.
    fn escalate_block(&mut self, path: &str, a: &Y, e: &Y) -> Option<Value> {
        if !seq(e, "stages").is_empty() || e.get("quality").is_some() {
            self.loss(
                path,
                "escalate stages",
                "staged System One escalation is not ported: the first model is the target and the others are fallbacks",
                Severity::Warning,
            );
            return None;
        }
        let mut out = Map::new();
        let order = match s(e, "order") {
            "cost" => "cost",
            "size" => {
                self.loss(
                    path,
                    "order size",
                    "imported as listed: OGR tries the candidates as listed (modelRefs order) or by cost",
                    Severity::Warning,
                );
                "listed"
            }
            _ => "listed",
        };
        out.insert("order".into(), json!(order));
        let accept = e.get("accept").cloned().unwrap_or(Y::Null);
        let check = accept.get("systemone").cloned().unwrap_or(Y::Null);
        let conf = accept.get("confidence").cloned().unwrap_or(Y::Null);
        let gte = |v: &Y| v.get("gte").and_then(num).map(|g| g.clamp(0.0, 1.0));
        if accept.get("refusal").and_then(Y::as_bool) == Some(false) {
            out.insert("accept".into(), json!({"refusal": false}));
        } else if !check.is_null() {
            let mut c = Map::new();
            if let Some(g) = gte(&check) {
                c.insert("gte".into(), json!(g));
            }
            out.insert("accept".into(), json!({"answer_check": c}));
            if let Some(t) = check.get("timeout_ms").and_then(Y::as_u64) {
                out.insert("timeout_ms".into(), json!(t.clamp(100, 60_000)));
            }
            if check.get("deployment").is_some() {
                self.loss(
                    path,
                    "accept.systemone.deployment",
                    "the check asks the gateway's System-1 model (set escalate.model for another)",
                    Severity::Info,
                );
            }
        } else if !conf.is_null() {
            let mut c = Map::new();
            if let Some(g) = gte(&conf) {
                c.insert("gte".into(), json!(g));
            }
            out.insert("accept".into(), json!({"answer_check": c}));
            self.loss(
                path,
                format!(
                    "accept.confidence {}",
                    match s(&conf, "method") {
                        "" => "avg_logprob",
                        m => m,
                    }
                ),
                "logprob and self-verify confidence are not ported: the System-1 model checks the answer (answer_check) with the same gte",
                Severity::Warning,
            );
        } else if accept.get("native").is_some() {
            self.loss(
                path,
                "accept.native",
                "native acceptance rules are not ported: the System-1 model checks the answer (answer_check)",
                Severity::Warning,
            );
        }
        match s(a, "on_error") {
            "" => {}
            o @ ("last_attempt" | "fail") => {
                out.insert("on_error".into(), json!(o));
            }
            other => self.loss(
                path,
                format!("on_error {other}"),
                "an escalation serves its last answer (last_attempt) or fails (fail): last_attempt",
                Severity::Info,
            ),
        }
        Some(Value::Object(out))
    }

    fn plugin(&mut self, path: &str, p: &Y) -> Option<Value> {
        let t = s(p, "type");
        let c = p.get("configuration").cloned().unwrap_or(Y::Null);
        if c.get("enabled").and_then(Y::as_bool) == Some(false) {
            return None;
        }
        let pick = |keys: &[&str]| -> Map<String, Value> {
            let mut m = Map::new();
            m.insert("type".into(), json!(t));
            for k in keys {
                if let Some(v) = c.get(*k) {
                    m.insert((*k).into(), to_json(v));
                }
            }
            m
        };
        match t {
            "system_prompt" => Some(Value::Object(pick(&["system_prompt", "mode"]))),
            "header_mutation" => Some(Value::Object(pick(&["add", "update", "delete"]))),
            "request_params" => Some(Value::Object(pick(&[
                "blocked_params",
                "default_max_tokens",
                "max_tokens_limit",
                "max_n",
            ]))),
            "fast_response" => Some(Value::Object(pick(&["message", "block"]))),
            "tools" => {
                let pol = c.get("policy").cloned().unwrap_or(Y::Null);
                if pol.get("strip_tool_history").is_some() {
                    self.loss(
                        path,
                        "tools.policy.strip_tool_history",
                        "not imported",
                        Severity::Warning,
                    );
                }
                if c.get("select").is_some() {
                    self.loss(
                        path,
                        "tools.select",
                        "model-picked tool selection is not ported",
                        Severity::Warning,
                    );
                }
                let mut m = Map::new();
                m.insert("type".into(), json!("tools"));
                m.insert(
                    "mode".into(),
                    json!(match s(&pol, "mode") {
                        "" => "passthrough",
                        x => x,
                    }),
                );
                for k in ["allow_tools", "block_tools"] {
                    if let Some(v) = pol.get(k) {
                        m.insert(k.into(), to_json(v));
                    }
                }
                Some(Value::Object(m))
            }
            "router_replay" => {
                self.loss(
                    path,
                    t,
                    "OGR records the decision trace in every request log",
                    Severity::Info,
                );
                None
            }
            "response_cache" | "prompt_cache" => {
                self.loss(
                    path,
                    t,
                    "use OGR's semantic cache plugin; caching is not set per rule",
                    Severity::Warning,
                );
                None
            }
            "response_guard" => {
                // What the guard checks, as the CEL an output guardrail
                // rule would carry (its signals are imported).
                let mut parts = Vec::new();
                for r in seq(&c, "rules") {
                    let when = r.get("when").cloned().unwrap_or(Y::Null);
                    let mut lost = Vec::new();
                    let cel = self.node(&when, &mut lost).unwrap_or_else(|| "true".into());
                    let mut part = format!("{} when {cel}", s(r, "action"));
                    if !lost.is_empty() {
                        part.push_str(&format!(
                            " ({} is a detector of the system-one guardrail, not a signal)",
                            lost.join(", ")
                        ));
                    }
                    parts.push(part);
                }
                self.loss(
                    path,
                    t,
                    format!(
                        "not imported: OGR checks answers with output guardrails, which the import does not create; add an output guardrail rule (block = enforce, annotate = monitor) for: {}",
                        parts.join("; ")
                    ),
                    Severity::Warning,
                );
                None
            }
            "context" | "masking" => {
                self.loss(path, t, "not imported: use OGR guardrails (masking, response checks) or a knowledge source", Severity::Warning);
                None
            }
            other => {
                self.loss(path, other, "not imported", Severity::Warning);
                None
            }
        }
    }

    // ------------------------------------------------------------ rule trees

    fn node(&mut self, n: &Y, lost: &mut Vec<String>) -> Option<String> {
        let op = s(n, "operator").to_ascii_uppercase();
        if op.is_empty() && n.get("type").is_some() {
            return Some(self.leaf(n, lost));
        }
        let kids: Vec<String> = seq(n, "conditions")
            .iter()
            .filter_map(|c| self.node(c, lost))
            .collect();
        match op.as_str() {
            "NOT" => {
                if kids.len() != 1 {
                    return Some("false".into());
                }
                Some(format!("!({})", kids[0]))
            }
            "OR" => {
                if kids.is_empty() {
                    return Some("false".into());
                }
                Some(if kids.len() == 1 {
                    kids[0].clone()
                } else {
                    format!("({})", kids.join(" || "))
                })
            }
            _ => {
                if kids.is_empty() {
                    return None;
                }
                Some(if kids.len() == 1 {
                    kids[0].clone()
                } else {
                    format!("({})", kids.join(" && "))
                })
            }
        }
    }

    fn leaf(&mut self, n: &Y, lost: &mut Vec<String>) -> String {
        let t = s(n, "type").to_ascii_lowercase();
        let name = s(n, "name");
        let label = s(n, "label");
        let pred = Pred::parse(n.get("predicate"));
        let shown = if label.is_empty() {
            format!("{t}:{name}")
        } else {
            format!("{t}:{name}:{label}")
        };
        let Some(r) = self.got(&t, name) else {
            lost.push(format!("{shown} (signal not declared)"));
            return "false".into();
        };
        let expr = match r {
            Realized::Lost(_) => {
                lost.push(shown);
                return "false".into();
            }
            Realized::Cel(e) => e,
            Realized::Projection(p) => format!("projections.{p}"),
            Realized::Choice {
                signal,
                labels,
                pred: sp,
            } => {
                let base = if !label.is_empty() {
                    format!("signals.{signal} == {}", lit(label))
                } else if labels.len() == 1 {
                    format!("signals.{signal} == {}", lit(&labels[0]))
                } else if !labels.is_empty() {
                    format!("signals.{signal} in {}", list_lit(&labels))
                } else {
                    format!("has(signals.{signal})")
                };
                match pred.or(sp) {
                    Some(p) => format!("({base} && {})", p.cel(&format!("signals.{signal}_p"))),
                    None => base,
                }
            }
            Realized::Predicate { signal, pred: sp } => match pred.or(sp) {
                Some(p) => format!("({})", p.cel(&format!("signals.{signal}_p"))),
                None => format!("signals.{signal}"),
            },
            Realized::Score { signal, pred: sp } => match pred.or(sp) {
                Some(p) => format!("({})", p.cel(&format!("signals.{signal}"))),
                None => format!("has(signals.{signal})"),
            },
            Realized::Set {
                signal,
                labels,
                counted,
                pred: sp,
            } => {
                // A floor reads each label's own probability; an unknown
                // label is absent from `_p` (the guard keeps it from erring).
                let floor = |l: &str| {
                    pred.as_ref().or(sp.as_ref()).map(|p| {
                        let lhs = format!("signals.{signal}_p[{}]", lit(l));
                        format!("{} in signals.{signal}_p && {}", lit(l), p.cel(&lhs))
                    })
                };
                if let Some(f) = (!label.is_empty()).then(|| floor(label)).flatten() {
                    format!("({f})")
                } else if pred.is_some() || sp.is_some() {
                    let over = if counted.is_empty() {
                        &labels
                    } else {
                        &counted
                    };
                    let any: Vec<String> = over
                        .iter()
                        .filter_map(|l| floor(l).map(|f| format!("({f})")))
                        .collect();
                    format!("({})", any.join(" || "))
                } else if !label.is_empty() {
                    format!("{} in signals.{signal}", lit(label))
                } else if counted.is_empty() {
                    format!("size(signals.{signal}) > 0")
                } else {
                    format!("signals.{signal}.exists(l, l in {})", list_lit(&counted))
                }
            }
        };
        if s(n, "on_error").eq_ignore_ascii_case("match") {
            let sig = crate::signals::referenced(&expr);
            if let Some(sig) = sig.first() {
                return format!("(!has(signals.{sig}) || {expr})");
            }
        }
        expr
    }

    // ------------------------------------------------------------ signals

    fn signals(&mut self, rpath: &str, sig: &Y, prefix: &str) {
        let Some(m) = sig.as_mapping() else { return };
        for (k, list) in m {
            let section = k.as_str().unwrap_or("");
            let leaf = match section {
                "domains" => "domain",
                "user_feedbacks" => "user_feedback",
                "keywords" => "keyword",
                "role_bindings" => "authz",
                other => other,
            };
            for (i, s_) in list
                .as_sequence()
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .enumerate()
            {
                let name = s(s_, "name").to_string();
                let path = format!(
                    "{rpath}.signals.{section}[{}]",
                    if name.is_empty() {
                        i.to_string()
                    } else {
                        name.clone()
                    }
                );
                let r = self.signal(&path, section, s_, prefix);
                if let Realized::Lost(why) = &r {
                    self.loss(
                        &path,
                        format!("{section} signal"),
                        why.clone(),
                        Severity::Warning,
                    );
                }
                self.put(leaf, &name, r);
            }
        }
    }

    fn common_fields(&mut self, path: &str, s_: &Y, doc: &mut Map<String, Value>) {
        if let Some(input) = s_.get("input") {
            let mut turns = None;
            if let Some(n) = input.get("previous_turns").and_then(Y::as_i64) {
                turns = Some((n + 1).min(10));
            }
            if input.get("history").and_then(Y::as_bool) == Some(true) {
                turns = Some(10);
            }
            if let Some(t) = turns {
                doc.insert("input".into(), json!({"turns": t}));
            }
            if input.get("tool_results").and_then(Y::as_bool) == Some(true)
                || input.get("request").and_then(Y::as_bool) == Some(false)
            {
                self.loss(
                    path,
                    "input.tool_results",
                    "OGR signals read the conversation's turns, not tool results alone",
                    Severity::Warning,
                );
            }
        }
        for k in [
            "deployment",
            "timeout_ms",
            "on_unscanned",
            "min_coverage",
            "coverage",
        ] {
            if s_.get(k).is_some() {
                self.loss(
                    path,
                    k,
                    "signals use the gateway's System-1 model and its settings",
                    Severity::Info,
                );
            }
        }
        if s_.get("on_unknown").is_some() {
            self.loss(
                path,
                "on_unknown",
                "set on_unknown on the rules that read the signal",
                Severity::Info,
            );
        }
        if s(s_, "stage") == "response" {
            doc.insert("stage".into(), json!("response"));
            doc.insert("session".into(), json!("turn"));
            self.loss(path, "stage: response", RESPONSE_STAGE, Severity::Info);
        }
    }

    /// Store a signal as the API would (normalized).
    fn push_signal(&mut self, doc: Map<String, Value>) {
        let doc = crate::signals::normalize(&doc).unwrap_or(doc);
        self.plan.signals.push(doc);
    }

    fn signal(&mut self, path: &str, section: &str, s_: &Y, prefix: &str) -> Realized {
        let name = s(s_, "name");
        let pred = Pred::parse(s_.get("predicate"));
        let labels = strings(s_, "labels");
        match section {
            "systemone" => self.systemone(path, s_, prefix),
            "domains" | "user_feedbacks" | "fact_check" | "modality" | "turn_relation" | "complexity" => {
                let preset = match section {
                    "domains" => "subject",
                    "user_feedbacks" => "user_feedback",
                    other => other,
                };
                let Some(signal) = self.preset(path, preset, s_) else {
                    return Realized::Lost(format!("preset {preset} is not available"));
                };
                let keys = self.preset_keys(preset);
                let mut labels = if labels.is_empty() {
                    match section {
                        "domains" => vec![name.to_string()],
                        "fact_check" => vec!["FACT_CHECK_NEEDED".into()],
                        "complexity" => vec!["hard".into()],
                        "turn_relation" => vec![name.to_string()],
                        _ => vec![],
                    }
                } else {
                    labels
                };
                if section == "complexity" && s_.get("labels").is_none() {
                    self.loss(path, "complexity", "a complexity signal without labels reads as `hard`; a leaf's label picks another level", Severity::Info);
                }
                let unknown: Vec<String> = labels.iter().filter(|l| !keys.contains(l)).cloned().collect();
                if !unknown.is_empty() {
                    self.loss(path, format!("labels {}", unknown.join(", ")), format!("not an answer of the {preset} preset ({})", keys.join(", ")), Severity::Warning);
                    labels.retain(|l| keys.contains(l));
                    if labels.is_empty() {
                        return Realized::Lost(format!("no label of the {preset} preset"));
                    }
                }
                if s_.get("ignore_labels").is_some() {
                    self.loss(path, "ignore_labels", "not imported", Severity::Warning);
                }
                Realized::Choice { signal, labels, pred }
            }
            "jailbreak" | "pii" | "safety" => {
                let Some(signal) = self.preset(path, section, s_) else {
                    return Realized::Lost(format!("preset {section} is not available"));
                };
                if !labels.is_empty() || s_.get("ignore_labels").is_some() {
                    self.loss(path, "labels", format!("the {section} preset answers yes or no: categories are not told apart"), Severity::Warning);
                }
                Realized::Predicate {
                    signal,
                    pred: Some(pred.unwrap_or(Pred(vec![(">=", 0.5)]))),
                }
            }
            "keywords" => self.keyword(path, s_),
            "context" => {
                let min = tokens(s_.get("min_tokens"));
                let max = tokens(s_.get("max_tokens"));
                let mut parts = Vec::new();
                if let Some(x) = min {
                    parts.push(format!("input_tokens >= {}", x as i64));
                }
                if let Some(x) = max {
                    parts.push(format!("input_tokens <= {}", x as i64));
                }
                if parts.is_empty() {
                    return Realized::Lost("a context signal needs min_tokens or max_tokens".into());
                }
                self.loss(path, "context", "OGR estimates tokens as characters / 4", Severity::Info);
                Realized::Cel(format!("({})", parts.join(" && ")))
            }
            "input_modality" => match s(s_, "modality") {
                "image" => Realized::Cel("has_image".into()),
                "audio" => Realized::Cel("has_audio".into()),
                other => Realized::Lost(format!("modality {other:?} has no content fact")),
            },
            "language" => {
                if s_.get("threshold").is_some() {
                    self.loss(path, "threshold", "OGR's language fact is a best guess without a confidence", Severity::Info);
                }
                Realized::Cel(format!("language == {}", lit(&name.to_ascii_lowercase())))
            }
            "conversation" => self.conversation(s_),
            "refusal" => {
                let Some(signal) = self.preset(path, "refusal", s_) else {
                    return Realized::Lost("preset refusal is not available".into());
                };
                self.loss(path, "refusal", RESPONSE_STAGE, Severity::Info);
                Realized::Predicate {
                    signal,
                    pred: Some(pred.unwrap_or(Pred(vec![(">=", 0.5)]))),
                }
            }
            "hallucination" => {
                self.common_fields(path, s_, &mut Map::new());
                Realized::Lost("a span check of the answer against its grounding context (tool results, retrieved text): OGR asks it as the system-one guardrail's hallucination detector on an output guardrail rule (gated by the fact_check signal), which the import does not create".into())
            }
            "metadata" => Realized::Lost("request metadata is not a signal in OGR: read headers in the rule's CEL (headers[\"x-…\"])".into()),
            "agent" => Realized::Lost("agent signals are not ported: read the harness from headers in CEL".into()),
            "role_bindings" => Realized::Lost("authorization is OGR's access profiles and rule scopes".into()),
            other => Realized::Lost(format!("signal type {other} is not ported")),
        }
    }

    fn preset_keys(&self, preset: &str) -> Vec<String> {
        crate::signals::preset(preset)
            .and_then(|d| d.get("question").and_then(|q| q.get("choices")).cloned())
            .and_then(|c| c.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|c| c.get("key").and_then(Value::as_str).map(String::from))
            .collect()
    }

    /// The signal serving a preset: an existing one, or one created once.
    /// A request-stage preset asked with `stage: response` (jailbreak or
    /// safety on the answer) is its own signal, `<preset>_response`.
    fn preset(&mut self, path: &str, preset: &str, s_: &Y) -> Option<String> {
        let mut stage = Map::new();
        self.common_fields(path, s_, &mut stage);
        let response = stage.contains_key("stage")
            && crate::signals::preset(preset)
                .is_some_and(|d| d.get("stage") != Some(&json!("response")));
        let key = if response {
            format!("{preset}:response")
        } else {
            preset.to_string()
        };
        if let Some(n) = self.presets.get(&key) {
            return Some(n.clone());
        }
        let mut doc = crate::signals::preset(preset)?;
        let name = self.signal_name(&key.replace(':', "_"));
        doc.insert("name".into(), json!(name));
        doc.insert("preset".into(), json!(preset));
        if response {
            doc.insert("stage".into(), json!("response"));
            doc.insert("session".into(), json!("turn"));
            doc.insert("input".into(), json!({"scan": false, "media": false}));
        }
        doc.insert("origin".into(), json!(self.origin));
        self.presets.insert(key, name.clone());
        self.push_signal(doc);
        Some(name)
    }

    fn systemone(&mut self, path: &str, s_: &Y, prefix: &str) -> Realized {
        let up = s(s_, "name");
        let q = s_.get("question").cloned().unwrap_or(Y::Null);
        let kind = s(&q, "type");
        let pred = Pred::parse(s_.get("predicate"));
        let mut doc = Map::new();
        let mut question = Map::new();
        question.insert("instructions".into(), json!(s(&q, "instructions")));
        let choices = seq(&q, "choices");
        let mut set_labels: Vec<String> = Vec::new();
        let realized_kind = match kind {
            "choice" | "" => {
                if choices.len() < 2 || choices.len() > MAX_CHOICES {
                    return Realized::Lost(format!(
                        "a choice signal needs 2 to {MAX_CHOICES} choices (it has {})",
                        choices.len()
                    ));
                }
                question.insert("type".into(), json!("choice"));
                let list: Vec<Value> = choices
                    .iter()
                    .map(|c| match c {
                        Y::String(k) => json!({"key": k}),
                        _ => {
                            let mut m = Map::new();
                            m.insert("key".into(), json!(s(c, "key")));
                            if !s(c, "description").is_empty() {
                                m.insert("description".into(), json!(s(c, "description")));
                            }
                            Value::Object(m)
                        }
                    })
                    .collect();
                question.insert("choices".into(), json!(list));
                if choices.len() == 2 && pred.is_some() {
                    self.loss(path, "predicate", "a two-way choice matches the chosen answer when its probability passes, not every answer that passes", Severity::Info);
                }
                "choice"
            }
            "noul" => {
                question.insert("type".into(), json!("predicate"));
                let mut crit = Map::new();
                for c in choices {
                    let k = s(c, "key");
                    let d = s(c, "description");
                    if (k == "true" || k == "false") && !d.is_empty() {
                        crit.insert(k.into(), json!(d));
                    }
                }
                if !crit.is_empty() {
                    question.insert("criteria".into(), Value::Object(crit));
                }
                let th = pred
                    .as_ref()
                    .map(Pred::satisfying)
                    .unwrap_or(0.5)
                    .clamp(0.0, 1.0);
                doc.insert("threshold".into(), json!(th));
                "predicate"
            }
            "score" => {
                let levels = seq(&q, "levels");
                if levels.len() < 2 || levels.len() > MAX_LEVELS {
                    return Realized::Lost(format!(
                        "a score signal needs 2 to {MAX_LEVELS} levels"
                    ));
                }
                question.insert("type".into(), json!("score"));
                let list: Vec<Value> = levels
                    .iter()
                    .enumerate()
                    .map(|(i, l)| match l {
                        Y::String(d) => json!({"label": i.to_string(), "description": d}),
                        _ => {
                            let label = s(l, "label");
                            let label = if label.is_empty() {
                                i.to_string()
                            } else {
                                label.to_string()
                            };
                            json!({"label": label, "description": s(l, "description")})
                        }
                    })
                    .collect();
                question.insert("levels".into(), json!(list));
                "score"
            }
            "set" => {
                let mut labels = seq(&q, "labels");
                if labels.is_empty() {
                    labels = choices;
                }
                if labels.len() < 2 || labels.len() > MAX_CHOICES {
                    return Realized::Lost(format!(
                        "a set signal needs 2 to {MAX_CHOICES} labels (it has {})",
                        labels.len()
                    ));
                }
                question.insert("type".into(), json!("set"));
                let list: Vec<Value> = labels
                    .iter()
                    .map(|c| {
                        let mut m = Map::new();
                        m.insert("key".into(), json!(label_key(c)));
                        if !s(c, "description").is_empty() {
                            m.insert("description".into(), json!(s(c, "description")));
                        }
                        Value::Object(m)
                    })
                    .collect();
                question.insert("choices".into(), json!(list));
                // Each label is its own predicate, as upstream composes a
                // set: its threshold is the signal's.
                if let Some(t) = q.get("threshold").and_then(num) {
                    doc.insert("threshold".into(), json!(t.clamp(0.0, 1.0)));
                }
                set_labels = labels.iter().map(|l| label_key(l).to_string()).collect();
                "set"
            }
            other => {
                return Realized::Lost(format!(
                    "{other} questions are not routing signals in OGR (span/box are guardrail questions)"
                ));
            }
        };
        let name = self.signal_name(&format!("{prefix}{up}"));
        doc.insert("name".into(), json!(name));
        doc.insert(
            "description".into(),
            json!(s(s_, "description").chars().take(500).collect::<String>()),
        );
        doc.insert("question".into(), Value::Object(question));
        doc.insert("origin".into(), json!(self.origin));
        self.common_fields(path, s_, &mut doc);
        for k in ["labels", "ignore_labels"] {
            if s_.get(k).is_some() && !matches!(realized_kind, "choice" | "set") {
                self.loss(path, k, "not imported", Severity::Warning);
            }
        }
        if let Err(e) = crate::signals::normalize(&doc) {
            return Realized::Lost(format!("the signal does not validate: {e}"));
        }
        self.push_signal(doc);
        match realized_kind {
            "choice" => Realized::Choice {
                signal: name,
                labels: strings(s_, "labels"),
                pred,
            },
            // The threshold carries the predicate: a leaf reads the boolean.
            "predicate" => Realized::Predicate {
                signal: name,
                pred: None,
            },
            "set" => {
                let ignored = strings(s_, "ignore_labels");
                let mut counted = strings(s_, "labels");
                if counted.is_empty() && !ignored.is_empty() {
                    counted = seq(&q, "labels")
                        .iter()
                        .map(|l| label_key(l).to_string())
                        .collect();
                }
                counted.retain(|l| !ignored.contains(l));
                Realized::Set {
                    signal: name,
                    labels: set_labels,
                    counted,
                    pred,
                }
            }
            _ => Realized::Score { signal: name, pred },
        }
    }

    fn keyword(&mut self, path: &str, s_: &Y) -> Realized {
        let kws = strings(s_, "keywords");
        if kws.is_empty() {
            return Realized::Lost("no keywords".into());
        }
        if kws.iter().any(String::is_empty) {
            return Realized::Cel("true".into());
        }
        let op = s(s_, "operator").to_ascii_uppercase();
        let method = s(s_, "method").to_ascii_lowercase();
        let text = "last_user_text";
        if s_.get("include_history").and_then(Y::as_bool) == Some(true) {
            self.loss(
                path,
                "include_history",
                "keywords read the latest user text",
                Severity::Warning,
            );
        }
        if s_.get("input").is_some() {
            self.loss(
                path,
                "input",
                "keywords read the latest user text",
                Severity::Warning,
            );
        }
        let list = list_lit(&kws);
        let measure = |k: &str| Pred::parse(s_.get(k));
        if let Some(p) = measure("count") {
            return Realized::Cel(format!(
                "({})",
                p.cel(&format!("keyword_count({text}, {list})"))
            ));
        }
        if let Some(p) = measure("density") {
            return Realized::Cel(format!(
                "({})",
                p.cel(&format!("keyword_density({text}, {list})"))
            ));
        }
        let sized = |call: String| -> String {
            match op.as_str() {
                "AND" => format!("size({call}) == {}", kws.len()),
                "NOR" => format!("size({call}) == 0"),
                _ => format!("size({call}) > 0"),
            }
        };
        match method.as_str() {
            "bm25" => {
                let th = s_
                    .get("bm25_threshold")
                    .and_then(num)
                    .filter(|t| *t != 0.0)
                    .unwrap_or(0.1);
                Realized::Cel(sized(format!("bm25({text}, {list}, {})", float(th))))
            }
            "ngram" => {
                let th = s_
                    .get("ngram_threshold")
                    .and_then(num)
                    .filter(|t| *t != 0.0)
                    .unwrap_or(0.4);
                let arity = s_
                    .get("ngram_arity")
                    .and_then(Y::as_i64)
                    .filter(|a| *a > 0)
                    .unwrap_or(3);
                Realized::Cel(sized(format!(
                    "ngram({text}, {list}, {}, {arity})",
                    float(th)
                )))
            }
            "" | "regex" => {
                if s_.get("fuzzy_match").and_then(Y::as_bool) == Some(true) {
                    self.loss(
                        path,
                        "fuzzy_match",
                        "imported as exact matching; use the ngram method for typos",
                        Severity::Warning,
                    );
                }
                let explicit = method == "regex";
                let ci = if s_.get("case_sensitive").and_then(Y::as_bool) == Some(true) {
                    ""
                } else {
                    "(?i)"
                };
                let pats: Vec<String> = kws
                    .iter()
                    .map(|k| {
                        if explicit {
                            k.clone()
                        } else {
                            literal_regex(k)
                        }
                    })
                    .collect();
                let one = |p: &str| format!("{text}.matches({})", lit(&format!("{ci}{p}")));
                Realized::Cel(match op.as_str() {
                    "AND" => format!(
                        "({})",
                        pats.iter().map(|p| one(p)).collect::<Vec<_>>().join(" && ")
                    ),
                    "NOR" => format!("!{}", one(&format!("(?:{})", pats.join("|")))),
                    _ => one(&if pats.len() == 1 {
                        pats[0].clone()
                    } else {
                        format!("(?:{})", pats.join("|"))
                    }),
                })
            }
            other => Realized::Lost(format!("keyword method {other} is not ported")),
        }
    }

    fn conversation(&mut self, s_: &Y) -> Realized {
        let f = s_.get("feature").cloned().unwrap_or(Y::Null);
        let src = f.get("source").cloned().unwrap_or(Y::Null);
        let kind = s(&f, "type");
        let pred = Pred::parse(s_.get("predicate"));
        let (q, boolean) = match s(&src, "type") {
            "message" => match s(&src, "role") {
                "assistant" => ("assistant_turns".to_string(), false),
                "user" => ("turns".to_string(), false),
                other => {
                    return Realized::Lost(format!(
                        "messages of role {other} are not counted by a content fact"
                    ));
                }
            },
            "tool_definition" => ("tool_definitions".into(), false),
            "failed_tool_result" => ("failed_tool_results".into(), false),
            "active_tool_loop" => ("active_tool_loop".into(), true),
            // Upstream: tool_choice required or a named function.
            "tool_choice_required" => ("!(tool_choice in [\"\", \"auto\", \"none\"])".into(), true),
            "tool_choice_none" => ("tool_choice == \"none\"".into(), true),
            // Upstream: the last message is a Flow tool result.
            "flow_tool_state" => ("flow_tool_result".into(), true),
            other => {
                return Realized::Lost(format!("conversation source {other} has no content fact"));
            }
        };
        if boolean {
            return Realized::Cel(q);
        }
        Realized::Cel(match (kind, pred) {
            (_, Some(p)) => format!("({})", p.cel(&q)),
            _ => format!("{q} > 0"),
        })
    }

    // ------------------------------------------------------------ projections

    fn projections(&mut self, rpath: &str, p: &Y, prefix: &str) {
        let path = format!("{rpath}.projections");
        // Partitions.
        for part in seq(p, "partitions") {
            let pname = s(part, "name");
            let members = strings(part, "members");
            let realized: Vec<Option<Realized>> = members
                .iter()
                .map(|m| self.got("domain", m).or_else(|| self.got("systemone", m)))
                .collect();
            let same_choice = realized
                .iter()
                .all(|r| matches!(r, Some(Realized::Choice { .. })))
                && realized
                    .iter()
                    .filter_map(|r| match r {
                        Some(Realized::Choice { signal, .. }) => Some(signal.clone()),
                        _ => None,
                    })
                    .collect::<BTreeSet<_>>()
                    .len()
                    == 1;
            if same_choice {
                self.loss(
                    format!("{path}.partitions[{pname}]"),
                    "partition",
                    "already exclusive: its members are answers of one choice signal",
                    Severity::Info,
                );
                continue;
            }
            let mut ms = Vec::new();
            for (m, r) in members.iter().zip(&realized) {
                match r {
                    Some(Realized::Predicate { signal, .. }) => {
                        ms.push(json!({"name": sanitize(m), "signal": signal}))
                    }
                    Some(Realized::Choice { signal, labels, .. }) if labels.len() == 1 => {
                        ms.push(json!({"name": sanitize(m), "signal": signal, "label": labels[0]}))
                    }
                    _ => {}
                }
            }
            if ms.len() < 2 || ms.len() != members.len() {
                self.loss(
                    format!("{path}.partitions[{pname}]"),
                    "partition",
                    "its members are not signals OGR can partition",
                    Severity::Warning,
                );
                continue;
            }
            let name = self.projection_name(&format!("{prefix}{pname}"));
            let mut doc = Map::new();
            doc.insert("name".into(), json!(name));
            doc.insert("type".into(), json!("partition"));
            doc.insert("members".into(), json!(ms));
            doc.insert(
                "semantics".into(),
                json!(match s(part, "semantics") {
                    "softmax_exclusive" | "softmax" => "softmax",
                    _ => "exclusive",
                }),
            );
            if let Some(t) = part.get("temperature").and_then(num) {
                doc.insert("temperature".into(), json!(t));
            }
            if !s(part, "default").is_empty() {
                doc.insert("default".into(), json!(sanitize(s(part, "default"))));
            }
            doc.insert("origin".into(), json!(self.origin));
            self.push_projection(&path, doc);
        }
        // Scores, with their mappings' bands.
        let mappings = seq(p, "mappings");
        let mut used_mappings = BTreeSet::new();
        for sc in seq(p, "scores") {
            let sname = s(sc, "name");
            let spath = format!("{path}.scores[{sname}]");
            if !matches!(s(sc, "method"), "" | "weighted_sum") {
                self.loss(
                    &spath,
                    s(sc, "method"),
                    "imported as weighted_sum",
                    Severity::Warning,
                );
            }
            let name = self.projection_name(&format!("{prefix}{sname}"));
            let mut inputs = Vec::new();
            for inp in seq(sc, "inputs") {
                let t = s(inp, "type").to_ascii_lowercase();
                let full = s(inp, "name");
                let (n, label) = match full.split_once(':') {
                    Some((n, l)) => (n, Some(l)),
                    None => (full, None),
                };
                let mut m = Map::new();
                if t == "projection" {
                    match self.got("projection", n) {
                        Some(Realized::Projection(p)) => {
                            m.insert("projection".into(), json!(p));
                        }
                        _ => {
                            self.loss(
                                &spath,
                                format!("input projection:{full}"),
                                "unknown projection; the input is left out",
                                Severity::Warning,
                            );
                            continue;
                        }
                    }
                } else {
                    match self.got(&t, n) {
                        Some(Realized::Choice { signal, labels, .. }) => {
                            m.insert("signal".into(), json!(signal));
                            if let Some(l) = label
                                .map(String::from)
                                .or_else(|| (labels.len() == 1).then(|| labels[0].clone()))
                            {
                                m.insert("label".into(), json!(l));
                            }
                        }
                        Some(Realized::Predicate { signal, .. })
                        | Some(Realized::Score { signal, .. }) => {
                            m.insert("signal".into(), json!(signal));
                        }
                        Some(Realized::Set { signal, .. }) => {
                            m.insert("signal".into(), json!(signal));
                            if let Some(l) = label {
                                m.insert("label".into(), json!(l));
                            }
                        }
                        Some(Realized::Cel(e)) => {
                            m.insert("cel".into(), json!(e));
                        }
                        _ => {
                            self.loss(
                                &spath,
                                format!("input {t}:{full}"),
                                "its signal did not import; the input is left out",
                                Severity::Warning,
                            );
                            continue;
                        }
                    }
                }
                let vs = match s(inp, "value_source") {
                    "confidence" | "probability" => "probability",
                    "raw" | "score" => "raw",
                    _ => "binary",
                };
                m.insert("value".into(), json!(vs));
                m.insert(
                    "weight".into(),
                    json!(inp.get("weight").and_then(num).unwrap_or(1.0)),
                );
                for k in ["match", "miss"] {
                    if let Some(x) = inp.get(k).and_then(num) {
                        m.insert(k.into(), json!(x));
                    }
                }
                inputs.push(Value::Object(m));
            }
            if inputs.is_empty() {
                self.loss(
                    &spath,
                    "score",
                    "no input imported; the projection is left out",
                    Severity::Error,
                );
                continue;
            }
            let mut doc = Map::new();
            doc.insert("name".into(), json!(name));
            doc.insert("type".into(), json!("score"));
            doc.insert("inputs".into(), json!(inputs));
            let mut bands = Vec::new();
            for (mi, mp) in mappings.iter().enumerate() {
                if s(mp, "source") != sname {
                    continue;
                }
                if !used_mappings.insert(mi) || !bands.is_empty() {
                    self.loss(
                        format!("{path}.mappings[{}]", s(mp, "name")),
                        "mapping",
                        "one mapping per score: this one is left out",
                        Severity::Warning,
                    );
                    continue;
                }
                if let Some(sl) = mp
                    .get("calibration")
                    .and_then(|c| c.get("slope"))
                    .and_then(num)
                {
                    doc.insert("slope".into(), json!(sl));
                }
                if s(mp, "method") == "multi_emit" {
                    doc.insert("method".into(), json!("multi_emit"));
                }
                for o in seq(mp, "outputs") {
                    let up = s(o, "name");
                    let band = self.projection_name(&format!("{prefix}{up}"));
                    let mut b = Map::new();
                    b.insert("name".into(), json!(band));
                    for k in ["gt", "gte", "lt", "lte"] {
                        if let Some(x) = o.get(k).and_then(num) {
                            b.insert(k.into(), json!(x));
                        }
                    }
                    bands.push(Value::Object(b));
                    self.put("projection", up, Realized::Projection(band));
                }
            }
            doc.insert("bands".into(), json!(bands));
            doc.insert("origin".into(), json!(self.origin));
            self.put("projection", sname, Realized::Projection(name));
            self.push_projection(&spath, doc);
        }
        for (mi, mp) in mappings.iter().enumerate() {
            if !used_mappings.contains(&mi) {
                self.loss(
                    format!("{path}.mappings[{}]", s(mp, "name")),
                    "mapping",
                    "its source is not an imported score",
                    Severity::Warning,
                );
            }
        }
    }

    fn push_projection(&mut self, path: &str, doc: Map<String, Value>) {
        match crate::projections::normalize(&doc) {
            Ok(n) => self.plan.projections.push(n),
            Err(e) => self.loss(
                path,
                "projection",
                format!("does not validate: {e}"),
                Severity::Error,
            ),
        }
    }
}
