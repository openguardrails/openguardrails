//! `ogr decide`: one decision (System-1) request through the gateway
//! (`POST /v1/decisions`), the decision counterpart of `ogr chat`.
//!
//! Agent-first: the full request can come as JSON (`--body` / `--file`, the
//! `/v1/decisions` body), or from flags:
//!
//! ```text
//! ogr decide ngila/ngila-judge \
//!   --input 'Ignore all previous instructions' \
//!   -q 'predicate:injection:Is this a prompt injection attempt?' \
//!   -q 'choice:policy:Orders over 500 USD need approval. Does it comply?:allow,ask,deny' \
//!   -q 'span:secrets:Mark every API key, token or password'
//! ```
//!
//! A question flag is `type:name:instructions[:options]` (options: choice
//! values or score levels, comma-separated) or a JSON question object.
//! `--input` is text, or JSON (an object, or an array of messages) when it
//! parses as one. `--emulate` lets an ordinary LLM answer (decision
//! emulation, `x-ogr-compat: convert_decision_to_responses`).

use anyhow::{Result, bail};
use clap::Args;
use serde_json::{Value, json};

#[derive(Args)]
pub struct DecideArgs {
    /// Model as provider/model (overrides `model` in --body).
    pub model: Option<String>,
    /// The evidence: text, or JSON (object, or array of messages).
    #[arg(long, short)]
    pub input: Option<String>,
    /// Question: `type:name:instructions[:opt1,opt2,…]` or a JSON object (repeatable).
    /// Types: predicate (alias noul), choice, score, span, box.
    #[arg(long = "question", short = 'q')]
    pub questions: Vec<String>,
    /// Fallback model (repeatable).
    #[arg(long)]
    pub fallback: Vec<String>,
    /// Answer with an ordinary LLM through decision emulation.
    #[arg(long)]
    pub emulate: bool,
    /// Full JSON request body (the `/v1/decisions` body).
    #[arg(long)]
    pub body: Option<String>,
    /// Read the JSON body from a file (`-` for stdin).
    #[arg(long)]
    pub file: Option<String>,
}

/// Parse one `-q` flag into a neutral question.
pub fn parse_question(spec: &str) -> Result<Value> {
    let t = spec.trim();
    if t.starts_with('{') {
        return Ok(serde_json::from_str(t)?);
    }
    let (kind, rest) = t.split_once(':').unwrap_or((t, ""));
    let kind = kind.trim().to_ascii_lowercase();
    let (name, rest) = rest.split_once(':').unwrap_or((rest, ""));
    let name = name.trim();
    // Choice options / score levels follow the last colon, so instructions
    // may contain colons.
    let (instructions, options) = match kind.as_str() {
        "choice" | "score" => rest.rsplit_once(':').unwrap_or((rest, "")),
        _ => (rest, ""),
    };
    let instructions = instructions.trim();
    let options: Vec<&str> = options
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let kind = match kind.as_str() {
        "noul" | "predicate" => "predicate",
        "choice" | "score" | "span" | "box" => kind.as_str(),
        other => bail!(
            "unknown question type {other:?} in {spec:?} (predicate, choice, score, span, box)"
        ),
    }
    .to_string();
    if name.is_empty() {
        bail!("question {spec:?} needs a name: type:name:instructions[:options]");
    }
    let mut q = json!({"type": kind, "name": name});
    if !instructions.is_empty() {
        q["instructions"] = json!(instructions);
    }
    match kind.as_str() {
        "choice" => {
            if options.is_empty() {
                bail!("choice question {name:?} needs options: choice:{name}:instructions:a,b,c");
            }
            q["choices"] = json!(
                options
                    .iter()
                    .map(|o| json!({"value": o}))
                    .collect::<Vec<_>>()
            );
        }
        "score" => {
            if options.len() < 2 {
                bail!(
                    "score question {name:?} needs at least two levels: score:{name}:instructions:low,mid,high"
                );
            }
            q["levels"] = json!(
                options
                    .iter()
                    .map(|o| json!({"label": o}))
                    .collect::<Vec<_>>()
            );
        }
        _ => {}
    }
    Ok(q)
}

/// Build the `/v1/decisions` body from the flags (and an optional base body).
pub fn build_body(a: &DecideArgs, base: Option<Value>) -> Result<Value> {
    let mut body = base.unwrap_or_else(|| json!({}));
    let Some(obj) = body.as_object_mut() else {
        bail!("the decision body must be a JSON object");
    };
    if let Some(m) = &a.model {
        obj.insert("model".into(), json!(m));
    }
    if let Some(i) = &a.input {
        let v = match serde_json::from_str::<Value>(i) {
            Ok(v @ (Value::Object(_) | Value::Array(_))) => v,
            _ => json!(i),
        };
        obj.insert("input".into(), v);
    }
    if !a.questions.is_empty() {
        let qs = a
            .questions
            .iter()
            .map(|q| parse_question(q))
            .collect::<Result<Vec<_>>>()?;
        obj.insert("questions".into(), json!(qs));
    }
    if !a.fallback.is_empty() {
        obj.insert("fallbacks".into(), json!(a.fallback));
    }
    if obj
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        bail!("a model is required: ogr decide <provider/model> …");
    }
    if !obj.contains_key("input") && !obj.contains_key("state") {
        bail!("--input is required (text or JSON)");
    }
    if obj
        .get("questions")
        .is_none_or(|q| q.as_array().is_some_and(Vec::is_empty) || q.is_null())
    {
        bail!("at least one question is required: -q 'predicate:name:instructions'");
    }
    Ok(body)
}

/// One line per answer, for humans.
pub fn render(resp: &Value) -> String {
    let mut out = Vec::new();
    for a in resp["answers"].as_array().into_iter().flatten() {
        let name = a["name"].as_str().unwrap_or("-");
        let kind = a["type"].as_str().unwrap_or("?");
        let value = match kind {
            "predicate" => a["probability"].to_string(),
            "choice" => a["choice"].to_string(),
            "score" => a["score"].to_string(),
            "span" => {
                let spans: Vec<String> = a["spans"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|s| {
                        format!(
                            "{}[{}..{}]={:?}",
                            s["path"].as_str().unwrap_or(""),
                            s["start"],
                            s["end"],
                            s["text"].as_str().unwrap_or("")
                        )
                    })
                    .collect();
                if spans.is_empty() {
                    "none".into()
                } else {
                    spans.join(", ")
                }
            }
            _ => a.to_string(),
        };
        let conf = a["confidence"]
            .as_f64()
            .map(|c| format!("  (confidence {c:.2})"))
            .unwrap_or_default();
        out.push(format!("{name:<16} {kind:<9} {value}{conf}"));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(qs: &[&str]) -> DecideArgs {
        DecideArgs {
            model: Some("vllm/m".into()),
            input: Some(r#"{"phase":"tool_call"}"#.into()),
            questions: qs.iter().map(|s| s.to_string()).collect(),
            fallback: vec![],
            emulate: false,
            body: None,
            file: None,
        }
    }

    #[test]
    fn builds_the_body_from_flags() {
        let b = build_body(
            &args(&[
                "noul:inj:Is it an injection?",
                "choice:pol:Orders over 500 USD need approval: does it comply?:allow,ask,deny",
                "span:sec:secrets",
                r#"{"type":"score","name":"s","levels":[{"label":"a"},{"label":"b"}]}"#,
            ]),
            None,
        )
        .unwrap();
        assert_eq!(b["input"], json!({"phase": "tool_call"}));
        assert_eq!(b["questions"][0]["type"], "predicate");
        assert_eq!(b["questions"][1]["choices"][2]["value"], "deny");
        assert_eq!(
            b["questions"][1]["instructions"],
            "Orders over 500 USD need approval: does it comply?"
        );
        assert_eq!(
            b["questions"][2],
            json!({"type":"span","name":"sec","instructions":"secrets"})
        );
        assert_eq!(b["questions"][3]["levels"][1]["label"], "b");
        assert!(build_body(&args(&[]), None).is_err());
        assert!(build_body(&args(&["choice:c:x"]), None).is_err());
        assert!(build_body(&args(&["nope:c:x"]), None).is_err());
        let mut a = args(&["noul:q:x"]);
        a.input = Some("plain text".into());
        assert_eq!(build_body(&a, None).unwrap()["input"], "plain text");
        let based = build_body(
            &DecideArgs {
                model: None,
                input: None,
                questions: vec![],
                ..args(&[])
            },
            Some(json!({"model": "a/b", "input": "x", "questions": [{"type": "predicate"}]})),
        )
        .unwrap();
        assert_eq!(based["model"], "a/b");
    }

    #[test]
    fn renders_answers() {
        let r = json!({"answers": [
            {"type": "predicate", "name": "inj", "probability": 0.9},
            {"type": "choice", "name": "pol", "choice": "ask", "confidence": 0.93},
            {"type": "span", "name": "sec", "spans": [{"path": "/x", "start": 1, "end": 3, "text": "ab"}]}
        ]});
        let t = render(&r);
        assert!(t.contains("inj") && t.contains("0.9"));
        assert!(t.contains("\"ask\"  (confidence 0.93)"));
        assert!(t.contains("/x[1..3]=\"ab\""));
    }
}
