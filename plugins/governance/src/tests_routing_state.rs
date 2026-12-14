//! Routing state and admission (vLLM Semantic Router port, P3b): the
//! session switch margin, the hard lock on a stored Responses chain's
//! provider-bound reasoning, and context-window admission.

use super::tests::{put_rule, setup};
use super::*;
use ogr_schemas::{ChatMessage, RequestType, Role};

fn convo(turns: &[&str]) -> Vec<ChatMessage> {
    let mut m = Vec::new();
    for (i, t) in turns.iter().enumerate() {
        if i > 0 {
            m.push(ChatMessage::text(Role::Assistant, "ok"));
        }
        m.push(ChatMessage::text(Role::User, *t));
    }
    m
}

/// One request through governance, served on the route it chose.
async fn serve(g: &Governance, mut c: Context, mut r: ChatRequest) -> (Context, ChatRequest) {
    match g.pre_hook(&mut c, &mut r).await.unwrap() {
        PreHookOutcome::Continue => {}
        PreHookOutcome::Deny(e) => panic!("denied: {}", e.error.message),
        _ => panic!("short-circuited"),
    }
    let (p, m) = r.model.split_once('/').unwrap();
    c.provider = Some(p.into());
    c.model = Some(m.into());
    let mut ok = Ok(ChatResponse::default());
    g.post_hook(&mut c, &r, &mut ok).await.unwrap();
    (c, r)
}

fn ctx(session: &str, go: Option<&str>, scores: Option<Value>) -> Context {
    let mut c = Context::new(RequestType::ChatCompletion);
    c.headers.insert("x-ogr-session-id".into(), session.into());
    if let Some(g) = go {
        c.headers.insert("x-go".into(), g.into());
    }
    if let Some(s) = scores {
        c.values.insert(signals_session::ROUTE_SCORES_KEY.into(), s);
    }
    c
}

fn req(messages: Vec<ChatMessage>) -> ChatRequest {
    ChatRequest {
        model: "openai/gpt-4o".into(),
        messages,
        ..Default::default()
    }
}

#[tokio::test]
async fn session_switch_margin_holds_the_current_route() {
    let (s, g) = setup().await;
    put_rule(
        &s,
        "coder",
        json!({"name": "coder", "cel_expression": "headers[\"x-go\"] == \"coder\"",
            "targets": [{"provider": "qwen", "model": "coder", "weight": 1}]}),
    )
    .await;
    s.update_client_config(&json!({"session_routing": {"enabled": true}}))
        .await
        .unwrap();
    g.reload().await.unwrap();
    let scores = |cur: f64, new: f64| Some(json!({"openai/gpt-4o": cur, "qwen/coder": new}));

    let (_, r) = serve(&g, ctx("s1", None, None), req(convo(&["a"]))).await;
    assert_eq!(r.model, "openai/gpt-4o");
    // A 0.1 lead does not beat margin + stay bias (0.15).
    let (c, r) = serve(
        &g,
        ctx("s1", Some("coder"), scores(0.5, 0.6)),
        req(convo(&["a", "b"])),
    )
    .await;
    assert_eq!(r.model, "openai/gpt-4o");
    let rec = &c.values["log_metadata"][signals_session::SWITCH_LOG_KEY];
    assert_eq!(rec["switched"], false);
    assert_eq!(rec["proposed"], "qwen/coder");
    // A clear winner switches.
    let (c, r) = serve(
        &g,
        ctx("s1", Some("coder"), scores(0.5, 0.9)),
        req(convo(&["a", "b", "c"])),
    )
    .await;
    assert_eq!(r.model, "qwen/coder");
    assert_eq!(
        c.values["log_metadata"][signals_session::SWITCH_LOG_KEY]["switched"],
        true
    );
    // Without scores the margin does not apply: the route stands.
    let (c, r) = serve(&g, ctx("s1", None, None), req(convo(&["a", "b", "c", "d"]))).await;
    assert_eq!(r.model, "openai/gpt-4o");
    assert!(
        c.values
            .get("log_metadata")
            .and_then(|m| m.get(signals_session::SWITCH_LOG_KEY))
            .is_none()
    );

    // Off: no session plan, nothing held.
    s.update_client_config(&json!({"session_routing": {"enabled": false}}))
        .await
        .unwrap();
    let (c, r) = serve(
        &g,
        ctx("s2", Some("coder"), scores(0.5, 0.51)),
        req(convo(&["a"])),
    )
    .await;
    assert_eq!(r.model, "qwen/coder");
    assert!(!c.values.contains_key(signals_session::PLAN_KEY));
}

#[tokio::test]
async fn a_stored_responses_chain_locks_its_provider() {
    let (s, g) = setup().await;
    put_rule(
        &s,
        "all",
        json!({"name": "all", "cel_expression": "true",
            "targets": [{"provider": "qwen", "model": "coder", "weight": 1}]}),
    )
    .await;
    g.reload().await.unwrap();
    let signed = || {
        let mut m = convo(&["a", "b"]);
        m[1].extra.insert(
            "reasoning_details".into(),
            json!([{"type": "reasoning.text", "text": "hmm", "signature": "sig"}]),
        );
        m
    };
    let stored = |model: &str| {
        let mut c = Context::new(RequestType::Responses);
        c.values.insert(
            signals_session::PREVIOUS_ROUTE_KEY.into(),
            json!({"route": "openai/gpt-4o", "model": model}),
        );
        c
    };
    // The stored response's provider produced the signature: kept there.
    let (c, r) = serve(&g, stored("openai/gpt-4o"), req(signed())).await;
    assert_eq!(r.model, "openai/gpt-4o");
    assert_eq!(
        c.values["log_metadata"][signals_session::LOCK_LOG_KEY]["kept"],
        "openai/gpt-4o"
    );
    // A client that asked for another model than last time is not held.
    let (_, r) = serve(&g, stored("openai/gpt-4.1"), req(signed())).await;
    assert_eq!(r.model, "qwen/coder");
    // Without provider-bound state the rule routes.
    let (_, r) = serve(&g, stored("openai/gpt-4o"), req(convo(&["a", "b"]))).await;
    assert_eq!(r.model, "qwen/coder");
}

#[tokio::test]
async fn context_admission_drops_routes_that_cannot_hold_the_request() {
    let (s, g) = setup().await;
    g.reload().await.unwrap();
    let big = |fallbacks: Option<Vec<&str>>| {
        let mut r = req(convo(&["hello"]));
        r.extra.insert("max_tokens".into(), json!(200_000));
        r.fallbacks = fallbacks.map(|f| f.into_iter().map(String::from).collect());
        r
    };
    let plain = || Context::new(RequestType::ChatCompletion);
    // Off: nothing changes.
    let (_, r) = serve(&g, plain(), big(None)).await;
    assert_eq!(r.model, "openai/gpt-4o");

    s.update_client_config(&json!({"context_admission": {"enabled": true}}))
        .await
        .unwrap();
    // gpt-4o's 128k window cannot hold 200k: gpt-4.1 (1M) takes it.
    let (c, r) = serve(&g, plain(), big(Some(vec!["openai/gpt-4.1"]))).await;
    assert_eq!(r.model, "openai/gpt-4.1");
    assert_eq!(r.fallbacks, None);
    let rec = &c.values["log_metadata"][admission::LOG_KEY];
    assert_eq!(rec["routes"][0]["verdict"], "exceeds");
    assert_eq!(rec["routes"][0]["window"], 128_000);
    assert_eq!(rec["routes"][1]["verdict"], "fits");
    // A request that fits is untouched.
    let (_, r) = serve(&g, plain(), req(convo(&["hello"]))).await;
    assert_eq!(r.model, "openai/gpt-4o");
    // The requested output is exact: 150k does not fit 128k even though it
    // is inside the estimate's band around the window.
    let mut r150 = req(convo(&["hello"]));
    r150.extra.insert("max_tokens".into(), json!(150_000));
    r150.fallbacks = Some(vec!["openai/gpt-4.1".into()]);
    let (c, r) = serve(&g, plain(), r150).await;
    assert_eq!(r.model, "openai/gpt-4.1");
    assert_eq!(
        c.values["log_metadata"][admission::LOG_KEY]["routes"][0]["verdict"],
        "exceeds"
    );
    // Nothing fits: refused.
    let mut c = plain();
    let mut r = big(None);
    match g.pre_hook(&mut c, &mut r).await.unwrap() {
        PreHookOutcome::Deny(e) => {
            assert_eq!(e.status(), 400);
            assert_eq!(e.error.code.as_deref(), Some("context_length_exceeded"));
            assert!(
                e.error.message.contains("128000 tokens"),
                "{}",
                e.error.message
            );
        }
        _ => panic!("admitted"),
    }
}
