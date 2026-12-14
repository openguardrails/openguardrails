use std::sync::atomic::{AtomicUsize, Ordering};

use futures::StreamExt;
use ogr_core::{Key, Provider, ProviderConfig, ProviderRegistry, engine::response_to_stream};
use ogr_framework::vectorstore::MemoryStore;
use ogr_schemas::{ChatMessage, Choice, EmbeddingResponse, ToolCall, Usage};

use super::*;

const DIM: usize = 16;

/// Fake provider: echoes the last user message, counts calls, embeds as a
/// bag of words (similar wording → similar vectors).
#[derive(Default)]
struct Fake {
    chats: AtomicUsize,
    embeds: AtomicUsize,
}

fn bow(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; DIM];
    for w in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let h = w
            .bytes()
            .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
        v[(h as usize) % DIM] += 1.0;
    }
    v
}

#[async_trait]
impl Provider for Fake {
    fn name(&self) -> &str {
        "fake"
    }
    fn requires_key(&self) -> bool {
        false
    }
    async fn chat(
        &self,
        _: &Context,
        _: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        let n = self.chats.fetch_add(1, Ordering::SeqCst) + 1;
        let last = req
            .messages
            .last()
            .map(|m| m.text_content())
            .unwrap_or_default();
        let mut msg = ChatMessage::text(Role::Assistant, format!("answer #{n} to {last}"));
        if last.contains("tool") {
            msg.tool_calls = Some(vec![ToolCall {
                id: Some("t1".into()),
                kind: Some("function".into()),
                function: ogr_schemas::FunctionCall {
                    name: Some("f".into()),
                    arguments: Some("{}".into()),
                },
                ..Default::default()
            }]);
        }
        Ok(ChatResponse {
            id: format!("r{n}"),
            model: req.model.clone(),
            choices: vec![Choice {
                message: msg,
                finish_reason: Some("stop".into()),
                ..Default::default()
            }],
            usage: Some(Usage {
                prompt_tokens: 3,
                completion_tokens: 4,
                total_tokens: 7,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    async fn chat_stream(
        &self,
        ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ogr_core::provider::ChunkStream, OgrError> {
        Ok(response_to_stream(self.chat(ctx, key, req).await?))
    }
    async fn embedding(
        &self,
        _: &Context,
        _: Option<&Key>,
        req: &EmbeddingRequest,
    ) -> Result<EmbeddingResponse, OgrError> {
        self.embeds.fetch_add(1, Ordering::SeqCst);
        Ok(EmbeddingResponse {
            object: "list".into(),
            data: vec![json!({"embedding": bow(req.input.as_str().unwrap_or_default())})],
            model: req.model.clone(),
            usage: Some(json!({"prompt_tokens": 5, "total_tokens": 5})),
            extra: Map::new(),
        })
    }
}

struct Harness {
    engine: Arc<Engine>,
    fake: Arc<Fake>,
    cache: Arc<SemanticCache>,
}

async fn harness(cfg: Value) -> Harness {
    harness_with(cfg, Arc::new(MemoryStore::default())).await
}

async fn harness_with(cfg: Value, store: Arc<dyn VectorStore>) -> Harness {
    let fake = Arc::new(Fake::default());
    let mut reg = ProviderRegistry::default();
    reg.insert("fake", fake.clone(), ProviderConfig::default());
    let engine = Arc::new(Engine::new(reg));
    let cache = Arc::new(
        SemanticCache::new(
            Config::from_json(&cfg).unwrap(),
            store,
            Some(Arc::new(EngineEmbedder(Arc::downgrade(&engine)))),
        )
        .await
        .unwrap(),
    );
    engine.add_plugin(cache.clone());
    Harness {
        engine,
        fake,
        cache,
    }
}

fn req(text: &str) -> ChatRequest {
    ChatRequest {
        model: "fake/m1".into(),
        messages: vec![ChatMessage::text(Role::User, text)],
        ..Default::default()
    }
}

fn ctx(headers: &[(&str, &str)]) -> Context {
    let mut c = Context::new(RequestType::ChatCompletion);
    for (k, v) in headers {
        c.headers.insert(k.to_string(), v.to_string());
    }
    c
}

impl Harness {
    async fn ask(&self, headers: &[(&str, &str)], r: ChatRequest) -> (ChatResponse, Context) {
        let mut c = ctx(headers);
        let resp = self.engine.chat(&mut c, r).await.unwrap();
        self.cache.flush().await;
        (resp, c)
    }
    fn calls(&self) -> usize {
        self.fake.chats.load(Ordering::SeqCst)
    }
}

const KEY: (&str, &str) = (HEADER_CACHE_KEY, "session-1");

#[tokio::test]
async fn no_cache_key_means_no_caching() {
    let h = harness(json!({"dimension": 1})).await;
    let (_, c) = h.ask(&[], req("hi")).await;
    h.ask(&[], req("hi")).await;
    assert_eq!(h.calls(), 2);
    assert!(!c.values.contains_key(CACHE_DEBUG_KEY));
    assert!(response_headers(&c).is_empty());
}

#[tokio::test]
async fn direct_hit_serves_cached_response() {
    let h = harness(json!({"dimension": 1})).await;
    let (r1, c1) = h.ask(&[KEY], req("Hello there")).await;
    assert_eq!(c1.values[CACHE_DEBUG_KEY]["cache_hit"], json!(false));
    assert_eq!(
        r1.extra["extra_fields"]["cache_debug"]["cache_hit"],
        json!(false)
    );
    let id = c1.values[CACHE_DEBUG_KEY]["cache_id"].clone();
    // normalization: case and surrounding whitespace don't matter
    let (r2, c2) = h.ask(&[KEY], req("  hello THERE ")).await;
    assert_eq!(h.calls(), 1);
    assert_eq!(
        r2.choices[0].message.text_content(),
        r1.choices[0].message.text_content()
    );
    let d = &c2.values[CACHE_DEBUG_KEY];
    assert_eq!(d["cache_hit"], json!(true));
    assert_eq!(d["hit_type"], json!("direct"));
    assert_eq!(d["cache_id"], id);
    assert_eq!(
        r2.extra["extra_fields"]["cache_debug"]["hit_type"],
        json!("direct")
    );
    assert_eq!(c2.provider.as_deref(), Some("fake"));
    let hdrs = response_headers(&c2);
    assert!(hdrs.contains(&("x-ogr-cache-hit", "true".into())));
    assert!(hdrs.contains(&("x-ogr-cache-hit-type", "direct".into())));
    // other params, other key, other model → miss
    let mut r = req("hello there");
    r.extra.insert("temperature".into(), json!(0.5));
    h.ask(&[KEY], r).await;
    h.ask(&[(HEADER_CACHE_KEY, "other")], req("hello there"))
        .await;
    let mut r = req("hello there");
    r.model = "fake/m2".into();
    h.ask(&[KEY], r).await;
    assert_eq!(h.calls(), 4);
}

#[tokio::test]
async fn default_cache_key_and_no_store() {
    let h = harness(json!({"dimension": 1, "default_cache_key": "global"})).await;
    h.ask(&[(HEADER_CACHE_NO_STORE, "TRUE")], req("q")).await;
    h.ask(&[], req("q")).await;
    assert_eq!(h.calls(), 2, "no-store must not write");
    let (_, c) = h.ask(&[(HEADER_CACHE_NO_STORE, "true")], req("q")).await;
    assert_eq!(h.calls(), 2, "no-store still reads");
    assert_eq!(c.values[CACHE_DEBUG_KEY]["cache_hit"], json!(true));
}

#[tokio::test]
async fn ttl_expiry() {
    let h = harness(json!({"dimension": 1})).await;
    h.ask(&[KEY, (HEADER_CACHE_TTL, "1s")], req("ttl")).await;
    h.ask(&[KEY], req("ttl")).await;
    assert_eq!(h.calls(), 1);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    h.ask(&[KEY], req("ttl")).await;
    assert_eq!(h.calls(), 2);
}

#[tokio::test]
async fn semantic_hit_on_similar_wording() {
    let h = harness(
        json!({"provider": "fake", "embedding_model": "emb", "dimension": DIM, "threshold": 0.8}),
    )
    .await;
    let (_, c1) = h.ask(&[KEY], req("what is the capital of france")).await;
    assert_eq!(c1.values[CACHE_DEBUG_KEY]["provider_used"], json!("fake"));
    assert_eq!(c1.values[CACHE_DEBUG_KEY]["input_tokens"], json!(5));
    let (r2, c2) = h.ask(&[KEY], req("what is the capital of france?!")).await;
    assert_eq!(h.calls(), 1, "{:?}", c2.values.get(CACHE_DEBUG_KEY));
    let d = &c2.values[CACHE_DEBUG_KEY];
    // punctuation-only difference: direct misses (different text), semantic hits
    assert_eq!(d["hit_type"], json!("semantic"));
    assert!(d["similarity"].as_f64().unwrap() >= 0.8);
    assert_eq!(d["threshold"], json!(0.8));
    assert!(r2.choices[0].message.text_content().contains("answer #1"));
    // unrelated question misses
    h.ask(&[KEY], req("how do volcanoes erupt")).await;
    assert_eq!(h.calls(), 2);
    // a stricter per-request threshold (capped at 1.0) turns a near-match into a miss
    h.ask(
        &[KEY, (HEADER_CACHE_THRESHOLD, "1")],
        req("what is the capital of germany"),
    )
    .await;
    assert_eq!(h.calls(), 3);
    // a lower per-request threshold cannot loosen matching
    h.ask(
        &[KEY, (HEADER_CACHE_THRESHOLD, "0.01")],
        req("tell me about volcanoes"),
    )
    .await;
    assert_eq!(h.calls(), 4);
}

#[tokio::test]
async fn cache_type_header_narrows_lookup() {
    let h = harness(json!({"provider": "fake", "embedding_model": "emb", "dimension": DIM})).await;
    h.ask(&[KEY], req("alpha beta gamma")).await;
    let embeds = h.fake.embeds.load(Ordering::SeqCst);
    h.ask(
        &[KEY, (HEADER_CACHE_TYPE, "direct")],
        req("alpha beta gamma"),
    )
    .await;
    assert_eq!(
        h.fake.embeds.load(Ordering::SeqCst),
        embeds,
        "direct-only skips embedding"
    );
    assert_eq!(h.calls(), 1);
    let (_, c) = h
        .ask(
            &[KEY, (HEADER_CACHE_TYPE, "semantic")],
            req("gamma beta alpha"),
        )
        .await;
    assert_eq!(c.values[CACHE_DEBUG_KEY]["hit_type"], json!("semantic"));
    assert_eq!(h.calls(), 1);
    // semantic narrowing on a direct-only plugin skips the cache entirely
    let h = harness(json!({"dimension": 1})).await;
    let (_, c) = h
        .ask(&[KEY, (HEADER_CACHE_TYPE, "semantic")], req("x"))
        .await;
    assert!(!c.values.contains_key(CACHE_DEBUG_KEY));
}

#[tokio::test]
async fn identity_scoping() {
    let h = harness(json!({"dimension": 1})).await;
    let mut a = ctx(&[KEY]);
    a.virtual_key_id = Some("vk-a".into());
    h.engine.chat(&mut a, req("shared")).await.unwrap();
    h.cache.flush().await;
    let mut b = ctx(&[KEY]);
    b.virtual_key_id = Some("vk-b".into());
    h.engine.chat(&mut b, req("shared")).await.unwrap();
    h.cache.flush().await;
    assert_eq!(h.calls(), 2, "different virtual keys never share entries");
    let mut a2 = ctx(&[KEY]);
    a2.virtual_key_id = Some("vk-a".into());
    h.engine.chat(&mut a2, req("shared")).await.unwrap();
    assert_eq!(h.calls(), 2);

    let h = harness(json!({"dimension": 1, "disable_identity_scoping": true})).await;
    let mut a = ctx(&[KEY]);
    a.virtual_key_id = Some("vk-a".into());
    h.engine.chat(&mut a, req("shared")).await.unwrap();
    h.cache.flush().await;
    let mut b = ctx(&[KEY]);
    b.virtual_key_id = Some("vk-b".into());
    h.engine.chat(&mut b, req("shared")).await.unwrap();
    assert_eq!(h.calls(), 1);
}

#[tokio::test]
async fn tool_calls_and_history_threshold() {
    let h = harness(json!({"dimension": 1})).await;
    h.ask(&[KEY], req("use a tool")).await;
    h.ask(&[KEY], req("use a tool")).await;
    assert_eq!(
        h.calls(),
        2,
        "tool-call responses are not cached by default"
    );
    let h = harness(json!({"dimension": 1, "cache_tool_call_responses": true})).await;
    h.ask(&[KEY], req("use a tool")).await;
    h.ask(&[KEY], req("use a tool")).await;
    assert_eq!(h.calls(), 1);

    let h = harness(json!({"dimension": 1, "conversation_history_threshold": 1})).await;
    let mut r = req("a");
    r.messages
        .insert(0, ChatMessage::text(Role::User, "earlier"));
    h.ask(&[KEY], r.clone()).await;
    let (_, c) = h.ask(&[KEY], r).await;
    assert_eq!(h.calls(), 2);
    assert!(!c.values.contains_key(CACHE_DEBUG_KEY));
}

#[tokio::test]
async fn exclude_system_prompt() {
    let h = harness(json!({"dimension": 1, "exclude_system_prompt": true})).await;
    let mut r1 = req("q");
    r1.messages
        .insert(0, ChatMessage::text(Role::System, "be terse"));
    let mut r2 = req("q");
    r2.messages
        .insert(0, ChatMessage::text(Role::System, "be verbose"));
    h.ask(&[KEY], r1).await;
    h.ask(&[KEY], r2).await;
    assert_eq!(h.calls(), 1);
}

#[tokio::test]
async fn streaming_is_cached_and_replayed() {
    let h = harness(json!({"dimension": 1})).await;
    let mut r = req("stream me");
    r.stream = Some(true);
    let mut c = ctx(&[KEY]);
    c.request_type = RequestType::ChatCompletionStream;
    let s = h.engine.chat_stream(&mut c, r.clone()).await.unwrap();
    let first: Vec<_> = s.collect().await;
    // the end hook runs in the background after the last chunk
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        h.cache.flush().await;
        if h.cache
            .store()
            .get_all(&h.cache.config().vector_store_namespace, &[], 10)
            .await
            .unwrap()
            .len()
            == 1
        {
            break;
        }
    }
    // a non-streaming request with the same input does not share the entry
    h.ask(&[KEY], req("stream me")).await;
    assert_eq!(h.calls(), 2);
    let mut c2 = ctx(&[KEY]);
    c2.request_type = RequestType::ChatCompletionStream;
    let s = h.engine.chat_stream(&mut c2, r).await.unwrap();
    let replay: Vec<_> = s.collect().await;
    assert_eq!(h.calls(), 2);
    assert_eq!(c2.values[CACHE_DEBUG_KEY]["cache_hit"], json!(true));
    let text = |chunks: &[Result<ogr_schemas::ChatChunk, OgrError>]| {
        chunks
            .iter()
            .filter_map(|c| c.as_ref().ok())
            .flat_map(|c| c.choices.iter().filter_map(|ch| ch.delta.content.clone()))
            .collect::<String>()
    };
    assert_eq!(text(&replay), text(&first));
    assert!(
        replay
            .iter()
            .any(|c| c.as_ref().is_ok_and(|c| c.usage.is_some()))
    );
}

#[tokio::test]
async fn clear_by_key_and_id() {
    let h = harness(json!({"dimension": 1})).await;
    let (_, c) = h.ask(&[KEY], req("one")).await;
    h.ask(&[KEY], req("two")).await;
    let id = c.values[CACHE_DEBUG_KEY]["cache_id"]
        .as_str()
        .unwrap()
        .to_string();
    h.cache.clear_for_id(&id).await.unwrap();
    h.cache.clear_for_id("does-not-exist").await.unwrap();
    h.ask(&[KEY], req("one")).await;
    assert_eq!(h.calls(), 3);
    assert_eq!(h.cache.clear_for_key("session-1").await.unwrap(), 2);
    h.ask(&[KEY], req("two")).await;
    assert_eq!(h.calls(), 4);
}

#[tokio::test]
async fn dimension_mismatch_is_refused() {
    let store: Arc<dyn VectorStore> = Arc::new(MemoryStore::default());
    let h = harness_with(
        json!({"provider": "fake", "embedding_model": "emb", "dimension": DIM}),
        store.clone(),
    )
    .await;
    h.ask(&[KEY], req("pin the dimension")).await;
    let err = SemanticCache::new(
        Config::from_json(&json!({"provider": "fake", "embedding_model": "emb", "dimension": 8}))
            .unwrap(),
        store,
        None,
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, VectorStoreError::DimensionMismatch { .. }));
}

/// `OGR_TEST_REDIS_ADDR=127.0.0.1:6379` runs the plugin end to end on Redis Stack.
#[tokio::test]
async fn redis_end_to_end() {
    let Ok(addr) = std::env::var("OGR_TEST_REDIS_ADDR") else {
        return;
    };
    let store: Arc<dyn VectorStore> = Arc::new(
        ogr_framework::vectorstore::RedisStore::connect(&json!({ "addr": addr }))
            .await
            .unwrap(),
    );
    let ns = format!("OgrCacheTest{}", uuid::Uuid::new_v4().simple());
    let h = harness_with(
        json!({"provider": "fake", "embedding_model": "emb", "dimension": DIM, "vector_store_namespace": ns}),
        store.clone(),
    )
    .await;
    h.ask(&[KEY], req("redis capital of france")).await;
    let (_, c) = h.ask(&[KEY], req("redis capital of france")).await;
    assert_eq!(c.values[CACHE_DEBUG_KEY]["hit_type"], json!("direct"));
    let (_, c) = h.ask(&[KEY], req("france capital redis of")).await;
    assert_eq!(c.values[CACHE_DEBUG_KEY]["hit_type"], json!("semantic"));
    assert_eq!(h.calls(), 1);
    assert_eq!(h.cache.clear_for_key("session-1").await.unwrap(), 1);
    h.ask(&[KEY], req("redis capital of france")).await;
    assert_eq!(h.calls(), 2);
    store.delete_namespace(&ns).await.unwrap();
}

// ------------------------------------------------ polarity guard and judge

/// A `same_request` judge answering a fixed probability (or an error).
struct FakeJudge {
    answer: Result<f64, String>,
    calls: AtomicUsize,
    model: std::sync::Mutex<String>,
}

#[async_trait]
impl Judge for FakeJudge {
    async fn same_request(
        &self,
        model: &str,
        request: &str,
        candidate: &str,
        _timeout: Duration,
    ) -> Result<f64, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.model.lock().unwrap() = model.to_string();
        assert!(!request.is_empty() && !candidate.is_empty());
        self.answer.clone()
    }
}

fn fake_judge(answer: Result<f64, String>) -> Arc<FakeJudge> {
    Arc::new(FakeJudge {
        answer,
        calls: AtomicUsize::new(0),
        model: std::sync::Mutex::new(String::new()),
    })
}

async fn judged_harness(cfg: Value, judge: Arc<FakeJudge>) -> Harness {
    let fake = Arc::new(Fake::default());
    let mut reg = ProviderRegistry::default();
    reg.insert("fake", fake.clone(), ProviderConfig::default());
    let engine = Arc::new(Engine::new(reg));
    let cache = Arc::new(
        SemanticCache::new(
            Config::from_json(&cfg).unwrap(),
            Arc::new(MemoryStore::default()),
            Some(Arc::new(EngineEmbedder(Arc::downgrade(&engine)))),
        )
        .await
        .unwrap()
        .with_judge(judge, Arc::new(|| "ngila/ngila-judge".to_string())),
    );
    engine.add_plugin(cache.clone());
    Harness {
        engine,
        fake,
        cache,
    }
}

fn semantic_cfg(extra: Value) -> Value {
    let mut c =
        json!({"provider": "fake", "embedding_model": "emb", "dimension": DIM, "threshold": 0.3});
    for (k, v) in extra.as_object().unwrap() {
        c[k] = v.clone();
    }
    c
}

const ASK: &str = "Should I merge this change?";
const ASK_NOT: &str = "Should I not merge this change?";

#[tokio::test]
async fn polarity_guard_refuses_a_negated_near_hit_and_serves_a_paraphrase() {
    let h = harness(semantic_cfg(json!({}))).await;
    h.ask(&[KEY], req(ASK)).await;
    let (_, c) = h.ask(&[KEY], req(ASK_NOT)).await;
    assert_eq!(
        h.calls(),
        2,
        "the negated request is not served the cached answer"
    );
    let d = &c.values[CACHE_DEBUG_KEY];
    assert_eq!(d["cache_hit"], json!(false));
    assert_eq!(d["polarity_rejected"], json!(1), "{d}");

    let h = harness(semantic_cfg(json!({}))).await;
    h.ask(&[KEY], req("How can I reset my password?")).await;
    let (_, c) = h.ask(&[KEY], req("How do I reset my password?")).await;
    assert_eq!(h.calls(), 1);
    let d = &c.values[CACHE_DEBUG_KEY];
    assert_eq!(d["hit_type"], json!("semantic"));
    assert_eq!(d["polarity_rejected"], json!(0));
    // "do" vs "can": another word changed, so the lexicon could not judge it.
    assert_eq!(d["negation_guard"], json!("not_applicable"));
}

#[tokio::test]
async fn polarity_guard_off_serves_the_negated_near_hit() {
    let h = harness(semantic_cfg(json!({"polarity_guard": false}))).await;
    h.ask(&[KEY], req(ASK)).await;
    let (_, c) = h.ask(&[KEY], req(ASK_NOT)).await;
    assert_eq!(h.calls(), 1);
    assert!(c.values[CACHE_DEBUG_KEY].get("polarity_rejected").is_none());
}

/// Drop the stored request of the entry `id`, as entries written before the
/// guard existed lack it.
async fn forget_query(h: &Harness, id: &str, embedded: &str) {
    let ns = h.cache.config().vector_store_namespace.clone();
    let store = h.cache.store().clone();
    let r = store.get(&ns, id).await.unwrap().unwrap();
    let mut props = r.properties.clone();
    assert!(
        props.remove("query").is_some(),
        "the entry stored its request"
    );
    store
        .add(&ns, id, Some(&bow(embedded)), props)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_entry_without_its_request_is_a_miss_under_the_guard() {
    for guard in [true, false] {
        let h = harness(semantic_cfg(json!({"polarity_guard": guard}))).await;
        let (_, c1) = h.ask(&[KEY], req("what is the capital of france")).await;
        let id = c1.values[CACHE_DEBUG_KEY]["cache_id"]
            .as_str()
            .unwrap()
            .to_string();
        forget_query(&h, &id, "user: what is the capital of france").await;
        h.ask(&[KEY], req("what is the capital of france please"))
            .await;
        assert_eq!(h.calls(), if guard { 2 } else { 1 }, "guard={guard}");
    }
}

#[tokio::test]
async fn judge_serves_a_hit_it_confirms() {
    let j = fake_judge(Ok(0.93));
    let h = judged_harness(
        semantic_cfg(json!({"same_request": {"enabled": true}})),
        j.clone(),
    )
    .await;
    h.ask(&[KEY], req("How can I reset my password?")).await;
    assert_eq!(
        j.calls.load(Ordering::SeqCst),
        0,
        "nothing to judge on an empty cache"
    );
    let (r, c) = h.ask(&[KEY], req("How do I reset my password?")).await;
    assert_eq!(h.calls(), 1);
    assert_eq!(j.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *j.model.lock().unwrap(),
        "ngila/ngila-judge",
        "the System-1 model by default"
    );
    let d = &c.values[CACHE_DEBUG_KEY];
    assert_eq!(d["judge"]["score"], json!(0.93));
    assert_eq!(d["judge_score"], json!(0.93));
    assert_eq!(
        r.extra["extra_fields"]["cache_debug"]["judge"]["model"],
        json!("ngila/ngila-judge")
    );
    assert!(
        response_headers(&c)
            .iter()
            .any(|(h, v)| *h == "x-ogr-cache-judge-score" && v == "0.93")
    );
}

#[tokio::test]
async fn judge_refusal_or_error_is_a_miss() {
    for (answer, model) in [
        (Ok(0.4), "ngila/custom"),
        (Err("timed out".to_string()), ""),
    ] {
        let failed = answer.is_err();
        let j = fake_judge(answer);
        let h = judged_harness(
            semantic_cfg(json!({"same_request": {"enabled": true, "model": model}})),
            j.clone(),
        )
        .await;
        h.ask(&[KEY], req("How can I reset my password?")).await;
        let (_, c) = h.ask(&[KEY], req("How do I reset my password?")).await;
        assert_eq!(h.calls(), 2);
        assert_eq!(j.calls.load(Ordering::SeqCst), 1);
        let d = &c.values[CACHE_DEBUG_KEY];
        assert_eq!(d["cache_hit"], json!(false));
        assert_eq!(d.get("judge_error").is_some(), failed, "{d}");
        if !failed {
            assert_eq!(*j.model.lock().unwrap(), "ngila/custom");
            assert_eq!(d["judge"]["score"], json!(0.4));
        }
    }
}

#[tokio::test]
async fn judge_off_asks_nothing() {
    let j = fake_judge(Ok(0.0));
    let h = judged_harness(semantic_cfg(json!({})), j.clone()).await;
    h.ask(&[KEY], req("How can I reset my password?")).await;
    h.ask(&[KEY], req("How do I reset my password?")).await;
    assert_eq!(h.calls(), 1);
    assert_eq!(j.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn polarity_guard_runs_before_the_judge() {
    let j = fake_judge(Ok(0.99));
    let h = judged_harness(
        semantic_cfg(json!({"same_request": {"enabled": true}})),
        j.clone(),
    )
    .await;
    h.ask(&[KEY], req(ASK)).await;
    h.ask(&[KEY], req(ASK_NOT)).await;
    assert_eq!(h.calls(), 2);
    assert_eq!(
        j.calls.load(Ordering::SeqCst),
        0,
        "a refused candidate is not judged"
    );
}
