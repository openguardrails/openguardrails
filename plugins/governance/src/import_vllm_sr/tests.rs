use super::*;

const CONFIG: &str = r#"
version: v0.5
providers:
  defaults:
    model: openai/gpt-4o-mini
    reasoning_effort: low
global:
  plugins:
    - type: router_replay
recipes:
  - name: default
    strategy: confidence
    signals:
      systemone:
        - name: task
          description: What kind of work.
          question:
            type: choice
            instructions: What kind of work does this request ask for?
            choices:
              - key: chat
              - key: code
          predicate:
            gte: 0.4
        - name: verification
          question:
            type: noul
            instructions: Does the user ask for sources?
            choices:
              - key: 'false'
                description: no sources asked
              - key: 'true'
                description: sources asked
          predicate:
            gte: 0.7
        - name: needs
          question:
            type: set
            instructions: What does it need?
      keywords:
        - name: urgent
          operator: OR
          keywords: ["asap", "urgent!"]
        - name: refund_bm25
          method: bm25
          operator: AND
          keywords: [refund, invoice]
      jailbreak:
        - name: prompt-attack
          predicate:
            gte: 0.8
      domains:
        - name: law
          labels: [law]
      context:
        - name: long
          min_tokens: 16K
      conversation:
        - name: has_prior_answer
          feature:
            type: exists
            source:
              type: message
              role: assistant
    projections:
      scores:
        - name: difficulty
          inputs:
            - type: systemone
              name: task:code
              weight: 0.5
              value_source: confidence
            - type: context
              name: long
              weight: 0.5
      mappings:
        - name: band
          source: difficulty
          calibration:
            slope: 10
          outputs:
            - name: hard_band
              gte: 0.5
    decisions:
      - name: catch_all
        priority: 900
        rules:
          operator: AND
          conditions: []
        modelRefs:
          - model: openai/gpt-4o
      - name: guard
        priority: 100
        rules:
          operator: OR
          on_unknown: fail_request
          conditions:
            - type: jailbreak
              name: prompt-attack
        plugins:
          - type: fast_response
            configuration:
              block: true
              message: No.
      - name: code
        priority: 500
        rules:
          operator: AND
          conditions:
            - type: systemone
              name: task
              label: code
            - operator: NOT
              conditions:
                - type: keyword
                  name: urgent
        modelRefs:
          - model: anthropic/claude
            use_reasoning: true
            reasoning_effort: high
          - model: openai/gpt-4o
        algorithm:
          type: multi_factor
        plugins:
          - type: system_prompt
            configuration:
              system_prompt: Be precise.
      - name: legal
        priority: 400
        rules:
          operator: AND
          conditions:
            - type: domain
              name: law
            - type: projection
              name: hard_band
        modelRefs:
          - model: big
      - name: needs_lost
        priority: 300
        rules:
          operator: AND
          conditions:
            - type: systemone
              name: needs
              label: x
        modelRefs:
          - model: openai/gpt-4o
entrypoints:
  - model_names: [vllm-sr/auto]
    recipe: default
"#;

fn existing() -> Existing {
    Existing {
        providers: vec!["openai".into(), "anthropic".into()],
        ..Default::default()
    }
}

fn rule<'a>(p: &'a Plan, name: &str) -> &'a Map<String, Value> {
    p.rules
        .iter()
        .find(|r| r["name"] == name)
        .unwrap_or_else(|| panic!("no rule {name}"))
}

#[test]
fn imports_signals_projections_and_rules() {
    let p = plan(CONFIG, &Options::default(), &existing()).unwrap();
    let names: Vec<&str> = p
        .rules
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    // Upstream order: real matches by priority desc, the catch-all, then the defaults.
    assert_eq!(
        names,
        [
            "code",
            "legal",
            "needs_lost",
            "guard",
            "catch_all",
            "defaults"
        ]
    );
    let prios: Vec<i64> = p
        .rules
        .iter()
        .map(|r| r["priority"].as_i64().unwrap())
        .collect();
    assert_eq!(prios, [1000, 1001, 1002, 1003, 1004, 1005]);
    let guard = r#"(provider == "" ? model : provider + "/" + model) in ["vllm-sr/auto"]"#;
    let code = rule(&p, "code");
    assert_eq!(
        code["cel_expression"],
        json!(format!(
            r#"{guard} && ((signals.task == "code" && signals.task_p >= 0.4) && !(last_user_text.matches("(?i)(?:\\basap\\b|\\burgent!)")))"#
        ))
    );
    assert_eq!(
        code["targets"],
        json!([{"provider": "anthropic", "model": "claude", "weight": 1.0}])
    );
    assert_eq!(code["fallbacks"], json!(["openai/gpt-4o"]));
    assert_eq!(
        code["actions"],
        json!([{"type": "system_prompt", "system_prompt": "Be precise."},
               {"type": "request_params", "set": {"reasoning_effort": "high"}}])
    );
    let g = rule(&p, "guard");
    assert_eq!(g["on_unknown"], json!("reject"));
    assert_eq!(
        g["cel_expression"],
        json!(format!("{guard} && (signals.jailbreak_p >= 0.8)"))
    );
    assert_eq!(g["targets"], json!([]));
    assert_eq!(
        rule(&p, "legal")["cel_expression"],
        json!(format!(
            r#"{guard} && (signals.subject == "law" && projections.hard_band)"#
        ))
    );
    assert_eq!(rule(&p, "needs_lost")["enabled"], json!(false));
    assert_eq!(rule(&p, "catch_all")["cel_expression"], json!(guard));
    let d = rule(&p, "defaults");
    assert_eq!(d["targets"][0]["model"], json!("gpt-4o-mini"));
    assert_eq!(d["actions"][0]["set"]["reasoning_effort"], json!("low"));
    // Every rule is served as written.
    let set = crate::routing::RuleSet::compile_with(
        &p.rules
            .iter()
            .cloned()
            .map(Value::Object)
            .collect::<Vec<_>>(),
        std::sync::Arc::new(crate::projections::Projections::compile(
            &p.projections
                .iter()
                .cloned()
                .map(Value::Object)
                .collect::<Vec<_>>(),
        )),
    );
    assert_eq!(set.rules().count(), 5, "the disabled rule is not served");

    // Signals: the choice and predicate, the jailbreak and subject presets.
    let sig: BTreeMap<&str, &Map<String, Value>> = p
        .signals
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), s))
        .collect();
    assert_eq!(
        sig.keys().copied().collect::<Vec<_>>(),
        ["jailbreak", "subject", "task", "verification"]
    );
    assert_eq!(sig["verification"]["threshold"], json!(0.7));
    assert_eq!(
        sig["verification"]["question"]["criteria"]["true"],
        json!("sources asked")
    );
    for s in p.signals.iter() {
        crate::signals::normalize(s).unwrap();
    }
    // Projections: one score with its band.
    assert_eq!(p.projections.len(), 1);
    assert_eq!(
        p.projections[0]["inputs"][0],
        json!({"signal": "task", "label": "code", "value": "probability", "weight": 0.5})
    );
    assert_eq!(
        p.projections[0]["inputs"][1]["cel"],
        json!("(input_tokens >= 16000)")
    );
    assert_eq!(
        p.projections[0]["bands"],
        json!([{"name": "hard_band", "gte": 0.5}])
    );
    // Losses.
    let has = |item: &str, sev: Severity| {
        p.losses
            .iter()
            .any(|l| l.item.contains(item) && l.severity == sev)
    };
    assert!(has("confidence", Severity::Warning));
    // multi_factor imports as a router refining the `code` rule.
    assert!(!p.losses.iter().any(|l| l.item == "multi_factor"));
    assert_eq!(p.routers.len(), 1);
    let r = &p.routers[0];
    assert_eq!(r["id"], json!("vllm-sr-default-default-code"));
    assert_eq!(r["classifier"], json!("multi_factor"));
    assert_eq!(
        r["targets"],
        json!([{"provider": "anthropic", "model": "claude"}, {"provider": "openai", "model": "gpt-4o"}])
    );
    assert_eq!(
        r["routing"],
        json!({"enabled": true, "scope": "global", "priority": 1000,
               "cel_expression": "routing_rule == \"vllm-sr.default.default.code\""})
    );
    assert!(
        r["origin"]
            .as_str()
            .unwrap()
            .starts_with("vllm-sr:default@")
    );
    assert!(
        p.text()
            .contains("router multi_factor vllm-sr:default/code")
    );
    assert!(has("model big", Severity::Warning));
    assert!(has("systemone:needs:x", Severity::Error));
    assert!(has("router_replay", Severity::Info));
    assert!(p.text().contains("[error]"), "{}", p.text());
    let j = p.to_json();
    assert_eq!(j["report"]["errors"], json!(1));
    assert!(p.origin.starts_with("vllm-sr:default@"));
}

#[test]
fn reimport_replaces_and_avoids_others() {
    let first = plan(CONFIG, &Options::default(), &existing()).unwrap();
    let mut ex = existing();
    // An earlier import's leftover, someone else's signal named "task" and rule at 1000.
    let mut old = first.rules[0].clone();
    old.insert("id".into(), json!("vllm-sr.default.default.gone"));
    ex.rules.push(old);
    ex.rules.push(
        json!({"id": "mine", "name": "mine", "priority": 1000})
            .as_object()
            .unwrap()
            .clone(),
    );
    ex.signals.push(
        json!({"name": "task", "question": {}})
            .as_object()
            .unwrap()
            .clone(),
    );
    ex.signals.push(
        json!({"name": "jb", "preset": "jailbreak"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let p = plan(CONFIG, &Options::default(), &ex).unwrap();
    assert_eq!(p.remove_rules, ["vllm-sr.default.default.gone"]);
    assert_eq!(p.rules[0]["priority"], json!(1001));
    assert!(p.signals.iter().any(|s| s["name"] == "task_2"));
    assert!(
        rule(&p, "code")["cel_expression"]
            .as_str()
            .unwrap()
            .contains("signals.task_2 ==")
    );
    // The existing jailbreak preset signal is reused, not created.
    assert!(
        !p.signals
            .iter()
            .any(|s| s.get("preset") == Some(&json!("jailbreak")))
    );
    assert!(
        rule(&p, "guard")["cel_expression"]
            .as_str()
            .unwrap()
            .contains("signals.jb_p >= 0.8")
    );
    // Mapped models.
    let mut o = Options::default();
    o.model_map.insert("big".into(), "openai/gpt-5".into());
    let p = plan(CONFIG, &o, &existing()).unwrap();
    assert_eq!(
        rule(&p, "legal")["targets"][0],
        json!({"provider": "openai", "model": "gpt-5", "weight": 1.0})
    );
}

const SET_CONFIG: &str = r#"
version: v0.5
recipes:
  - name: default
    signals:
      systemone:
        - name: needs
          question:
            type: set
            instructions: What does it need?
            threshold: 0.6
            labels:
              - key: tools
                description: Calling tools
              - key: proof
              - key: essay
          ignore_labels: [essay]
        - name: bad
          question:
            type: set
            instructions: Which?
            labels: [none, other]
    projections:
      scores:
        - name: effort
          inputs:
            - type: systemone
              name: needs:proof
              weight: 1
              value_source: raw
      mappings:
        - name: effort_bands
          source: effort
          outputs:
            - name: high
              gte: 0.5
    decisions:
      - name: tools
        priority: 300
        rules:
          operator: AND
          conditions:
            - type: systemone
              name: needs
              label: tools
              predicate:
                gte: 0.5
        modelRefs:
          - model: openai/gpt-4o
      - name: any
        priority: 200
        rules:
          operator: AND
          conditions:
            - type: systemone
              name: needs
        modelRefs:
          - model: openai/gpt-4o
      - name: floor_any
        priority: 100
        rules:
          operator: AND
          conditions:
            - type: systemone
              name: needs
              predicate:
                gt: 0.7
        modelRefs:
          - model: openai/gpt-4o
"#;

#[test]
fn set_questions_import_as_set_signals() {
    let p = plan(SET_CONFIG, &Options::default(), &existing()).unwrap();
    let s = p.signals.iter().find(|s| s["name"] == "needs").unwrap();
    assert_eq!(s["question"]["type"], json!("set"));
    assert_eq!(
        s["question"]["choices"][0],
        json!({"key": "tools", "description": "Calling tools"})
    );
    // Upstream's threshold is on each label's own probability, as OGR's.
    assert_eq!(s["threshold"], json!(0.6));
    crate::signals::Signal::compile(&crate::signals::normalize(s).unwrap()).unwrap();
    // A label's probability floor reads the label's own probability.
    assert_eq!(
        rule(&p, "tools")["cel_expression"],
        json!(r#"("tools" in signals.needs_p && signals.needs_p["tools"] >= 0.5)"#)
    );
    // Without a label: any counted label past the floor.
    assert_eq!(
        rule(&p, "floor_any")["cel_expression"],
        json!(
            r#"(("tools" in signals.needs_p && signals.needs_p["tools"] > 0.7) || ("proof" in signals.needs_p && signals.needs_p["proof"] > 0.7))"#
        )
    );
    assert!(
        !p.losses
            .iter()
            .any(|l| l.path.contains("[tools].rules") && l.severity == Severity::Error)
    );
    // Without a label: one of the counted labels (ignore_labels left out).
    assert_eq!(
        rule(&p, "any")["cel_expression"],
        json!(r#"signals.needs.exists(l, l in ["tools", "proof"])"#)
    );
    assert_eq!(
        p.projections[0]["inputs"][0],
        json!({"signal": "needs", "label": "proof", "value": "raw", "weight": 1.0})
    );
    // Nothing is lost: the floor and the threshold map directly.
    assert!(
        !p.losses
            .iter()
            .any(|l| l.item.contains("systemone:needs") || l.item.contains("threshold")),
        "{:?}",
        p.losses
    );
    // `none` is an ordinary label (no option is added).
    assert!(p.signals.iter().any(|s| s["name"] == "bad"));
    assert!(
        !p.losses.iter().any(|l| l.path.contains("[bad]")),
        "{:?}",
        p.losses
    );
    assert!(!p.losses.iter().any(|l| l.reason.contains("set questions")));
}

const SELECTION_CONFIG: &str = r#"
version: v0.5
providers:
  models:
    - name: openai/gpt-4o
      description: Broad general model
recipes:
  - name: default
    signals:
      refusal:
        - name: refused
          predicate:
            gte: 0.6
      hallucination:
        - name: ungrounded
      jailbreak:
        - name: unsafe_completion
          stage: response
          predicate:
            gte: 0.9
      systemone:
        - name: hard
          question:
            type: noul
            instructions: Is it hard?
    decisions:
      - name: pick
        priority: 300
        rules:
          operator: AND
          conditions:
            - type: systemone
              name: hard
        modelRefs:
          - model: openai/gpt-4o
          - model: anthropic/claude
        algorithm:
          type: systemone
          systemone:
            instructions: Which model?
            timeout_ms: 90000
            candidates:
              anthropic/claude: Careful long-form writing
        plugins:
          - type: response_guard
            configuration:
              rules:
                - when:
                    type: jailbreak
                    name: unsafe_completion
                  action: block
                - when:
                    type: hallucination
                    name: ungrounded
                  action: annotate
      - name: cheap
        priority: 200
        modelRefs:
          - model: openai/gpt-4o-mini
          - model: openai/gpt-4o
          - model: openai/gpt-4o-mini
        algorithm:
          type: multi_factor
          multi_factor:
            quality:
              index: vllm-sr/general@1.0.0
              on_missing: exclude
              min_score: 0.4
            objective:
              strategy: lexicographic
              priorities:
                - factor: quality
                  tolerance: 0.1
                - factor: cost
                - factor: latency
            slo:
              max_ttft_ms: 800
              max_tpot_ms: 50
              max_inflight: 4
            latency_metric: ttft
            on_no_candidates: fail
      - name: verified
        priority: 100
        modelRefs:
          - model: openai/gpt-4o-mini
          - model: openai/gpt-4o
        algorithm:
          type: escalate
          on_error: fail
          escalate:
            order: size
            accept:
              confidence:
                method: avg_logprob
                gte: 0.72
      - name: checked
        priority: 50
        modelRefs:
          - model: openai/gpt-4o-mini
          - model: openai/gpt-4o
        algorithm:
          type: escalate
          escalate:
            order: cost
            accept:
              systemone:
                gte: 0.8
                timeout_ms: 5000
      - name: unbound
        priority: 10
        algorithm:
          type: multi_factor
          multi_factor:
            weights: {cost: 1}
entrypoints:
  - model_names: [auto]
    recipe: default
"#;

/// Selection algorithms import as model routers on the rule; response-stage
/// signals as response-stage signals; response_guard as a reported guardrail.
#[test]
fn selection_algorithms_import_as_model_routers() {
    let p = plan(SELECTION_CONFIG, &Options::default(), &existing()).unwrap();
    let router = |rule: &str| {
        p.routers
            .iter()
            .find(|r| r["id"] == json!(format!("vllm-sr-default-default-{rule}")))
            .unwrap_or_else(|| panic!("no router for {rule}: {:?}", p.routers))
    };
    let has = |item: &str, sev: Severity| {
        p.losses
            .iter()
            .any(|l| l.item.contains(item) && l.severity == sev)
    };
    // systemone → targets, with descriptions from the algorithm, then the catalog.
    let t = router("pick");
    assert_eq!(t["classifier"], json!("targets"));
    assert_eq!(
        t["system_one"],
        json!({"instructions": "Which model?", "timeout_ms": 60000})
    );
    assert_eq!(
        t["targets"],
        json!([
            {"provider": "openai", "model": "gpt-4o", "description": "Broad general model"},
            {"provider": "anthropic", "model": "claude", "description": "Careful long-form writing"}
        ])
    );
    // multi_factor: lexicographic as halving weights, ttft as latency, the floor.
    let m = router("cheap");
    assert_eq!(m["classifier"], json!("multi_factor"));
    assert_eq!(m["targets"].as_array().unwrap().len(), 2, "each route once");
    let mf = &m["multi_factor"];
    assert_eq!(mf["on_no_candidates"], json!("fail"));
    assert_eq!(mf["quality_min"], json!(0.4));
    assert_eq!(
        mf["slo"],
        json!({"max_latency_ms": 800.0, "max_inflight": 4.0})
    );
    let w = |k: &str| mf["weights"][k].as_f64().unwrap_or(0.0);
    assert!(w("quality") > w("cost") && w("cost") > w("latency") && w("load") == 0.0);
    assert!(has("objective lexicographic", Severity::Warning));
    assert!(has("slo.max_tpot_ms", Severity::Warning));
    assert!(has(
        "quality.index vllm-sr/general@1.0.0",
        Severity::Warning
    ));
    assert!(has("latency_metric", Severity::Info));
    // escalate: confidence → answer check, size → listed, on_error.
    let e = router("verified");
    assert_eq!(
        e["escalate"],
        json!({"accept": {"answer_check": {"gte": 0.72}}, "order": "listed", "on_error": "fail"})
    );
    assert!(has("accept.confidence avg_logprob", Severity::Warning));
    assert!(has("order size", Severity::Warning));
    // Escalation is opt-in: imported escalate routers start switched off,
    // while the other imported routers follow their rule.
    assert_eq!(e["routing"]["enabled"], json!(false));
    assert!(has("escalate router enabled", Severity::Info));
    assert_eq!(router("unbound")["routing"]["enabled"], json!(true));
    assert_eq!(
        router("checked")["escalate"],
        json!({"accept": {"answer_check": {"gte": 0.8}}, "order": "cost", "on_error": "last_attempt", "timeout_ms": 5000})
    );
    // A decision without models: a router without candidates, reported.
    assert_eq!(router("unbound")["targets"], json!([]));
    assert!(has("multi_factor candidates", Severity::Warning));
    // Priorities are distinct; every router validates as the API would.
    let prios: BTreeSet<i64> = p
        .routers
        .iter()
        .map(|r| r["routing"]["priority"].as_i64().unwrap())
        .collect();
    assert_eq!(prios.len(), p.routers.len());
    for r in &p.routers {
        crate::modelrouter::config_of(r).unwrap();
        crate::modelrouter::check_targets_for(r, &r["targets"]).unwrap();
        crate::modelrouter::check_routing(r["routing"].as_object().unwrap()).unwrap();
    }
    // Rules keep their first model and fallbacks.
    assert_eq!(rule(&p, "pick")["targets"][0]["model"], json!("gpt-4o"));
    // Response-stage signals.
    let sig = |n: &str| p.signals.iter().find(|s| s["name"] == n).unwrap();
    assert_eq!(sig("refusal")["stage"], json!("response"));
    let jr = sig("jailbreak_response");
    assert_eq!(jr["stage"], json!("response"));
    assert_eq!(jr["input"]["scan"], json!(false));
    assert!(has("stage: response", Severity::Info));
    assert!(
        p.losses.iter().any(
            |l| l.item == "hallucination signal" && l.reason.contains("hallucination detector")
        )
    );
    let guard = p
        .losses
        .iter()
        .find(|l| l.item == "response_guard")
        .unwrap();
    assert!(
        guard
            .reason
            .contains("block when (signals.jailbreak_response_p >= 0.9)"),
        "{}",
        guard.reason
    );
    assert!(guard.reason.contains("hallucination:ungrounded"));
    // Re-importing without the routers removes them.
    let mut ex = existing();
    ex.routers = p.routers.clone();
    ex.routers.push(
        json!({"id": "mine", "name": "mine", "routing": {"scope": "global", "priority": 1000}})
            .as_object()
            .unwrap()
            .clone(),
    );
    let again = plan(CONFIG, &Options::default(), &ex).unwrap();
    assert_eq!(again.remove_routers.len(), p.routers.len());
    // Another router's priority is skipped.
    assert_eq!(again.routers[0]["routing"]["priority"], json!(1001));
}

/// Upstream router learning maps to `learning.mode` on the routers of multi_factor and
/// systemone decisions: apply → enforce, observe → observe (an apply under an observe
/// decision stays observe), bypass → off; off when global learning is. What has no
/// equivalent is reported.
#[test]
fn router_learning_maps_to_the_routers_mode() {
    let learning = "version: v0.5
global:
  router:
    learning:
      enabled: true
      adaptation:
        candidate_set: decision
        strategy: routing_sampling
      state_store:
        backend: redis
      protection:
        release:
          enabled: true
";
    let config = SELECTION_CONFIG
        .replacen("version: v0.5\n", learning, 1)
        .replacen(
            "      - name: cheap\n        priority: 200\n",
            "      - name: cheap\n        priority: 200\n        adaptations:\n          mode: observe\n          adaptation:\n            mode: apply\n",
            1,
        )
        .replacen(
            "      - name: verified\n        priority: 100\n",
            "      - name: verified\n        priority: 100\n        adaptations:\n          mode: apply\n",
            1,
        )
        .replacen(
            "      - name: unbound\n        priority: 10\n",
            "      - name: unbound\n        priority: 10\n        adaptations:\n          mode: bypass\n",
            1,
        );
    let p = plan(&config, &Options::default(), &existing()).unwrap();
    let router = |rule: &str| {
        p.routers
            .iter()
            .find(|r| r["id"] == json!(format!("vllm-sr-default-default-{rule}")))
            .unwrap()
    };
    let mode = |rule: &str| router(rule)["learning"]["mode"].clone();
    assert_eq!(mode("pick"), json!("enforce"), "apply by default");
    assert_eq!(
        router("pick")["learning"]["min_samples"],
        json!(ogr_signals::learning::DEFAULT_MIN_SAMPLES)
    );
    assert_eq!(mode("cheap"), json!("observe"));
    assert_eq!(router("unbound").get("learning"), None, "bypass: off");
    assert_eq!(
        router("verified").get("learning"),
        None,
        "escalate does not learn"
    );
    for r in &p.routers {
        crate::modelrouter::check_learning(&mut r.clone()).unwrap();
    }
    let has = |path: &str, sev: Severity| {
        p.losses
            .iter()
            .any(|l| l.path.ends_with(path) && l.severity == sev)
    };
    assert!(has("global.router.learning.adaptation", Severity::Info));
    assert!(has("global.router.learning.state_store", Severity::Info));
    assert!(has(
        "global.router.learning.protection.release",
        Severity::Info
    ));
    assert!(has("decisions[verified].adaptations", Severity::Info));
    assert!(!has("decisions[cheap].adaptations", Severity::Info));
    assert!(
        !p.losses
            .iter()
            .any(|l| l.reason.contains("not imported") && l.path.contains("learning.adaptation"))
    );

    // A tier candidate set and another strategy are reported; learning still maps.
    let tier = config
        .replacen("candidate_set: decision", "candidate_set: tier", 1)
        .replacen("strategy: routing_sampling", "strategy: bandit", 1);
    let p = plan(&tier, &Options::default(), &existing()).unwrap();
    let warn = |item: &str| {
        p.losses
            .iter()
            .any(|l| l.item == item && l.severity == Severity::Warning)
    };
    assert!(warn("tier") && warn("bandit"), "{:?}", p.losses);

    // Learning off globally (or its adaptation): no router learns.
    for off in [
        "enabled: true\n      adaptation:\n        enabled: false\n        ",
        "enabled: false\n      adaptation:\n        ",
    ] {
        let c = config.replacen("enabled: true\n      adaptation:\n        ", off, 1);
        let p = plan(&c, &Options::default(), &existing()).unwrap();
        assert!(
            p.routers.iter().all(|r| r.get("learning").is_none()),
            "{off}"
        );
    }
}

#[test]
fn router_ids_fit() {
    assert_eq!(router_id("vllm-sr.a.b.c"), "vllm-sr-a-b-c");
    let long = format!("vllm-sr.{}", "x".repeat(80));
    let id = router_id(&long);
    assert_eq!(id.len(), 64);
    assert_ne!(id, router_id(&format!("{long}y")));
}

#[test]
fn refuses_what_is_not_a_config() {
    assert!(plan("a: [", &Options::default(), &existing()).is_err());
    assert!(plan("listeners: []", &Options::default(), &existing()).is_err());
    let o = Options {
        name: "a@b".into(),
        ..Default::default()
    };
    assert!(plan(CONFIG, &o, &existing()).is_err());
}

#[test]
fn names_and_literals() {
    assert_eq!(sanitize("prompt-attack"), "prompt_attack");
    assert_eq!(sanitize("9lives"), "s_9lives");
    assert_eq!(sanitize("need_p"), "need_p_x");
    assert_eq!(sanitize("computer science"), "computer_science");
    assert_eq!(literal_regex("c++"), r"\bc\+\+");
    assert_eq!(tokens(Some(&Y::String("1M".into()))), Some(1e6));
}
