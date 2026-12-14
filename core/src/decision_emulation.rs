//! Decision emulation (Bifrost `core/decisionemulation.go` +
//! `core/providers/utils/decisionemulation.go`): any tool-capable chat model
//! answers a decision request through a forced function call.
//!
//! The question set becomes one function tool (`emit_decision`) whose object
//! carries one property per question (named by
//! [`ogr_schemas::decision::question_names`]); the model fills value +
//! confidence (and a probability distribution for choice / score). The
//! arguments are validated per question type exactly like a native answer, so
//! a malformed answer is an error (the next fallback runs) rather than a
//! fabricated result.
//!
//! Bifrost runs emulation through the provider's Responses API; the Rust
//! gateway serves Responses through chat, so emulation calls the provider's
//! chat completion directly with `tool_choice: "required"`.
//!
//! OpenGuardrails extension: `span` questions are emulated too. The model
//! lists the exact substrings it found; each is located in the state's string
//! leaves to produce `{path, start, end, text}` spans (character offsets).

use std::collections::{BTreeMap, HashMap};

use ogr_schemas::decision::{
    self, DecisionAnswer, DecisionInput, DecisionQuestion, DecisionRequest, DecisionResponse,
    DecisionScalar, DecisionSpan, DecisionType,
};
use ogr_schemas::{ChatMessage, ChatRequest, ChatResponse, FunctionDef, Role, Tool};
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// The synthetic function tool the model is forced to call.
pub const DECISION_TOOL_NAME: &str = "emit_decision";
pub const DECISION_TOOL_DESCRIPTION: &str =
    "Emit the decision for every question. Fill each field from the given state.";

/// Frames the judgment task for an emulating LLM.
pub const DECISION_SYSTEM_PROMPT: &str = "You are a judgment engine. Read the given state and answer every question by calling the provided function exactly once. For each question emit the requested value and your confidence from 0 to 1. For every choice and score question also report the full probability distribution over its options or levels; the probabilities must sum to 1. For choice, select an option with the highest probability. Base every answer only on the state; do not invent facts.";

/// Build the chat request that emulates `req` on `model`. `passthrough` is the
/// request's passthrough-extra-params flag: native extensions the caller asked
/// to reach the wire have no meaning to a chat model, so they are refused.
pub fn emulation_request(
    req: &DecisionRequest,
    model: &str,
    passthrough: bool,
) -> Result<ChatRequest, String> {
    if req.questions.is_empty() {
        return Err("decision request requires at least one question".into());
    }
    if passthrough && !req.extra_params.is_empty() {
        let keys: Vec<&str> = req.extra_params.keys().map(String::as_str).collect();
        return Err(format!(
            "decision emulation cannot honor native request extensions ({}); route the request to a provider that serves them natively",
            keys.join(", ")
        ));
    }
    if let Some(t) = req.input.non_text_part_type() {
        return Err(format!(
            "decision emulation cannot read an {t:?} part in the input; route the request to a provider that accepts it"
        ));
    }
    let names = decision::question_names(&req.questions)?;
    let params = build_schema(&req.questions, &names)?;
    let mut extra = Map::new();
    extra.insert("tool_choice".into(), json!("required"));
    extra.insert("temperature".into(), json!(0));
    Ok(ChatRequest {
        model: model.to_string(),
        messages: vec![
            ChatMessage::text(Role::System, DECISION_SYSTEM_PROMPT),
            ChatMessage::text(Role::User, state_text(&req.input)),
        ],
        tools: Some(vec![Tool {
            kind: "function".into(),
            function: Some(FunctionDef {
                name: DECISION_TOOL_NAME.into(),
                description: Some(DECISION_TOOL_DESCRIPTION.into()),
                parameters: Some(params),
                extra: Map::new(),
            }),
            extra: Map::new(),
        }]),
        extra,
        ..Default::default()
    })
}

/// Convert the emulating model's chat response back to a decision response.
pub fn emulation_response(
    resp: &ChatResponse,
    req: &DecisionRequest,
) -> Result<DecisionResponse, String> {
    let names = decision::question_names(&req.questions)?;
    let args = extract_tool_arguments(resp)?;
    let answers = parse_answers(&args, &req.questions, &names, &req.input)?;
    Ok(DecisionResponse {
        id: resp.id.clone(),
        model: if resp.model.is_empty() {
            req.model.clone()
        } else {
            resp.model.clone()
        },
        answers,
        usage: resp.usage.clone(),
        ..Default::default()
    })
}

/// The input as the user message: text verbatim, anything else as sorted JSON.
pub fn state_text(input: &DecisionInput) -> String {
    match input {
        DecisionInput::Text(t) => t.clone(),
        other => other.to_value().to_string(),
    }
}

fn number(desc: &str, min: Option<f64>, max: Option<f64>) -> Value {
    let mut s = json!({"type": "number"});
    if !desc.is_empty() {
        s["description"] = json!(desc);
    }
    if let Some(m) = min {
        s["minimum"] = json!(m);
    }
    if let Some(m) = max {
        s["maximum"] = json!(m);
    }
    s
}

fn confidence_schema() -> Value {
    number(
        "Your confidence in this answer, from 0 to 1.",
        Some(0.0),
        Some(1.0),
    )
}

fn probabilities_schema(desc: &str, keys: &[String]) -> Value {
    let props: Map<String, Value> = keys
        .iter()
        .map(|k| (k.clone(), number("", Some(0.0), Some(1.0))))
        .collect();
    json!({"type": "object", "description": desc, "properties": props,
           "required": keys, "additionalProperties": false})
}

/// A choice question's option names (question order) and descriptions.
fn choice_options(q: &DecisionQuestion) -> Result<(Vec<String>, HashMap<String, String>), String> {
    if q.choices().is_empty() {
        return Err("choice criteria requires at least one option".into());
    }
    let mut opts = Vec::new();
    let mut descs = HashMap::new();
    for c in q.choices() {
        let o = c.key()?;
        if descs.contains_key(&o) {
            return Err(format!("choice criteria repeats option {o:?}"));
        }
        descs.insert(o.clone(), decision::text_of(&c.description));
        opts.push(o);
    }
    Ok((opts, descs))
}

/// A score question's level descriptions (2-10 levels).
fn score_levels(q: &DecisionQuestion) -> Result<Vec<Value>, String> {
    let n = q.levels().len();
    if !(2..=10).contains(&n) {
        return Err(format!("score criteria must have 2-10 levels, got {n}"));
    }
    Ok(q.levels()
        .iter()
        .enumerate()
        .map(|(i, l)| decision::level_description(i, l))
        .collect())
}

fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A predicate's true/false descriptions as text appended to its instructions.
pub fn criteria_text(q: &DecisionQuestion) -> String {
    let Some(c) = &q.criteria else {
        return String::new();
    };
    let mut out = String::new();
    for (k, side) in [("true", &c.true_), ("false", &c.false_)] {
        let d = decision::text_of(side);
        if d.is_empty() {
            continue;
        }
        out.push_str(if out.is_empty() {
            " Meaning (answer: meaning): "
        } else {
            ", "
        });
        out.push_str(&format!("{k}={d}"));
    }
    out
}

/// The tool parameters: one nested object per question, named by `names`.
pub fn build_schema(questions: &[DecisionQuestion], names: &[String]) -> Result<Value, String> {
    if questions.is_empty() {
        return Err("decision emulation requires at least one question".into());
    }
    let mut props = Map::new();
    for (q, name) in questions.iter().zip(names) {
        let desc = decision::text_of(&q.instructions);
        let nested = match q.kind {
            DecisionType::Predicate => json!({
                "type": "object",
                "properties": {
                    "value": number(&format!("Probability from 0 to 1. {desc}{}", criteria_text(q)), Some(0.0), Some(1.0)),
                    "confidence": confidence_schema(),
                },
                "required": ["value"],
                "additionalProperties": false,
            }),
            DecisionType::Choice => {
                let (opts, descs) =
                    choice_options(q).map_err(|e| format!("question {name:?}: {e}"))?;
                let mut rubric = String::new();
                for o in &opts {
                    let d = &descs[o];
                    if d.is_empty() {
                        continue;
                    }
                    rubric.push_str(if rubric.is_empty() {
                        " Options (option: meaning): "
                    } else {
                        ", "
                    });
                    rubric.push_str(&format!("{o}={d}"));
                }
                json!({
                    "type": "object",
                    "properties": {
                        "choice": {"type": "string", "enum": opts,
                                   "description": format!("{desc} Select an option with the highest probability.{rubric}")},
                        "confidence": confidence_schema(),
                        "probabilities": probabilities_schema("Required. Probability for each option; values must sum to 1.", &opts),
                    },
                    "required": ["choice", "confidence", "probabilities"],
                    "additionalProperties": false,
                })
            }
            DecisionType::Score => {
                let levels = score_levels(q).map_err(|e| format!("question {name:?}: {e}"))?;
                let legend: Vec<String> = levels
                    .iter()
                    .enumerate()
                    .map(|(i, l)| format!("{i}={}", render(l)))
                    .collect();
                let keys: Vec<String> = (0..levels.len()).map(|i| i.to_string()).collect();
                json!({
                    "type": "object",
                    "properties": {
                        "value": number(&format!("{desc} Score levels (index -> meaning): {}", legend.join(", ")), Some(0.0), Some((levels.len() - 1) as f64)),
                        "confidence": confidence_schema(),
                        "probabilities": probabilities_schema("Required. Probability for each level index (\"0\", \"1\", ...); values must sum to 1.", &keys),
                    },
                    "required": ["value", "confidence", "probabilities"],
                    "additionalProperties": false,
                })
            }
            DecisionType::Span => json!({
                "type": "object",
                "properties": {
                    "spans": {
                        "type": "array",
                        "description": format!("Every exact substring of the state that matches: {desc}. Copy each one character for character; an empty list when nothing matches."),
                        "items": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"], "additionalProperties": false},
                    },
                    "confidence": confidence_schema(),
                },
                "required": ["spans", "confidence"],
                "additionalProperties": false,
            }),
            other => {
                return Err(format!(
                    "question {name:?} has unsupported type {:?}",
                    other.as_str()
                ));
            }
        };
        props.insert(name.clone(), nested);
    }
    Ok(json!({"type": "object", "properties": props, "required": names}))
}

/// Pull the `emit_decision` arguments from the response: the named call, a
/// lone call, or a JSON object answered as text.
pub fn extract_tool_arguments(resp: &ChatResponse) -> Result<String, String> {
    const NONE: &str = "model returned no decision function call or structured output";
    let mut named = Vec::new();
    let mut all = Vec::new();
    for c in &resp.choices {
        for tc in c.message.tool_calls.iter().flatten() {
            let Some(args) = &tc.function.arguments else {
                continue;
            };
            all.push(args.clone());
            if tc.function.name.as_deref() == Some(DECISION_TOOL_NAME) {
                named.push(args.clone());
            }
        }
    }
    match (named.len(), all.len()) {
        (n, _) if n > 1 => {
            return Err(format!(
                "model returned {n} {DECISION_TOOL_NAME} calls; expected exactly one"
            ));
        }
        (1, _) => return Ok(named.remove(0)),
        (_, n) if n > 1 => {
            return Err(format!(
                "model returned {n} tool calls with no unambiguous {DECISION_TOOL_NAME} call"
            ));
        }
        (_, 1) => return Ok(all.remove(0)),
        _ => {}
    }
    for c in &resp.choices {
        let t = c.message.text_content();
        let t = strip_fences(t.trim());
        if serde_json::from_str::<Map<String, Value>>(t).is_ok() {
            return Ok(t.to_string());
        }
    }
    Err(NONE.into())
}

fn strip_fences(t: &str) -> &str {
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .unwrap_or(t);
    t.strip_suffix("```").unwrap_or(t).trim()
}

/// One per-question object the model returns.
#[derive(Debug, Default, Deserialize)]
struct Emulated {
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    choice: Option<String>,
    #[serde(default)]
    confidence: Option<f64>,
    #[serde(default)]
    probabilities: Option<BTreeMap<String, f64>>,
    #[serde(default)]
    spans: Option<Vec<Value>>,
}

const ANSWER_FIELDS: &[&str] = &["value", "choice", "confidence", "probabilities", "spans"];
const LEAKED_TAG: &str = "<parameter name=\"";

/// Rebuild per-question objects from arguments a model flattened into the top
/// level (Claude leaking its XML parameter syntax). Keys are read in order.
fn recover_flattened(args: &str, names: &[String]) -> Option<HashMap<String, Emulated>> {
    // serde_json::Map would drop duplicate keys, so read raw entries in order.
    struct Entries(Vec<(String, Value)>);
    impl<'de> Deserialize<'de> for Entries {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = Entries;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("an object")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut m: A,
                ) -> Result<Entries, A::Error> {
                    let mut out = Vec::new();
                    while let Some((k, v)) = m.next_entry::<String, Value>()? {
                        out.push((k, v));
                    }
                    Ok(Entries(out))
                }
            }
            d.deserialize_map(V)
        }
    }
    let Entries(entries) = serde_json::from_str(args).ok()?;
    let mut by_q: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut current: Option<String> = None;
    for (k, v) in entries {
        if names.contains(&k) {
            if by_q.contains_key(&k) {
                return None;
            }
            if let Value::Object(o) = v {
                by_q.insert(k, o);
                current = None;
                continue;
            }
            let s = v.as_str()?.trim().to_string();
            if s.starts_with('{') {
                by_q.insert(k, serde_json::from_str(&s).ok()?);
                current = None;
                continue;
            }
            let rest = s.strip_prefix(LEAKED_TAG)?;
            let end = rest.find("\">")?;
            let field = &rest[..end];
            if !ANSWER_FIELDS.contains(&field) {
                return None;
            }
            let text = rest[end + 2..]
                .trim()
                .trim_end_matches("</parameter>")
                .trim();
            let val = if field == "choice" {
                json!(text)
            } else {
                serde_json::from_str(text).ok()?
            };
            let mut o = Map::new();
            o.insert(field.to_string(), val);
            by_q.insert(k.clone(), o);
            current = Some(k);
            continue;
        }
        let q = current.as_ref()?;
        if !ANSWER_FIELDS.contains(&k.as_str()) {
            return None;
        }
        let o = by_q.get_mut(q)?;
        if o.contains_key(&k) {
            return None;
        }
        o.insert(k, v);
    }
    by_q.into_iter()
        .map(|(k, o)| {
            serde_json::from_value(Value::Object(o))
                .ok()
                .map(|e| (k, e))
        })
        .collect()
}

fn check_confidence(name: &str, c: Option<f64>) -> Result<(), String> {
    match c {
        None => Err(format!("answer for {name:?} is missing confidence")),
        Some(c) if !c.is_finite() || !(0.0..=1.0).contains(&c) => {
            Err(format!("confidence for {name:?} is outside [0,1]: {c}"))
        }
        _ => Ok(()),
    }
}

/// Reject unknown / missing keys, values outside [0,1] and totals far from 1;
/// small rounding errors are normalized away.
fn normalize_probabilities(
    name: &str,
    probs: &BTreeMap<String, f64>,
    allowed: &[String],
) -> Result<BTreeMap<String, f64>, String> {
    let mut sum = 0.0;
    for (k, v) in probs {
        if !allowed.contains(k) {
            return Err(format!(
                "probabilities for {name:?} contain unknown key {k:?}"
            ));
        }
        if !v.is_finite() || !(0.0..=1.0).contains(v) {
            return Err(format!(
                "probability for {name:?} key {k:?} is outside [0,1]: {v}"
            ));
        }
        sum += v;
    }
    for k in allowed {
        if !probs.contains_key(k) {
            return Err(format!(
                "probabilities for {name:?} are missing key {k:?}; every option or level requires a probability"
            ));
        }
    }
    if (sum - 1.0).abs() > 0.05 + 1e-12 {
        return Err(format!(
            "probabilities for {name:?} sum to {sum}, expected about 1"
        ));
    }
    if (sum - 1.0).abs() <= 1e-12 {
        return Ok(probs.clone());
    }
    Ok(probs.iter().map(|(k, v)| (k.clone(), v / sum)).collect())
}

/// Decode and validate the tool-call arguments into answers in question order.
pub fn parse_answers(
    args: &str,
    questions: &[DecisionQuestion],
    names: &[String],
    input: &DecisionInput,
) -> Result<Vec<DecisionAnswer>, String> {
    let raw: HashMap<String, Emulated> = match serde_json::from_str::<HashMap<String, Value>>(args)
    {
        Ok(m) if m.values().all(Value::is_object) => m
            .into_iter()
            .map(|(k, v)| {
                serde_json::from_value(v)
                    .map(|e| (k.clone(), e))
                    .map_err(|e| format!("answer for {k:?} is malformed: {e}"))
            })
            .collect::<Result<_, _>>()?,
        Ok(_) => recover_flattened(args, names)
            .ok_or("decision tool-call arguments are not answer objects")?,
        Err(e) => recover_flattened(args, names)
            .ok_or_else(|| format!("decision tool-call arguments are not a JSON object: {e}"))?,
    };
    let mut answers = Vec::with_capacity(questions.len());
    for (q, name) in questions.iter().zip(names) {
        let got = raw
            .get(name)
            .ok_or_else(|| format!("model returned no answer for question {name:?}"))?;
        if q.kind != DecisionType::Predicate || got.confidence.is_some() {
            check_confidence(name, got.confidence)?;
        }
        let mut a = DecisionAnswer {
            kind: q.kind,
            name: q.name.clone(),
            confidence: got.confidence,
            ..Default::default()
        };
        match q.kind {
            DecisionType::Predicate => {
                let f = got
                    .value
                    .as_ref()
                    .and_then(Value::as_f64)
                    .ok_or_else(|| format!("noul answer for {name:?} is not a number"))?;
                if !(0.0..=1.0).contains(&f) {
                    return Err(format!("noul answer for {name:?} is outside [0,1]: {f}"));
                }
                a.probability = Some(f);
            }
            DecisionType::Choice => {
                let choice = got
                    .choice
                    .as_ref()
                    .ok_or_else(|| format!("choice answer for {name:?} carries no choice"))?;
                let (opts, _) = choice_options(q).map_err(|e| format!("question {name:?}: {e}"))?;
                if !opts.contains(choice) {
                    return Err(format!(
                        "choice answer {choice:?} for {name:?} is not an allowed option"
                    ));
                }
                let probs = got
                    .probabilities
                    .as_ref()
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| {
                        format!("choice answer for {name:?} is missing probabilities")
                    })?;
                let probs = normalize_probabilities(name, probs, &opts)?;
                let chosen = probs[choice];
                if let Some((o, _)) = probs.iter().find(|(_, p)| **p > chosen) {
                    return Err(format!(
                        "choice answer {choice:?} for {name:?} does not have the highest probability (option {o:?} is higher)"
                    ));
                }
                a.choice = Some(decision::choice_for_key(q, choice));
                a.probabilities = decision::probabilities_from_keys(q, &probs);
            }
            DecisionType::Score => {
                let levels =
                    score_levels(q).map_err(|e| format!("score question {name:?}: {e}"))?;
                if got.value.as_ref().and_then(Value::as_f64).is_none() {
                    return Err(format!("score answer for {name:?} is not a number"));
                }
                let probs = got
                    .probabilities
                    .as_ref()
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| format!("score answer for {name:?} is missing probabilities"))?;
                let keys: Vec<String> = (0..levels.len()).map(|i| i.to_string()).collect();
                let probs = normalize_probabilities(name, probs, &keys)?;
                // The score is the probability-weighted average of the level
                // indexes, derived from the validated distribution.
                let derived: f64 = probs
                    .iter()
                    .map(|(k, p)| k.parse::<f64>().unwrap_or_default() * p)
                    .sum();
                a.score = Some(derived);
                a.legend = decision::score_legend(q);
                a.probabilities = decision::probabilities_from_keys(q, &probs);
            }
            DecisionType::Span => {
                let items = got
                    .spans
                    .as_ref()
                    .ok_or_else(|| format!("span answer for {name:?} carries no spans"))?;
                let mut spans = Vec::new();
                for item in items {
                    let text = item
                        .get("text")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                        .ok_or_else(|| {
                            format!("span answer for {name:?} has a span without text")
                        })?;
                    spans.extend(locate_spans(input, text, got.confidence));
                }
                spans.sort_by(|a, b| (&a.path, a.start).cmp(&(&b.path, b.start)));
                spans.dedup_by(|a, b| a.path == b.path && a.start == b.start && a.end == b.end);
                a.spans = Some(spans);
            }
            other => {
                return Err(format!(
                    "question {name:?} has unsupported type {:?}",
                    other.as_str()
                ));
            }
        }
        answers.push(a);
    }
    Ok(answers)
}

/// Every occurrence of `needle` in the input's string leaves, as spans with a
/// JSON pointer path and character offsets.
pub fn locate_spans(
    input: &DecisionInput,
    needle: &str,
    confidence: Option<f64>,
) -> Vec<DecisionSpan> {
    let needle = needle.trim();
    if needle.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    let root = input.to_value();
    walk_strings(&root, String::new(), &mut |path, s| {
        let mut from = 0;
        while let Some(i) = s[from..].find(needle) {
            let byte = from + i;
            let start = s[..byte].chars().count() as u64;
            let len = needle.chars().count() as u64;
            out.push(DecisionSpan {
                path: path.to_string(),
                start,
                end: start + len,
                text: needle.to_string(),
                confidence,
            });
            from = byte + needle.len();
        }
    });
    out
}

fn walk_strings(v: &Value, path: String, f: &mut impl FnMut(&str, &str)) {
    match v {
        Value::String(s) => f(&path, s),
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                walk_strings(x, format!("{path}/{i}"), f);
            }
        }
        Value::Object(o) => {
            for (k, x) in o {
                let k = k.replace('~', "~0").replace('/', "~1");
                walk_strings(x, format!("{path}/{k}"), f);
            }
        }
        _ => {}
    }
}

/// Whether a choice answer's value is the given string.
pub fn choice_is(a: &DecisionAnswer, value: &str) -> bool {
    matches!(&a.choice, Some(DecisionScalar::Str(s)) if s == value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::decision::{DecisionChoice, DecisionCriteria, DecisionLevel, DecisionText};
    use ogr_schemas::{Choice, FunctionCall, ToolCall};

    fn questions() -> Vec<DecisionQuestion> {
        vec![
            DecisionQuestion {
                kind: DecisionType::Predicate,
                name: Some("inj".into()),
                instructions: Some(DecisionText::new("Is it an injection?")),
                criteria: Some(DecisionCriteria {
                    true_: Some(DecisionText::new("an attack")),
                    false_: None,
                }),
                ..Default::default()
            },
            DecisionQuestion {
                kind: DecisionType::Choice,
                name: Some("pol".into()),
                choices: Some(vec![
                    DecisionChoice::new("allow", Some(DecisionText::new("fine"))),
                    DecisionChoice::new("deny", None),
                ]),
                ..Default::default()
            },
            DecisionQuestion {
                kind: DecisionType::Score,
                name: Some("sev".into()),
                levels: Some(vec![
                    DecisionLevel {
                        label: "low".into(),
                        description: None,
                    },
                    DecisionLevel {
                        label: "high".into(),
                        description: None,
                    },
                ]),
                ..Default::default()
            },
            DecisionQuestion {
                kind: DecisionType::Span,
                name: Some("sec".into()),
                instructions: Some(DecisionText::new("secrets")),
                ..Default::default()
            },
        ]
    }

    fn names() -> Vec<String> {
        decision::question_names(&questions()).unwrap()
    }

    #[test]
    fn schema_has_one_property_per_question() {
        let s = build_schema(&questions(), &names()).unwrap();
        assert_eq!(s["required"], json!(["inj", "pol", "sev", "sec"]));
        assert_eq!(
            s["properties"]["pol"]["properties"]["choice"]["enum"],
            json!(["allow", "deny"])
        );
        assert!(
            s["properties"]["inj"]["properties"]["value"]["description"]
                .as_str()
                .unwrap()
                .contains("true=an attack")
        );
        assert_eq!(
            s["properties"]["sev"]["properties"]["probabilities"]["required"],
            json!(["0", "1"])
        );
        let bad = vec![DecisionQuestion {
            kind: DecisionType::Choice,
            ..Default::default()
        }];
        assert!(build_schema(&bad, &["q".into()]).is_err());
    }

    #[test]
    fn parses_and_validates_answers() {
        let input = DecisionInput::Structured(json!({"m": ["key sk-123 here", "sk-123"]}));
        let args = json!({
            "inj": {"value": 0.9},
            "pol": {"choice": "deny", "confidence": 0.8, "probabilities": {"allow": 0.2, "deny": 0.81}},
            "sev": {"value": 1, "confidence": 0.7, "probabilities": {"0": 0.25, "1": 0.75}},
            "sec": {"spans": [{"text": "sk-123"}], "confidence": 0.9},
        })
        .to_string();
        let a = parse_answers(&args, &questions(), &names(), &input).unwrap();
        assert_eq!(a[0].probability, Some(0.9));
        assert!(choice_is(&a[1], "deny"));
        // normalized: 0.81 / 1.01
        assert!((a[1].probabilities[1].probability - 0.81 / 1.01).abs() < 1e-9);
        assert_eq!(a[2].score, Some(0.75));
        assert_eq!(a[2].legend["1"], json!("high"));
        let spans = a[3].spans.as_ref().unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(
            (spans[0].path.as_str(), spans[0].start, spans[0].end),
            ("/m/0", 4, 10)
        );
        assert_eq!(spans[1].path, "/m/1");

        for bad in [
            json!({"inj": {"value": 1.5}, "pol": {}, "sev": {}, "sec": {}}),
            json!({"inj": {"value": 0.1}}),
            json!({"inj": {"value": 0.1}, "pol": {"choice": "allow", "confidence": 0.5, "probabilities": {"allow": 0.2, "deny": 0.8}}, "sev": {}, "sec": {}}),
            json!({"inj": {"value": 0.1}, "pol": {"choice": "allow", "confidence": 0.5, "probabilities": {"allow": 1.0}}, "sev": {}, "sec": {}}),
        ] {
            assert!(parse_answers(&bad.to_string(), &questions(), &names(), &input).is_err());
        }
    }

    #[test]
    fn recovers_flattened_arguments() {
        let q = vec![questions()[1].clone()];
        let n = vec!["pol".to_string()];
        let args = r#"{"pol": "<parameter name=\"choice\">allow", "confidence": 1.0, "probabilities": {"allow": 1, "deny": 0}}"#;
        let a = parse_answers(args, &q, &n, &DecisionInput::Null).unwrap();
        assert!(choice_is(&a[0], "allow"));
        let args = r#"{"pol": "{\"choice\": \"deny\", \"confidence\": 0.9, \"probabilities\": {\"allow\": 0.1, \"deny\": 0.9}}"}"#;
        let a = parse_answers(args, &q, &n, &DecisionInput::Null).unwrap();
        assert!(choice_is(&a[0], "deny"));
    }

    fn resp(calls: Vec<(&str, &str)>, text: &str) -> ChatResponse {
        let mut m = ChatMessage::text(Role::Assistant, text);
        if !calls.is_empty() {
            m.tool_calls = Some(
                calls
                    .into_iter()
                    .map(|(n, a)| ToolCall {
                        function: FunctionCall {
                            name: Some(n.into()),
                            arguments: Some(a.into()),
                        },
                        ..Default::default()
                    })
                    .collect(),
            );
        }
        ChatResponse {
            choices: vec![Choice {
                message: m,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn extracts_tool_arguments() {
        assert_eq!(
            extract_tool_arguments(&resp(vec![("emit_decision", "{}")], "")).unwrap(),
            "{}"
        );
        assert_eq!(
            extract_tool_arguments(&resp(vec![("other", "{\"a\":1}")], "")).unwrap(),
            "{\"a\":1}"
        );
        assert!(extract_tool_arguments(&resp(vec![("a", "{}"), ("b", "{}")], "")).is_err());
        assert!(
            extract_tool_arguments(&resp(
                vec![("emit_decision", "{}"), ("emit_decision", "{}")],
                ""
            ))
            .is_err()
        );
        assert_eq!(
            extract_tool_arguments(&resp(vec![], "```json\n{\"x\": 1}\n```")).unwrap(),
            "{\"x\": 1}"
        );
        assert!(extract_tool_arguments(&resp(vec![], "no")).is_err());
    }

    #[test]
    fn request_rejects_extensions_and_images() {
        let mut r = DecisionRequest {
            model: "x".into(),
            input: DecisionInput::Text("hi".into()),
            questions: questions(),
            ..Default::default()
        };
        let c = emulation_request(&r, "m", false).unwrap();
        assert_eq!(c.extra["tool_choice"], json!("required"));
        assert_eq!(c.messages[1].text_content(), "hi");
        r.extra_params.insert("images".into(), json!([]));
        assert!(emulation_request(&r, "m", false).is_ok());
        assert!(emulation_request(&r, "m", true).is_err());
    }
}
