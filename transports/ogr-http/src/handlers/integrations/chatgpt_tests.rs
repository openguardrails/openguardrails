use std::sync::Mutex;

use super::*;

type Seen = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

fn token(iss: &str) -> String {
    let e = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
    format!(
        "Bearer {}.{}.sig",
        e("{\"alg\":\"RS256\"}"),
        e(&format!("{{\"iss\":\"{iss}\"}}"))
    )
}

/// Events with fields no converter knows: the client must get them unchanged.
const EVENTS: &str = concat!(
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"model\":\"gpt-x\",\"vendor\":1}}\n\n",
    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
    "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"encrypted_content\":\"zzz\"}}\n\n",
    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n",
);

async fn gateway() -> (String, SharedState, Seen) {
    let seen = Seen::default();
    let s2 = seen.clone();
    let up = Router::new().fallback(move |h: HeaderMap, b: Bytes| async move {
        s2.lock()
            .unwrap()
            .push((h, serde_json::from_slice(&b).unwrap_or(Value::Null)));
        ([("content-type", "text/event-stream")], EVENTS)
    });
    let spawn = crate::handlers::async_inference::tests::spawn;
    let base: &'static str = Box::leak(spawn(up).await.into_boxed_str());
    let state = crate::state::test_state(None).await;
    let cfg: ogr_core::ProviderConfig =
        serde_json::from_value(json!({"keys":[{"id":"k","value":"STORED-KEY","models":["*"]}]}))
            .unwrap();
    let mut reg = ogr_core::ProviderRegistry::default();
    reg.insert(
        PROVIDER,
        ogr_providers::create(PROVIDER, &cfg).unwrap(),
        cfg,
    );
    state.engine.set_providers(reg);
    let url = spawn(routes_to(base).with_state(state.clone())).await;
    (
        format!("{url}/chatgpt_passthrough/backend-api/codex"),
        state,
        seen,
    )
}

fn body() -> Value {
    json!({"model":"gpt-x","stream":true,"instructions":"i","vendor_field":7,
        "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"secret"}]}]})
}

#[tokio::test]
async fn caller_token_raw_body_and_raw_events() {
    let (gw, _, seen) = gateway().await;
    let zstd = zstd::encode_all(body().to_string().as_bytes(), 0).unwrap();
    let r = reqwest::Client::new()
        .post(format!("{gw}/responses"))
        .header("authorization", token("https://auth.openai.com"))
        .header("chatgpt-account-id", "acc")
        .header("x-ogr-vk", "sk-ogr-x")
        .header("cookie", "a=b")
        .header("content-encoding", "zstd")
        .body(zstd)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), EVENTS);
    let (h, b) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(
        h["authorization"],
        token("https://auth.openai.com").as_str()
    );
    assert_eq!(h["chatgpt-account-id"], "acc");
    assert!(!h.contains_key("x-ogr-vk") && !h.contains_key("cookie"));
    assert_eq!(b, body());
}

#[tokio::test]
async fn other_tokens_and_routes_are_refused() {
    let (gw, _, seen) = gateway().await;
    let c = reqwest::Client::new();
    for auth in [
        "Bearer sk-ogr-x".to_string(),
        "Bearer sk-proj".into(),
        token("https://idp.corp"),
    ] {
        let r = c
            .post(format!("{gw}/responses"))
            .header("authorization", auth)
            .json(&body())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
    }
    let r = c.post(format!("{gw}/other")).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert!(seen.lock().unwrap().is_empty());
}

struct Redact;

#[async_trait::async_trait]
impl ogr_core::Plugin for Redact {
    fn name(&self) -> &str {
        "redact"
    }
    async fn pre_hook(
        &self,
        _: &mut ogr_core::Context,
        req: &mut ogr_schemas::ChatRequest,
    ) -> anyhow::Result<ogr_core::PreHookOutcome> {
        for m in &mut req.messages {
            m.content = Some(ogr_schemas::MessageContent::Text("[REDACTED]".into()));
        }
        Ok(ogr_core::PreHookOutcome::Continue)
    }
}

/// The opaque body cannot carry a redaction, so nothing is sent.
#[tokio::test]
async fn redaction_fails_closed() {
    let (gw, state, seen) = gateway().await;
    state.engine.add_plugin(Arc::new(Redact));
    let r = reqwest::Client::new()
        .post(format!("{gw}/responses"))
        .header("authorization", token("https://auth.openai.com"))
        .json(&body())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert!(seen.lock().unwrap().is_empty());
}
