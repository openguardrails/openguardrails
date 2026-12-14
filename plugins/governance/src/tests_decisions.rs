//! vLLM Semantic Router's decision engine tests (`pkg/decision/*_test.go` at
//! 42578dd5b) as CEL rule tables: "these signal values pick this rule". The
//! decision trees are written as the CEL `ogr import vllm-sr` produces
//! (`crate::import_vllm_sr`); priority strategy only (OGR evaluates first
//! match in priority order).

use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::*;
use crate::projections::Projections;

fn rule(name: &str, priority: i64, expr: &str, on_unknown: &str) -> Value {
    json!({
        "id": name, "name": name, "priority": priority, "cel_expression": expr,
        "on_unknown": on_unknown,
        "targets": [{"provider": "p", "model": name}]
    })
}

fn input(signals: Value) -> EvalInput {
    EvalInput {
        model: "auto".into(),
        signals: Some(signals.as_object().cloned().unwrap_or_default()),
        max_depth: 10,
        ..Default::default()
    }
}

fn pick(set: &RuleSet, signals: Value) -> Result<Option<String>, String> {
    let e = set.evaluate(&input(signals), &|_, _| (0.0, 0.0, 0.0), &mut Vec::new());
    if let Some(r) = e.rejected {
        return Err(r.rule_name);
    }
    Ok(e.decision.map(|d| d.rule_name))
}

const RISKY: &str = r#"(signals.risk == "RISKY" && signals.risk_p >= 0.5)"#;
const PRESENT: &str = "true";
const MISSING: &str = "false";

// Upstream `TestUnknownTruthTable` (decision/engine_unknown_test.go): Kleene logic.
#[test]
fn unknown_truth_table() {
    let cases = [
        ("not", format!("!{RISKY}"), "unknown"),
        (
            "false and unknown",
            format!("{MISSING} && {RISKY}"),
            "no_match",
        ),
        (
            "true and unknown",
            format!("{PRESENT} && {RISKY}"),
            "unknown",
        ),
        ("true or unknown", format!("{PRESENT} || {RISKY}"), "match"),
        (
            "false or unknown",
            format!("{MISSING} || {RISKY}"),
            "unknown",
        ),
        (
            "unknown and false",
            format!("{RISKY} && {MISSING}"),
            "no_match",
        ),
        ("unknown or true", format!("{RISKY} || {PRESENT}"), "match"),
    ];
    for (name, expr, want) in cases {
        let set = RuleSet::compile(&[rule("r", 1, &expr, "")]);
        let r = set.rules().next().unwrap();
        let vars = input(json!({})).variables("", "auto", (0.0, 0.0, 0.0));
        assert_eq!(r.verdict(&vars).as_str(), want, "{name}");
    }
}

// Upstream `TestOnUnknownPolicies`.
#[test]
fn on_unknown_policies() {
    for (policy, want) in [
        ("", Ok(None)),
        ("no_match", Ok(None)),
        ("match", Ok(Some("route".to_string()))),
        ("reject", Err("route".to_string())),
        ("fail_request", Err("route".to_string())),
    ] {
        let set = RuleSet::compile(&[rule("route", 1, RISKY, policy)]);
        assert_eq!(pick(&set, json!({})), want, "{policy}");
    }
}

// Upstream `TestDecisionEngine_EvaluateDecisions` and `…WithNOTOperator`
// (decision/engine_test.go): AND / OR / NOT and priority order.
#[test]
fn boolean_trees_and_priority() {
    let set = RuleSet::compile(&[
        rule(
            "math_and_hard",
            1,
            r#"signals.domain == "math" && signals.hard"#,
            "no_match",
        ),
        rule(
            "math_or_physics",
            2,
            r#"signals.domain == "math" || signals.domain == "physics""#,
            "no_match",
        ),
        rule(
            "not_code_nor_chat",
            3,
            r#"!(signals.domain == "code" || signals.domain == "chat")"#,
            "no_match",
        ),
        rule("default", 9, "", "no_match"),
    ]);
    let cases = [
        (
            "all AND conditions match",
            json!({"domain": "math", "hard": true}),
            "math_and_hard",
        ),
        (
            "partial AND conditions do not match",
            json!({"domain": "math", "hard": false}),
            "math_or_physics",
        ),
        (
            "one OR condition matches",
            json!({"domain": "physics", "hard": false}),
            "math_or_physics",
        ),
        (
            "NOT matches when no nested OR condition matches",
            json!({"domain": "law", "hard": false}),
            "not_code_nor_chat",
        ),
        (
            "NOT does not match when one nested OR condition matches",
            json!({"domain": "code", "hard": false}),
            "default",
        ),
    ];
    for (name, signals, want) in cases {
        assert_eq!(
            pick(&set, signals).unwrap().as_deref(),
            Some(want),
            "{name}"
        );
    }
}

// Upstream `TestNOTOverAFailedSignalDoesNotMatchWithoutOnUnknown` and
// `TestUnknownOrTrueMatchesResolvedBranch`.
#[test]
fn not_over_unknown_needs_a_policy() {
    let set = RuleSet::compile(&[
        rule("not_guard", 1, "!signals.jailbreak", ""),
        rule("guard_or_kw", 2, "signals.jailbreak || true", ""),
    ]);
    assert_eq!(
        pick(&set, json!({})).unwrap().as_deref(),
        Some("guard_or_kw")
    );
    assert_eq!(
        pick(&set, json!({"jailbreak": false})).unwrap().as_deref(),
        Some("not_guard")
    );
}

// Upstream `TestDecisionEngine_EmptyANDActsAsCatchAll`, `…OmittedRulesActsAsCatchAll`,
// `TestCatchAllRanksLastUnderEitherStrategy` (selection_order_test.go): the importer gives
// a catch-all the last place of its tier, so first match agrees with upstream ranking.
#[test]
fn catch_all_ranks_last() {
    let set = RuleSet::compile(&[
        rule("catch_all", 5, "", ""),
        rule("specific", 6, "signals.hard", ""),
    ]);
    // Same tier: the importer orders real matches first (priority 5 < 6 would be wrong).
    assert_eq!(
        pick(&set, json!({"hard": true})).unwrap().as_deref(),
        Some("catch_all")
    );
    let set = RuleSet::compile(&[
        rule("specific", 5, "signals.hard", ""),
        rule("catch_all", 6, "", ""),
    ]);
    assert_eq!(
        pick(&set, json!({"hard": true})).unwrap().as_deref(),
        Some("specific")
    );
    assert_eq!(
        pick(&set, json!({"hard": false})).unwrap().as_deref(),
        Some("catch_all")
    );
    assert_eq!(pick(&set, json!({})).unwrap().as_deref(), Some("catch_all"));
}

// Upstream `TestFailRequestOverridesHigherPriorityMatch`: upstream evaluates every decision
// and fails the request even when a higher-priority one matched. OGR evaluates in order and
// rejects only when the rejecting rule is reached (documented deviation).
#[test]
fn reject_applies_when_reached() {
    let set = RuleSet::compile(&[
        rule("first", 1, "signals.ok", ""),
        rule("guard", 2, "signals.jailbreak", "reject"),
    ]);
    assert_eq!(
        pick(&set, json!({"ok": true})).unwrap().as_deref(),
        Some("first")
    );
    assert_eq!(pick(&set, json!({"ok": false})), Err("guard".to_string()));
}

#[test]
fn actions_without_targets_keep_the_route() {
    let set = RuleSet::compile(&[json!({
        "id": "a", "name": "prompt", "priority": 1, "cel_expression": "signals.code",
        "actions": [{"type": "system_prompt", "system_prompt": "Be terse."}]
    })]);
    let e = set.evaluate(
        &input(json!({"code": true})),
        &|_, _| (0.0, 0.0, 0.0),
        &mut Vec::new(),
    );
    let d = e.decision.clone().unwrap();
    assert_eq!((d.provider.as_str(), d.model.as_str()), ("", "auto"));
    assert_eq!(e.actions.len(), 1);
    let t = e.trace();
    assert_eq!(t["matched"], json!("prompt"));
    assert_eq!(t["actions"], json!(["system_prompt"]));
    assert_eq!(t["rules"][0]["verdict"], json!("match"));
    // Invalid actions: the rule is not served.
    let set = RuleSet::compile(&[json!({"name": "bad", "actions": [{"type": "nope"}]})]);
    assert!(set.is_empty());
}

#[test]
fn rules_read_projections_and_need_their_signals() {
    let p = Arc::new(Projections::compile(&[json!({
        "name": "risk",
        "inputs": [{"signal": "pii", "weight": 0.6}, {"cel": "has_image", "weight": 0.4}],
        "bands": [{"name": "risk_high", "gte": 0.5}, {"name": "risk_low", "lt": 0.5}]
    })]));
    let set = RuleSet::compile_with(
        &[
            rule("high", 1, "projections.risk_high", ""),
            rule("low", 2, "projections.risk_low", ""),
            rule("unknown", 3, "!has(projections.risk)", ""),
        ],
        p,
    );
    assert!(set.references_projections && set.references_signals && set.references_facts);
    let chain = vec![("global".to_string(), String::new())];
    assert!(set.chain_signals(&chain).contains("pii"));
    assert!(set.chain_facts(&chain).contains("has_image"));
    let mut i = input(json!({"pii": true, "pii_p": 0.9}));
    i.facts = Map::from_iter([("has_image".to_string(), json!(false))]);
    let e = set.evaluate(&i, &|_, _| (0.0, 0.0, 0.0), &mut Vec::new());
    assert_eq!(e.decision.unwrap().rule_name, "high");
    assert_eq!(e.projections.as_ref().unwrap().0["risk"], json!(0.6));
    i.signals = Some(Map::new());
    let e = set.evaluate(&i, &|_, _| (0.0, 0.0, 0.0), &mut Vec::new());
    assert_eq!(e.decision.as_ref().unwrap().rule_name, "unknown");
    let t = e.trace();
    assert_eq!(t["rules"][0]["verdict"], json!("unknown"));
    assert!(
        t["projection_trace"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("pii")
    );
}
