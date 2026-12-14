//! Integration tests: real stdio / streamable-HTTP / SSE MCP servers, tool
//! execution through the MCP hook chain, the gateway's own MCP server, config
//! persistence, tool injection and agent mode.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::StreamExt;
use ogr_core::{
    Context, Engine, Key, McpPlugin, McpPreOutcome, Plugin, Provider, ProviderConfig,
    ProviderRegistry,
};
use ogr_mcp::{ConnectionState, McpClientConfig, McpManager, McpToolsPlugin};
use ogr_schemas::{
    ChatMessage, ChatRequest, ChatResponse, Choice, FunctionCall, McpToolCall, McpToolResult,
    MessageContent, OgrError, RequestType, Role, ToolCall,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};

use ogr_mcp::testing as upstream;

fn ctx() -> Context {
    Context::new(RequestType::ChatCompletion)
}

fn stdio_config(name: &str) -> McpClientConfig {
    serde_json::from_value(json!({
        "name": name,
        "connection_type": "stdio",
        "stdio_config": {
            "command": env!("CARGO_BIN_EXE_ogr-mcp-test-server"),
            "args": [],
            "envs": ["OGR_MCP_TEST_VAR=from-config"]
        },
        "tools_to_execute": ["*"]
    }))
    .unwrap()
}

// ------------------------------------------------------------ test servers

/// Streamable HTTP server: JSON replies, except `tools/call` which answers as an SSE stream.
async fn http_handler(headers: HeaderMap, body: String) -> Response {
    let msg: Value = serde_json::from_str(&body).unwrap();
    if msg.get("method").and_then(Value::as_str) != Some("initialize") {
        assert_eq!(
            headers.get("mcp-session-id").and_then(|v| v.to_str().ok()),
            Some("sess-1"),
            "session id must be echoed"
        );
    }
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer t0ken") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(reply) = upstream::handle(&msg) else {
        return StatusCode::ACCEPTED.into_response();
    };
    let is_call = msg.get("method").and_then(Value::as_str) == Some("tools/call");
    if is_call {
        let body = format!("event: message\ndata: {reply}\n\n");
        return Response::builder()
            .header("content-type", "text/event-stream")
            .header("mcp-session-id", "sess-1")
            .body(Body::from(body))
            .unwrap();
    }
    Response::builder()
        .header("content-type", "application/json")
        .header("mcp-session-id", "sess-1")
        .body(Body::from(reply.to_string()))
        .unwrap()
}

#[derive(Clone, Default)]
struct SseState {
    tx: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
}

async fn sse_open(State(st): State<SseState>) -> Response {
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    tx.send("event: endpoint\ndata: /messages?session=1\n\n".into())
        .unwrap();
    *st.tx.lock().await = Some(tx);
    let stream = tokio_stream_from(rx).map(Ok::<_, Infallible>);
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn tokio_stream_from(
    mut rx: mpsc::UnboundedReceiver<String>,
) -> impl futures::Stream<Item = String> {
    futures::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

async fn sse_message(State(st): State<SseState>, body: String) -> StatusCode {
    let msg: Value = serde_json::from_str(&body).unwrap();
    if let Some(reply) = upstream::handle(&msg)
        && let Some(tx) = st.tx.lock().await.as_ref()
    {
        let _ = tx.send(format!("event: message\ndata: {reply}\n\n"));
    }
    StatusCode::ACCEPTED
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

// ------------------------------------------------------------ tests

#[tokio::test]
async fn stdio_connect_list_execute() {
    let m = McpManager::new(Arc::new(Engine::default()), None);
    m.add_client(stdio_config("local")).await.unwrap();
    let snap = &m.list_clients()[0];
    assert_eq!(snap.state, ConnectionState::Healthy);
    let names: Vec<_> = snap
        .tools
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["add", "echo", "fail", "getenv"]);
    assert_eq!(
        snap.instructions.as_deref(),
        Some("Test server instructions.")
    );

    let mut c = ctx();
    let r = m
        .execute_tool(
            &mut c,
            McpToolCall {
                client: "local".into(),
                tool: "add".into(),
                arguments: json!({"a": 2, "b": 40}).as_object().unwrap().clone(),
                call_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(r.text_content(), "42");

    // Chat format, env passing, error results.
    let tc = ToolCall {
        id: Some("call_1".into()),
        kind: Some("function".into()),
        function: FunctionCall {
            name: Some("local-getenv".into()),
            arguments: Some(r#"{"name":"OGR_MCP_TEST_VAR"}"#.into()),
        },
        ..Default::default()
    };
    let msg = m.execute_chat_tool(&mut c, &tc).await.unwrap();
    assert_eq!(
        msg,
        json!({"role": "tool", "content": "from-config", "tool_call_id": "call_1"})
    );

    let out = m
        .execute_responses_tool(
            &mut c,
            &json!({"type": "function_call", "call_id": "c2", "name": "local-fail", "arguments": "{}"}),
        )
        .await
        .unwrap();
    assert_eq!(out["type"], "function_call_output");
    assert_eq!(out["status"], "incomplete");
    assert_eq!(out["output"], "tool failed on purpose");

    // Reconnect and refresh keep the client healthy.
    let id = snap.config.id.clone();
    m.reconnect_client(&id).await.unwrap();
    assert_eq!(m.refresh_client_tools(&id).await.unwrap(), 4);
    m.remove_client(&id).await.unwrap();
    assert!(m.list_clients().is_empty());
}

#[tokio::test]
async fn streamable_http_with_headers_and_sse_replies() {
    let base = serve(Router::new().route("/mcp", post(http_handler))).await;
    let m = McpManager::new(Arc::new(Engine::default()), None);
    let cfg: McpClientConfig = serde_json::from_value(json!({
        "name": "remote",
        "connection_type": "http",
        "connection_string": format!("{base}/mcp"),
        "headers": {"Authorization": "Bearer t0ken"},
        "tools_to_execute": ["echo", "add"]
    }))
    .unwrap();
    m.add_client(cfg).await.unwrap();
    let snap = &m.list_clients()[0];
    assert_eq!(snap.config.auth_type, "headers");
    assert_eq!(snap.tools.len(), 4);

    let mut c = ctx();
    let tools: Vec<_> = m
        .chat_tools(&c)
        .into_iter()
        .map(|t| t.function.unwrap().name)
        .collect();
    assert_eq!(tools, ["remote-add", "remote-echo"]);

    let r = m
        .execute_tool(
            &mut c,
            McpToolCall {
                client: "remote".into(),
                tool: "echo".into(),
                arguments: json!({"text": "over sse"}).as_object().unwrap().clone(),
                call_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(r.text_content(), "over sse");

    // Not in tools_to_execute → refused.
    let err = m
        .execute_tool(
            &mut c,
            McpToolCall {
                client: "remote".into(),
                tool: "fail".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), 403);

    // Header narrowing.
    c.headers
        .insert("x-ogr-mcp-include-tools".into(), "remote-echo".into());
    let tools: Vec<_> = m
        .chat_tools(&c)
        .into_iter()
        .map(|t| t.function.unwrap().name)
        .collect();
    assert_eq!(tools, ["remote-echo"]);

    // Wrong credentials fail the create and nothing is registered.
    let bad: McpClientConfig = serde_json::from_value(json!({
        "name": "bad", "connection_type": "http",
        "connection_string": format!("{base}/mcp"), "tools_to_execute": ["*"]
    }))
    .unwrap();
    let e = m.add_client(bad).await.unwrap_err();
    assert_eq!(e.status, 500);
    assert_eq!(m.list_clients().len(), 1);
}

#[tokio::test]
async fn legacy_sse_transport() {
    let st = SseState::default();
    let base = serve(
        Router::new()
            .route("/sse", get(sse_open))
            .route("/messages", post(sse_message))
            .with_state(st),
    )
    .await;
    let m = McpManager::new(Arc::new(Engine::default()), None);
    let cfg: McpClientConfig = serde_json::from_value(json!({
        "name": "legacy", "connection_type": "sse",
        "connection_string": format!("{base}/sse"), "tools_to_execute": ["*"]
    }))
    .unwrap();
    m.add_client(cfg).await.unwrap();
    assert_eq!(m.list_clients()[0].tools.len(), 4);
    let mut c = ctx();
    let r = m
        .execute_tool(
            &mut c,
            McpToolCall {
                client: "legacy".into(),
                tool: "echo".into(),
                arguments: json!({"text": "hi"}).as_object().unwrap().clone(),
                call_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(r.text_content(), "hi");
}

struct Guard {
    post_calls: AtomicUsize,
}

#[async_trait]
impl McpPlugin for Guard {
    fn name(&self) -> &str {
        "guard"
    }

    async fn pre_mcp_hook(
        &self,
        _ctx: &mut Context,
        call: &mut McpToolCall,
    ) -> anyhow::Result<McpPreOutcome> {
        Ok(match call.arguments.get("text").and_then(Value::as_str) {
            Some("block") => {
                McpPreOutcome::ShortCircuit(McpToolResult::text("blocked by guard", true))
            }
            Some("deny") => {
                McpPreOutcome::Deny(OgrError::gateway(403, "guardrail", "denied by guard"))
            }
            Some("permission") => McpPreOutcome::Deny(
                OgrError::gateway(446, "guardrail_violation", "permission blocked")
                    .with_code("guardrail_violation"),
            ),
            Some("rewrite") => {
                call.arguments.insert("text".into(), json!("rewritten"));
                McpPreOutcome::Continue
            }
            _ => McpPreOutcome::Continue,
        })
    }

    async fn post_mcp_hook(
        &self,
        _ctx: &mut Context,
        _call: &McpToolCall,
        result: &mut Result<McpToolResult, OgrError>,
    ) -> anyhow::Result<()> {
        self.post_calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(r) = result
            && r.text_content() == "secret"
        {
            *r = McpToolResult::text("[redacted]", false);
        }
        Ok(())
    }
}

#[tokio::test]
async fn mcp_hooks_short_circuit_deny_and_post() {
    let engine = Arc::new(Engine::default());
    let guard = Arc::new(Guard {
        post_calls: AtomicUsize::new(0),
    });
    engine.add_mcp_plugin(guard.clone());
    let m = McpManager::new(engine, None);
    m.add_client(stdio_config("local")).await.unwrap();
    let call = |text: &str| McpToolCall {
        client: "local".into(),
        tool: "echo".into(),
        arguments: json!({"text": text}).as_object().unwrap().clone(),
        call_id: None,
    };
    let mut c = ctx();
    let r = m.execute_tool(&mut c, call("block")).await.unwrap();
    assert!(r.is_error);
    assert_eq!(r.text_content(), "blocked by guard");
    let e = m.execute_tool(&mut c, call("deny")).await.unwrap_err();
    assert_eq!(e.status(), 403);
    assert_eq!(e.error.message, "denied by guard");
    let r = m.execute_tool(&mut c, call("rewrite")).await.unwrap();
    assert_eq!(r.text_content(), "rewritten");
    let r = m.execute_tool(&mut c, call("secret")).await.unwrap();
    assert_eq!(r.text_content(), "[redacted]");
    assert_eq!(guard.post_calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn gateway_server_lists_and_calls() {
    let engine = Arc::new(Engine::default());
    engine.add_mcp_plugin(Arc::new(Guard {
        post_calls: AtomicUsize::new(0),
    }));
    let m = McpManager::new(engine, None);
    m.add_client(stdio_config("local")).await.unwrap();
    let mut c = ctx();
    let init = m
        .handle_gateway_message(
            &mut c,
            None,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
        )
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("Test server")
    );
    assert!(
        m.handle_gateway_message(
            &mut c,
            None,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .await
        .is_none()
    );
    let list = m
        .handle_gateway_message(
            &mut c,
            None,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await
        .unwrap();
    let names: Vec<_> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        ["local-add", "local-echo", "local-fail", "local-getenv"]
    );

    let call = m
        .handle_gateway_message(
            &mut c,
            Some("local"),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"local-echo","arguments":{"text":"via gateway"}}}),
        )
        .await
        .unwrap();
    assert_eq!(call["result"]["content"][0]["text"], "via gateway");
    assert_eq!(call["result"]["isError"], false);

    let blocked = m.handle_gateway_message(&mut c,None,json!({
        "jsonrpc":"2.0","id":30,"method":"tools/call","params":{"name":"local-echo","arguments":{"text":"permission"}}
    })).await.unwrap();
    assert_eq!(blocked["id"], 30);
    assert_eq!(blocked["error"]["code"], -32001);
    assert!(
        blocked["error"]["message"]
            .as_str()
            .unwrap()
            .contains("PermissionDenied")
    );
    assert!(blocked.get("result").is_none());

    let denied = m
        .handle_gateway_message(
            &mut c,
            None,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"local-echo","arguments":{"text":"deny"}}}),
        )
        .await
        .unwrap();
    assert_eq!(denied["result"]["isError"], true);
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("denied by guard")
    );

    let unknown = m
        .handle_gateway_message(
            &mut c,
            None,
            json!({"jsonrpc":"2.0","id":5,"method":"nope"}),
        )
        .await
        .unwrap();
    assert_eq!(unknown["error"]["code"], -32601);
}

#[tokio::test]
async fn persistence_seeds_from_config_and_reloads() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let section = json!({
        "client_configs": [serde_json::to_value(stdio_config("seeded")).unwrap()],
        "tool_manager_config": {"tool_execution_timeout": "20s", "max_agent_depth": 3}
    });
    let m = McpManager::new(Arc::new(Engine::default()), Some(pool.clone()));
    m.bootstrap(Some(&section)).await.unwrap();
    assert_eq!(m.settings().tool_execution_timeout, Duration::from_secs(20));
    assert_eq!(m.settings().max_agent_depth, 3);
    let id = m.list_clients()[0].config.id.clone();
    // Connects in the background.
    for _ in 0..100 {
        if m.list_clients()[0].state == ConnectionState::Healthy {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(m.list_clients()[0].state, ConnectionState::Healthy);

    // Update persists; the store (not config.json) is the source on the next boot.
    let msg = m
        .update_client(
            &id,
            &json!({"tools_to_execute": ["echo"], "tool_sync_interval": 5, "disabled": true}),
        )
        .await
        .unwrap();
    assert!(msg.contains("updated"));
    assert_eq!(m.get_client(&id).unwrap().state, ConnectionState::Disabled);

    let m2 = McpManager::new(Arc::new(Engine::default()), Some(pool));
    m2.bootstrap(Some(&json!({"client_configs": []})))
        .await
        .unwrap();
    let c = m2.get_client(&id).unwrap().config;
    assert_eq!(c.tools_to_execute, Some(vec!["echo".to_string()]));
    assert_eq!(c.tool_sync_interval, Some(Duration::from_secs(300)));
    assert!(c.disabled);
    m.shutdown().await;
}

// ------------------------------------------------------------ chat integration

/// Fake provider: asks for `local-add` until it sees a tool result, then answers with it.
struct FakeModel {
    calls: AtomicUsize,
}

#[async_trait]
impl Provider for FakeModel {
    fn name(&self) -> &str {
        "fake"
    }
    fn requires_key(&self) -> bool {
        false
    }
    async fn chat(
        &self,
        _ctx: &Context,
        _key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let has_tool = req
            .tools
            .iter()
            .flatten()
            .any(|t| t.function.as_ref().is_some_and(|f| f.name == "local-add"));
        assert!(has_tool, "MCP tools must be injected");
        let last = req.messages.last().unwrap();
        let message = if last.role == Role::Tool {
            ChatMessage::text(
                Role::Assistant,
                format!("result is {}", last.text_content()),
            )
        } else {
            let call = |id: &str, name: &str, args: &str| ToolCall {
                id: Some(id.into()),
                kind: Some("function".into()),
                function: FunctionCall {
                    name: Some(name.into()),
                    arguments: Some(args.into()),
                },
                ..Default::default()
            };
            let mut calls = vec![call("call_9", "local-add", r#"{"a":1,"b":2}"#)];
            if last.text_content().contains("mixed") {
                calls.push(call("call_10", "local-echo", r#"{"text":"later"}"#));
            }
            ChatMessage {
                role: Role::Assistant,
                tool_calls: Some(calls),
                ..Default::default()
            }
        };
        Ok(ChatResponse {
            choices: vec![Choice {
                message,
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
        let r = self.chat(ctx, key, req).await?;
        Ok(ogr_core::engine::response_to_stream(r))
    }
}

async fn agent_setup(auto: Value) -> (Arc<Engine>, Arc<McpManager>, Arc<FakeModel>) {
    let fake = Arc::new(FakeModel {
        calls: AtomicUsize::new(0),
    });
    let mut reg = ProviderRegistry::default();
    reg.insert("fake", fake.clone(), ProviderConfig::default());
    let engine = Arc::new(Engine::new(reg));
    let m = Arc::new(McpManager::new(engine.clone(), None));
    let mut cfg = stdio_config("local");
    cfg.tools_to_auto_execute = serde_json::from_value(auto).unwrap();
    m.add_client(cfg).await.unwrap();
    let plugin: Arc<dyn Plugin> = Arc::new(McpToolsPlugin::new(Arc::downgrade(&m)));
    engine.add_plugin(plugin);
    (engine, m, fake)
}

fn user_req() -> ChatRequest {
    ChatRequest {
        model: "fake/m".into(),
        messages: vec![ChatMessage {
            role: Role::User,
            content: Some(MessageContent::Text("add 1 and 2".into())),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn tool_injection_without_auto_execute_returns_tool_calls() {
    let (engine, _m, fake) = agent_setup(json!([])).await;
    let resp = engine.chat(&mut ctx(), user_req()).await.unwrap();
    let calls = resp.choices[0].message.tool_calls.as_ref().unwrap();
    assert_eq!(calls[0].function.name.as_deref(), Some("local-add"));
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn agent_mode_auto_executes_and_calls_model_again() {
    let (engine, _m, fake) = agent_setup(json!(["add"])).await;
    let resp = engine.chat(&mut ctx(), user_req()).await.unwrap();
    assert_eq!(resp.choices[0].message.text_content(), "result is 3");
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
}

fn chat_tool_names(m: &McpManager, c: &Context) -> Vec<String> {
    m.chat_tools(c)
        .into_iter()
        .filter_map(|t| t.function.map(|f| f.name))
        .collect()
}

/// Governance stamps a key's grant; the manager enforces it on injection,
/// auto-execution and execution, and folds in attached Virtual MCPs.
#[tokio::test]
async fn virtual_key_grant_and_virtual_mcp_union() {
    let m = McpManager::new(Arc::new(Engine::default()), None);
    m.add_client(stdio_config("local")).await.unwrap();
    let id = m.list_clients()[0].config.id.clone();
    let grant = |configs: Value| {
        let mut c = ctx();
        c.values.insert(
            ogr_mcp::manager::CTX_VK_MCP_ACCESS.into(),
            json!({"virtual_key_id": "vk1", "mcp_configs": configs}),
        );
        c
    };
    // No grant: everything allowed by tools_to_execute.
    assert_eq!(chat_tool_names(&m, &ctx()).len(), 4);
    // Deny by default; configured clients by name or id.
    assert!(chat_tool_names(&m, &grant(json!([]))).is_empty());
    let c = grant(json!([{"mcp_client_name": "local", "tools_to_execute": ["echo"]}]));
    assert_eq!(chat_tool_names(&m, &c), ["local-echo"]);
    let c = grant(json!([{"mcp_client_id": id, "tools_to_execute": ["*"]}]));
    assert_eq!(chat_tool_names(&m, &c).len(), 4);
    let mut c = grant(json!([{"mcp_client_name": "local", "tools_to_execute": []}]));
    let call = McpToolCall {
        client: "local".into(),
        tool: "echo".into(),
        arguments: serde_json::Map::new(),
        call_id: None,
    };
    let e = m.execute_tool(&mut c, call).await.unwrap_err();
    assert_eq!(e.status(), 403);
    // A Virtual MCP attached to the key adds its tools (union with the key's own).
    let v = m
        .create_virtual_mcp(ogr_mcp::VirtualMcpRequest {
            name: Some("bundle".into()),
            tools: Some(vec![ogr_mcp::McpToolSpec {
                mcp_client_id: id.clone(),
                tool_names: vec!["add".into()],
            }]),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(v.endpoint_slug, "bundle");
    let c = grant(json!([{"mcp_client_name": "local", "tools_to_execute": ["echo"]}]));
    assert_eq!(chat_tool_names(&m, &c), ["local-echo"]);
    m.set_virtual_mcp_key(v.id, "vk1", true).await.unwrap();
    assert_eq!(chat_tool_names(&m, &c), ["local-add", "local-echo"]);
    assert_eq!(m.virtual_mcp_ids_for_key("vk1"), [v.id]);
    // The gateway narrows /mcp/bundle to the bundle.
    let mut c = c;
    let list = m
        .handle_gateway_message(
            &mut c,
            Some("bundle"),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        )
        .await
        .unwrap();
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 1);
    // Unknown slugs are refused in-band too.
    let refused = m
        .handle_gateway_message(
            &mut c,
            Some("nope"),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await
        .unwrap();
    assert_eq!(refused["error"]["message"], "access_denied");
    m.forget_virtual_key("vk1").await;
    assert!(m.virtual_mcp_ids_for_key("vk1").is_empty());
    // allow_by_default opens an unconfigured client.
    m.update_client(&id, &json!({"allow_by_default": true}))
        .await
        .unwrap();
    assert_eq!(chat_tool_names(&m, &grant(json!([]))).len(), 4);
}

#[tokio::test]
async fn agent_mode_mixed_calls_return_pending() {
    let (engine, _m, fake) = agent_setup(json!(["add"])).await;
    let mut req = user_req();
    req.messages[0].content = Some(MessageContent::Text("mixed please".into()));
    let resp = engine.chat(&mut ctx(), req).await.unwrap();
    let c = &resp.choices[0];
    assert_eq!(c.finish_reason.as_deref(), Some("stop"));
    let pending = c.message.tool_calls.as_ref().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].function.name.as_deref(), Some("local-echo"));
    assert!(
        c.message.text_content().contains(r#""local-add":"3""#),
        "{}",
        c.message.text_content()
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn agent_mode_streaming_is_buffered_and_completed() {
    let (engine, _m, fake) = agent_setup(json!(["add"])).await;
    let stream = engine.chat_stream(&mut ctx(), user_req()).await.unwrap();
    let chunks: Vec<_> = stream.collect().await;
    let text: String = chunks
        .iter()
        .filter_map(|c| c.as_ref().ok())
        .flat_map(|c| c.choices.iter())
        .filter_map(|ch| ch.delta.content.clone())
        .collect();
    assert_eq!(text, "result is 3");
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
}
