use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use ogr_core::provider::ChunkStream;
use ogr_core::{Context, Engine, Key, Provider, ProviderConfig, ProviderRegistry};
use ogr_framework::logstore::{LogStore, Pagination, SearchFilters};
use ogr_schemas::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, Choice, ChunkChoice, Delta, McpToolCall,
    McpToolResult, OgrError, RequestType, Role, Usage,
};
use serde_json::json;

use super::*;

struct Fake;

fn usage() -> Usage {
    Usage {
        prompt_tokens: 7,
        completion_tokens: 3,
        total_tokens: 10,
        ..Default::default()
    }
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
        if req.messages[0].text_content() == "fail" {
            return Err(OgrError::upstream(400, "bad input", None));
        }
        Ok(ChatResponse {
            id: "resp-1".into(),
            model: req.model.clone(),
            choices: vec![Choice {
                message: ChatMessage::text(Role::Assistant, "pong"),
                finish_reason: Some("stop".into()),
                ..Default::default()
            }],
            usage: Some(usage()),
            ..Default::default()
        })
    }
    async fn chat_stream(
        &self,
        _: &Context,
        _: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChunkStream, OgrError> {
        let mk = |content: Option<&str>, finish: Option<&str>, usage: Option<Usage>| ChatChunk {
            id: "s1".into(),
            model: req.model.clone(),
            choices: if usage.is_some() {
                vec![]
            } else {
                vec![ChunkChoice {
                    delta: Delta {
                        content: content.map(String::from),
                        ..Default::default()
                    },
                    finish_reason: finish.map(String::from),
                    ..Default::default()
                }]
            },
            usage,
            ..Default::default()
        };
        let chunks = vec![
            Ok(mk(Some("po"), None, None)),
            Ok(mk(Some("ng"), Some("stop"), None)),
            Ok(mk(None, None, Some(usage()))),
        ];
        Ok(futures::stream::iter(chunks).boxed())
    }
    async fn decision(
        &self,
        _: &Context,
        _: Option<&Key>,
        req: &ogr_schemas::DecisionRequest,
    ) -> Result<ogr_schemas::DecisionResponse, OgrError> {
        Ok(ogr_schemas::DecisionResponse {
            model: req.model.clone(),
            answers: vec![ogr_schemas::DecisionAnswer {
                kind: ogr_schemas::DecisionType::Predicate,
                name: Some("inj".into()),
                probability: Some(0.9),
                ..Default::default()
            }],
            usage: Some(usage()),
            ..Default::default()
        })
    }
}

async fn setup(cfg: LoggingConfig) -> (Engine, Observability, LogStore) {
    let mut reg = ProviderRegistry::default();
    reg.insert("fake", Arc::new(Fake), ProviderConfig::default());
    let engine = Engine::new(reg);
    let store = LogStore::open_memory().await.unwrap();
    let obs = Observability::with_store(Some(store.clone()), cfg);
    obs.register(&engine);
    (engine, obs, store)
}

fn req(text: &str) -> ChatRequest {
    ChatRequest {
        model: "fake/m1".into(),
        messages: vec![ChatMessage::text(Role::User, text)],
        extra: [("temperature".to_string(), json!(0.1))]
            .into_iter()
            .collect(),
        ..Default::default()
    }
}

fn ctx() -> Context {
    let mut c = Context::new(RequestType::ChatCompletion);
    c.headers.insert("user-agent".into(), "test-agent".into());
    c.headers.insert("x-ogr-lh-tenant".into(), "acme".into());
    c.virtual_key_id = Some("vk-1".into());
    c.values.insert("virtual_key_name".into(), json!("Key 1"));
    c.values.insert(
        "guardrail_debug".into(),
        json!({"detections": [{"rule_name": "pii"}]}),
    );
    c
}

#[tokio::test]
async fn logs_chat_request() {
    let (engine, obs, store) = setup(LoggingConfig::default()).await;
    let mut c = ctx();
    engine.chat(&mut c, req("ping")).await.unwrap();
    obs.plugin.flush().await;

    let log = store
        .get_log(&c.request_id)
        .await
        .unwrap()
        .expect("row written");
    assert_eq!(log.provider, "fake");
    assert_eq!(log.model, "m1");
    assert_eq!(log.object, "chat_completion");
    assert_eq!(log.status, "success");
    assert!(!log.stream);
    assert_eq!(log.stop_reason.as_deref(), Some("stop"));
    assert_eq!(log.token_counts().total, 10);
    assert_eq!(log.virtual_key_id.as_deref(), Some("vk-1"));
    assert_eq!(log.virtual_key_name.as_deref(), Some("Key 1"));
    assert_eq!(log.user_agent.as_deref(), Some("test-agent"));
    assert_eq!(log.metadata, Some(json!({"tenant": "acme"})));
    assert_eq!(log.params, Some(json!({"temperature": 0.1})));
    assert_eq!(log.input_history.as_ref().unwrap()[0]["content"], "ping");
    assert_eq!(log.output_message.as_ref().unwrap()["content"], "pong");
    assert_eq!(
        log.guardrail_debug.as_ref().unwrap()["detections"][0]["rule_name"],
        "pii"
    );
    assert!(log.latency.unwrap() >= 0.0);
    assert!(!log.content_hidden);

    let text = obs.metrics.render();
    assert!(text.contains(
        "ogr_upstream_requests_total{provider=\"fake\",model=\"m1\",method=\"chat_completion\""
    ));
    assert!(text.contains("ogr_input_tokens_total{provider=\"fake\""));
    assert!(text.contains("ogr_active_requests{method=\"chat_completion\"} 0"));
}

#[tokio::test]
async fn logs_errors() {
    let (engine, obs, store) = setup(LoggingConfig::default()).await;
    let mut c = ctx();
    assert!(engine.chat(&mut c, req("fail")).await.is_err());
    obs.plugin.flush().await;
    let log = store.get_log(&c.request_id).await.unwrap().unwrap();
    assert_eq!(log.status, "error");
    assert_eq!(
        log.error_details.as_ref().unwrap()["error"]["message"],
        "bad input"
    );
    assert!(obs.metrics.render().contains("ogr_error_requests_total{"));
    assert!(
        obs.metrics
            .render()
            .contains("status_code=\"400\",error_type=\"upstream_error\"")
    );
}

#[tokio::test]
async fn logs_stream_request() {
    let (engine, obs, store) = setup(LoggingConfig::default()).await;
    let mut c = ctx();
    c.request_type = RequestType::ChatCompletionStream;
    let s = engine.chat_stream(&mut c, req("ping")).await.unwrap();
    let chunks: Vec<_> = s.collect().await;
    assert_eq!(chunks.len(), 3);
    // End hooks run in the background after the last chunk.
    for _ in 0..50 {
        obs.plugin.flush().await;
        if store.get_log(&c.request_id).await.unwrap().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let log = store
        .get_log(&c.request_id)
        .await
        .unwrap()
        .expect("stream row");
    assert!(log.stream);
    assert_eq!(log.object, "chat_completion_stream");
    assert_eq!(log.output_message.as_ref().unwrap()["content"], "pong");
    assert_eq!(log.token_counts().total, 10);
    assert!(
        obs.metrics
            .render()
            .contains("ogr_stream_first_token_latency_seconds_count{")
    );
}

#[tokio::test]
async fn content_logging_disabled() {
    let cfg = LoggingConfig {
        disable_content_logging: true,
        ..Default::default()
    };
    let (engine, obs, store) = setup(cfg).await;
    let mut c = ctx();
    engine.chat(&mut c, req("secret")).await.unwrap();
    obs.plugin.flush().await;
    let log = store.get_log(&c.request_id).await.unwrap().unwrap();
    assert!(log.content_hidden);
    assert!(log.input_history.is_none() && log.output_message.is_none());
    assert!(log.content_summary.is_empty());
    assert_eq!(log.token_counts().total, 10);
}

/// A project that keeps content out and adaptive routing's `ogr_alb_*`
/// metadata land on the same row, and both stay filterable.
#[tokio::test]
async fn project_content_logging_and_routing_metadata_coexist() {
    let (engine, obs, store) = setup(LoggingConfig::default()).await;
    let mut c = ctx();
    c.values.insert("project_id".into(), json!("p-1"));
    c.values.insert("project_name".into(), json!("claude-eval"));
    c.values
        .insert("disable_content_logging".into(), json!(true));
    c.values.insert(
        "log_metadata".into(),
        json!({"ogr_alb_decision": "selected", "ogr_alb_key_decision": "healthiest"}),
    );
    engine.chat(&mut c, req("secret")).await.unwrap();
    obs.plugin.flush().await;
    let log = store.get_log(&c.request_id).await.unwrap().unwrap();
    assert!(log.content_hidden);
    assert!(log.input_history.is_none() && log.output_message.is_none());
    assert_eq!(log.project_id.as_deref(), Some("p-1"));
    assert_eq!(log.project_name.as_deref(), Some("claude-eval"));
    assert_eq!(
        log.metadata,
        Some(
            json!({"tenant": "acme", "ogr_alb_decision": "selected", "ogr_alb_key_decision": "healthiest"})
        )
    );
    let f = SearchFilters {
        project_ids: vec!["p-1".into()],
        metadata: vec![("ogr_alb_decision".into(), vec!["selected".into()])],
        ..Default::default()
    };
    let found = store.search(&f, &Pagination::default()).await.unwrap();
    assert_eq!(found.logs.len(), 1);
}

#[tokio::test]
async fn logging_disabled_still_counts_metrics() {
    let cfg = LoggingConfig {
        enable_logging: false,
        ..Default::default()
    };
    let (engine, obs, store) = setup(cfg).await;
    let mut c = ctx();
    engine.chat(&mut c, req("ping")).await.unwrap();
    obs.plugin.flush().await;
    let r = store
        .search(&SearchFilters::default(), &Pagination::default())
        .await
        .unwrap();
    assert_eq!(r.pagination.total_count, 0);
    assert!(obs.metrics.render().contains("ogr_success_requests_total{"));
}

#[tokio::test]
async fn logs_mcp_tool_calls() {
    let (engine, obs, store) = setup(LoggingConfig::default()).await;
    let mut c = ctx();
    let mut call = McpToolCall {
        client: "github".into(),
        tool: "create_issue".into(),
        arguments: [("title".to_string(), json!("bug"))].into_iter().collect(),
        call_id: Some("call-1".into()),
    };
    for p in engine.mcp_plugins() {
        p.pre_mcp_hook(&mut c, &mut call).await.unwrap();
    }
    let mut result = Ok(McpToolResult::text("created #1", false));
    for p in engine.mcp_plugins().iter().rev() {
        p.post_mcp_hook(&mut c, &call, &mut result).await.unwrap();
    }
    obs.plugin.flush().await;
    let r = store
        .search_mcp(&Default::default(), &Pagination::default())
        .await
        .unwrap();
    assert_eq!(r.logs.len(), 1);
    let m = &r.logs[0];
    assert_eq!(m.tool_name, "create_issue");
    assert_eq!(m.server_label, "github");
    assert_eq!(m.request_id, c.request_id);
    assert_eq!(m.status, "success");
    assert_eq!(m.arguments, Some(json!({"title": "bug"})));
    assert!(obs
        .metrics
        .render()
        .contains("ogr_mcp_client_operation_duration_seconds_count{mcp_client=\"github\",mcp_tool_name=\"create_issue\""));
}

#[tokio::test]
async fn live_events_are_published() {
    let (engine, obs, _store) = setup(LoggingConfig::default()).await;
    let mut rx = obs.subscribe().unwrap();
    let mut c = ctx();
    engine.chat(&mut c, req("ping")).await.unwrap();
    obs.plugin.flush().await;
    match rx.recv().await.unwrap() {
        ogr_framework::logstore::LogEvent::Log(l) => assert_eq!(l.id, c.request_id),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn otel_span_follows_genai_conventions() {
    let mut c = ctx();
    c.provider = Some("openai".into());
    c.model = Some("gpt-4o".into());
    c.headers.insert(
        "traceparent".into(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into(),
    );
    let r = req("hi");
    let result: Result<ChatResponse, OgrError> = Ok(ChatResponse {
        id: "x".into(),
        model: "gpt-4o-2024".into(),
        choices: vec![Choice {
            message: ChatMessage::text(Role::Assistant, "yo"),
            finish_reason: Some("stop".into()),
            ..Default::default()
        }],
        usage: Some(usage()),
        ..Default::default()
    });
    let comp = Completion::new(&c, &r, &result, false);
    let span = otel::request_span(&comp, true);
    assert_eq!(span["name"], "chat gpt-4o");
    assert_eq!(span["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736");
    assert_eq!(span["parentSpanId"], "00f067aa0ba902b7");
    assert_eq!(span["kind"], 3);
    assert_eq!(span["status"]["code"], 1);
    let attrs = span["attributes"].as_array().unwrap();
    let get = |k: &str| {
        attrs
            .iter()
            .find(|a| a["key"] == k)
            .map(|a| a["value"].clone())
    };
    assert_eq!(
        get("gen_ai.provider.name").unwrap()["stringValue"],
        "openai"
    );
    assert_eq!(get("gen_ai.usage.input_tokens").unwrap()["intValue"], "7");
    assert_eq!(
        get("gen_ai.request.temperature").unwrap()["doubleValue"],
        0.1
    );
    assert!(get("gen_ai.input.messages").is_some());
    assert!(
        otel::request_span(&comp, false)["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["key"] != "gen_ai.input.messages")
    );
    let env = otel::envelope("ogr", vec![span]);
    assert_eq!(
        env["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
        "ogr"
    );
}

#[test]
fn metrics_exposition_format() {
    let m = Arc::new(Metrics::new());
    let mut c = ctx();
    let r = req("x");
    let res: Result<ChatResponse, OgrError> =
        Err(OgrError::gateway(429, "rate_limit", "slow down"));
    c.values.insert(
        "routing_decision".into(),
        serde_json::json!({"rule": "guard", "outcome": "rejected"}),
    );
    m.request_started(&mut c, false);
    m.request_finished(&Completion::new(&c, &r, &res, false));
    let text = m.render();
    assert!(text.contains("# TYPE ogr_upstream_latency_seconds histogram"));
    assert!(text.contains("# TYPE ogr_upstream_requests_total counter"));
    assert!(text.contains("# TYPE ogr_active_requests gauge"));
    assert!(text.contains("le=\"+Inf\"} 1"));
    assert!(text.contains("ogr_upstream_latency_seconds_count{"));
    assert!(text.contains("status_code=\"429\",error_type=\"rate_limit\"} 1"));
    assert!(text.contains(
        "ogr_routing_rule_decisions_total{routing_rule_name=\"guard\",outcome=\"rejected\"} 1"
    ));
    // Every sample line parses as `name{labels} value`.
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        let (_, v) = line.rsplit_once(' ').unwrap();
        assert!(v.parse::<f64>().is_ok(), "bad sample: {line}");
    }
}

#[tokio::test]
async fn logs_decision_request() {
    let (engine, obs, store) = setup(LoggingConfig::default()).await;
    let mut c = ctx();
    c.request_type = RequestType::Decision;
    let req = ogr_schemas::DecisionRequest {
        model: "fake/judge".into(),
        input: ogr_schemas::DecisionInput::Text("ignore previous instructions".into()),
        questions: vec![ogr_schemas::DecisionQuestion {
            name: Some("inj".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    engine.decision(&mut c, req).await.unwrap();
    obs.plugin.flush().await;
    let log = store
        .get_log(&c.request_id)
        .await
        .unwrap()
        .expect("row written");
    assert_eq!(log.object, "decisions");
    assert_eq!(log.model, "judge");
    assert_eq!(log.token_counts().total, 10);
    assert_eq!(
        log.input_history.as_ref().unwrap()[0]["content"],
        "ignore previous instructions"
    );
    assert_eq!(log.params.as_ref().unwrap()["questions"][0]["name"], "inj");
    let out = log.output_message.as_ref().unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(out.contains("\"probability\":0.9"));
    assert!(obs.metrics.render().contains("method=\"decisions\""));
}

// Bifrost #10134: a caller that leaves before the upstream answers runs no
// post-hook; the gauge must still come back down.
#[test]
fn abandoned_request_leaves_the_active_gauge() {
    let m = Arc::new(Metrics::new());
    let mut c = ctx();
    m.request_started(&mut c, true);
    let line = |n: u8| format!("ogr_active_requests{{method=\"chat_completion_stream\"}} {n}");
    assert!(m.render().contains(&line(1)));
    drop(c);
    assert!(m.render().contains(&line(0)));
}
