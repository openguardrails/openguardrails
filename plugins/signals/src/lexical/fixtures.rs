//! Ported from vLLM Semantic Router `pkg/classification/lexical/fixtures_test.go` (Apache-2.0) at
//! 42578dd5b.
//!
//! Upstream `TestMatchesBindingFixtures` (`pkg/classification/lexical/fixtures_test.go`,
//! 42578dd5b): 29 rule sets over 266 texts each, recorded from nlp-binding (bm25 2.3.2,
//! ngrammatic 0.7.0). Scores compare bit for bit.

use std::io::Read;

use serde_json::Value;

use super::{Bm25, Match, Ngram, Operator, Rule, Text};

fn canonical(rule: &str, m: Option<(&[Value], &[Value], u64, u64)>) -> String {
    let Some((keywords, scores, count, total)) = m else {
        return "none".into();
    };
    let mut pairs: Vec<String> = keywords
        .iter()
        .zip(scores)
        .map(|(k, s)| {
            format!(
                "{}={:08x}",
                k.as_str().unwrap_or(""),
                (s.as_f64().unwrap_or(0.0) as f32).to_bits()
            )
        })
        .collect();
    pairs.sort();
    format!("{rule} {count}/{total} [{}]", pairs.join(" "))
}

fn canonical_match(rule: &str, m: &Match) -> String {
    let k: Vec<Value> = m.keywords.iter().map(|k| Value::from(k.as_str())).collect();
    let s: Vec<Value> = m.scores.iter().map(|s| Value::from(*s as f64)).collect();
    canonical(
        rule,
        Some((&k, &s, m.match_count as u64, m.total_keywords as u64)),
    )
}

fn canonical_recorded(v: &Value) -> String {
    if v.is_null() {
        return "none".into();
    }
    let empty = Vec::new();
    canonical(
        v["rule"].as_str().unwrap_or(""),
        Some((
            v["keywords"].as_array().unwrap_or(&empty),
            v["scores"].as_array().unwrap_or(&empty),
            v["match_count"].as_u64().unwrap_or(0),
            v["total_keywords"].as_u64().unwrap_or(0),
        )),
    )
}

enum Matcher {
    Bm25(Bm25),
    Ngram(Ngram),
}

#[test]
fn matches_binding_fixtures() {
    let gz = include_bytes!("../../tests/vllm_sr/keyword_binding_fixtures.json.gz");
    let mut json = String::new();
    flate2::read::GzDecoder::new(&gz[..])
        .read_to_string(&mut json)
        .unwrap();
    let fixtures: Value = serde_json::from_str(&json).unwrap();
    let mut compared = 0;
    let mut wrong = Vec::new();
    for case in fixtures["cases"].as_array().unwrap() {
        let method = case["method"].as_str().unwrap();
        let mut matchers = Vec::new();
        for r in case["rules"].as_array().unwrap() {
            let rule = Rule {
                name: r["name"].as_str().unwrap().into(),
                operator: Operator::parse(r["operator"].as_str().unwrap()).unwrap(),
                keywords: r["keywords"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|k| k.as_str().unwrap().to_string())
                    .collect(),
                threshold: r["threshold"].as_f64().unwrap() as f32,
                case_sensitive: r["case_sensitive"].as_bool().unwrap_or(false),
            };
            let name = rule.name.clone();
            let m = if method == "bm25" {
                Matcher::Bm25(Bm25::new(rule).unwrap())
            } else {
                let arity = r["arity"].as_u64().unwrap_or(0) as usize;
                Matcher::Ngram(Ngram::new(rule, arity).unwrap())
            };
            matchers.push((name, m));
        }
        for t in case["texts"].as_array().unwrap() {
            let text = Text::new(t["text"].as_str().unwrap());
            let all: Vec<String> = matchers
                .iter()
                .filter_map(|(name, m)| {
                    let hit = match m {
                        Matcher::Bm25(b) => b.matches(&text),
                        Matcher::Ngram(n) => n.matches(&text),
                    };
                    hit.map(|h| canonical_match(name, &h))
                })
                .collect();
            let first = all.first().cloned().unwrap_or_else(|| "none".into());
            let want_first = canonical_recorded(&t["first"]);
            let want_all: Vec<String> = t["all"]
                .as_array()
                .into_iter()
                .flatten()
                .map(canonical_recorded)
                .collect();
            if first != want_first || all != want_all {
                wrong.push(format!(
                    "{} {:?}:\n got  {all:?}\n want {want_all:?}",
                    case["name"], t["text"]
                ));
            }
            compared += 1;
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {compared} differ; first: {}",
        wrong.len(),
        wrong.iter().take(5).cloned().collect::<Vec<_>>().join("\n")
    );
    assert!(compared >= 7000, "compared only {compared} fixture texts");
}
