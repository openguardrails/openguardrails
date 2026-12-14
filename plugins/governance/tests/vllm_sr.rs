//! vLLM Semantic Router recipes (vendored under `tests/vllm_sr/recipes`, see
//! its README) through `ogr import vllm-sr`:
//!
//! - golden snapshots of each recipe's import (`tests/vllm_sr/golden/*.json`;
//!   `UPDATE_GOLDENS=1` rewrites them),
//! - the recipes' conformance probes (`probes.yaml`), run offline: every
//!   System-1 signal is stubbed from the probe's `expected_signals`, content
//!   facts are computed from the probe's request, and the imported rules must
//!   pick the probe's `expected_decision`. Where a probe does not assert a
//!   signal its decision reads, `tests/vllm_sr/vela_values/<recipe>.yaml`
//!   supplies the reference model's answer. Known differences are listed with
//!   their reason in `tests/vllm_sr/probes_allowlist.txt`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ogr_governance::import_vllm_sr::{self as imp, Plan, Realized};
use ogr_governance::projections::Projections;
use ogr_governance::routing::{EvalInput, RuleSet};
use serde_json::{Map, Value, json};
use serde_yaml::Value as Y;

const RECIPES: [&str; 9] = [
    "accuracy",
    "agent",
    "balance",
    "feedback",
    "knowledge",
    "mom-v1",
    "multi-objective",
    "privacy",
    "vela-amd",
];

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vllm_sr")
}

/// The recipe's config. mom-v1 is a catalog bundle: its other recipes'
/// entrypoints live in upstream's `config/recipes/built-in/latest/catalog.yaml`
/// (`vllm-sr/mom-v1-{lite,flash,ultra,vault}`), added here.
fn config_text(recipe: &str) -> String {
    let text =
        std::fs::read_to_string(dir().join("recipes").join(recipe).join("config.yaml")).unwrap();
    if recipe != "mom-v1" {
        return text;
    }
    let mut y: Y = serde_yaml::from_str(&text).unwrap();
    let entries: Y = serde_yaml::from_str(
        "- {model_names: [vllm-sr/mom-v1-blend], recipe: balance, default: true}\n\
         - {model_names: [vllm-sr/mom-v1-lite], recipe: cost}\n\
         - {model_names: [vllm-sr/mom-v1-flash], recipe: speed}\n\
         - {model_names: [vllm-sr/mom-v1-ultra], recipe: accuracy}\n\
         - {model_names: [vllm-sr/mom-v1-vault], recipe: vault}\n",
    )
    .unwrap();
    y["entrypoints"] = entries;
    serde_yaml::to_string(&y).unwrap()
}

fn import(recipe: &str) -> Plan {
    let config = config_text(recipe);
    let opts = imp::Options {
        name: recipe.to_string(),
        ..Default::default()
    };
    imp::plan(&config, &opts, &imp::Existing::default()).unwrap()
}

/// What a golden pins: the documents and the loss report.
fn snapshot(p: &Plan) -> Value {
    let strip = |docs: &[Map<String, Value>]| -> Vec<Value> {
        docs.iter()
            .map(|d| {
                let mut d = d.clone();
                d.remove("origin");
                Value::Object(d)
            })
            .collect()
    };
    json!({
        "signals": strip(&p.signals),
        "projections": strip(&p.projections),
        "rules": strip(&p.rules),
        "routers": strip(&p.routers),
        "losses": p.losses.iter().map(|l| l.to_json()).collect::<Vec<_>>(),
    })
}

#[test]
fn golden_imports() {
    let update = std::env::var("UPDATE_GOLDENS").is_ok();
    let mut stale = Vec::new();
    for r in RECIPES {
        let got = serde_json::to_string_pretty(&snapshot(&import(r))).unwrap() + "\n";
        let path = dir().join("golden").join(format!("{r}.json"));
        if update {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &got).unwrap();
            continue;
        }
        let want = std::fs::read_to_string(&path).unwrap_or_default();
        if want != got {
            stale.push(r);
        }
    }
    assert!(
        stale.is_empty(),
        "golden imports differ for {stale:?}; rerun with UPDATE_GOLDENS=1 and review the diff"
    );
}

#[test]
fn every_imported_document_validates() {
    for r in RECIPES {
        let p = import(r);
        for s in &p.signals {
            ogr_governance::signals::normalize(s)
                .unwrap_or_else(|e| panic!("{r}: signal {}: {e}", s["name"]));
        }
        for d in &p.projections {
            ogr_governance::projections::normalize(d)
                .unwrap_or_else(|e| panic!("{r}: projection {}: {e}", d["name"]));
        }
        ogr_governance::projections::check_set(&p.projections)
            .unwrap_or_else(|e| panic!("{r}: {e}"));
        for rule in &p.rules {
            let e = rule["cel_expression"].as_str().unwrap();
            ogr_governance::routing::validate_expression(e)
                .unwrap_or_else(|err| panic!("{r}: {}: {err}", rule["name"]));
            ogr_governance::actions::validate(rule.get("actions"))
                .unwrap_or_else(|err| panic!("{r}: {}: {err}", rule["name"]));
        }
        use ogr_governance::modelrouter as mr;
        for router in &p.routers {
            let checks = [
                mr::config_of(router).map(|_| ()),
                mr::check_targets_for(router, &router["targets"]).map(|_| ()),
                mr::check_routing(router["routing"].as_object().unwrap()).map(|_| ()),
            ];
            for c in checks {
                if let Err(e) = c {
                    panic!("{r}: router {}: {e}", router["id"]);
                }
            }
            // It takes the requests of a rule of the import.
            let cond = router["routing"]["cel_expression"].as_str().unwrap();
            assert!(
                p.rules
                    .iter()
                    .any(|rule| cond
                        == format!("routing_rule == {:?}", rule["id"].as_str().unwrap())),
                "{r}: {cond}"
            );
        }
    }
}

// ================================================================ probes

fn ys<'a>(v: &'a Y, k: &str) -> &'a str {
    v.get(k).and_then(Y::as_str).unwrap_or("")
}

/// `expected_signal_values` (`gte`) as a map of signal key to value.
fn signal_values(v: &Y) -> BTreeMap<String, f64> {
    v.get("expected_signal_values")
        .and_then(Y::as_mapping)
        .into_iter()
        .flatten()
        .filter_map(|(k, r)| Some((k.as_str()?.to_string(), r.get("gte").and_then(Y::as_f64)?)))
        .collect()
}

/// The reference model's System-1 values (`vllm-sr/Vela-2.0-0.8B`, the
/// model the recipes are calibrated for) for probes that do not assert every
/// signal their decision reads, keyed `recipe/decision/variant`.
fn vela_values(recipe: &str) -> BTreeMap<String, BTreeMap<String, f64>> {
    let Ok(text) =
        std::fs::read_to_string(dir().join("vela_values").join(format!("{recipe}.yaml")))
    else {
        return BTreeMap::new();
    };
    let y: Y = serde_yaml::from_str(&text).unwrap();
    y.as_mapping()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.as_str()?.to_string(), signal_values(v))))
        .collect()
}

fn to_json(v: &Y) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// The probe's request as an OpenAI chat request.
fn request(model: &str, v: &Y, fixtures: &Y) -> ogr_schemas::ChatRequest {
    let mut text = ys(v, "query").to_string();
    if let Some(n) = v.get("repeat").and_then(Y::as_u64) {
        text = vec![text.as_str(); n as usize].join(" ");
    }
    if let Some(p) = v.get("padding") {
        let n = p.get("repeat").and_then(Y::as_u64).unwrap_or(1) as usize;
        let pad = vec![ys(p, "text"); n].join(" ");
        text = if ys(p, "placement") == "before" {
            format!("{pad} {text}")
        } else {
            format!("{text} {pad}")
        };
    }
    let mut messages: Vec<Value> = Vec::new();
    for m in v
        .get("messages")
        .and_then(Y::as_sequence)
        .into_iter()
        .flatten()
    {
        let mut m = to_json(m);
        if let Some(parts) = m.get_mut("content").and_then(Value::as_array_mut) {
            for part in parts.iter_mut() {
                if part["type"] == "image_fixture" {
                    let name = part["fixture"].as_str().unwrap_or("");
                    let f = fixtures.get("images").and_then(|i| i.get(name));
                    let data = f.map(|f| ys(f, "data_base64")).unwrap_or("");
                    let mt = f.map(|f| ys(f, "media_type")).unwrap_or("image/png");
                    *part = json!({"type": "image_url", "image_url": {"url": format!("data:{mt};base64,{data}")}});
                }
            }
        }
        messages.push(m);
    }
    if !text.is_empty() {
        messages.push(json!({"role": "user", "content": text}));
    }
    // Synthetic long text, into the message (and content part) it names.
    if let Some(g) = v.get("generated_text") {
        let bytes = g.get("target_text_bytes").and_then(Y::as_u64).unwrap_or(0) as usize;
        let filler = "lorem ".repeat(bytes / 6);
        let mi = g.get("message_index").and_then(Y::as_u64).unwrap_or(0) as usize;
        let ci = g.get("content_index").and_then(Y::as_u64).unwrap_or(0) as usize;
        match messages.get_mut(mi).map(|m| &mut m["content"]) {
            Some(Value::String(s)) => s.push_str(&filler),
            Some(Value::Array(parts)) => match parts.get_mut(ci) {
                Some(p) if p["type"] == "text" => {
                    let t = p["text"].as_str().unwrap_or("").to_string();
                    p["text"] = json!(t + &filler);
                }
                _ => parts.push(json!({"type": "text", "text": filler})),
            },
            _ => messages.push(json!({"role": "user", "content": filler})),
        }
    }
    let mut body = json!({"model": model, "messages": messages});
    if let Some(t) = v.get("tools") {
        body["tools"] = to_json(t);
    }
    if let Some(t) = v.get("tool_choice") {
        body["tool_choice"] = to_json(t);
    }
    serde_json::from_value(body).unwrap_or_else(|e| panic!("probe request: {e}"))
}

fn leaf_type(t: &str) -> &str {
    match t {
        "keywords" => "keyword",
        "domains" => "domain",
        "user_feedbacks" => "user_feedback",
        other => other,
    }
}

/// System-1 answers as the probe asserts them: asserted choices answer
/// their label, asserted predicates and scores pass; others do not, unless
/// `model` (the reference model's values, for predicates, scores and set
/// labels the probe leaves unasserted) answers them.
fn stub(p: &Plan, recipe: &str, v: &Y, model: &BTreeMap<String, f64>) -> Map<String, Value> {
    let mut asserted: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    if let Some(m) = v.get("expected_signals").and_then(Y::as_mapping) {
        for (t, list) in m {
            let t = leaf_type(t.as_str().unwrap_or(""));
            for e in list
                .as_sequence()
                .into_iter()
                .flatten()
                .filter_map(Y::as_str)
            {
                let (n, l) = e.split_once(':').unwrap_or((e, ""));
                asserted
                    .entry((t.to_string(), n.to_string()))
                    .or_default()
                    .push(l.to_string());
            }
        }
    }
    // The probe's own values first, then the reference model's.
    let mut values = model.clone();
    values.extend(signal_values(v));
    let mut out = Map::new();
    let mut set = BTreeSet::new();
    for ((rc, t, n), r) in &p.realized {
        if rc != recipe {
            continue;
        }
        let hit = asserted.get(&(t.clone(), n.clone()));
        let p_of = |pred: &Option<imp::Pred>| {
            values.get(&format!("{t}:{n}")).copied().unwrap_or_else(|| {
                pred.as_ref()
                    .map(|p| p.satisfying())
                    .unwrap_or(0.0)
                    .max(0.99)
            })
        };
        match r {
            Realized::Choice {
                signal,
                labels,
                pred,
            } => {
                if let Some(ls) = hit {
                    let l = ls
                        .iter()
                        .find(|l| !l.is_empty())
                        .cloned()
                        .or_else(|| labels.first().cloned())
                        .unwrap_or_default();
                    out.insert(signal.clone(), json!(l));
                    out.insert(format!("{signal}_p"), json!(p_of(pred)));
                    set.insert(signal.clone());
                } else if !set.contains(signal) {
                    out.insert(signal.clone(), json!("__none__"));
                    out.insert(format!("{signal}_p"), json!(0.99));
                }
            }
            Realized::Predicate { signal, pred } => {
                if hit.is_some() {
                    out.insert(signal.clone(), json!(true));
                    out.insert(format!("{signal}_p"), json!(p_of(pred)));
                    set.insert(signal.clone());
                } else if let Some(x) = model.get(&format!("{t}:{n}")) {
                    // The reference model's P(yes), read against the
                    // signal's threshold as the gateway reads a predicate.
                    let th = p
                        .signals
                        .iter()
                        .find(|d| d["name"] == json!(signal))
                        .and_then(|d| d["threshold"].as_f64())
                        .unwrap_or(0.5);
                    out.insert(signal.clone(), json!(*x >= th));
                    out.insert(format!("{signal}_p"), json!(x));
                    set.insert(signal.clone());
                } else if !set.contains(signal) {
                    out.insert(signal.clone(), json!(false));
                    out.insert(format!("{signal}_p"), json!(0.0));
                }
            }
            Realized::Score { signal, pred } => {
                if hit.is_some() {
                    let x = values
                        .get(&format!("{t}:{n}"))
                        .copied()
                        .unwrap_or_else(|| pred.as_ref().map(|p| p.satisfying()).unwrap_or(1.0));
                    out.insert(signal.clone(), json!(x));
                    set.insert(signal.clone());
                } else if let Some(x) = model.get(&format!("{t}:{n}")) {
                    out.insert(signal.clone(), json!(x));
                    set.insert(signal.clone());
                } else if !set.contains(signal) {
                    out.insert(signal.clone(), json!(0.0));
                }
            }
            Realized::Set {
                signal,
                counted,
                pred,
                ..
            } => {
                let picked: Vec<String> = match hit {
                    None => vec![],
                    Some(ls) => {
                        let named: Vec<String> =
                            ls.iter().filter(|l| !l.is_empty()).cloned().collect();
                        if named.is_empty() {
                            counted.first().cloned().into_iter().collect()
                        } else {
                            named
                        }
                    }
                };
                // Each label its own predicate: an asserted label passes
                // the floor (or the asserted value), an unasserted one
                // answers the reference model's value, else it does not.
                let prob = |l: &str| {
                    let key = format!("{t}:{n}:{l}");
                    if picked.iter().any(|x| x == l) {
                        values.get(&key).copied().unwrap_or_else(|| p_of(pred))
                    } else {
                        model.get(&key).copied().unwrap_or(0.01)
                    }
                };
                set_answer(p, signal, prob, &mut out);
            }
            _ => {}
        }
    }
    out
}

/// A set signal's CEL values as the gateway reads them from its System-1
/// answers: one predicate per label, each answering `prob(label)`.
fn set_answer(p: &Plan, signal: &str, prob: impl Fn(&str) -> f64, out: &mut Map<String, Value>) {
    use ogr_governance::signals::{self, Signal};
    use ogr_schemas::decision::{DecisionAnswer, DecisionResponse, DecisionScalar, DecisionType};
    let doc = p
        .signals
        .iter()
        .find(|d| d["name"] == signal)
        .unwrap_or_else(|| panic!("set signal {signal} is not in the plan"));
    let sig = Signal::compile(&signals::normalize(doc).unwrap()).unwrap();
    let answers = sig
        .keys
        .iter()
        .zip(&sig.label_questions)
        .map(|(l, q)| {
            let prob = prob(l);
            DecisionAnswer {
                kind: DecisionType::Predicate,
                name: q.name.clone(),
                choice: Some(DecisionScalar::Bool(prob >= 0.5)),
                probability: Some(prob),
                ..Default::default()
            }
        })
        .collect();
    let resp = DecisionResponse {
        answers,
        ..Default::default()
    };
    signals::publish(out, &sig, &signals::read(&sig, &resp));
}

/// The model a probe asks for: its own, else the recipe's default entrypoint.
fn default_model(config: &Y, recipe: &str) -> String {
    let entries = config
        .get("entrypoints")
        .and_then(Y::as_sequence)
        .cloned()
        .unwrap_or_default();
    let e = entries
        .iter()
        .find(|e| e.get("recipe").and_then(Y::as_str) == Some(recipe))
        .or_else(|| {
            entries
                .iter()
                .find(|e| e.get("default").and_then(Y::as_bool) == Some(true))
        })
        .or_else(|| entries.first());
    e.and_then(|e| e.get("model_names"))
        .and_then(Y::as_sequence)
        .and_then(|m| m.first())
        .and_then(Y::as_str)
        .unwrap_or("auto")
        .to_string()
}

fn allowlist() -> BTreeMap<String, String> {
    std::fs::read_to_string(dir().join("probes_allowlist.txt"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let (k, why) = l.split_once(char::is_whitespace).unwrap_or((l, ""));
            (k.to_string(), why.trim().to_string())
        })
        .collect()
}

#[test]
fn probes_conformance() {
    let allowed = allowlist();
    let mut failures: BTreeMap<String, String> = BTreeMap::new();
    let mut summary = Vec::new();
    let names: Vec<String> = ogr_core::facts::NAMES
        .iter()
        .map(|s| s.to_string())
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    for r in RECIPES {
        let base = dir().join("recipes").join(r);
        let config: Y = serde_yaml::from_str(&config_text(r)).unwrap();
        let probes: Y =
            serde_yaml::from_str(&std::fs::read_to_string(base.join("probes.yaml")).unwrap())
                .unwrap();
        let plan = import(r);
        let docs: Vec<Value> = plan.rules.iter().cloned().map(Value::Object).collect();
        let projections: Vec<Value> = plan
            .projections
            .iter()
            .cloned()
            .map(Value::Object)
            .collect();
        let set = RuleSet::compile_with(&docs, Arc::new(Projections::compile(&projections)));
        let fixtures = probes.get("fixtures").cloned().unwrap_or(Y::Null);
        let mut vela = vela_values(r);
        let single = config
            .get("recipes")
            .and_then(Y::as_sequence)
            .map(|s| s.len())
            == Some(1);
        let (mut pass, mut total, mut unasserted) = (0, 0, 0);
        for d in probes
            .get("decisions")
            .and_then(Y::as_sequence)
            .into_iter()
            .flatten()
        {
            let recipe = match ys(d, "expected_recipe") {
                "" => config["recipes"][0]["name"]
                    .as_str()
                    .unwrap_or("default")
                    .to_string(),
                x => x.to_string(),
            };
            let expected = ys(d, "expected_decision");
            let want = plan
                .rule_names
                .get(&format!("{recipe}/{expected}"))
                .cloned()
                .unwrap_or_else(|| {
                    if single {
                        expected.to_string()
                    } else {
                        format!("{recipe}:{expected}")
                    }
                });
            let model = match ys(d, "model") {
                "" => default_model(&config, &recipe),
                m => m.to_string(),
            };
            for v in d
                .get("variants")
                .and_then(Y::as_sequence)
                .into_iter()
                .flatten()
            {
                total += 1;
                let key = format!("{r}/{}/{}", ys(d, "id"), ys(v, "id"));
                let req = request(&model, v, &fixtures);
                let ctx = ogr_core::Context::new(ogr_schemas::RequestType::ChatCompletion);
                let input = EvalInput {
                    model: model.clone(),
                    signals: Some(stub(
                        &plan,
                        &recipe,
                        v,
                        &vela.remove(&key).unwrap_or_default(),
                    )),
                    facts: ogr_core::facts::compute(&ctx, &req, &names),
                    max_depth: 10,
                    ..Default::default()
                };
                let e = set.evaluate(&input, &|_, _| (0.0, 0.0, 0.0), &mut Vec::new());
                if std::env::var("PROBE_DEBUG").is_ok_and(|k| k == key) {
                    eprintln!(
                        "{key}: signals {:?}\nfacts {:?}\ntrace {}",
                        input.signals,
                        input.facts,
                        e.trace()
                    );
                }
                let got = match (&e.rejected, &e.decision) {
                    (Some(rej), _) => format!("{} (rejected)", rej.rule_name),
                    (None, Some(dd)) => dd.rule_name.clone(),
                    (None, None) => "(no rule)".to_string(),
                };
                // A probe that asserts no signal rests on what upstream's
                // decision model answers: only checkable when the stubbed
                // "nothing matched" answers agree.
                let asserts =
                    v.get("expected_signals").is_some() || d.get("expected_signals").is_some();
                if got == want || got == format!("{want} (rejected)") {
                    pass += 1;
                    if allowed.contains_key(&key) {
                        failures.insert(key, "passes now: remove it from the allowlist".into());
                    }
                } else if !asserts {
                    unasserted += 1;
                } else if !allowed.contains_key(&key) {
                    failures.insert(key, format!("want {want}, got {got}"));
                }
            }
        }
        for k in vela.keys() {
            failures.insert(k.clone(), "in vela_values but not a probe".into());
        }
        summary.push(format!(
            "{r}: {pass}/{total} ({unasserted} rest on unasserted model answers)"
        ));
    }
    eprintln!("vllm-sr probes: {}", summary.join(", "));
    assert!(
        failures.is_empty(),
        "{} probe(s) differ from upstream (fix them or list them with a reason in probes_allowlist.txt):\n{}",
        failures.len(),
        failures
            .iter()
            .map(|(k, v)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
