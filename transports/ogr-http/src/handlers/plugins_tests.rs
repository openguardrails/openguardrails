//! Router-level tests for `/api/plugins*`, `/api/cache/*` and the plugins they
//! drive (semantic cache, mocker, JSON parser), with an in-process fake provider.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use ogr_core::engine::response_to_stream;
use ogr_core::{Context, Engine, Key, Provider, ProviderConfig, ProviderRegistry};
use ogr_framework::vectorstore::MemoryStore;
use ogr_schemas::{ChatMessage, ChatRequest, ChatResponse, Choice, OgrError, Role};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::{AppState, SharedState};

#[derive(Default)]
struct Fake {
    calls: AtomicUsize,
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
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let last = req
            .messages
            .last()
            .map(|m| m.text_content())
            .unwrap_or_default();
        let text = if last.starts_with("json") {
            r#"{"answer": "forty-two"}"#.to_string()
        } else {
            format!("answer #{n}: {last}")
        };
        Ok(ChatResponse {
            id: format!("r{n}"),
            model: req.model.clone(),
            choices: vec![Choice {
                message: ChatMessage::text(Role::Assistant, text),
                finish_reason: Some("stop".into()),
                ..Default::default()
            }],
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
}

async fn app(vector_store: bool) -> (Router, SharedState, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    let mut reg = ProviderRegistry::default();
    reg.insert("fake", fake.clone(), ProviderConfig::default());
    let engine = Arc::new(Engine::new(reg));
    let db = ogr_framework::db::open_memory().await.unwrap();
    let store = ogr_framework::configstore::ConfigStore::new(db.clone())
        .await
        .unwrap();
    let governance = ogr_governance::Governance::new(store.clone())
        .await
        .unwrap();
    let state: SharedState = Arc::new(AppState {
        app_dir: std::env::temp_dir(),
        config: None,
        guardrails: ogr_guardrails_gateway::GuardrailService::new(db.clone()),
        mcp: Arc::new(ogr_mcp::McpManager::new(engine.clone(), None)),
        relays: ogr_relays::RelayService::new(db.clone()),
        webhooks: ogr_webhooks::WebhookService::new(db.clone()),
        async_jobs: ogr_webhooks::AsyncJobs::new(db.clone()),
        edge: ogr_edge_control::EdgeService::new(db.clone()),
        sandboxes: Default::default(),
        rss: crate::handlers::rss::RssService::new(db.clone()),
        agents: Default::default(),
        adaptive: Default::default(),
        cluster: Default::default(),
        responses: Default::default(),
        catalog: ogr_modelcatalog::ModelCatalog::new(Some(store.clone()), None),
        db,
        plugins: crate::plugins::PluginManager::new(engine.clone(), store.clone()),
        engine: engine.clone(),
        observability: Default::default(),
        store,
        governance,
    });
    // core chain as the bootstrap builds it
    engine.add_plugin(state.governance.clone());
    engine.add_plugin(Arc::new(ogr_mcp::McpToolsPlugin::new(Arc::downgrade(
        &state.mcp,
    ))));
    if vector_store {
        state
            .plugins
            .set_vector_store(Some(Arc::new(MemoryStore::default())));
    }
    state.plugins.bootstrap(None).await.unwrap();
    (crate::server::router(state.clone()), state, fake)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, Value, HeaderMap, String) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let h = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::Null),
        h,
        text,
    )
}

fn chat(text: &str, stream: bool) -> Value {
    json!({"model": "fake/m", "messages": [{"role": "user", "content": text}], "stream": stream})
}

async fn flush(state: &SharedState) {
    if let Some(c) = state.plugins.semantic_cache() {
        c.flush().await;
    }
}

#[tokio::test]
async fn plugins_api_crud_and_errors() {
    let (app, state, _) = app(false).await;
    let (s, v, ..) = call(&app, "GET", "/api/plugins", Value::Null, &[]).await;
    assert_eq!(s, 200);
    let names: Vec<&str> = v["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"governance") && names.contains(&"compat"),
        "{names:?}"
    );
    let (_, v, ..) = call(&app, "GET", "/api/config", Value::Null, &[]).await;
    assert_eq!(v["is_cache_connected"], json!(false));
    let (_, v, ..) = call(&app, "GET", "/api/plugins/builtins", Value::Null, &[]).await;
    assert!(
        v["plugins"]
            .as_array()
            .unwrap()
            .contains(&json!("semantic_cache"))
    );

    // semantic_cache needs a vector store: refused, nothing stored
    let (s, v, ..) = call(
        &app,
        "POST",
        "/api/plugins",
        json!({"name": "semantic_cache", "enabled": true, "path": "", "config": {"dimension": 1}}),
        &[],
    )
    .await;
    assert_eq!(s, 400, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("vector store")
    );
    let (s, ..) = call(&app, "GET", "/api/plugins/semantic_cache", Value::Null, &[]).await;
    assert_eq!(s, 404);

    let (s, ..) = call(
        &app,
        "POST",
        "/api/plugins",
        json!({"name": "my-plugin", "enabled": true, "path": "/x/plugin.so"}),
        &[],
    )
    .await;
    assert_eq!(s, 400);
    let (s, ..) = call(
        &app,
        "PUT",
        "/api/plugins/governance",
        json!({"enabled": false}),
        &[],
    )
    .await;
    assert_eq!(s, 400);
    let (s, ..) = call(
        &app,
        "POST",
        "/api/plugins",
        json!({"name": "mocker", "enabled": false, "config": {"default_behavior": "bogus"}}),
        &[],
    )
    .await;
    assert_eq!(s, 400);
    let (s, ..) = call(
        &app,
        "POST",
        "/api/plugins",
        json!({"name": "mocker", "enabled": false, "placement": "middle"}),
        &[],
    )
    .await;
    assert_eq!(s, 400);

    // bifrost-mocker is accepted as an alias; a path is ignored for compiled-in plugins
    let (s, v, ..) = call(&app, "POST", "/api/plugins", json!({"name": "bifrost-mocker", "enabled": false, "path": "/plugins/mocker.so", "config": {}}), &[]).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["message"], json!("Plugin created successfully"));
    assert_eq!(v["plugin"]["name"], json!("mocker"));
    assert_eq!(v["plugin"]["isCustom"], json!(true));
    assert_eq!(v["plugin"]["status"]["status"], json!("disabled"));
    let (s, ..) = call(
        &app,
        "POST",
        "/api/plugins",
        json!({"name": "mocker", "enabled": false}),
        &[],
    )
    .await;
    assert_eq!(s, 409);
    let (s, ..) = call(&app, "DELETE", "/api/plugins/mocker", Value::Null, &[]).await;
    assert_eq!(s, 200);
    let (s, ..) = call(&app, "DELETE", "/api/plugins/mocker", Value::Null, &[]).await;
    assert_eq!(s, 404);
    assert!(state.plugins.mocker().is_none());
}

#[tokio::test]
async fn semantic_cache_end_to_end() {
    let (app, state, fake) = app(true).await;
    let (_, v, ..) = call(&app, "GET", "/api/config", Value::Null, &[]).await;
    assert_eq!(v["is_cache_connected"], json!(true));
    // the UI's first toggle: create with direct-only config
    let (s, v, ..) = call(&app, "POST", "/api/plugins", json!({"name": "semantic_cache", "enabled": true, "path": "", "config": {"ttl": 300, "threshold": 0.8, "dimension": 1, "provider": "", "embedding_model": ""}}), &[]).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["plugin"]["isCustom"], json!(false));
    assert_eq!(v["plugin"]["status"]["status"], json!("active"));
    let (_, v, ..) = call(&app, "GET", "/api/plugins/loaded", Value::Null, &[]).await;
    assert_eq!(
        v["plugins"],
        json!(["governance", "semantic_cache", "compat", "mcp"])
    );

    let key = [("x-ogr-cache-key", "session-1")];
    let (s, v, h, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("hi", false),
        &key,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(h["x-ogr-cache-hit"], "false");
    assert_eq!(v["extra_fields"]["cache_debug"]["cache_hit"], json!(false));
    let id = h["x-ogr-cache-id"].to_str().unwrap().to_string();
    flush(&state).await;
    let (_, v, h, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("hi", false),
        &key,
    )
    .await;
    assert_eq!(h["x-ogr-cache-hit"], "true");
    assert_eq!(h["x-ogr-cache-hit-type"], "direct");
    assert_eq!(h["x-ogr-cache-id"].to_str().unwrap(), id);
    assert_eq!(
        v["choices"][0]["message"]["content"],
        json!("answer #1: hi")
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    // no key, no cache headers
    let (_, _, h, _) = call(&app, "POST", "/v1/chat/completions", chat("hi", false), &[]).await;
    assert!(h.get("x-ogr-cache-hit").is_none());

    // streaming: miss then replay as SSE
    let (_, _, h, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("stream", true),
        &key,
    )
    .await;
    assert_eq!(h["x-ogr-cache-hit"], "false");
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        flush(&state).await;
        let (_, _, h, _) = call(
            &app,
            "POST",
            "/v1/chat/completions",
            chat("stream", true),
            &[
                ("x-ogr-cache-key", "session-1"),
                ("x-ogr-cache-no-store", "true"),
            ],
        )
        .await;
        if h["x-ogr-cache-hit"] == "true" {
            break;
        }
    }
    let calls = fake.calls.load(Ordering::SeqCst);
    let (_, _, h, text) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("stream", true),
        &key,
    )
    .await;
    assert_eq!(h["x-ogr-cache-hit"], "true");
    assert!(
        text.contains("answer #") && text.trim_end().ends_with("data: [DONE]"),
        "{text}"
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), calls);

    // Anthropic route gets the headers too
    let (s, _, h, _) = call(&app, "POST", "/anthropic/v1/messages", json!({"model": "fake/m", "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]}), &key).await;
    assert_eq!(s, 200);
    assert!(h.get("x-ogr-cache-hit").is_some());

    // clear by key → miss
    let (s, v, ..) = call(
        &app,
        "DELETE",
        "/api/cache/clear-by-key/session-1",
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["message"], json!("Cache cleared successfully"));
    let (_, _, h, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("hi", false),
        &key,
    )
    .await;
    assert_eq!(h["x-ogr-cache-hit"], "false");
    flush(&state).await;
    let (s, ..) = call(
        &app,
        "DELETE",
        &format!("/api/cache/clear/{id}"),
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, 200);
    let (_, _, h, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("hi", false),
        &key,
    )
    .await;
    assert_eq!(h["x-ogr-cache-hit"], "false");

    // update merges config; disabling unloads but keeps the row
    let (s, v, ..) = call(
        &app,
        "PUT",
        "/api/plugins/semantic_cache",
        json!({"enabled": false, "config": {"ttl": "10m"}}),
        &[],
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["plugin"]["config"]["ttl"], json!("10m"));
    assert_eq!(v["plugin"]["config"]["dimension"], json!(1));
    assert_eq!(v["plugin"]["status"]["status"], json!("disabled"));
    let (s, ..) = call(
        &app,
        "DELETE",
        "/api/cache/clear-by-key/x",
        Value::Null,
        &[],
    )
    .await;
    assert_eq!(s, 400);
    let (_, _, h, _) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("hi", false),
        &key,
    )
    .await;
    assert!(h.get("x-ogr-cache-hit").is_none());
    // a bad update is refused and the running config kept
    call(
        &app,
        "PUT",
        "/api/plugins/semantic_cache",
        json!({"enabled": true}),
        &[],
    )
    .await;
    let (s, ..) = call(
        &app,
        "PUT",
        "/api/plugins/semantic_cache",
        json!({"enabled": true, "config": {"provider": "fake", "dimension": 1}}),
        &[],
    )
    .await;
    assert_eq!(s, 400);
    let (_, v, ..) = call(&app, "GET", "/api/plugins/semantic_cache", Value::Null, &[]).await;
    assert_eq!(v["config"]["provider"], json!(""));
    assert_eq!(v["status"]["status"], json!("active"));
}

#[tokio::test]
async fn mocker_and_json_parser() {
    let (app, _state, fake) = app(false).await;
    let (s, v, ..) = call(&app, "POST", "/api/plugins", json!({"name": "mocker", "enabled": true, "config": {"rules": [
        {"name": "hello", "probability": 1, "conditions": {"message_regex": "(?i)hello"},
         "responses": [{"type": "success", "content": {"message_template": "mocked {{model}}"}}]},
        {"name": "boom", "probability": 1, "conditions": {"message_regex": "boom"},
         "responses": [{"type": "error", "error": {"message": "nope", "status_code": 429, "type": "rate_limit"}}]}
    ]}}), &[]).await;
    assert_eq!(s, 201, "{v}");
    let (_, v, ..) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("Hello", false),
        &[],
    )
    .await;
    assert_eq!(v["choices"][0]["message"]["content"], json!("mocked m"));
    let (s, v, ..) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("boom", false),
        &[],
    )
    .await;
    assert_eq!(s, 429, "{v}");
    let (_, v, ..) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("hello", false),
        &[("x-ogr-skip-mocker", "true")],
    )
    .await;
    assert_eq!(
        v["choices"][0]["message"]["content"],
        json!("answer #1: hello")
    );
    let (_, v, ..) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("other", false),
        &[],
    )
    .await;
    assert_eq!(
        v["choices"][0]["message"]["content"],
        json!("answer #2: other")
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2);

    let (s, ..) = call(&app, "POST", "/api/plugins", json!({"name": "streaming-json-parser", "enabled": true, "config": {"usage": "all_requests"}}), &[]).await;
    assert_eq!(s, 201);
    let (_, v, ..) = call(&app, "GET", "/api/plugins/loaded", Value::Null, &[]).await;
    assert_eq!(
        v["plugins"],
        json!([
            "governance",
            "compat",
            "mocker",
            "streaming-json-parser",
            "mcp"
        ])
    );
    let (_, _, _, text) = call(
        &app,
        "POST",
        "/v1/chat/completions",
        chat("json please", true),
        &[],
    )
    .await;
    let contents: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|c| {
            c["choices"][0]["delta"]["content"]
                .as_str()
                .map(String::from)
        })
        .collect();
    assert_eq!(contents, vec![r#"{"answer": "forty-two"}"#], "{text}");
}
