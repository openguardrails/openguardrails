//! Ported from vLLM Semantic Router `pkg/classification/classifier_projections.go`,
//! `classifier_projection_inputs.go`, `classifier_projection_order.go` and
//! `classifier_projection_outputs.go` (Apache-2.0) at 42578dd5b; re-implemented in Rust,
//! changes: a projection is one OGR object (a score with its bands, or a partition over
//! signals); inputs read OGR signals, CEL expressions or other projections; the values are
//! a CEL map (`projections.<name>`) instead of matched-rule lists.
//!
//! Copyright 2025 vLLM Semantic Router.
//!
//! A **projection** derives a value from signal answers before routing rules
//! run. Two kinds:
//!
//! - `score`: a weighted sum of inputs, then optional **bands** (vllm-sr's
//!   mappings): `threshold_bands` emits the first band the score falls in,
//!   `multi_emit` every one. Each band is a boolean `projections.<band>` with
//!   its confidence in `projections.<band>_p` (a logistic of the distance to
//!   the nearest boundary, slope 12 by default). The score itself is
//!   `projections.<name>` (a double).
//! - `partition`: one winner among member signals (`exclusive`: the matched
//!   member with the highest probability; `softmax`: the member with the
//!   highest softmax of the probabilities at `temperature`), or `default`
//!   when none matched. `projections.<name>` is the winner's name,
//!   `projections.<name>_p` its probability.
//!
//! An input that is unknown (an unknown signal, a CEL expression that fails)
//! makes the projection unknown: its name and its bands are absent from the
//! map, never zero, so a rule's `on_unknown` decides (vllm-sr's
//! `projection_input_failed`). Inputs with weight 0 are not read.
//!
//! This module is pure: the caller resolves each input to a [`Read`] and gets
//! the values back; [`ProjectionSet`] orders the projections so one that
//! reads another comes after it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::{Map, Value, json};

/// Default slope of a band's confidence curve (vllm-sr `projectionOutputConfidence`).
pub const DEFAULT_SLOPE: f64 = 12.0;
/// Most inputs, bands or members in one projection.
pub const MAX_ITEMS: usize = 64;

const FIELDS: [&str; 15] = [
    "name",
    "description",
    "type",
    "inputs",
    "bands",
    "method",
    "slope",
    "members",
    "semantics",
    "temperature",
    "default",
    "enabled",
    "origin",
    "created_at",
    "updated_at",
];

/// How an input's value is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueSource {
    /// `match` when the input matched, else `miss` (vllm-sr `binary`, the default).
    Binary,
    /// The matched answer's probability, 0 when it did not match (vllm-sr `confidence`).
    Probability,
    /// The number itself: a score signal's level, a predicate's P(true), a
    /// numeric CEL expression (vllm-sr `raw`).
    Raw,
}

impl ValueSource {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "" | "binary" => Some(Self::Binary),
            "probability" | "confidence" => Some(Self::Probability),
            "raw" | "score" => Some(Self::Raw),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Probability => "probability",
            Self::Raw => "raw",
        }
    }
}

/// What an input reads.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// A signal; with a label, a choice signal matches when it chose that label.
    Signal { name: String, label: Option<String> },
    /// A CEL expression over the rule variables: a bool matches, a number is its value.
    Cel(String),
    /// Another projection: its score (`raw`) or a band's confidence (`probability`).
    Projection(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Input {
    pub source: Source,
    pub value: ValueSource,
    pub weight: f64,
    /// Value of a matched binary input; 1 when unset (an explicit 0 stays 0).
    pub matched: f64,
    /// Value of an unmatched binary input.
    pub miss: f64,
}

/// One band of a score: bounds are combined (all set bounds must hold).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Band {
    pub name: String,
    pub gt: Option<f64>,
    pub gte: Option<f64>,
    pub lt: Option<f64>,
    pub lte: Option<f64>,
}

impl Band {
    /// vllm-sr `projectionOutputMatches`.
    pub fn contains(&self, x: f64) -> bool {
        self.gt.is_none_or(|b| x > b)
            && self.gte.is_none_or(|b| x >= b)
            && self.lt.is_none_or(|b| x < b)
            && self.lte.is_none_or(|b| x <= b)
    }

    /// vllm-sr `projectionOutputConfidence`: a logistic of the distance to the
    /// nearest boundary; 1/(1+e^-slope) without bounds.
    pub fn confidence(&self, x: f64, slope: f64) -> f64 {
        let d = [self.gt, self.gte, self.lt, self.lte]
            .into_iter()
            .flatten()
            .map(|b| (x - b).abs())
            .fold(None, |m: Option<f64>, d| Some(m.map_or(d, |m| m.min(d))))
            .unwrap_or(1.0);
        1.0 / (1.0 + (-slope * d).exp())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Score {
        inputs: Vec<Input>,
        bands: Vec<Band>,
        /// Emit every band the score falls in, not just the first.
        multi_emit: bool,
        slope: f64,
    },
    Partition {
        /// `(name, signal, label)`: a member is a predicate signal, or a
        /// choice signal's label.
        members: Vec<Member>,
        softmax: bool,
        temperature: f64,
        default: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    /// The value `projections.<partition>` takes when this member wins.
    pub name: String,
    pub signal: String,
    pub label: Option<String>,
}

/// A compiled projection.
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    pub name: String,
    pub kind: Kind,
}

/// What an input read: `None` is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Read {
    pub matched: bool,
    /// The answer's probability, when it has one.
    pub probability: Option<f64>,
    /// The raw number (a score level, P(true), a numeric expression).
    pub raw: Option<f64>,
}

impl Read {
    pub fn matched(probability: Option<f64>) -> Self {
        Self {
            matched: true,
            probability,
            raw: probability,
        }
    }

    pub fn missed() -> Self {
        Self::default()
    }
}

fn name_ok(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok || name.len() > 64 {
        return Err(format!(
            "{name:?} must match [a-z][a-z0-9_]* (at most 64 characters): it is a CEL field name"
        ));
    }
    if name.ends_with("_p") {
        return Err(format!(
            "{name:?} must not end in _p: projections.<name>_p is a probability"
        ));
    }
    Ok(())
}

fn known(o: &Map<String, Value>, fields: &[&str], what: &str) -> Result<(), String> {
    match o.keys().find(|k| !fields.contains(&k.as_str())) {
        Some(k) => Err(format!("{what}: unknown field {k:?}")),
        None => Ok(()),
    }
}

fn number(o: &Map<String, Value>, k: &str, what: &str) -> Result<Option<f64>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|x| x.is_finite())
            .map(Some)
            .ok_or_else(|| format!("{what}.{k} must be a number")),
    }
}

fn string(o: &Map<String, Value>, k: &str, what: &str) -> Result<Option<String>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(format!("{what}.{k} must be a string")),
    }
}

fn list<'a>(o: &'a Map<String, Value>, k: &str) -> Result<&'a [Value], String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(a)) if a.len() <= MAX_ITEMS => Ok(a),
        Some(Value::Array(_)) => Err(format!("{k} has more than {MAX_ITEMS} items")),
        Some(_) => Err(format!("{k} must be an array")),
    }
}

/// Validate and normalize a projection document (API bodies, `config.json`).
/// Unknown fields are refused; defaults are filled in. CEL inputs are only
/// checked for presence here: the caller compiles them.
pub fn normalize(doc: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    known(doc, &FIELDS, "projection")?;
    let name = string(doc, "name", "projection")?.ok_or("name is required")?;
    name_ok(&name)?;
    let mut out = Map::new();
    out.insert("name".into(), json!(name));
    let description = string(doc, "description", "projection")?.unwrap_or_default();
    if description.chars().count() > 500 {
        return Err("description must be at most 500 characters".into());
    }
    out.insert("description".into(), json!(description));
    let kind = string(doc, "type", "projection")?.unwrap_or_else(|| "score".into());
    match kind.as_str() {
        "score" => {
            let mut inputs = Vec::new();
            for (i, v) in list(doc, "inputs")?.iter().enumerate() {
                let what = format!("inputs[{i}]");
                let o = v
                    .as_object()
                    .ok_or_else(|| format!("{what} must be an object"))?;
                known(
                    o,
                    &[
                        "signal",
                        "label",
                        "cel",
                        "projection",
                        "value",
                        "weight",
                        "match",
                        "miss",
                    ],
                    &what,
                )?;
                let mut n = Map::new();
                let srcs = ["signal", "cel", "projection"]
                    .iter()
                    .filter(|k| o.get(**k).is_some_and(|v| !v.is_null()))
                    .count();
                if srcs != 1 {
                    return Err(format!(
                        "{what} must name exactly one of signal, cel or projection"
                    ));
                }
                for k in ["signal", "cel", "projection"] {
                    if let Some(s) = string(o, k, &what)? {
                        if k != "cel" {
                            name_ok(&s).map_err(|e| format!("{what}.{k}: {e}"))?;
                        }
                        n.insert(k.into(), json!(s));
                    }
                }
                if !n.contains_key("signal")
                    && !n.contains_key("cel")
                    && !n.contains_key("projection")
                {
                    return Err(format!("{what}: the source is empty"));
                }
                if let Some(l) = string(o, "label", &what)? {
                    if !n.contains_key("signal") {
                        return Err(format!("{what}.label applies to a signal input"));
                    }
                    n.insert("label".into(), json!(l));
                }
                let value = string(o, "value", &what)?.unwrap_or_default();
                let vs = ValueSource::parse(&value).ok_or_else(|| {
                    format!("{what}.value must be binary, probability or raw, not {value:?}")
                })?;
                n.insert("value".into(), json!(vs.as_str()));
                n.insert(
                    "weight".into(),
                    json!(number(o, "weight", &what)?.unwrap_or(1.0)),
                );
                if let Some(m) = number(o, "match", &what)? {
                    n.insert("match".into(), json!(m));
                }
                if let Some(m) = number(o, "miss", &what)? {
                    n.insert("miss".into(), json!(m));
                }
                inputs.push(Value::Object(n));
            }
            if inputs.is_empty() {
                return Err("a score needs at least one input".into());
            }
            out.insert("type".into(), json!("score"));
            out.insert("inputs".into(), Value::Array(inputs));
            let mut bands = Vec::new();
            let mut seen = BTreeSet::new();
            for (i, v) in list(doc, "bands")?.iter().enumerate() {
                let what = format!("bands[{i}]");
                let o = v
                    .as_object()
                    .ok_or_else(|| format!("{what} must be an object"))?;
                known(o, &["name", "gt", "gte", "lt", "lte"], &what)?;
                let n =
                    string(o, "name", &what)?.ok_or_else(|| format!("{what}.name is required"))?;
                name_ok(&n).map_err(|e| format!("{what}.name: {e}"))?;
                if n == name || !seen.insert(n.clone()) {
                    return Err(format!("{what}.name {n:?} is used twice"));
                }
                let mut b = Map::new();
                b.insert("name".into(), json!(n));
                for k in ["gt", "gte", "lt", "lte"] {
                    if let Some(x) = number(o, k, &what)? {
                        b.insert(k.into(), json!(x));
                    }
                }
                bands.push(Value::Object(b));
            }
            out.insert("bands".into(), Value::Array(bands));
            let method =
                string(doc, "method", "projection")?.unwrap_or_else(|| "threshold_bands".into());
            if !matches!(method.as_str(), "threshold_bands" | "multi_emit") {
                return Err(format!(
                    "method must be threshold_bands or multi_emit, not {method:?}"
                ));
            }
            out.insert("method".into(), json!(method));
            let slope = number(doc, "slope", "projection")?.unwrap_or(DEFAULT_SLOPE);
            if slope <= 0.0 {
                return Err("slope must be positive".into());
            }
            out.insert("slope".into(), json!(slope));
        }
        "partition" => {
            let mut members = Vec::new();
            let mut seen = BTreeSet::new();
            for (i, v) in list(doc, "members")?.iter().enumerate() {
                let what = format!("members[{i}]");
                let (signal, label, mname) = match v {
                    Value::String(s) => (s.trim().to_string(), None, None),
                    Value::Object(o) => {
                        known(o, &["name", "signal", "label"], &what)?;
                        (
                            string(o, "signal", &what)?
                                .ok_or_else(|| format!("{what}.signal is required"))?,
                            string(o, "label", &what)?,
                            string(o, "name", &what)?,
                        )
                    }
                    _ => {
                        return Err(format!(
                            "{what} must be a signal name or {{signal, label, name}}"
                        ));
                    }
                };
                name_ok(&signal).map_err(|e| format!("{what}.signal: {e}"))?;
                let mname = mname
                    .or_else(|| label.clone())
                    .unwrap_or_else(|| signal.clone());
                if !seen.insert(mname.clone()) {
                    return Err(format!("{what}: member {mname:?} is listed twice"));
                }
                let mut m = Map::new();
                m.insert("name".into(), json!(mname));
                m.insert("signal".into(), json!(signal));
                if let Some(l) = label {
                    m.insert("label".into(), json!(l));
                }
                members.push(Value::Object(m));
            }
            if members.len() < 2 {
                return Err("a partition needs at least two members".into());
            }
            out.insert("type".into(), json!("partition"));
            out.insert("members".into(), Value::Array(members));
            let semantics =
                string(doc, "semantics", "projection")?.unwrap_or_else(|| "exclusive".into());
            let semantics = match semantics.as_str() {
                "exclusive" => "exclusive",
                "softmax" | "softmax_exclusive" => "softmax",
                other => {
                    return Err(format!(
                        "semantics must be exclusive or softmax, not {other:?}"
                    ));
                }
            };
            out.insert("semantics".into(), json!(semantics));
            let t = number(doc, "temperature", "projection")?.unwrap_or(1.0);
            if t <= 0.0 {
                return Err("temperature must be positive".into());
            }
            out.insert("temperature".into(), json!(t));
            if let Some(d) = string(doc, "default", "projection")? {
                out.insert("default".into(), json!(d));
            }
        }
        other => return Err(format!("type must be score or partition, not {other:?}")),
    }
    let enabled = match doc.get("enabled") {
        None | Some(Value::Null) => true,
        Some(v) => v.as_bool().ok_or("enabled must be a boolean")?,
    };
    out.insert("enabled".into(), json!(enabled));
    if let Some(o) = string(doc, "origin", "projection")? {
        out.insert("origin".into(), json!(o));
    }
    for k in ["created_at", "updated_at"] {
        if let Some(v) = doc.get(k).filter(|v| v.is_string()) {
            out.insert(k.into(), v.clone());
        }
    }
    Ok(out)
}

impl Projection {
    /// Build from a normalized document.
    pub fn compile(d: &Map<String, Value>) -> Self {
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        let f = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);
        let name = d["name"].as_str().unwrap_or("").to_string();
        let kind = if d["type"] == "partition" {
            Kind::Partition {
                members: d["members"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|m| Member {
                        name: s(m, "name").unwrap_or_default(),
                        signal: s(m, "signal").unwrap_or_default(),
                        label: s(m, "label"),
                    })
                    .collect(),
                softmax: d["semantics"] == "softmax",
                temperature: d["temperature"].as_f64().unwrap_or(1.0),
                default: s(&Value::Object(d.clone()), "default"),
            }
        } else {
            Kind::Score {
                inputs: d["inputs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|i| Input {
                        source: if let Some(n) = s(i, "signal") {
                            Source::Signal {
                                name: n,
                                label: s(i, "label"),
                            }
                        } else if let Some(p) = s(i, "projection") {
                            Source::Projection(p)
                        } else {
                            Source::Cel(s(i, "cel").unwrap_or_default())
                        },
                        value: ValueSource::parse(i["value"].as_str().unwrap_or(""))
                            .unwrap_or(ValueSource::Binary),
                        weight: f(i, "weight").unwrap_or(1.0),
                        matched: f(i, "match").unwrap_or(1.0),
                        miss: f(i, "miss").unwrap_or(0.0),
                    })
                    .collect(),
                bands: d["bands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|b| Band {
                        name: s(b, "name").unwrap_or_default(),
                        gt: f(b, "gt"),
                        gte: f(b, "gte"),
                        lt: f(b, "lt"),
                        lte: f(b, "lte"),
                    })
                    .collect(),
                multi_emit: d["method"] == "multi_emit",
                slope: d["slope"].as_f64().unwrap_or(DEFAULT_SLOPE),
            }
        };
        Self { name, kind }
    }

    /// Band names (score) — the extra CEL names this projection publishes.
    pub fn band_names(&self) -> Vec<&str> {
        match &self.kind {
            Kind::Score { bands, .. } => bands.iter().map(|b| b.name.as_str()).collect(),
            Kind::Partition { .. } => Vec::new(),
        }
    }

    /// Signals the projection reads directly.
    pub fn signals(&self) -> Vec<&str> {
        match &self.kind {
            Kind::Score { inputs, .. } => inputs
                .iter()
                .filter(|i| i.weight != 0.0)
                .filter_map(|i| match &i.source {
                    Source::Signal { name, .. } => Some(name.as_str()),
                    _ => None,
                })
                .collect(),
            Kind::Partition { members, .. } => members.iter().map(|m| m.signal.as_str()).collect(),
        }
    }

    /// CEL expressions of the inputs (weight ≠ 0).
    pub fn expressions(&self) -> Vec<&str> {
        match &self.kind {
            Kind::Score { inputs, .. } => inputs
                .iter()
                .filter(|i| i.weight != 0.0)
                .filter_map(|i| match &i.source {
                    Source::Cel(e) => Some(e.as_str()),
                    _ => None,
                })
                .collect(),
            Kind::Partition { .. } => Vec::new(),
        }
    }

    /// Projection names (or band names) this one reads.
    pub fn reads(&self) -> Vec<&str> {
        match &self.kind {
            Kind::Score { inputs, .. } => inputs
                .iter()
                .filter(|i| i.weight != 0.0)
                .filter_map(|i| match &i.source {
                    Source::Projection(p) => Some(p.as_str()),
                    _ => None,
                })
                .collect(),
            Kind::Partition { .. } => Vec::new(),
        }
    }
}

/// One evaluated projection, for the decision trace.
#[derive(Debug, Clone, PartialEq)]
pub struct Traced {
    pub name: String,
    /// The score, or `None` when unknown.
    pub value: Option<Value>,
    /// Bands emitted.
    pub emitted: Vec<String>,
    /// Why it is unknown.
    pub reason: Option<String>,
}

impl Traced {
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("name".into(), json!(self.name));
        if let Some(v) = &self.value {
            o.insert("value".into(), v.clone());
        }
        if !self.emitted.is_empty() {
            o.insert("bands".into(), json!(self.emitted));
        }
        if let Some(r) = &self.reason {
            o.insert("reason".into(), json!(r));
        }
        Value::Object(o)
    }
}

/// The served projections, in evaluation order.
#[derive(Debug, Default)]
pub struct ProjectionSet {
    /// Dependencies before dependants.
    ordered: Vec<Arc<Projection>>,
    by_name: HashMap<String, usize>,
    /// Band name → owning projection name.
    bands: HashMap<String, String>,
}

/// Why a set of projections cannot be served together.
pub fn check_set(docs: &[Map<String, Value>]) -> Result<(), String> {
    let ps: Vec<Projection> = docs.iter().map(Projection::compile).collect();
    let mut names: BTreeMap<&str, &str> = BTreeMap::new();
    for p in &ps {
        for n in std::iter::once(p.name.as_str()).chain(p.band_names()) {
            if let Some(owner) = names.insert(n, &p.name) {
                return Err(format!(
                    "projection name {n:?} is used by both {owner:?} and {:?}",
                    p.name
                ));
            }
        }
    }
    order(&ps).map(|_| ())
}

/// Dependencies first (vllm-sr `topologicalScoreOrder`); a cycle is an error.
fn order(ps: &[Projection]) -> Result<Vec<usize>, String> {
    let mut owner: HashMap<&str, usize> = HashMap::new();
    for (i, p) in ps.iter().enumerate() {
        owner.insert(&p.name, i);
        for b in p.band_names() {
            owner.insert(b, i);
        }
    }
    let mut state = vec![0u8; ps.len()];
    let mut out = Vec::with_capacity(ps.len());
    fn visit(
        i: usize,
        ps: &[Projection],
        owner: &HashMap<&str, usize>,
        state: &mut [u8],
        out: &mut Vec<usize>,
    ) -> Result<(), String> {
        match state[i] {
            2 => return Ok(()),
            1 => {
                return Err(format!(
                    "projection {:?} reads itself through a cycle",
                    ps[i].name
                ));
            }
            _ => {}
        }
        state[i] = 1;
        for r in ps[i].reads() {
            if let Some(&j) = owner.get(r) {
                visit(j, ps, owner, state, out)?;
            }
        }
        state[i] = 2;
        out.push(i);
        Ok(())
    }
    for i in 0..ps.len() {
        visit(i, ps, &owner, &mut state, &mut out)?;
    }
    Ok(out)
}

impl ProjectionSet {
    /// Build from stored documents. A document that does not validate, a
    /// duplicate name or a cycle is logged by the caller and left out.
    pub fn compile(docs: &[Map<String, Value>]) -> (Self, Vec<String>) {
        let mut errors = Vec::new();
        let mut ps: Vec<Projection> = Vec::new();
        let mut taken: BTreeSet<String> = BTreeSet::new();
        for d in docs {
            let d = match normalize(d) {
                Ok(d) => d,
                Err(e) => {
                    errors.push(format!("projection {:?}: {e}", d.get("name")));
                    continue;
                }
            };
            if d["enabled"] == json!(false) {
                continue;
            }
            let p = Projection::compile(&d);
            let names: Vec<String> = std::iter::once(p.name.clone())
                .chain(p.band_names().into_iter().map(String::from))
                .collect();
            if let Some(n) = names.iter().find(|n| taken.contains(*n)) {
                errors.push(format!("projection {:?}: name {n:?} is taken", p.name));
                continue;
            }
            taken.extend(names);
            ps.push(p);
        }
        let idx = match order(&ps) {
            Ok(i) => i,
            Err(e) => {
                errors.push(e);
                return (Self::default(), errors);
            }
        };
        let mut set = Self::default();
        for i in idx {
            let p = ps[i].clone();
            for b in p.band_names() {
                set.bands.insert(b.to_string(), p.name.clone());
            }
            set.by_name.insert(p.name.clone(), set.ordered.len());
            set.ordered.push(Arc::new(p));
        }
        (set, errors)
    }

    pub fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ordered.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Projection>> {
        self.ordered.iter()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<Projection>> {
        self.by_name.get(name).map(|&i| &self.ordered[i])
    }

    /// The projection publishing a CEL name (its own name, a band or `<x>_p`).
    pub fn owner(&self, cel_name: &str) -> Option<&Arc<Projection>> {
        let n = cel_name.strip_suffix("_p").unwrap_or(cel_name);
        self.get(n)
            .or_else(|| self.bands.get(n).and_then(|o| self.get(o)))
            .or_else(|| self.get(cel_name))
    }

    /// The projections `names` (CEL names) need, dependencies included, in
    /// evaluation order.
    pub fn closure(&self, names: &[String]) -> Vec<Arc<Projection>> {
        let mut want: BTreeSet<usize> = BTreeSet::new();
        let mut stack: Vec<usize> = names
            .iter()
            .filter_map(|n| self.owner(n))
            .filter_map(|p| self.by_name.get(&p.name).copied())
            .collect();
        while let Some(i) = stack.pop() {
            if !want.insert(i) {
                continue;
            }
            for r in self.ordered[i].reads() {
                if let Some(p) = self.owner(r)
                    && let Some(&j) = self.by_name.get(&p.name)
                {
                    stack.push(j);
                }
            }
        }
        want.into_iter().map(|i| self.ordered[i].clone()).collect()
    }
}

/// Evaluate projections in order (as [`ProjectionSet::closure`] returns
/// them). `read(projection, input index)` resolves a signal or CEL input;
/// `member(signal, label)` resolves a partition member. Returns the CEL map
/// entries and the trace.
pub fn evaluate(
    projections: &[Arc<Projection>],
    read: &mut dyn FnMut(&Source) -> Option<Read>,
) -> (Map<String, Value>, Vec<Traced>) {
    let mut out = Map::new();
    let mut trace = Vec::new();
    for p in projections {
        let t = match &p.kind {
            Kind::Score {
                inputs,
                bands,
                multi_emit,
                slope,
            } => {
                let mut total = 0.0;
                let mut failed: Option<String> = None;
                for i in inputs.iter().filter(|i| i.weight != 0.0) {
                    let v = match &i.source {
                        Source::Projection(n) => {
                            // A projection input reads a score (or a band as 1/0), or with
                            // `probability` a band's confidence (0 when not emitted).
                            let p = format!("{n}_p");
                            match (i.value, out.get(n)) {
                                (_, None) => None,
                                (ValueSource::Probability, Some(Value::Bool(false))) => Some(0.0),
                                (ValueSource::Probability, Some(_)) => {
                                    Some(out.get(&p).and_then(Value::as_f64).unwrap_or(1.0))
                                }
                                (_, Some(Value::Bool(b))) => Some(if *b { 1.0 } else { 0.0 }),
                                (_, Some(v)) => Some(v.as_f64().unwrap_or(0.0)),
                            }
                        }
                        src => read(src).map(|r| match i.value {
                            ValueSource::Binary => {
                                if r.matched {
                                    i.matched
                                } else {
                                    i.miss
                                }
                            }
                            ValueSource::Probability => {
                                if r.matched {
                                    r.probability.filter(|p| *p > 0.0).unwrap_or(1.0)
                                } else {
                                    0.0
                                }
                            }
                            ValueSource::Raw => r.raw.unwrap_or(0.0),
                        }),
                    };
                    match v {
                        Some(v) => total += i.weight * v,
                        None => {
                            failed = Some(match &i.source {
                                Source::Signal { name, .. } => format!("signal {name} is unknown"),
                                Source::Cel(e) => format!("{e:?} could not be evaluated"),
                                Source::Projection(n) => format!("projection {n} is unknown"),
                            });
                            break;
                        }
                    }
                }
                if let Some(reason) = failed {
                    Traced {
                        name: p.name.clone(),
                        value: None,
                        emitted: Vec::new(),
                        reason: Some(reason),
                    }
                } else {
                    out.insert(p.name.clone(), json!(total));
                    let mut emitted = Vec::new();
                    for b in bands {
                        let hit = b.contains(total) && (*multi_emit || emitted.is_empty());
                        out.insert(b.name.clone(), json!(hit));
                        if hit {
                            out.insert(format!("{}_p", b.name), json!(b.confidence(total, *slope)));
                            emitted.push(b.name.clone());
                        }
                    }
                    Traced {
                        name: p.name.clone(),
                        value: Some(json!(total)),
                        emitted,
                        reason: None,
                    }
                }
            }
            Kind::Partition {
                members,
                softmax,
                temperature,
                default,
            } => {
                let mut reads = Vec::with_capacity(members.len());
                let mut failed = None;
                for m in members {
                    match read(&Source::Signal {
                        name: m.signal.clone(),
                        label: m.label.clone(),
                    }) {
                        Some(r) => reads.push(r),
                        None => {
                            failed = Some(format!("signal {} is unknown", m.signal));
                            break;
                        }
                    }
                }
                match failed {
                    Some(reason) => Traced {
                        name: p.name.clone(),
                        value: None,
                        emitted: Vec::new(),
                        reason: Some(reason),
                    },
                    None => {
                        let (winner, prob) = partition_winner(&reads, *softmax, *temperature);
                        let value = match winner {
                            Some(i) => Some(members[i].name.clone()),
                            None => default.clone(),
                        };
                        if let Some(v) = &value {
                            out.insert(p.name.clone(), json!(v));
                            out.insert(format!("{}_p", p.name), json!(prob.unwrap_or(0.0)));
                        }
                        Traced {
                            name: p.name.clone(),
                            value: value.map(Value::String),
                            emitted: Vec::new(),
                            reason: None,
                        }
                    }
                }
            }
        };
        trace.push(t);
    }
    (out, trace)
}

/// The winning member: exclusive picks the matched member with the highest
/// probability (first on ties); softmax picks the member with the highest
/// softmax of the matched members' probabilities at `temperature` and
/// reports that softmax probability.
pub fn partition_winner(
    reads: &[Read],
    softmax: bool,
    temperature: f64,
) -> (Option<usize>, Option<f64>) {
    let scored: Vec<(usize, f64)> = reads
        .iter()
        .enumerate()
        .filter(|(_, r)| r.matched)
        .map(|(i, r)| (i, r.probability.unwrap_or(1.0)))
        .collect();
    let best = scored
        .iter()
        .copied()
        .fold(None, |b: Option<(usize, f64)>, (i, p)| match b {
            Some((_, bp)) if bp >= p => b,
            _ => Some((i, p)),
        });
    let Some((i, p)) = best else {
        return (None, None);
    };
    if !softmax {
        return (Some(i), Some(p));
    }
    let t = temperature.max(1e-6);
    let z: f64 = scored.iter().map(|(_, q)| ((q - p) / t).exp()).sum();
    (Some(i), Some(1.0 / z))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(docs: Value) -> ProjectionSet {
        let docs: Vec<Map<String, Value>> = docs
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d.as_object().unwrap().clone())
            .collect();
        let (s, errors) = ProjectionSet::compile(&docs);
        assert!(errors.is_empty(), "{errors:?}");
        s
    }

    /// Signal answers: name → (value, probability); `None` value = unknown.
    fn run(s: &ProjectionSet, answers: &[(&str, Option<Value>, f64)]) -> Map<String, Value> {
        let all: Vec<String> = s.iter().map(|p| p.name.clone()).collect();
        let ps = s.closure(&all);
        let mut read = |src: &Source| match src {
            Source::Signal { name, label } => {
                let (_, v, p) = answers.iter().find(|(n, _, _)| n == name)?;
                let v = v.as_ref()?;
                let matched = match (v, label) {
                    (Value::String(s), Some(l)) => s == l,
                    (Value::Bool(b), _) => *b,
                    (Value::Number(_), _) => true,
                    _ => true,
                };
                Some(Read {
                    matched,
                    probability: Some(*p),
                    raw: v.as_f64().or(Some(*p)),
                })
            }
            Source::Cel(e) => match e.as_str() {
                "true" => Some(Read::matched(None)),
                "false" => Some(Read::missed()),
                _ => None,
            },
            Source::Projection(_) => None,
        };
        evaluate(&ps, &mut read).0
    }

    // Upstream `TestApplyProjectionsAddsDerivedOutputsAndScores`
    // (classification/classifier_projections_test.go @ 42578dd5b).
    #[test]
    fn weighted_sum_with_threshold_bands() {
        let s = set(json!([{
            "name": "difficulty_score",
            "inputs": [
                {"signal": "reasoning_request_markers", "weight": 0.6, "value": "confidence"},
                {"cel": "true", "weight": 0.2}
            ],
            "bands": [{"name": "balance_medium", "lt": 0.7}, {"name": "balance_reasoning", "gte": 0.7}]
        }]));
        let m = run(&s, &[("reasoning_request_markers", Some(json!(true)), 0.9)]);
        let score = m["difficulty_score"].as_f64().unwrap();
        assert!((0.73..=0.75).contains(&score), "{score}");
        assert_eq!(m["balance_reasoning"], json!(true));
        assert_eq!(m["balance_medium"], json!(false));
        let c = m["balance_reasoning_p"].as_f64().unwrap();
        assert!(c > 0.0 && c <= 1.0);
    }

    // Upstream `TestProjectionInputExplicitZeroMatch` (classifier_projection_inputs_test.go).
    #[test]
    fn explicit_zero_match_stays_zero() {
        let s = set(json!([{
            "name": "s",
            "inputs": [{"signal": "a", "weight": 1.0, "match": 0.0, "miss": 0.5}],
            "bands": [{"name": "zero", "lte": 0.0}]
        }]));
        let m = run(&s, &[("a", Some(json!(true)), 1.0)]);
        assert_eq!(m["s"], json!(0.0));
        assert_eq!(m["zero"], json!(true));
        let m = run(&s, &[("a", Some(json!(false)), 1.0)]);
        assert_eq!(m["s"], json!(0.5));
    }

    // Upstream `TestApplyProjectionsScoreConsumesEarlierScore`,
    // `TestApplyProjectionsReverseDeclarationOrder` and `TestTopologicalScoreOrderIndependentOfDeclaration`.
    #[test]
    fn score_reads_another_score_in_any_declaration_order() {
        let s = set(json!([
            {"name": "outer", "inputs": [{"projection": "inner", "weight": 2.0, "value": "raw"}],
             "bands": [{"name": "outer_high", "gte": 1.0}]},
            {"name": "inner", "inputs": [{"signal": "a", "weight": 0.6}]}
        ]));
        let order: Vec<&str> = s.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(order, ["inner", "outer"]);
        let m = run(&s, &[("a", Some(json!(true)), 1.0)]);
        assert!((m["outer"].as_f64().unwrap() - 1.2).abs() < 1e-9);
        assert_eq!(m["outer_high"], json!(true));
    }

    // Upstream `TestApplyProjectionsThreeLevelChain`.
    #[test]
    fn three_level_chain() {
        let s = set(json!([
            {"name": "c", "inputs": [{"projection": "b", "weight": 1.0}]},
            {"name": "b", "inputs": [{"projection": "a", "weight": 0.5}]},
            {"name": "a", "inputs": [{"signal": "x", "weight": 4.0}]}
        ]));
        let m = run(&s, &[("x", Some(json!(true)), 1.0)]);
        assert_eq!(m["c"], json!(2.0));
    }

    // Upstream `TestApplyProjectionsScoreConsumesConfidence`: a band's confidence as an input.
    #[test]
    fn score_reads_a_band_confidence() {
        let s = set(json!([
            {"name": "base", "inputs": [{"signal": "x", "weight": 1.0}],
             "bands": [{"name": "base_high", "gte": 0.5}]},
            {"name": "derived", "inputs": [{"projection": "base_high", "weight": 1.0, "value": "probability"}]}
        ]));
        let m = run(&s, &[("x", Some(json!(true)), 1.0)]);
        let expected = 1.0 / (1.0 + (-12.0f64 * 0.5).exp());
        assert!((m["derived"].as_f64().unwrap() - expected).abs() < 1e-9);
        let m = run(&s, &[("x", Some(json!(false)), 1.0)]);
        assert_eq!(m["derived"], json!(0.0));
    }

    // Upstream `TestProjectionInputValueRawReadsSignalValues`, `…RawNegativeValues`,
    // `TestProjectionMixedRawAndConfidenceInputs`.
    #[test]
    fn raw_and_probability_inputs_mix() {
        let s = set(json!([{
            "name": "mix",
            "inputs": [
                {"signal": "level", "weight": -0.5, "value": "raw"},
                {"signal": "p", "weight": 1.0, "value": "probability"}
            ]
        }]));
        let m = run(
            &s,
            &[
                ("level", Some(json!(2.0)), 0.0),
                ("p", Some(json!(true)), 0.8),
            ],
        );
        assert!((m["mix"].as_f64().unwrap() - (-1.0 + 0.8)).abs() < 1e-9);
    }

    // Upstream `TestApplyProjectionsMultiEmitEmitsAllMatchingBands`,
    // `TestApplyProjectionsThresholdBandsEmitsFirstMatchOnly`, `…EmptyMethodDefaultsToFirstHit`.
    #[test]
    fn multi_emit_and_first_hit() {
        let bands = json!([{"name": "b1", "gte": 0.1}, {"name": "b2", "gte": 0.2}, {"name": "b3", "gte": 0.9}]);
        let first =
            set(json!([{"name": "s", "inputs": [{"signal": "x", "weight": 0.5}], "bands": bands}]));
        let m = run(&first, &[("x", Some(json!(true)), 1.0)]);
        assert_eq!(
            (m["b1"].clone(), m["b2"].clone(), m["b3"].clone()),
            (json!(true), json!(false), json!(false))
        );
        let multi = set(
            json!([{"name": "s", "method": "multi_emit", "inputs": [{"signal": "x", "weight": 0.5}], "bands": bands}]),
        );
        let m = run(&multi, &[("x", Some(json!(true)), 1.0)]);
        assert_eq!(
            (m["b1"].clone(), m["b2"].clone(), m["b3"].clone()),
            (json!(true), json!(true), json!(false))
        );
    }

    // Upstream `TestProjectionFailureReachesDecisionUnknownPolicy` and
    // `TestProjectionNoMatchRemainsAnObservedZero` (classifier_projection_unknown_test.go).
    #[test]
    fn unknown_input_leaves_the_projection_absent_but_a_miss_is_zero() {
        let s = set(json!([
            {"name": "risk", "inputs": [{"signal": "jb", "weight": 1.0}, {"signal": "ignored", "weight": 0.0}],
             "bands": [{"name": "risk_low", "lt": 0.5}]},
            {"name": "after", "inputs": [{"projection": "risk", "weight": 1.0}]}
        ]));
        let m = run(&s, &[("jb", None, 0.0)]);
        assert!(!m.contains_key("risk") && !m.contains_key("risk_low") && !m.contains_key("after"));
        let m = run(&s, &[("jb", Some(json!(false)), 0.9)]);
        assert_eq!(m["risk"], json!(0.0));
        assert_eq!(m["risk_low"], json!(true));
        assert_eq!(m["after"], json!(0.0));
    }

    #[test]
    fn band_confidence_follows_the_nearest_boundary() {
        let b = Band {
            name: "x".into(),
            gte: Some(0.5),
            lt: Some(0.9),
            ..Default::default()
        };
        let c = b.confidence(0.6, 12.0);
        assert!((c - 1.0 / (1.0 + (-12.0f64 * 0.1).exp())).abs() < 1e-12);
        let none = Band::default();
        assert!((none.confidence(3.0, 12.0) - 1.0 / (1.0 + (-12.0f64).exp())).abs() < 1e-12);
    }

    #[test]
    fn partitions_pick_one_winner() {
        let s = set(json!([{
            "name": "lane", "type": "partition", "default": "chat",
            "members": ["math", {"signal": "subject", "label": "law", "name": "law"}]
        }]));
        let m = run(
            &s,
            &[
                ("math", Some(json!(true)), 0.7),
                ("subject", Some(json!("law")), 0.9),
            ],
        );
        assert_eq!(m["lane"], json!("law"));
        let m = run(
            &s,
            &[
                ("math", Some(json!(true)), 0.7),
                ("subject", Some(json!("bio")), 0.9),
            ],
        );
        assert_eq!(m["lane"], json!("math"));
        let m = run(
            &s,
            &[
                ("math", Some(json!(false)), 0.7),
                ("subject", Some(json!("bio")), 0.9),
            ],
        );
        assert_eq!(m["lane"], json!("chat"));
        let (w, p) = partition_winner(
            &[Read::matched(Some(0.6)), Read::matched(Some(0.6))],
            true,
            1.0,
        );
        assert_eq!(w, Some(0));
        assert!((p.unwrap() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn validation_refuses_bad_documents() {
        let bad = |d: Value| normalize(d.as_object().unwrap()).unwrap_err();
        assert!(bad(json!({"name": "x"})).contains("at least one input"));
        assert!(bad(json!({"name": "x_p", "inputs": [{"signal": "a"}]})).contains("_p"));
        assert!(
            bad(json!({"name": "x", "inputs": [{"signal": "a", "cel": "true"}]}))
                .contains("exactly one")
        );
        assert!(
            bad(json!({"name": "x", "inputs": [{"signal": "a", "value": "loud"}]}))
                .contains("binary")
        );
        assert!(
            bad(json!({"name": "x", "inputs": [{"signal": "a"}], "bands": [{"name": "x"}]}))
                .contains("twice")
        );
        assert!(
            bad(json!({"name": "x", "type": "partition", "members": ["a"]}))
                .contains("two members")
        );
        assert!(bad(json!({"name": "x", "inputs": [{"signal": "a"}], "oops": 1})).contains("oops"));
        let cyc = vec![
            normalize(
                json!({"name": "a", "inputs": [{"projection": "b"}]})
                    .as_object()
                    .unwrap(),
            )
            .unwrap(),
            normalize(
                json!({"name": "b", "inputs": [{"projection": "a"}]})
                    .as_object()
                    .unwrap(),
            )
            .unwrap(),
        ];
        assert!(check_set(&cyc).unwrap_err().contains("cycle"));
        let dup = vec![
            normalize(
                json!({"name": "a", "inputs": [{"signal": "s"}], "bands": [{"name": "hi"}]})
                    .as_object()
                    .unwrap(),
            )
            .unwrap(),
            normalize(
                json!({"name": "b", "inputs": [{"signal": "s"}], "bands": [{"name": "hi"}]})
                    .as_object()
                    .unwrap(),
            )
            .unwrap(),
        ];
        assert!(check_set(&dup).unwrap_err().contains("hi"));
    }
}
