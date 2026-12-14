//! Projections served to routing rules (`ogr_signals::projections`, ported
//! from vLLM Semantic Router's `routing.projections`).
//!
//! A projection is a governance document (kind `routing_projection`). Rules
//! read its values as `projections.<name>` (a score, or a partition's
//! winner), `projections.<band>` (a band of a score: true when emitted) and
//! `projections.<x>_p` (a band's or a winner's probability). A rule that
//! reads a projection makes the gateway ask the signals the projection reads
//! and compute the content facts its CEL inputs read; nothing is computed
//! for a request whose rules read no projection. CEL inputs compile with the
//! rule set.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use ogr_signals::projections::{self as core, Projection, ProjectionSet, Read, Source, Traced};
use serde_json::{Map, Value, json};

/// Governance document kind.
pub const KIND: &str = "routing_projection";
/// The CEL map variable.
pub const VAR: &str = "projections";

/// A compiled CEL input.
pub(crate) struct Program {
    program: cel::Program,
    lexicon: Option<Arc<ogr_signals::cel::Lexicon>>,
}

/// The served projections with their compiled CEL inputs.
#[derive(Default)]
pub struct Projections {
    pub set: ProjectionSet,
    programs: HashMap<String, Program>,
    /// Per projection: the signals and content facts it reads (directly).
    reads: HashMap<String, (Vec<String>, Vec<&'static str>)>,
}

impl std::fmt::Debug for Projections {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Projections")
            .field("len", &self.set.len())
            .finish()
    }
}

/// Validate a projection document (API, `config.json`): the shape, and that
/// its CEL inputs compile.
pub fn normalize(doc: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let d = core::normalize(doc)?;
    for e in Projection::compile(&d).expressions() {
        cel::Program::compile(e).map_err(|err| format!("invalid CEL input {e:?}: {err}"))?;
    }
    Ok(d)
}

/// Check that documents can be served together (unique names, no cycle).
pub fn check_set(docs: &[Map<String, Value>]) -> Result<(), String> {
    core::check_set(docs)
}

impl Projections {
    /// Build from stored documents; one that cannot be served is logged and left out.
    pub fn compile(docs: &[Value]) -> Self {
        let maps: Vec<Map<String, Value>> =
            docs.iter().filter_map(|d| d.as_object().cloned()).collect();
        let (set, errors) = ProjectionSet::compile(&maps);
        for e in errors {
            tracing::warn!(error = %e, "projection cannot be served");
        }
        let mut programs = HashMap::new();
        let mut reads = HashMap::new();
        for p in set.iter() {
            let mut signals: BTreeSet<String> = p.signals().into_iter().map(String::from).collect();
            let mut facts: BTreeSet<&'static str> = BTreeSet::new();
            for e in p.expressions() {
                signals.extend(crate::signals::referenced(e));
                facts.extend(ogr_core::facts::referenced(e));
                if programs.contains_key(e) {
                    continue;
                }
                match cel::Program::compile(e) {
                    Ok(program) => {
                        let lexicon = ogr_signals::cel::Lexicon::compile(&program);
                        programs.insert(e.to_string(), Program { program, lexicon });
                    }
                    Err(err) => {
                        tracing::warn!(projection = %p.name, error = %err, "projection CEL input does not compile; it is unknown")
                    }
                }
            }
            reads.insert(
                p.name.clone(),
                (signals.into_iter().collect(), facts.into_iter().collect()),
            );
        }
        Self {
            set,
            programs,
            reads,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// The signals and facts that reading `names` (CEL names under
    /// `projections.`) needs, through every projection they depend on.
    pub fn needs(&self, names: &[String]) -> (Vec<String>, Vec<&'static str>) {
        let mut signals = BTreeSet::new();
        let mut facts = BTreeSet::new();
        for p in self.set.closure(names) {
            if let Some((s, f)) = self.reads.get(&p.name) {
                signals.extend(s.iter().cloned());
                facts.extend(f.iter().copied());
            }
        }
        (signals.into_iter().collect(), facts.into_iter().collect())
    }

    /// Compute what `names` need over the rule variables (`signals`, facts,
    /// request metadata): the `projections` map and the trace.
    pub fn evaluate(
        &self,
        names: &[String],
        vars: &Map<String, Value>,
    ) -> (Map<String, Value>, Vec<Traced>) {
        let ps = self.set.closure(names);
        if ps.is_empty() {
            return (Map::new(), Vec::new());
        }
        let empty = Map::new();
        let signals = vars
            .get("signals")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let mut read = |src: &Source| -> Option<Read> {
            match src {
                Source::Signal { name, label } => read_signal(signals, name, label.as_deref()),
                Source::Cel(e) => {
                    let p = self.programs.get(e)?;
                    match crate::routing::execute(&p.program, p.lexicon.as_ref(), vars).ok()? {
                        cel::Value::Bool(b) => Some(if b {
                            Read::matched(None)
                        } else {
                            Read::missed()
                        }),
                        cel::Value::Int(i) => Some(Read {
                            matched: i != 0,
                            probability: None,
                            raw: Some(i as f64),
                        }),
                        cel::Value::UInt(u) => Some(Read {
                            matched: u != 0,
                            probability: None,
                            raw: Some(u as f64),
                        }),
                        cel::Value::Float(f) => Some(Read {
                            matched: f != 0.0,
                            probability: None,
                            raw: Some(f),
                        }),
                        _ => None,
                    }
                }
                Source::Projection(_) => None,
            }
        };
        core::evaluate(&ps, &mut read)
    }
}

/// How a signal answer reads as a projection input: a choice matches its
/// label (any answer without one), a predicate matches when true, a score
/// always (its level is the raw value). Absent = unknown.
pub fn read_signal(signals: &Map<String, Value>, name: &str, label: Option<&str>) -> Option<Read> {
    let v = signals.get(name)?;
    let pv = signals.get(&format!("{name}_p"));
    let p = pv.and_then(Value::as_f64);
    Some(match v {
        // A set: the selected labels, `<name>_p` every answered label's
        // probability. With a label, it matches when selected and reads its
        // probability (an unanswered label is unknown); without one, when
        // anything is selected, reading the best label's.
        Value::Array(selected) => {
            let ps = pv.and_then(Value::as_object);
            let p_of = |l: &str| ps.and_then(|m| m.get(l)).and_then(Value::as_f64);
            let has = |l: &str| selected.iter().any(|s| s.as_str() == Some(l));
            match label {
                Some(l) => {
                    let matched = has(l);
                    if !matched && ps.is_some() && p_of(l).is_none() {
                        return None;
                    }
                    let pl = p_of(l).unwrap_or(if matched { 1.0 } else { 0.0 });
                    Read {
                        matched,
                        probability: Some(pl),
                        raw: Some(pl),
                    }
                }
                None => {
                    let best = selected
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|l| p_of(l).unwrap_or(1.0))
                        .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
                    Read {
                        matched: !selected.is_empty(),
                        probability: Some(best.unwrap_or(0.0)),
                        raw: Some(best.unwrap_or(0.0)),
                    }
                }
            }
        }
        Value::String(s) => {
            let matched = label.is_none_or(|l| l == s);
            Read {
                matched,
                probability: if matched { p } else { Some(0.0) },
                raw: Some(if matched { p.unwrap_or(1.0) } else { 0.0 }),
            }
        }
        Value::Bool(b) => Read {
            matched: *b,
            probability: p.map(|p| if *b { p } else { 1.0 - p }),
            raw: p.or(Some(if *b { 1.0 } else { 0.0 })),
        },
        other => Read {
            matched: true,
            probability: None,
            raw: other.as_f64(),
        },
    })
}

/// The trace as JSON.
pub fn trace_json(t: &[Traced]) -> Value {
    Value::Array(t.iter().map(Traced::to_json).collect())
}

/// Every CEL name projections publish (for the console's autocomplete).
pub fn cel_names(p: &Projection) -> Vec<String> {
    let mut out = vec![p.name.clone()];
    for b in p.band_names() {
        out.push(b.to_string());
        out.push(format!("{b}_p"));
    }
    if matches!(p.kind, ogr_signals::projections::Kind::Partition { .. }) {
        out.push(format!("{}_p", p.name));
    }
    out
}

/// A projection as served (for the API's `served` field).
pub fn describe(p: &Projection) -> Value {
    json!({"name": p.name, "cel": cel_names(p)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_reads() {
        let s = json!({"task": "legal", "task_p": 0.8, "pii": false, "pii_p": 0.1, "level": 2.0})
            .as_object()
            .unwrap()
            .clone();
        let r = read_signal(&s, "task", Some("legal")).unwrap();
        assert!(r.matched && r.probability == Some(0.8));
        let r = read_signal(&s, "task", Some("code")).unwrap();
        assert!(!r.matched && r.raw == Some(0.0));
        let r = read_signal(&s, "pii", None).unwrap();
        assert!(!r.matched && (r.probability.unwrap() - 0.9).abs() < 1e-12 && r.raw == Some(0.1));
        assert_eq!(read_signal(&s, "level", None).unwrap().raw, Some(2.0));
        assert!(read_signal(&s, "missing", None).is_none());
    }

    #[test]
    fn set_signal_reads() {
        let s = json!({"needs": ["deliberation", "long_output"],
            "needs_p": {"deliberation": 0.55, "long_output": 0.3, "tools": 0.05},
            "empty": [], "empty_p": {"a": 0.1}})
        .as_object()
        .unwrap()
        .clone();
        let r = read_signal(&s, "needs", Some("long_output")).unwrap();
        assert!(r.matched && r.probability == Some(0.3) && r.raw == Some(0.3));
        let r = read_signal(&s, "needs", Some("tools")).unwrap();
        assert!(!r.matched && r.raw == Some(0.05));
        let r = read_signal(&s, "needs", None).unwrap();
        assert!(r.matched && r.raw == Some(0.55));
        let r = read_signal(&s, "empty", None).unwrap();
        assert!(!r.matched && r.raw == Some(0.0));
        // A label the model left unanswered is unknown.
        assert!(read_signal(&s, "needs", Some("creativity")).is_none());
    }

    #[test]
    fn evaluates_cel_and_signal_inputs_and_reports_needs() {
        let p = Projections::compile(&[json!({
            "name": "risk",
            "inputs": [
                {"signal": "pii", "weight": 0.5},
                {"cel": "has_image", "weight": 0.25},
                {"cel": "double(input_tokens) / 1000.0", "weight": 0.1, "value": "raw"}
            ],
            "bands": [{"name": "risky", "gte": 0.5}]
        })]);
        let (s, f) = p.needs(&["risky".into()]);
        assert_eq!(s, vec!["pii".to_string()]);
        assert_eq!(f, vec!["has_image", "input_tokens"]);
        let vars = json!({"signals": {"pii": true, "pii_p": 0.9}, "has_image": true, "input_tokens": 2000})
            .as_object()
            .unwrap()
            .clone();
        let (m, t) = p.evaluate(&["risky".into()], &vars);
        let risk = m
            .get("risk")
            .and_then(Value::as_f64)
            .unwrap_or_else(|| panic!("{m:?} {:?}", trace_json(&t)));
        assert!((risk - 0.95).abs() < 1e-9, "{m:?}");
        assert_eq!(m["risky"], json!(true));
        assert_eq!(t[0].emitted, vec!["risky".to_string()]);
        let vars = json!({"signals": {}, "has_image": true, "input_tokens": 2000})
            .as_object()
            .unwrap()
            .clone();
        let (m, t) = p.evaluate(&["risky".into()], &vars);
        assert!(m.is_empty());
        assert!(t[0].reason.as_deref().unwrap().contains("pii"));
    }
}
