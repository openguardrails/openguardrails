//! Escalation and the response stage, end to end through governance and the
//! engine with a fake provider.

use super::*;
use ogr_core::plugin::PreHookOutcome;
use ogr_framework::configstore::ConfigStore;
use ogr_schemas::decision::{DecisionAnswer, DecisionRequest, DecisionResponse};
use ogr_schemas::{ChatMessage, Choice, RequestType, Role, Usage};
use std::sync::Mutex;

/// Provider `m`: chat model `cheap` answers "bad answer", `mid` "good
/// answer", `big` "good answer from big", `down` fails. The System-1 model
/// (`judge`) answers every predicate 0.9 when the answer says "good" (0.1
/// otherwise); model `broken` fails.
#[derive(Default)]
struct Fake {
    chats: Mutex<Vec<String>>,
    decisions: Mutex<Vec<DecisionRequest>>,
}

#[async_trait]
impl ogr_core::Provider for Fake {
    fn name(&self) -> &str {
        "m"
    }
    fn requires_key(&self) -> bool {
        false
    }
    fn decision_native(&self, _: &str) -> bool {
        true
    }
    async fn decision(
        &self,
        _: &Context,
        _: Option<&ogr_core::Key>,
        req: &DecisionRequest,
    ) -> Result<DecisionResponse, OgrError> {
        self.decisions.lock().unwrap().push(req.clone());
        if req.model.contains("broken") {
            return Err(OgrError::bad_request("judge down"));
        }
        let state = req.input.to_value();
        let last = state["messages"]
            .as_array()
            .and_then(|m| m.last())
            .and_then(|m| m["text"].as_str())
            .unwrap_or("")
            .to_string();
        let p = if last.contains("good") { 0.9 } else { 0.1 };
        Ok(DecisionResponse {
            model: req.model.clone(),
            answers: req
                .questions
                .iter()
                .map(|q| DecisionAnswer {
                    kind: q.kind,
                    name: q.name.clone(),
                    probability: Some(p),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }
    async fn chat(
        &self,
        _: &Context,
        _: Option<&ogr_core::Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        self.chats.lock().unwrap().push(req.model.clone());
        let text = match req.model.as_str() {
            "cheap" => "bad answer",
            "mid" => "good answer",
            "big" => "good answer from big",
            _ => return Err(OgrError::bad_request("model down")),
        };
        Ok(response(&req.model, text))
    }
    async fn chat_stream(
        &self,
        _: &Context,
        _: Option<&ogr_core::Key>,
        _: &ChatRequest,
    ) -> Result<ogr_core::provider::ChunkStream, OgrError> {
        unreachable!()
    }
}

fn response(model: &str, text: &str) -> ChatResponse {
    ChatResponse {
        model: model.into(),
        choices: vec![Choice {
            index: 0,
            message: ChatMessage::text(Role::Assistant, text),
            finish_reason: Some("stop".into()),
            extra: Map::new(),
        }],
        usage: Some(Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            ..Default::default()
        }),
        ..Default::default()
    }
}

struct Setup {
    store: Arc<ConfigStore>,
    gov: Arc<Governance>,
    looper: Arc<Looper>,
    fake: Arc<Fake>,
    _engine: Arc<Engine>,
}

async fn setup() -> Setup {
    let pool = ogr_framework::db::open_memory().await.unwrap();
    let store = ConfigStore::new(pool).await.unwrap();
    store.upsert_provider("m", &Map::new()).await.unwrap();
    store
        .update_client_config(&json!({"system_one": {"default_model": "m/judge"}}))
        .await
        .unwrap();
    let gov = Governance::new(store.clone()).await.unwrap();
    let fake = Arc::new(Fake::default());
    let mut reg = ogr_core::ProviderRegistry::default();
    reg.insert("m", fake.clone(), ogr_core::ProviderConfig::default());
    let engine = Arc::new(Engine::new(reg));
    gov.set_engine(Arc::downgrade(&engine));
    let looper = Looper::new(gov.clone());
    looper.set_engine(Arc::downgrade(&engine));
    Setup {
        store,
        gov,
        looper,
        fake,
        _engine: engine,
    }
}

async fn put_escalate(s: &Setup, escalate: Value, targets: Value) {
    let router = json!({
        "id": "esc", "name": "esc", "classifier": "escalate", "escalate": escalate,
        "targets": targets, "routing": {"enabled": true},
    });
    s.store
        .doc_put("model_router", "esc", "esc", &router)
        .await
        .unwrap();
    s.gov.reload().await.unwrap();
}

fn three() -> Value {
    json!([
        {"provider": "m", "model": "cheap"},
        {"provider": "m", "model": "mid"},
        {"provider": "m", "model": "big"},
    ])
}

/// The request through governance's pre-hook, its model's answer, then the
/// looper's post-hook: the served result and the context.
async fn ask(s: &Setup, text: &str) -> (Result<ChatResponse, OgrError>, Context, ChatRequest) {
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let mut req = ChatRequest {
        model: "m/default".into(),
        messages: vec![ChatMessage::text(Role::User, text)],
        ..Default::default()
    };
    match s.gov.pre_hook(&mut ctx, &mut req).await.unwrap() {
        PreHookOutcome::Continue => {}
        _ => panic!("pre-hook stopped the request"),
    }
    let (p, m) = req.model.split_once('/').unwrap();
    ctx.provider = Some(p.into());
    ctx.model = Some(m.into());
    let mut sent = req.clone();
    sent.model = m.into();
    let mut result = ogr_core::Provider::chat(&*s.fake, &ctx, None, &sent).await;
    s.looper
        .post_hook(&mut ctx, &req, &mut result)
        .await
        .unwrap();
    (result, ctx, req)
}

fn text(r: &Result<ChatResponse, OgrError>) -> String {
    match r {
        Ok(r) => r.choices[0].message.text_content(),
        Err(e) => format!("error: {}", e.error.message),
    }
}

#[tokio::test]
async fn idle_without_a_plan_or_response_signals() {
    let s = setup().await;
    let (r, ctx, req) = ask(&s, "hi").await;
    assert_eq!(req.model, "m/default");
    assert!(r.is_err(), "model default is down in the fake");
    assert!(!s.looper.active(&ctx));
    assert!(s.fake.decisions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn escalates_until_the_check_passes() {
    let s = setup().await;
    put_escalate(&s, json!({}), three()).await;
    let (r, ctx, req) = ask(&s, "question").await;
    assert_eq!(req.model, "m/cheap", "the first candidate answers first");
    assert_eq!(text(&r), "good answer", "mid passes the check");
    assert_eq!(ctx.model.as_deref(), Some("mid"));
    assert_eq!(*s.fake.chats.lock().unwrap(), vec!["cheap", "mid"]);
    let log = &ctx.values["log_metadata"][LOG_KEY];
    assert_eq!(log["check"], json!("answer_check"));
    assert_eq!(log["served"], json!("m/mid"));
    assert_eq!(log["escalated"], json!(true));
    let a = log["attempts"].as_array().unwrap();
    assert_eq!(a.len(), 2);
    assert_eq!(a[0]["accepted"], json!(false));
    assert_eq!(a[0]["threshold"], json!(0.7));
    assert_eq!(a[1]["accepted"], json!(true));
    assert_eq!(a[1]["served"], json!(true));
    // One check per judged answer, on the gateway's System-1 model.
    let d = s.fake.decisions.lock().unwrap();
    assert_eq!(d.len(), 2);
    assert_eq!(d[0].model, "judge");
    assert_eq!(d[0].questions[0].name.as_deref(), Some(CHECK_QUESTION));
    assert_eq!(d[0].input.to_value()["phase"], json!("output"));
}

#[tokio::test]
async fn an_accepted_first_answer_is_kept() {
    let s = setup().await;
    put_escalate(
        &s,
        json!({}),
        json!([{"provider": "m", "model": "mid"}, {"provider": "m", "model": "big"}]),
    )
    .await;
    let (r, ctx, _) = ask(&s, "q").await;
    assert_eq!(text(&r), "good answer");
    assert_eq!(*s.fake.chats.lock().unwrap(), vec!["mid"]);
    assert_eq!(
        ctx.values["log_metadata"][LOG_KEY]["escalated"],
        json!(false)
    );
}

#[tokio::test]
async fn the_last_candidate_is_served_unchecked_and_down_models_are_skipped() {
    let s = setup().await;
    put_escalate(
        &s,
        json!({"accept": {"refusal": false}}),
        json!([
            {"provider": "m", "model": "cheap"},
            {"provider": "m", "model": "down"},
            {"provider": "m", "model": "big"},
        ]),
    )
    .await;
    // The refusal check: the fake says P(refusal)=0.1 for "bad answer".
    let (r, _, _) = ask(&s, "q").await;
    assert_eq!(text(&r), "bad answer", "P(refusal) 0.1 < 0.5 accepts");

    put_escalate(
        &s,
        json!({"accept": {"answer_check": {"gte": 0.95}}}),
        json!([
            {"provider": "m", "model": "cheap"},
            {"provider": "m", "model": "down"},
            {"provider": "m", "model": "big"},
        ]),
    )
    .await;
    s.fake.chats.lock().unwrap().clear();
    let (r, ctx, _) = ask(&s, "q").await;
    assert_eq!(text(&r), "good answer from big");
    assert_eq!(*s.fake.chats.lock().unwrap(), vec!["cheap", "down", "big"]);
    let a = ctx.values["log_metadata"][LOG_KEY]["attempts"].clone();
    assert_eq!(a[1]["route"], json!("m/down"));
    assert!(a[1]["error"].is_string());
    assert_eq!(a[2], json!({"route": "m/big", "served": true}));
}

#[tokio::test]
async fn a_failed_check_follows_on_error() {
    let s = setup().await;
    put_escalate(&s, json!({"model": "m/broken"}), three()).await;
    let (r, _, _) = ask(&s, "q").await;
    assert_eq!(text(&r), "bad answer", "last_attempt serves what it has");
    assert_eq!(*s.fake.chats.lock().unwrap(), vec!["cheap"]);

    put_escalate(
        &s,
        json!({"model": "m/broken", "on_error": "fail"}),
        three(),
    )
    .await;
    let (r, _, _) = ask(&s, "q").await;
    assert!(text(&r).starts_with("error: the answer check failed"));
}

#[tokio::test]
async fn cost_order_without_prices_keeps_the_listed_order() {
    let s = setup().await;
    put_escalate(&s, json!({"order": "cost"}), three()).await;
    let (_, _, req) = ask(&s, "q").await;
    assert_eq!(req.model, "m/cheap", "unpriced candidates keep their order");
}

async fn put_praise(s: &Setup, always_ask: bool) {
    let mut sig = json!({"name": "praise", "stage": "response", "session": "turn",
        "input": {"scan": false, "media": false},
        "question": {"type": "predicate", "instructions": "Is the answer good?"}});
    if always_ask {
        sig["always_ask"] = json!(true);
    }
    s.store
        .doc_put(ogr_governance::signals::KIND, "praise", "praise", &sig)
        .await
        .unwrap();
}

fn names(d: &DecisionRequest) -> Vec<String> {
    d.questions.iter().filter_map(|q| q.name.clone()).collect()
}

#[tokio::test]
async fn response_signals_are_asked_about_the_served_answer_only() {
    let s = setup().await;
    put_praise(&s, true).await;
    put_escalate(&s, json!({}), three()).await;
    let (_, ctx, _) = ask(&s, "q").await;
    // cheap is checked and rejected, mid is checked and accepted: the checks
    // ask nothing else; the signal is asked once, about mid's answer.
    let d = s.fake.decisions.lock().unwrap().clone();
    assert_eq!(d.len(), 3, "nothing asked on the request side");
    assert_eq!(names(&d[0]), vec![CHECK_QUESTION.to_string()]);
    assert_eq!(names(&d[1]), vec![CHECK_QUESTION.to_string()]);
    assert_eq!(names(&d[2]), vec!["signal:praise".to_string()]);
    assert_eq!(ctx.values["signals"]["praise"], json!(true));
    assert_eq!(
        ctx.values["log_metadata"]["ogr_signals"]["praise"]["stage"],
        json!("response")
    );
    // The last candidate is served unchecked: its signals ride on one call.
    s.fake.decisions.lock().unwrap().clear();
    put_escalate(
        &s,
        json!({"accept": {"answer_check": {"gte": 0.95}}}),
        json!([{"provider": "m", "model": "cheap"}, {"provider": "m", "model": "big"}]),
    )
    .await;
    let (r, _, _) = ask(&s, "q").await;
    assert_eq!(text(&r), "good answer from big");
    let d = s.fake.decisions.lock().unwrap();
    assert_eq!(d.len(), 2);
    assert_eq!(names(&d[0]), vec![CHECK_QUESTION.to_string()]);
    assert_eq!(names(&d[1]), vec!["signal:praise".to_string()]);
}

#[tokio::test]
async fn response_signals_nothing_reads_are_not_asked() {
    let s = setup().await;
    put_praise(&s, false).await;
    s.gov.reload().await.unwrap();
    let (_, ctx, _) = ask(&s, "q").await;
    assert!(!s.looper.active(&ctx), "no guardrail reads praise");
    assert!(s.fake.decisions.lock().unwrap().is_empty());
    // With an escalation, only the checks are asked.
    put_escalate(&s, json!({}), three()).await;
    let (_, ctx, _) = ask(&s, "q").await;
    let d = s.fake.decisions.lock().unwrap();
    assert_eq!(d.len(), 2);
    assert!(
        d.iter()
            .all(|d| names(d) == vec![CHECK_QUESTION.to_string()])
    );
    assert!(
        ctx.values
            .get("signals")
            .and_then(|m| m.get("praise"))
            .is_none()
    );
}

#[tokio::test]
async fn presets_create_disabled_routers() {
    let p = ogr_governance::modelrouter::preset("escalate").unwrap();
    assert_eq!(p["classifier"], json!("escalate"));
    assert!(!p.contains_key("routing"), "a new router's routing is off");
    let doc = ogr_governance::modelrouter::config_of(&p).unwrap();
    assert_eq!(
        doc["escalate"],
        json!({"accept": {"answer_check": {"gte": 0.7}}, "order": "listed", "on_error": "last_attempt"})
    );
}
