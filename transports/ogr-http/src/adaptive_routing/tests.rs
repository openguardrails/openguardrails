use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ogr_core::provider::ChunkStream;
use ogr_core::{Context, Engine, FailureClass, Key, Provider, ProviderConfig, ProviderRegistry};
use ogr_schemas::{ChatRequest, ChatResponse, OgrError, RequestType};
use serde_json::{Map, Value, json};

use super::health::{self, Calc, State, TickInput};
use super::holds;
use super::settings::RerouteTarget;
use super::{AdaptiveRouting, Settings};

/// status, message, retry hint (ms).
type Answer = (u16, String, Option<u64>);

/// A provider whose keys answer as told: `fail[key] = (status, message, retry_after_ms)`.
#[derive(Default)]
struct Mock {
    name: String,
    fail: Mutex<HashMap<String, Answer>>,
    calls: Mutex<Vec<String>>,
    /// Serves without a stored key (like a local vLLM).
    keyless: bool,
}

impl Mock {
    fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            ..Default::default()
        })
    }
    fn fail(&self, key: &str, status: u16, msg: &str) {
        self.fail
            .lock()
            .unwrap()
            .insert(key.into(), (status, msg.into(), None));
    }
    fn fail_hint(&self, key: &str, status: u16, msg: &str, ms: u64) {
        self.fail
            .lock()
            .unwrap()
            .insert(key.into(), (status, msg.into(), Some(ms)));
    }
    fn heal(&self, key: &str) {
        self.fail.lock().unwrap().remove(key);
    }
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl Provider for Mock {
    fn name(&self) -> &str {
        &self.name
    }
    fn requires_key(&self) -> bool {
        !self.keyless
    }
    async fn chat(
        &self,
        _: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        let id = key.map(|k| k.id.clone()).unwrap_or_default();
        self.calls.lock().unwrap().push(id.clone());
        if let Some((status, msg, hint)) = self.fail.lock().unwrap().get(&id).cloned() {
            let mut e = OgrError::upstream(status, msg, None);
            if let Some(ms) = hint {
                e.extra_fields = Some(json!({"retry_after_ms": ms}));
            }
            return Err(e);
        }
        Ok(serde_json::from_value(json!({
            "id": "r", "object": "chat.completion", "created": 0, "model": req.model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": format!("{}:{id}", self.name)}, "finish_reason": "stop"}]
        }))
        .unwrap())
    }
    async fn chat_stream(
        &self,
        _: &Context,
        _: Option<&Key>,
        _: &ChatRequest,
    ) -> Result<ChunkStream, OgrError> {
        Err(OgrError::internal("no streams"))
    }
}

fn key(id: &str, models: &[&str]) -> Key {
    Key {
        id: id.into(),
        name: format!("{id}-name"),
        value: format!("secret-{id}"),
        models: models.iter().map(|m| m.to_string()).collect(),
        weight: 1.0,
        enabled: true,
        extra: Default::default(),
    }
}

struct World {
    engine: Engine,
    ar: Arc<AdaptiveRouting>,
    openai: Arc<Mock>,
    azure: Arc<Mock>,
}

fn registry(openai: &Arc<Mock>, azure: &Arc<Mock>, openai_keys: Vec<Key>) -> ProviderRegistry {
    let mut reg = ProviderRegistry::default();
    reg.insert(
        "openai",
        openai.clone(),
        ProviderConfig {
            keys: openai_keys,
            ..Default::default()
        },
    );
    reg.insert(
        "azure",
        azure.clone(),
        ProviderConfig {
            keys: vec![key("a1", &["gpt-4o"])],
            ..Default::default()
        },
    );
    reg
}

fn world() -> World {
    let (openai, azure) = (Mock::new("openai"), Mock::new("azure"));
    let reg = registry(
        &openai,
        &azure,
        vec![key("k1", &["gpt-4o"]), key("k2", &["gpt-4o"])],
    );
    let engine = Engine::new(reg);
    let ar = Arc::new(AdaptiveRouting::default());
    ar.set_jitter(false);
    engine.set_router(Some(ar.clone()));
    World {
        engine,
        ar,
        openai,
        azure,
    }
}

fn req(model: &str, fallbacks: &[&str]) -> ChatRequest {
    let mut v = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    if !fallbacks.is_empty() {
        v["fallbacks"] = json!(fallbacks);
    }
    serde_json::from_value(v).unwrap()
}

impl World {
    async fn send(
        &self,
        model: &str,
        fallbacks: &[&str],
    ) -> (Context, Result<ChatResponse, OgrError>) {
        self.send_with(model, fallbacks, |_| {}).await
    }
    async fn send_with(
        &self,
        model: &str,
        fallbacks: &[&str],
        f: impl FnOnce(&mut Context),
    ) -> (Context, Result<ChatResponse, OgrError>) {
        let mut ctx = Context::new(RequestType::ChatCompletion);
        f(&mut ctx);
        let r = self
            .engine
            .chat_unhooked(&mut ctx, req(model, fallbacks))
            .await;
        (ctx, r)
    }
    fn tick(&self) {
        self.ar.tick(&self.engine.providers());
    }
    fn settings(&self, f: impl FnOnce(&mut Settings)) {
        let mut s = (*self.ar.settings()).clone();
        f(&mut s);
        self.ar.settings.store(Arc::new(s));
    }
}

fn meta(ctx: &Context, k: &str) -> Option<String> {
    ctx.values
        .get("log_metadata")?
        .get(format!("ogr_alb_{k}"))?
        .as_str()
        .map(String::from)
}

fn served_by(r: &Result<ChatResponse, OgrError>) -> String {
    let v = serde_json::to_value(r.as_ref().unwrap()).unwrap();
    v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .to_string()
}

// ------------------------------------------------------------ state machine

fn run(c: &mut Calc, now: u64, ok: u64, err: u64) {
    health::step(
        c,
        TickInput {
            now,
            ..Default::default()
        },
        ok,
        err,
        ok * 100_000,
        ok,
        0.0,
    );
}

#[test]
fn key_states_move_with_errors_and_recover() {
    let mut c = Calc::default();
    run(&mut c, 0, 10, 0);
    assert_eq!(c.state, State::Healthy);
    assert_eq!(c.score.score, 100);
    // Some errors: degraded, less weight.
    run(&mut c, 2_000, 8, 2);
    assert_eq!(c.state, State::Degraded);
    assert!(health::weight_of(&c) < 1000);
    // Keeps failing: failed, no weight.
    for i in 0..4 {
        run(&mut c, 4_000 + i * 2_000, 1, 4);
    }
    assert_eq!(c.state, State::Failed);
    assert_eq!(health::weight_of(&c), 0);
    // Not held: back to recovering after the cooldown, with a reduced share.
    let failed_at = c.failed_at;
    run(&mut c, failed_at + 10_000, 0, 0);
    assert_eq!(c.state, State::Failed);
    run(&mut c, failed_at + health::FAILED_COOLDOWN_MS, 0, 0);
    assert_eq!(c.state, State::Recovering);
    let w = health::weight_of(&c);
    assert!((health::MIN_WEIGHT..300).contains(&w), "{w}");
    // Serves cleanly: earns its share back.
    for i in 0..6 {
        run(&mut c, failed_at + 40_000 + i * 2_000, 4, 0);
    }
    assert_eq!(c.state, State::Healthy);
    // A sharp burst goes straight to failed; a failure while recovering too.
    let mut c = Calc::default();
    run(&mut c, 0, 0, 5);
    assert_eq!(c.state, State::Failed);
    c.state = State::Recovering;
    run(&mut c, 1, 1, 1);
    assert_eq!(c.state, State::Failed);
    // Slow against its own baseline: degraded.
    let mut c = Calc::default();
    for i in 0..5 {
        run(&mut c, i, 10, 0);
    }
    health::step(
        &mut c,
        TickInput {
            now: 10,
            ..Default::default()
        },
        10,
        0,
        10 * 2_000_000,
        10,
        0.0,
    );
    health::step(
        &mut c,
        TickInput {
            now: 12,
            ..Default::default()
        },
        10,
        0,
        10 * 2_000_000,
        10,
        0.0,
    );
    assert_eq!(c.state, State::Degraded);
    assert!(c.score.latency_penalty > 0);
}

#[test]
fn providers_roll_up_from_their_keys() {
    use State::*;
    assert_eq!(health::roll_up(&[Some(Healthy), Some(Recovering)]), Healthy);
    assert_eq!(health::roll_up(&[Some(Healthy), Some(Failed)]), Degraded);
    assert_eq!(health::roll_up(&[Some(Failed), Some(Failed)]), Failed);
    // A key never tried keeps the provider out of failed.
    assert_eq!(health::roll_up(&[Some(Failed), None]), Degraded);
}

#[test]
fn hold_waits_climb_the_ladder_to_the_cap() {
    use FailureClass::*;
    assert_eq!(holds::wait_ms(RateLimit, 0, None, false), (30_000, false));
    assert_eq!(holds::wait_ms(RateLimit, 1, None, false), (60_000, false));
    assert_eq!(holds::wait_ms(RateLimit, 9, None, false), (120_000, false));
    assert_eq!(holds::wait_ms(Credential, 9, None, false), (900_000, false));
    assert_eq!(
        holds::wait_ms(ModelGone, 9, None, false),
        (1_800_000, false)
    );
    // A provider hint is used as given, never under 10 s.
    assert_eq!(holds::wait_ms(Quota, 3, Some(1_000), false), (10_000, true));
    assert_eq!(
        holds::wait_ms(Quota, 3, Some(45_000), false),
        (45_000, true)
    );
    for _ in 0..50 {
        let (w, _) = holds::wait_ms(RateLimit, 0, None, true);
        assert!((27_000..=33_000).contains(&w), "{w}");
    }
    assert!(holds::whole_key(Credential) && holds::whole_key(Quota));
    assert!(!holds::whole_key(ModelAccess) && !holds::whole_key(RateLimit));
}

// ------------------------------------------------------------- selection

#[tokio::test]
async fn refused_key_is_held_checked_and_released() {
    let w = world();
    w.openai.fail("k1", 401, "Incorrect API key provided");
    // A refused key rotates to the next key, and is held.
    for _ in 0..20 {
        let (_, r) = w.send("openai/gpt-4o", &[]).await;
        assert!(r.is_ok());
        if !w.ar.holds_now().is_empty() {
            break;
        }
    }
    let held = w.ar.holds_now();
    assert_eq!(held.len(), 1);
    let h = held[0].clone();
    assert_eq!(
        (h.key_id.as_str(), h.model.as_deref()),
        ("k1", None),
        "a rejected credential holds the whole key"
    );
    assert_eq!(h.reason, FailureClass::Credential);
    w.openai.calls();
    // Held: never tried until the wait is over.
    for _ in 0..10 {
        let (ctx, r) = w.send("openai/gpt-4o", &[]).await;
        assert_eq!(served_by(&r), "openai:k2");
        assert_eq!(
            meta(&ctx, "excluded_keys").as_deref(),
            Some("k1-name:held credential")
        );
    }
    assert!(!w.openai.calls().contains(&"k1".to_string()));
    // Due: one request checks it first; still refused → next rung, the request is served by k2.
    w.ar.advance(Duration::from_secs(31));
    let (ctx, r) = w.send("openai/gpt-4o", &[]).await;
    assert_eq!(served_by(&r), "openai:k2");
    assert_eq!(w.openai.calls(), vec!["k1", "k2"]);
    assert_eq!(meta(&ctx, "key_decision").as_deref(), Some("failover"));
    assert_eq!(h.rung.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(h.wait.load(std::sync::atomic::Ordering::Relaxed), 60_000);
    assert_eq!(
        h.failed_checks.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    // The key is fixed; the next check serves and releases it.
    w.openai.heal("k1");
    w.ar.advance(Duration::from_secs(61));
    let (ctx, r) = w.send("openai/gpt-4o", &[]).await;
    assert_eq!(served_by(&r), "openai:k1");
    assert_eq!(meta(&ctx, "key_decision").as_deref(), Some("probe"));
    assert!(w.ar.holds_now().is_empty());
    assert_eq!(
        w.ar.route("openai", "k1", "gpt-4o").unwrap().state(),
        State::Recovering
    );
}

#[tokio::test]
async fn model_refusal_holds_one_model_and_rate_limit_hint_is_used() {
    let (openai, azure) = (Mock::new("openai"), Mock::new("azure"));
    let reg = registry(
        &openai,
        &azure,
        vec![
            key("k1", &["gpt-4o", "gpt-4o-mini"]),
            key("k2", &["gpt-4o"]),
        ],
    );
    let w = World {
        engine: Engine::new(reg),
        ar: Arc::new(AdaptiveRouting::default()),
        openai,
        azure,
    };
    w.ar.set_jitter(false);
    w.engine.set_router(Some(w.ar.clone()));
    w.openai.fail_hint("k1", 429, "Rate limit reached", 1_500);
    let (_, r) = w
        .send_with("openai/gpt-4o", &[], |c| {
            c.values
                .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k1"}));
        })
        .await;
    assert!(r.is_err());
    let h = w.ar.hold_for("openai", "k1", "gpt-4o").expect("held");
    assert_eq!(h.model.as_deref(), Some("gpt-4o"));
    assert!(h.provider_hint.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(
        h.until.load(std::sync::atomic::Ordering::Relaxed) - h.since,
        10_000,
        "a hint under 10 s is raised to 10 s"
    );
    // The key keeps serving its other models.
    w.openai.heal("k1");
    assert!(w.ar.hold_for("openai", "k1", "gpt-4o-mini").is_none());
    let (_, r) = w.send("openai/gpt-4o-mini", &[]).await;
    assert_eq!(served_by(&r), "openai:k1");
}

#[tokio::test]
async fn every_key_held_sends_anyway_as_a_check() {
    let w = world();
    for k in ["k1", "k2"] {
        w.ar.hold(
            "openai",
            k,
            k,
            "gpt-4o",
            FailureClass::RateLimit,
            "slow down",
            None,
        );
    }
    let (ctx, r) = w.send("openai/gpt-4o", &[]).await;
    assert!(
        r.is_ok(),
        "sent anyway rather than refused inside the gateway"
    );
    assert_eq!(meta(&ctx, "key_decision").as_deref(), Some("recheck"));
    // Its answer counts as a check: the key that served is released.
    assert_eq!(w.ar.holds_now().len(), 1);
}

#[tokio::test]
async fn pinned_keys_are_used_as_given() {
    let w = world();
    w.ar.hold(
        "openai",
        "k2",
        "k2",
        "gpt-4o",
        FailureClass::Credential,
        "bad",
        None,
    );
    let (ctx, r) = w
        .send_with("openai/gpt-4o", &[], |c| {
            c.values
                .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k1"}));
        })
        .await;
    assert_eq!(served_by(&r), "openai:k1");
    assert_eq!(meta(&ctx, "key_decision").as_deref(), Some("rule_pinned"));
    let (ctx, _) = w
        .send_with("openai/gpt-4o", &[], |c| {
            c.headers.insert("x-ogr-api-key-id".into(), "k1".into());
            c.allowed_key_ids = Some(vec!["k1".into()]);
        })
        .await;
    assert_eq!(meta(&ctx, "key_decision").as_deref(), Some("caller_pinned"));
    // A held key pinned by a rule is still sent; its answer is a check.
    let (ctx, r) = w
        .send_with("openai/gpt-4o", &[], |c| {
            c.values
                .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k2"}));
        })
        .await;
    assert!(r.is_ok());
    assert_eq!(meta(&ctx, "key_decision").as_deref(), Some("recheck"));
    assert!(w.ar.holds_now().is_empty());
}

/// Fail every openai key for gpt-4o until the provider rolls up as failed.
async fn fail_openai(w: &World) {
    w.openai.fail("k1", 500, "boom");
    w.openai.fail("k2", 500, "boom");
    for _ in 0..3 {
        for _ in 0..5 {
            let _ = w
                .send_with("openai/gpt-4o", &[], |c| {
                    c.values
                        .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k1"}));
                })
                .await;
            let _ = w
                .send_with("openai/gpt-4o", &[], |c| {
                    c.values
                        .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k2"}));
                })
                .await;
        }
        w.tick();
    }
    assert_eq!(w.ar.direction_state("openai", "gpt-4o"), State::Failed);
    w.openai.calls();
}

#[tokio::test]
async fn bare_models_go_to_the_healthiest_provider() {
    let w = world();
    // Both serve gpt-4o: every request is served, either may be first.
    let (ctx, r) = w.send("gpt-4o", &[]).await;
    assert!(r.is_ok());
    assert_eq!(meta(&ctx, "decision").as_deref(), Some("selected"));
    fail_openai(&w).await;
    for _ in 0..10 {
        let (ctx, r) = w.send("gpt-4o", &[]).await;
        assert_eq!(served_by(&r), "azure:a1");
        assert_eq!(
            meta(&ctx, "excluded_providers").as_deref(),
            Some("openai:failed")
        );
    }
    assert!(w.openai.calls().is_empty(), "a failed provider is left out");
    // With provider selection off, requests keep the default pick (the first
    // provider listing the model) and no fallbacks are added.
    w.azure.fail("a1", 500, "down");
    w.settings(|s| s.direction_selection_enabled = false);
    let (ctx, r) = w.send("gpt-4o", &[]).await;
    assert_eq!(meta(&ctx, "decision").as_deref(), Some("disabled"));
    assert!(r.is_err());
    assert!(w.openai.calls().is_empty());
}

#[tokio::test]
async fn named_failing_provider_is_kept_or_redirected() {
    let w = world();
    fail_openai(&w).await;
    // Redirecting is off by default: kept on it.
    let (ctx, r) = w.send("openai/gpt-4o", &[]).await;
    assert!(r.is_err());
    assert_eq!(
        meta(&ctx, "decision").as_deref(),
        Some("pinned_kept_failed")
    );
    w.openai.calls();
    // Redirect to the best healthy provider; the failing one stays last.
    w.settings(|s| s.reroute_failed_directions = true);
    let (ctx, r) = w.send("openai/gpt-4o", &[]).await;
    assert_eq!(served_by(&r), "azure:a1");
    assert_eq!(meta(&ctx, "decision").as_deref(), Some("pinned_rerouted"));
    assert_eq!(meta(&ctx, "reroute_target").as_deref(), Some("pool"));
    assert_eq!(meta(&ctx, "requested_provider").as_deref(), Some("openai"));
    assert_eq!(meta(&ctx, "fallback_added").as_deref(), Some("true"));
    assert!(w.openai.calls().is_empty());
    // Redirect to the request's own fallbacks.
    w.settings(|s| s.reroute_target = RerouteTarget::Fallbacks);
    let (ctx, r) = w.send("openai/gpt-4o", &["azure/gpt-4o"]).await;
    assert_eq!(served_by(&r), "azure:a1");
    assert_eq!(meta(&ctx, "reroute_target").as_deref(), Some("fallbacks"));
    assert_eq!(
        meta(&ctx, "fallback_added"),
        None,
        "its own fallback, not an added one"
    );
    // The redirect was counted as a saved request.
    assert!(
        w.ar.counters
            .saved
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 2
    );
}

#[tokio::test]
async fn add_fallbacks_when_named_and_prune_failing_ones() {
    let w = world();
    w.settings(|s| s.append_fallbacks_to_pinned = true);
    w.azure.fail("a1", 500, "down");
    let (ctx, r) = w
        .send_with("openai/gpt-4o", &[], |c| {
            c.values
                .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k1"}));
        })
        .await;
    assert!(r.is_ok());
    assert_eq!(meta(&ctx, "decision").as_deref(), Some("pinned"));
    // openai fails: the added healthy provider serves.
    w.azure.heal("a1");
    w.openai.fail("k1", 500, "boom");
    let (ctx, r) = w
        .send_with("openai/gpt-4o", &[], |c| {
            c.values
                .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k1"}));
        })
        .await;
    assert_eq!(served_by(&r), "azure:a1");
    assert_eq!(meta(&ctx, "fallback_added").as_deref(), Some("true"));
    // A failing fallback is skipped when pruning is on.
    w.openai.heal("k1");
    fail_openai(&w).await;
    w.openai.heal("k1");
    w.openai.heal("k2");
    w.settings(|s| {
        s.append_fallbacks_to_pinned = false;
        s.reroute_failed_directions = false;
        s.prune_failed_fallbacks = true;
    });
    let (ctx, r) = w.send("gpt-4o", &["openai/gpt-4o"]).await;
    assert_eq!(served_by(&r), "azure:a1");
    assert_eq!(
        meta(&ctx, "excluded_providers").as_deref(),
        Some("openai:failed")
    );
}

#[tokio::test]
async fn governance_still_limits_added_providers() {
    let w = world();
    fail_openai(&w).await;
    w.settings(|s| s.reroute_failed_directions = true);
    let (ctx, r) = w
        .send_with("openai/gpt-4o", &[], |c| {
            c.allowed_providers = Some(vec!["openai".into()])
        })
        .await;
    assert!(r.is_err(), "the virtual key allows no other provider");
    assert_eq!(
        meta(&ctx, "decision").as_deref(),
        Some("pinned_no_alternative")
    );
    assert!(w.azure.calls().is_empty());
}

#[tokio::test]
async fn keyless_providers_report_latency() {
    let w = world();
    let local = Arc::new(Mock {
        name: "local".into(),
        keyless: true,
        ..Default::default()
    });
    let mut reg = registry(
        &w.openai,
        &w.azure,
        vec![key("k1", &["gpt-4o"]), key("k2", &["gpt-4o"])],
    );
    reg.insert("local", local.clone(), ProviderConfig::default());
    w.engine.set_providers(reg);
    use ogr_core::AdaptiveRouter;
    assert_eq!(w.ar.model_latency_ms("local", "qwen"), None);
    let (_, r) = w.send("local/qwen", &[]).await;
    assert_eq!(served_by(&r), "local:");
    let ms = w.ar.model_latency_ms("local", "qwen");
    assert!(ms.is_some_and(|ms| ms > 0.0), "{ms:?}");
    assert_eq!(w.ar.model_latency_ms("local", "other"), None);
    assert_eq!(
        w.engine.model_latency_ms("local", "qwen"),
        ms,
        "what multi_factor reads"
    );
}

// ------------------------------------------- pins from routing and escalation

/// The world with governance installed as the engine's plugin; `doc` is a
/// `routing_rule` or `model_router` that pins `azure/gpt-4o`.
async fn governed(kind: &str, doc: Value) -> World {
    let w = world();
    let pool = ogr_framework::db::open_memory().await.unwrap();
    let store = ogr_framework::configstore::ConfigStore::new(pool)
        .await
        .unwrap();
    for p in ["openai", "azure"] {
        store.upsert_provider(p, &Map::new()).await.unwrap();
    }
    store.doc_put(kind, "pin", "pin", &doc).await.unwrap();
    let gov = ogr_governance::Governance::new(store).await.unwrap();
    w.engine.add_plugin(gov);
    w
}

/// Both providers serve `gpt-4o` and are healthy: a request routing pinned to
/// azure stays on azure (key choice only), it is not re-ranked across both.
async fn assert_pinned_to_azure(w: &World, name: &str) {
    for _ in 0..8 {
        let mut ctx = Context::new(RequestType::ChatCompletion);
        let r = w.engine.chat(&mut ctx, req("gpt-4o", &[])).await;
        assert_eq!(served_by(&r), "azure:a1", "{name}");
        assert_eq!(meta(&ctx, "decision").as_deref(), Some("pinned"), "{name}");
        assert_eq!(
            meta(&ctx, "requested_provider").as_deref(),
            Some("azure"),
            "{name}"
        );
    }
    assert!(
        w.openai.calls().is_empty(),
        "{name}: never re-ranked to openai"
    );
}

#[tokio::test]
async fn a_routing_rule_pin_is_kept() {
    let w = governed(
        "routing_rule",
        json!({"id": "pin", "name": "pin", "cel_expression": "true",
               "targets": [{"provider": "azure", "model": "gpt-4o", "weight": 1}],
               "scope": "global", "priority": 0}),
    )
    .await;
    assert_pinned_to_azure(&w, "routing rule").await;
}

#[tokio::test]
async fn a_model_router_pin_is_kept() {
    let w = governed(
        "model_router",
        json!({"id": "pin", "name": "pin", "classifier": "multi_factor",
               "multi_factor": {"weights": {"quality": 1}},
               "targets": [{"provider": "azure", "model": "gpt-4o", "quality": 0.9}],
               "routing": {"enabled": true}}),
    )
    .await;
    assert_pinned_to_azure(&w, "model router").await;
}

#[tokio::test]
async fn an_escalation_step_pin_is_kept_and_catalog_defaults_stay_open() {
    let w = world();
    // An escalation candidate is dispatched on a copy of the request's
    // context, which still carries the caller's bare model.
    for _ in 0..8 {
        let (ctx, r) = w
            .send_with("azure/gpt-4o", &[], |c| {
                c.values.insert("requested_model".into(), json!("gpt-4o"));
            })
            .await;
        assert_eq!(served_by(&r), "azure:a1");
        assert_eq!(meta(&ctx, "decision").as_deref(), Some("pinned"));
    }
    assert!(w.openai.calls().is_empty());
    // The model catalog resolver's pick is not a pin.
    let (ctx, _) = w
        .send_with("azure/gpt-4o", &[], |c| {
            c.values.insert(
                ogr_governance::affinity::CATALOG_RESOLVED_KEY.into(),
                json!("azure/gpt-4o"),
            );
        })
        .await;
    assert_eq!(meta(&ctx, "decision").as_deref(), Some("selected"));
}

// --------------------------------------------------------------- incidents

#[tokio::test]
async fn incidents_open_need_attention_and_resolve() {
    let w = world();
    w.openai.fail("k1", 401, "Incorrect API key provided");
    let _ = w
        .send_with("openai/gpt-4o", &[], |c| {
            c.values
                .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k1"}));
        })
        .await;
    w.tick();
    let inc = {
        let h = w.ar.history.lock().unwrap();
        assert_eq!(h.incidents.len(), 1);
        h.incidents[0].clone()
    };
    assert_eq!(inc.scope, "key");
    assert_eq!(inc.status, "needs_attention");
    assert_eq!(inc.reason, "credential");
    assert!(inc.actions.held_key);
    assert!(
        inc.events.iter().any(|e| e.kind == "held"),
        "{:?}",
        inc.events
    );

    // Released by an operator: recovering, then resolved once it serves.
    w.openai.heal("k1");
    assert_eq!(
        w.ar.release(Some("openai"), Some("k1"), None, "operator", true),
        1
    );
    w.tick();
    {
        let h = w.ar.history.lock().unwrap();
        assert_eq!(h.incidents[0].status, "recovering");
        assert!(h.incidents[0].events.iter().any(|e| e.kind == "released"));
    }
    for _ in 0..8 {
        for _ in 0..3 {
            let _ = w
                .send_with("openai/gpt-4o", &[], |c| {
                    c.values
                        .insert("pinned_keys".into(), json!({"openai/gpt-4o": "k1"}));
                })
                .await;
        }
        w.tick();
    }
    let h = w.ar.history.lock().unwrap();
    let i = &h.incidents[0];
    assert_eq!(i.status, "resolved", "{:?}", i.events);
    assert!(i.ended_at.is_some());
    let detail = h.incident(&w.ar, &i.id).unwrap();
    assert_eq!(detail["nodes"][0]["state"], "healthy");
    assert!(detail["what_would_help"][0]["link"].is_string());
    let list = h.incidents_view(
        &w.ar,
        &super::history::ViewQuery {
            from: 0,
            to: w.ar.now(),
            ..Default::default()
        },
    );
    assert_eq!(list["total"], 1);
    assert_eq!(list["facets"]["status"]["resolved"], 1);
}

#[tokio::test]
async fn provider_outage_incident_counts_kept_requests() {
    let w = world();
    fail_openai(&w).await;
    for _ in 0..3 {
        let _ = w.send("openai/gpt-4o", &[]).await;
    }
    w.tick();
    let h = w.ar.history.lock().unwrap();
    let inc = h
        .incidents
        .iter()
        .find(|i| i.scope == "provider_model")
        .expect("provider incident");
    assert!(inc.figures.kept_on_failing >= 3, "{:?}", inc.figures);
    assert_eq!(inc.status, "needs_attention");
    assert_eq!(inc.attention.as_ref().unwrap().code, "kept");
}

#[tokio::test]
async fn editing_a_key_releases_its_holds_and_deleting_forgets_it() {
    let w = world();
    w.tick(); // first look at the keys
    w.ar.hold(
        "openai",
        "k1",
        "k1",
        "gpt-4o",
        FailureClass::Quota,
        "no credit",
        None,
    );
    w.ar.route_or_insert("openai", "k1", "gpt-4o");
    let mut keys = vec![key("k1", &["gpt-4o"]), key("k2", &["gpt-4o"])];
    keys[0].value = "rotated".into();
    w.engine.set_providers(registry(&w.openai, &w.azure, keys));
    w.tick();
    assert!(w.ar.holds_now().is_empty());
    {
        let h = w.ar.history.lock().unwrap();
        assert!(h.changes.iter().any(|c| c.kind == "key_edited"));
    }
    w.ar.hold(
        "openai",
        "k2",
        "k2",
        "gpt-4o",
        FailureClass::Quota,
        "no credit",
        None,
    );
    w.engine
        .set_providers(registry(&w.openai, &w.azure, vec![key("k1", &["gpt-4o"])]));
    w.tick();
    assert!(w.ar.holds_now().is_empty());
    assert!(w.ar.route("openai", "k2", "gpt-4o").is_none());
}

#[tokio::test]
async fn release_scopes_and_ladder_resume() {
    let w = world();
    w.ar.hold(
        "openai",
        "k1",
        "k1",
        "gpt-4o",
        FailureClass::RateLimit,
        "x",
        None,
    );
    w.ar.hold(
        "openai",
        "k1",
        "k1",
        "gpt-4o-mini",
        FailureClass::RateLimit,
        "x",
        None,
    );
    w.ar.hold(
        "openai",
        "k2",
        "k2",
        "gpt-4o",
        FailureClass::Credential,
        "x",
        None,
    );
    // A whole-key hold is not released by naming a model.
    assert_eq!(
        w.ar.release(Some("openai"), Some("k2"), Some("gpt-4o"), "op", true),
        0
    );
    assert_eq!(
        w.ar.release(Some("openai"), Some("k1"), Some("gpt-4o"), "op", true),
        1
    );
    assert_eq!(w.ar.holds_now().len(), 2);
    assert_eq!(w.ar.release(None, None, None, "op", true), 2);
    // Held again soon after a check released it: same rung; after an operator release: bottom.
    let h = w.ar.hold(
        "openai",
        "k1",
        "k1",
        "gpt-4o",
        FailureClass::RateLimit,
        "x",
        None,
    );
    h.rung.store(2, std::sync::atomic::Ordering::Relaxed);
    w.ar.release(Some("openai"), Some("k1"), None, "the check served", false);
    let h = w.ar.hold(
        "openai",
        "k1",
        "k1",
        "gpt-4o",
        FailureClass::RateLimit,
        "x",
        None,
    );
    assert_eq!(h.rung.load(std::sync::atomic::Ordering::Relaxed), 2);
    w.ar.release(Some("openai"), Some("k1"), None, "op", true);
    let h = w.ar.hold(
        "openai",
        "k1",
        "k1",
        "gpt-4o",
        FailureClass::RateLimit,
        "x",
        None,
    );
    assert_eq!(h.rung.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[derive(Default)]
struct Recorder(Mutex<Vec<super::HoldEvent>>);
impl super::ClusterSync for Recorder {
    fn publish(&self, e: &super::HoldEvent) {
        self.0.lock().unwrap().push(e.clone());
    }
}

#[tokio::test]
async fn holds_are_published_for_the_cluster_and_applied_from_peers() {
    let a = world();
    let rec = Arc::new(Recorder::default());
    a.ar.set_cluster_sync(Some(rec.clone()));
    a.ar.hold(
        "openai",
        "k1",
        "k1",
        "gpt-4o",
        FailureClass::Credential,
        "bad",
        None,
    );
    a.ar.release(Some("openai"), Some("k1"), None, "op", true);
    let events = rec.0.lock().unwrap().clone();
    assert_eq!(events.len(), 2);
    // Another node applies them.
    let b = world();
    b.ar.apply_remote(events[0].clone());
    let held = b.ar.holds_now();
    assert_eq!(held.len(), 1);
    assert!(held[0].from_peer);
    let (_, r) = b.send("openai/gpt-4o", &[]).await;
    assert_eq!(
        served_by(&r),
        "openai:k2",
        "held before it sends k1 a request of its own"
    );
    b.ar.apply_remote(events[1].clone());
    assert!(b.ar.holds_now().is_empty());
    // A joining node takes the records.
    a.ar.hold(
        "openai",
        "k2",
        "k2",
        "gpt-4o",
        FailureClass::Quota,
        "x",
        None,
    );
    let recs = a.ar.hold_records();
    assert_eq!(recs.len(), 1);
    assert_eq!(
        serde_json::to_value(&recs[0]).unwrap()["reason"],
        json!("quota")
    );
}

#[tokio::test]
async fn snapshot_restores_holds_and_incidents() {
    let a = world();
    a.ar.hold(
        "openai",
        "k1",
        "k1",
        "gpt-4o",
        FailureClass::Credential,
        "bad",
        None,
    );
    a.tick();
    let snap = a.ar.snapshot();
    let b = world();
    b.ar.restore(&snap);
    assert_eq!(b.ar.holds_now().len(), 1);
    assert_eq!(b.ar.history.lock().unwrap().incidents.len(), 1);
    assert_eq!(snap["holds"][0]["key_id"], Value::from("k1"));
}

#[tokio::test]
async fn dashboard_samples_every_minute() {
    let w = world();
    let _ = w.send("openai/gpt-4o", &[]).await;
    w.ar.hold(
        "openai",
        "k2",
        "k2",
        "gpt-4o",
        FailureClass::RateLimit,
        "x",
        None,
    );
    w.tick();
    w.ar.advance(Duration::from_secs(61));
    w.tick();
    let h = w.ar.history.lock().unwrap();
    let now = w.ar.now();
    let d = h.dashboard(
        &w.ar,
        &super::history::ViewQuery {
            from: now - 3_600_000,
            to: now,
            buckets: 60,
            ..Default::default()
        },
    );
    let row = d["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["provider"] == "openai")
        .unwrap();
    assert_eq!(row["held_keys"], 1);
    let k2 = row["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["key_id"] == "k2")
        .unwrap();
    assert!(k2["held"].is_object());
    assert!(
        k2["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["held"] == "rate_limit"),
        "{k2}"
    );
    assert!(d["figures"]["requests_total"].as_u64().unwrap() >= 1);
}
