//! Router learning on routing rules and spend reservation, through the plugin.

use super::*;
use crate::learning::{OutcomeInput, Recorded, SOURCE_API};
use crate::tests::{put_rule, setup};
use ogr_schemas::{ChatMessage, RequestType};

fn req(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![ChatMessage::default()],
        ..Default::default()
    }
}

fn ctx() -> Context {
    Context::new(RequestType::ChatCompletion)
}

async fn learning_rule(s: &ConfigStore, mode: &str) {
    put_rule(
        s,
        "r1",
        json!({"name": "pick", "cel_expression": "model == \"auto\"",
               "targets": [{"provider": "openai", "model": "gpt-4o-mini", "weight": 1},
                           {"provider": "openai", "model": "gpt-4o", "weight": 0}],
               "scope": "global", "priority": 0,
               "learning": {"mode": mode, "min_samples": 4, "half_life_hours": 0}}),
    )
    .await;
}

async fn outcomes(g: &Governance, route: &str, value: f64, n: usize) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    for _ in 0..n {
        let i = NEXT.fetch_add(1, Ordering::Relaxed);
        let r = g
            .learning()
            .record(OutcomeInput {
                log_id: format!("{route}-{value}-{i}"),
                subject: "rule:r1".into(),
                route: route.into(),
                candidates: vec![],
                value,
                reason: None,
                source: SOURCE_API.into(),
            })
            .await
            .unwrap();
        assert!(matches!(r, Recorded::New(ref o) if o.counted), "{r:?}");
    }
}

fn routed(g: &Governance) -> (String, Value) {
    let mut c = ctx();
    let mut r = req("auto");
    g.evaluate(&mut c, &mut r).unwrap();
    let meta = c.values["log_metadata"][learning::LOG_KEY].clone();
    (r.model, meta)
}

#[tokio::test]
async fn learning_off_changes_nothing() {
    let (s, g) = setup().await;
    learning_rule(&s, "off").await;
    g.reload().await.unwrap();
    assert!(!g.learning().live());
    let mut c = ctx();
    let mut r = req("auto");
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(r.model, "openai/gpt-4o-mini");
    assert!(
        c.values
            .get("log_metadata")
            .is_none_or(|m| m.get(learning::LOG_KEY).is_none())
    );
    // The subject is listed (so it can be turned on), with no counts.
    assert_eq!(g.learning().subjects().len(), 1);
}

#[tokio::test]
async fn observe_logs_the_proposal_and_keeps_the_route() {
    let (s, g) = setup().await;
    learning_rule(&s, "observe").await;
    g.reload().await.unwrap();
    outcomes(&g, "openai/gpt-4o", 1.0, 5).await;
    outcomes(&g, "openai/gpt-4o-mini", 0.0, 5).await;
    for _ in 0..20 {
        let (model, meta) = routed(&g);
        assert_eq!(model, "openai/gpt-4o-mini");
        assert_eq!(meta["action"], "observe");
        assert_eq!(meta["proposal"], "openai/gpt-4o");
        assert_eq!(meta["subject"], "rule:r1");
        assert_eq!(
            meta["candidates"],
            json!(["openai/gpt-4o-mini", "openai/gpt-4o"])
        );
    }
}

#[tokio::test]
async fn enforce_warms_up_then_routes_to_the_better_target() {
    let (s, g) = setup().await;
    learning_rule(&s, "enforce").await;
    g.reload().await.unwrap();
    outcomes(&g, "openai/gpt-4o", 1.0, 2).await;
    let (model, meta) = routed(&g);
    assert_eq!(model, "openai/gpt-4o-mini");
    assert_eq!(meta["reason"], "warming_up");
    outcomes(&g, "openai/gpt-4o", 1.0, 20).await;
    outcomes(&g, "openai/gpt-4o-mini", 0.0, 20).await;
    let mut to_better = 0;
    for _ in 0..50 {
        let (model, meta) = routed(&g);
        if model == "openai/gpt-4o" {
            to_better += 1;
            assert_eq!(meta["action"], "switch");
        }
    }
    assert!(to_better >= 45, "{to_better} of 50");
}

#[tokio::test]
async fn rule_learning_is_validated_by_mode() {
    use ogr_signals::learning::Config;
    assert!(Config::parse(Some(&json!({"mode": "enforce"}))).is_ok());
    assert!(Config::parse(Some(&json!({"mode": "always"}))).is_err());
    let mut router = json!({"classifier": "decision", "learning": {"mode": "observe"}});
    assert!(modelrouter::check_learning(router.as_object_mut().unwrap()).is_err());
    let mut router = json!({"classifier": "targets", "learning": {"mode": "observe"}});
    modelrouter::check_learning(router.as_object_mut().unwrap()).unwrap();
    assert_eq!(router["learning"]["min_samples"], 10.0);
}

/// A user's feedback on the next turn of a session becomes the previous turn's outcome.
#[tokio::test]
async fn feedback_on_the_next_turn_is_an_outcome() {
    let (s, g) = setup().await;
    learning_rule(&s, "observe").await;
    s.doc_put(
        "routing_signal",
        "user_feedback",
        "user_feedback",
        &json!({"name": "user_feedback", "preset": "user_feedback", "question": {"type": "choice", "instructions": "x",
            "choices": [{"key": "SAT", "description": "a"}, {"key": "WRONG_ANSWER", "description": "b"}]}}),
    )
    .await
    .unwrap();
    g.reload().await.unwrap();
    let session = |c: &mut Context| {
        c.headers.insert("x-ogr-session-id".into(), "s-1".into());
    };
    let user = |t: &str| ChatMessage::text(ogr_schemas::Role::User, t);
    // Turn 1, served by the rule.
    let mut c1 = ctx();
    session(&mut c1);
    let mut r1 = ChatRequest {
        model: "auto".into(),
        messages: vec![user("what is 2+2")],
        ..Default::default()
    };
    g.evaluate(&mut c1, &mut r1).unwrap();
    c1.provider = Some("openai".into());
    c1.model = Some("gpt-4o-mini".into());
    let mut ok = Ok(ChatResponse::default());
    g.post_hook(&mut c1, &r1, &mut ok).await.unwrap();
    // Turn 2: the signals stage answered user_feedback = WRONG_ANSWER.
    let mut c2 = ctx();
    session(&mut c2);
    let r2 = ChatRequest {
        model: "auto".into(),
        messages: vec![
            user("what is 2+2"),
            ChatMessage::text(ogr_schemas::Role::Assistant, "5"),
            user("that is wrong"),
        ],
        ..Default::default()
    };
    let plan = signals_session::Plan::of(&c2, &r2).expect("a session plan");
    c2.values
        .insert(signals_session::PLAN_KEY.into(), plan.to_value());
    c2.values.insert(
        signals::CTX_KEY.into(),
        json!({"user_feedback": "WRONG_ANSWER"}),
    );
    g.learn_from_feedback(&mut c2);
    assert_eq!(
        c2.values["log_metadata"]["ogr_learning_feedback"]["log_id"],
        json!(c1.request_id)
    );
    // Recorded in the background.
    for _ in 0..50 {
        if let Some(o) = g
            .learning()
            .store()
            .unwrap()
            .outcome(&c1.request_id)
            .await
            .unwrap()
        {
            assert_eq!(o.value, 0.0);
            assert_eq!(o.source, learning::SOURCE_USER_FEEDBACK);
            assert!(o.counted);
            assert_eq!(
                g.learning()
                    .counts("rule:r1", "openai/gpt-4o-mini", 0.0)
                    .failures,
                1.0
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no outcome recorded");
}

/// Budget `cb` of `limit` on customer c1 (the good key's), and gpt-* priced at 0.0001 a
/// token in and 0.0002 out.
async fn priced_budget(s: &ConfigStore, g: &Governance, limit: f64) {
    s.put_budget(&Budget {
        id: "cb".into(),
        max_limit: limit,
        reset_duration: "1M".into(),
        last_reset: Utc::now().to_rfc3339(),
        customer_id: Some("c1".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    s.doc_put(
        "pricing_override",
        "po",
        "p",
        &json!({"id": "po", "scope_kind": "global", "match_type": "wildcard", "pattern": "gpt-*",
                "pricing_patch": "{\"input_cost_per_token\":0.0001,\"output_cost_per_token\":0.0002}"}),
    )
    .await
    .unwrap();
    g.reload().await.unwrap();
}

/// Concurrent requests reserve their estimated cost, so together they cannot overshoot
/// a budget; the reservation is released when the request's cost is charged.
#[tokio::test]
async fn concurrent_requests_cannot_overshoot_a_budget() {
    let (s, g) = setup().await;
    priced_budget(&s, &g, 0.01).await;
    // Each request asks for 20 output tokens: 20 × 0.0002 = 0.004 plus its input.
    let one = || {
        let mut c = ctx();
        c.virtual_key = Some("sk-ogr-good".into());
        let mut r = req("openai/gpt-4o");
        r.extra.insert("max_tokens".into(), json!(20));
        (g.evaluate(&mut c, &mut r), c, r)
    };
    let (a, ca, ra) = one();
    a.unwrap();
    assert!(ca.values[RESERVED_KEY].as_f64().unwrap() > 0.004);
    let (b, _cb, _rb) = one();
    b.unwrap();
    let (third, _, _) = one();
    let e = third.unwrap_err();
    assert_eq!(e.status(), 402);
    assert!(
        e.error.message.contains("reserved by requests in flight"),
        "{}",
        e.error.message
    );
    // The first request ends cheaply: its actual cost replaces its reservation.
    let mut ca = ca;
    ca.provider = Some("openai".into());
    ca.model = Some("gpt-4o".into());
    let mut done = Ok(ChatResponse {
        model: "gpt-4o".into(),
        usage: Some(Usage {
            prompt_tokens: 1,
            completion_tokens: 1,
            total_tokens: 2,
            ..Default::default()
        }),
        ..Default::default()
    });
    g.post_hook(&mut ca, &ra, &mut done).await.unwrap();
    assert!(g.reserved_spend("cb") > 0.0 && g.reserved_spend("cb") < 0.006);
    let (fourth, _, _) = one();
    fourth.unwrap();
}

/// A request without an output limit reserves the default output (256 tokens), not its
/// input alone.
#[tokio::test]
async fn a_request_without_max_tokens_reserves_the_default_output() {
    let (s, g) = setup().await;
    priced_budget(&s, &g, 1.0).await;
    let mut c = ctx();
    c.virtual_key = Some("sk-ogr-good".into());
    let mut r = req("openai/gpt-4o");
    g.evaluate(&mut c, &mut r).unwrap();
    // 256 × 0.0002 = 0.0512 plus the input.
    let held = c.values[RESERVED_KEY].as_f64().unwrap();
    assert!(held > 0.0512 && held < 0.06, "{held}");
}
