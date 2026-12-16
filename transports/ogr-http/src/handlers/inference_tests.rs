//! Router-level tests: the gateway runs against mock upstreams (OpenAI-compatible
//! and Anthropic) on random local ports; no network access is needed.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ogr_core::{Engine, ProviderConfig, ProviderRegistry};
use serde_json::{Value, json};

use crate::state::AppState;

// ------------------------------------------------------------ mock upstream

fn sse(frames: Vec<String>) -> Response {
    let body: String = frames.concat();
    ([("content-type", "text/event-stream")], body).into_response()
}

async fn mock_chat(body: Bytes) -> Response {
    let req: Value = serde_json::from_slice(&body).unwrap();
    let model = req["model"].as_str().unwrap_or_default().to_string();
    if model == "fail" {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":{"message":"slow down","type":"rate_limit"}})),
        )
            .into_response();
    }
    let wants_tool = req["tools"].as_array().is_some_and(|t| !t.is_empty());
    let tool_name = req["tools"][0]["function"]["name"]
        .as_str()
        .unwrap_or("f")
        .to_string();
    // Echo the last user text so tests can assert conversion.
    let last_user = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(|m| match &m["content"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    let n_system = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "system")
        .count();
    // Model `history`: echo every user and assistant text, in order.
    let last_user = if model.ends_with("history") {
        req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user" || m["role"] == "assistant")
            .map(|m| m["content"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
            .join("|")
    } else {
        last_user
    };
    if req["stream"] == true {
        assert_eq!(req["stream_options"]["include_usage"], true);
        let c = |delta: Value, finish: Value| {
            format!(
                "data: {}\n\n",
                json!({"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":model,
                       "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
            )
        };
        let mut frames = vec![
            c(
                json!({"role":"assistant","content":"","reasoning":"thinking"}),
                Value::Null,
            ),
            c(json!({"content":"echo:"}), Value::Null),
            c(json!({"content":last_user}), Value::Null),
        ];
        if wants_tool {
            frames.push(c(
                json!({"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":tool_name,"arguments":"{\"city\":"}}]}),
                Value::Null,
            ));
            frames.push(c(
                json!({"tool_calls":[{"index":0,"function":{"arguments":"\"LA\"}"}}]}),
                Value::Null,
            ));
            frames.push(c(json!({}), json!("tool_calls")));
        } else {
            frames.push(c(json!({}), json!("stop")));
        }
        frames.push(format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":model,"choices":[],
                   "usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}})
        ));
        frames.push("data: [DONE]\n\n".into());
        return sse(frames);
    }
    let mut message = json!({"role":"assistant","content": format!("echo:{last_user}"),"reasoning":"thinking","system_count": n_system});
    let mut finish = "stop";
    if wants_tool {
        // Decision emulation: answer every predicate question with 0.3.
        let args = if tool_name == "emit_decision" {
            let props = req["tools"][0]["function"]["parameters"]["properties"]
                .as_object()
                .unwrap();
            let answers: serde_json::Map<String, Value> = props
                .keys()
                .map(|k| (k.clone(), json!({"value": 0.3})))
                .collect();
            Value::Object(answers).to_string()
        } else {
            "{\"city\":\"LA\"}".to_string()
        };
        message["tool_calls"] = json!([{"id":"call_abc","type":"function","function":{"name":tool_name,"arguments":args}}]);
        finish = "tool_calls";
    }
    Json(
        json!({"id":"chatcmpl-1","object":"chat.completion","created":1,"model":model,
                "choices":[{"index":0,"message":message,"finish_reason":finish}],
                "usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}),
    )
    .into_response()
}

/// A System One server (`/v1/systemone`): answers every question by type.
async fn mock_systemone(headers: axum::http::HeaderMap, body: Bytes) -> Response {
    let ct = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let req: Value = if ct.starts_with("multipart/") {
        let text = String::from_utf8_lossy(&body).to_string();
        let start = text.find('{').unwrap();
        let end = text[start..].find("\r\n--").unwrap() + start;
        serde_json::from_str(&text[start..end]).unwrap()
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    if req["model"] == "broken" {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail":[{"loc":["body","model"],"msg":"unknown model"}]})),
        )
            .into_response();
    }
    let mut answers = serde_json::Map::new();
    for (name, q) in req["questions"].as_object().unwrap() {
        let a = match q["type"].as_str().unwrap() {
            "noul" => json!({"type":"noul","noul":0.8,"probabilities":{"yes":0.8,"no":0.2}}),
            "choice" => {
                let first = q["criteria"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .next()
                    .unwrap()
                    .clone();
                json!({"type":"choice","choice":first,"confidence":0.6})
            }
            "span" => json!({"type":"span","spans":[{"path":"","start":0,"end":2,"text":"hi"}]}),
            other => json!({"type": other, "score": 1.0}),
        };
        answers.insert(name.clone(), a);
    }
    Json(
        json!({"id":"dec-1","object":"structured_decision","created":1,"model":req["model"],
                "answers":answers,"usage":{"input_tokens":9,"output_tokens":0},
                "has_assets": req.get("assets").is_some()}),
    )
    .into_response()
}

async fn mock_models() -> Json<Value> {
    Json(
        json!({"object":"list","data":[{"id":"mock-model","object":"model","created":0,"owned_by":"me"}]}),
    )
}

async fn mock_embeddings(body: Bytes) -> Json<Value> {
    let req: Value = serde_json::from_slice(&body).unwrap();
    Json(
        json!({"object":"list","model":req["model"],"data":[{"object":"embedding","index":0,"embedding":[0.1,0.2]}],
                "usage":{"prompt_tokens":2,"total_tokens":2}}),
    )
}

async fn mock_anthropic(headers: axum::http::HeaderMap, body: Bytes) -> Response {
    assert_eq!(headers.get("x-api-key").unwrap(), "sk-ant-test");
    assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
    let req: Value = serde_json::from_slice(&body).unwrap();
    assert!(req["max_tokens"].as_u64().is_some());
    let text = req["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if req["stream"] == true {
        let ev = |name: &str, v: Value| format!("event: {name}\ndata: {v}\n\n");
        let mut frames = vec![
            ev(
                "message_start",
                json!({"type":"message_start","message":{"id":"msg_1","model":req["model"],"usage":{"input_tokens":5,"output_tokens":1}}}),
            ),
            ev(
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ),
            ev("ping", json!({"type":"ping"})),
            ev(
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":format!("claude:{text}")}}),
            ),
            ev(
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            ),
            ev(
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
            ),
            ev("message_stop", json!({"type":"message_stop"})),
        ];
        if text == "truncate-after-usage" {
            frames.pop();
        }
        return sse(frames);
    }
    Json(
        json!({"id":"msg_1","type":"message","role":"assistant","model":req["model"],
                "content":[{"type":"text","text":format!("claude:{text}")}],
                "stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":3}}),
    )
    .into_response()
}

async fn spawn(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

async fn gateway() -> String {
    let upstream = spawn(
        Router::new()
            .route("/v1/chat/completions", post(mock_chat))
            .route("/v1/models", get(mock_models))
            .route("/v1/embeddings", post(mock_embeddings))
            .route("/v1/messages", post(mock_anthropic))
            .route("/v1/systemone", post(mock_systemone)),
    )
    .await;

    let mut reg = ProviderRegistry::default();
    let add = |reg: &mut ProviderRegistry, name: &str, cfg: Value| {
        let cfg: ProviderConfig = serde_json::from_value(cfg).unwrap();
        let p = ogr_providers::create(name, &cfg).unwrap();
        reg.insert(name, p, cfg);
    };
    // Base URL with a trailing /v1 exercises the de-duplication.
    add(
        &mut reg,
        "vllm",
        json!({"network_config":{"base_url": format!("{upstream}/v1")}}),
    );
    add(
        &mut reg,
        "openai",
        json!({"keys":[{"id":"k1","value":"sk-test","models":[]}],"network_config":{"base_url": upstream}}),
    );
    add(
        &mut reg,
        "claude",
        json!({"keys":[{"id":"k2","value":"sk-ant-test"}],"network_config":{"base_url": upstream},
               "custom_provider_config":{"base_provider_type":"anthropic"}}),
    );
    add(
        &mut reg,
        "local",
        json!({"keys":[{"id":"k3","value":"","models":["listed-model"]}],"network_config":{"base_url": upstream},
               "custom_provider_config":{"base_provider_type":"openai","is_key_less":true}}),
    );
    add(
        &mut reg,
        "typesafe",
        json!({"keys":[{"id":"k4","value":"ts-key"}],"network_config":{"base_url": upstream}}),
    );
    let engine = Arc::new(Engine::new(reg));
    // compat is always in the production chain (x-ogr-compat header).
    engine.add_plugin(Arc::new(ogr_compat::Compat::new(Arc::new(|| json!({})))));
    let db = ogr_framework::db::open_memory().await.unwrap();
    let store = ogr_framework::configstore::ConfigStore::new(db.clone())
        .await
        .unwrap();
    let governance = ogr_governance::Governance::new(store.clone())
        .await
        .unwrap();
    let state = Arc::new(AppState {
        app_dir: std::env::temp_dir(),
        catalog: ogr_modelcatalog::ModelCatalog::embedded(),
        config: None,
        guardrails: ogr_guardrails_gateway::GuardrailService::new(
            ogr_framework::db::open_memory().await.unwrap(),
        ),
        mcp: Arc::new(ogr_mcp::McpManager::new(engine.clone(), None)),
        relays: ogr_relays::RelayService::new(db.clone()),
        webhooks: ogr_webhooks::WebhookService::new(db.clone()),
        async_jobs: ogr_webhooks::AsyncJobs::new(db.clone()),
        edge: ogr_edge_control::EdgeService::new(db.clone()),
        sandboxes: Default::default(),
        rss: crate::handlers::rss::RssService::new(db.clone()),
        db,
        plugins: crate::plugins::PluginManager::new(engine.clone(), store.clone()),
        engine,
        observability: Default::default(),
        store,
        governance,
        agents: Default::default(),
        adaptive: Default::default(),
        cluster: Default::default(),
        responses: Default::default(),
    });
    spawn(crate::server::router(state)).await
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn post_json(url: &str, body: Value) -> (u16, String) {
    let r = client().post(url).json(&body).send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.text().await.unwrap())
}

fn sse_data(text: &str) -> Vec<String> {
    text.split("\n\n")
        .filter_map(|f| {
            f.lines()
                .find_map(|l| l.strip_prefix("data: "))
                .map(String::from)
        })
        .collect()
}

fn sse_events(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter(|f| !f.trim().is_empty())
        .map(|f| {
            let ev = f
                .lines()
                .find_map(|l| l.strip_prefix("event: "))
                .unwrap_or("")
                .to_string();
            let data = f
                .lines()
                .find_map(|l| l.strip_prefix("data: "))
                .unwrap_or("null");
            (ev, serde_json::from_str(data).unwrap_or(Value::Null))
        })
        .collect()
}

// ------------------------------------------------------------------ tests

#[tokio::test]
async fn unified_chat_non_stream_and_stream() {
    let gw = gateway().await;
    let (s, body) = post_json(
        &format!("{gw}/v1/chat/completions"),
        json!({"model":"vllm/m1","messages":[{"role":"user","content":"hi"}]}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "echo:hi");
    assert_eq!(v["choices"][0]["message"]["reasoning"], "thinking");
    assert_eq!(v["model"], "m1");

    let (s, body) = post_json(
        &format!("{gw}/v1/chat/completions"),
        json!({"model":"vllm/m1","stream":true,"messages":[{"role":"user","content":"yo"}],
               "tools":[{"type":"function","function":{"name":"get_weather","parameters":{"type":"object"}}}]}),
    )
    .await;
    assert_eq!(s, 200);
    let data = sse_data(&body);
    assert_eq!(data.last().unwrap(), "[DONE]");
    let mut acc = ogr_schemas::ChunkAccumulator::default();
    for d in &data[..data.len() - 1] {
        acc.push(&serde_json::from_str(d).unwrap());
    }
    let r = acc.finish();
    assert_eq!(r.choices[0].message.text_content(), "echo:yo");
    let tc = &r.choices[0].message.tool_calls.as_ref().unwrap()[0];
    assert_eq!(tc.function.arguments.as_deref(), Some("{\"city\":\"LA\"}"));
    assert_eq!(r.usage.unwrap().total_tokens, 18);
}

#[tokio::test]
async fn upstream_errors_surface_status_and_message() {
    let gw = gateway().await;
    let (s, body) = post_json(
        &format!("{gw}/v1/chat/completions"),
        json!({"model":"vllm/fail","messages":[{"role":"user","content":"hi"}]}),
    )
    .await;
    assert_eq!(s, 429);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["message"], "slow down");
    assert_eq!(v["is_ogr_error"], false);

    let (s, body) = post_json(
        &format!("{gw}/anthropic/v1/messages"),
        json!({"model":"vllm/fail","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}),
    )
    .await;
    assert_eq!(s, 429);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert_eq!(v["error"]["message"], "slow down");

    let (s, body) = post_json(
        &format!("{gw}/genai/v1beta/models/vllm/fail:generateContent"),
        json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}),
    )
    .await;
    assert_eq!(s, 429);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["status"], "RESOURCE_EXHAUSTED");

    let (s, _) = post_json(&format!("{gw}/v1/chat/completions"), json!({"model":"x"})).await;
    assert_eq!(s, 400);
}

#[tokio::test]
async fn responses_api_stream_with_function_and_custom_tools() {
    let gw = gateway().await;
    let req = json!({
        "model":"vllm/m1","stream":true,"instructions":"be brief","store":false,
        "input":[
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"dev rules"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"weather"}]}
        ],
        "tools":[{"type":"function","name":"get_weather","parameters":{"type":"object","properties":{"city":{"type":"string"}}}}],
        "reasoning":{"effort":"low","summary":"auto"}
    });
    let (s, body) = post_json(&format!("{gw}/v1/responses"), req.clone()).await;
    assert_eq!(s, 200, "{body}");
    let evs = sse_events(&body);
    assert_eq!(evs[0].0, "response.created");
    let types: Vec<&str> = evs.iter().map(|(e, _)| e.as_str()).collect();
    assert!(types.contains(&"response.reasoning_summary_text.delta"));
    assert!(types.contains(&"response.output_text.delta"));
    assert!(types.contains(&"response.function_call_arguments.delta"));
    let (last, done) = evs.last().unwrap();
    assert_eq!(last, "response.completed");
    let out = done["response"]["output"].as_array().unwrap();
    let fc = out.iter().find(|o| o["type"] == "function_call").unwrap();
    assert_eq!(fc["name"], "get_weather");
    assert_eq!(fc["call_id"], "call_abc");
    assert_eq!(fc["arguments"], "{\"city\":\"LA\"}");
    assert_eq!(done["response"]["usage"]["total_tokens"], 18);
    for (i, (_, e)) in evs.iter().enumerate() {
        assert_eq!(e["sequence_number"], i as u64);
    }

    // Non-streaming, through the /openai drop-in.
    let mut req = req;
    req["stream"] = json!(false);
    let (s, body) = post_json(&format!("{gw}/openai/v1/responses"), req).await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["object"], "response");
    assert_eq!(v["status"], "completed");
    let msg = v["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["type"] == "message")
        .unwrap();
    assert_eq!(msg["content"][0]["text"], "echo:weather");
}

/// Poll `GET /v1/responses/{id}` until the background write landed.
async fn stored(gw: &str, id: &str) -> Value {
    for _ in 0..100 {
        let r = client()
            .get(format!("{gw}/v1/responses/{id}"))
            .send()
            .await
            .unwrap();
        if r.status() == 200 {
            return r.json().await.unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("response {id} was never stored");
}

fn output_text(v: &Value) -> String {
    v["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["type"] == "message")
        .map(|m| m["content"][0]["text"].as_str().unwrap().to_string())
        .unwrap_or_default()
}

#[tokio::test]
async fn responses_store_continues_across_providers() {
    let gw = gateway().await;
    // Off by default: previous_response_id is refused.
    let (s, body) = post_json(
        &format!("{gw}/v1/responses"),
        json!({"model": "vllm/history", "input": "x", "previous_response_id": "resp_1"}),
    )
    .await;
    assert_eq!(s, 400, "{body}");
    assert!(body.contains("responses_store"), "{body}");
    let r = client()
        .put(format!("{gw}/api/config"))
        .json(
            &json!({"client_config": {"responses_store": {"enabled": true, "ttl_seconds": 3600}}}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = client()
        .put(format!("{gw}/api/config"))
        .json(&json!({"client_config": {"responses_store": {"ttl_seconds": 1}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "TTL below a minute is refused");

    // Turn 1 on one provider.
    let (s, body) = post_json(
        &format!("{gw}/v1/responses"),
        json!({"model": "vllm/history", "input": "one"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let r1: Value = serde_json::from_str(&body).unwrap();
    let id1 = r1["id"].as_str().unwrap().to_string();
    assert_eq!(output_text(&r1), "echo:one");
    assert_eq!(stored(&gw, &id1).await["id"], json!(id1));

    // Turn 2, streamed, on another provider: the history is rebuilt.
    let (s, body) = post_json(
        &format!("{gw}/v1/responses"),
        json!({"model": "openai/history", "input": "two", "stream": true, "previous_response_id": id1}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (last, done) = sse_events(&body).pop().unwrap();
    assert_eq!(last, "response.completed");
    assert_eq!(output_text(&done["response"]), "echo:one|echo:one|two");
    assert_eq!(done["response"]["previous_response_id"], json!(id1));
    let id2 = done["response"]["id"].as_str().unwrap().to_string();
    stored(&gw, &id2).await;

    // Turn 3 reads the whole chain.
    let (s, body) = post_json(
        &format!("{gw}/v1/responses"),
        json!({"model": "vllm/history", "input": "three", "previous_response_id": id2, "store": false}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let r3: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        output_text(&r3),
        "echo:one|echo:one|two|echo:one|echo:one|two|three"
    );
    // store: false is not stored.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let r = client()
        .get(format!("{gw}/v1/responses/{}", r3["id"].as_str().unwrap()))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Another credential sees nothing.
    let r = client()
        .get(format!("{gw}/v1/responses/{id1}"))
        .header("authorization", "Bearer someone-else")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let (s, body) = post_json(
        &format!("{gw}/v1/responses"),
        json!({"model": "vllm/history", "input": "x", "previous_response_id": "resp_nope"}),
    )
    .await;
    assert_eq!(s, 404, "{body}");
    assert!(body.contains("previous_response_not_found"), "{body}");

    // Input items, status, delete: a deleted link breaks the chain.
    let items: Value = client()
        .get(format!("{gw}/v1/responses/{id2}/input_items"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        items["data"][0]["content"],
        json!([{"type": "input_text", "text": "two"}])
    );
    assert!(items["data"][0]["id"].is_string());
    assert_eq!(items["first_id"], items["data"][0]["id"]);
    let st: Value = client()
        .get(format!("{gw}/api/responses/store"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["enabled"], true);
    assert_eq!(st["stored"], 2);
    let del: Value = client()
        .delete(format!("{gw}/v1/responses/{id1}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(del["deleted"], true);
    let (s, _) = post_json(
        &format!("{gw}/v1/responses"),
        json!({"model": "vllm/history", "input": "x", "previous_response_id": id2}),
    )
    .await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn anthropic_drop_in_stream_with_tools_on_openai_compatible_upstream() {
    let gw = gateway().await;
    let (s, body) = post_json(
        &format!("{gw}/anthropic/v1/messages"),
        json!({"model":"vllm/m1","max_tokens":100,"stream":true,
               "system":"sys","messages":[{"role":"user","content":"weather?"}],
               "tools":[{"name":"get_weather","input_schema":{"type":"object","properties":{"city":{"type":"string"}}}}]}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let evs = sse_events(&body);
    assert_eq!(evs[0].0, "message_start");
    let tool_start = evs
        .iter()
        .find(|(e, v)| e == "content_block_start" && v["content_block"]["type"] == "tool_use")
        .unwrap();
    assert_eq!(tool_start.1["content_block"]["name"], "get_weather");
    let json_parts: String = evs
        .iter()
        .filter(|(_, v)| v["delta"]["type"] == "input_json_delta")
        .map(|(_, v)| v["delta"]["partial_json"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(json_parts, "{\"city\":\"LA\"}");
    let md = evs.iter().find(|(e, _)| e == "message_delta").unwrap();
    assert_eq!(md.1["delta"]["stop_reason"], "tool_use");
    assert_eq!(evs.last().unwrap().0, "message_stop");
}

#[tokio::test]
async fn anthropic_drop_in_to_anthropic_upstream() {
    let gw = gateway().await;
    let (s, body) = post_json(
        &format!("{gw}/anthropic/v1/messages"),
        json!({"model":"claude/claude-x","max_tokens":100,"messages":[{"role":"user","content":"hello"}]}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["content"][0]["text"], "claude:hello");
    assert_eq!(v["usage"]["output_tokens"], 3);

    // Canonical chat on an Anthropic upstream, streaming.
    let (s, body) = post_json(
        &format!("{gw}/v1/chat/completions"),
        json!({"model":"claude/claude-x","stream":true,"messages":[{"role":"user","content":"hey"}]}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let data = sse_data(&body);
    assert_eq!(data.last().unwrap(), "[DONE]");
    let text: String = data[..data.len() - 1]
        .iter()
        .map(|d| serde_json::from_str::<Value>(d).unwrap())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(String::from)
        })
        .collect();
    assert_eq!(text, "claude:hey");

    let (s, body) = post_json(
        &format!("{gw}/anthropic/v1/messages/count_tokens"),
        json!({"model":"x","messages":[{"role":"user","content":"hello there friend"}]}),
    )
    .await;
    assert_eq!(s, 200);
    assert!(
        serde_json::from_str::<Value>(&body).unwrap()["input_tokens"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[tokio::test]
async fn genai_drop_in_generate_and_stream() {
    let gw = gateway().await;
    let req = json!({"systemInstruction":{"parts":[{"text":"sys"}]},
                     "contents":[{"role":"user","parts":[{"text":"hi"}]}],
                     "tools":[{"functionDeclarations":[{"name":"get_weather","parameters":{"type":"OBJECT","properties":{"city":{"type":"STRING"}}}}]}]});
    let (s, body) = post_json(
        &format!("{gw}/genai/v1beta/models/vllm/m1:generateContent"),
        req.clone(),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let parts = &v["candidates"][0]["content"]["parts"];
    assert_eq!(parts[0]["thought"], true);
    assert_eq!(parts[1]["text"], "echo:hi");
    assert_eq!(parts[2]["functionCall"]["args"]["city"], "LA");
    assert_eq!(v["usageMetadata"]["totalTokenCount"], 18);

    let (s, body) = post_json(
        &format!("{gw}/genai/v1beta/models/vllm%2Fm1:streamGenerateContent?alt=sse"),
        req,
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let frames: Vec<Value> = body
        .split("\r\n\r\n")
        .filter_map(|f| f.strip_prefix("data: "))
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    let last = frames.last().unwrap();
    assert_eq!(last["candidates"][0]["finishReason"], "STOP");
    assert_eq!(
        last["candidates"][0]["content"]["parts"][0]["functionCall"]["name"],
        "get_weather"
    );
    let text: String = frames
        .iter()
        .flat_map(|f| {
            f["candidates"][0]["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|p| p["thought"] != true)
        .filter_map(|p| p["text"].as_str().map(String::from))
        .collect();
    assert_eq!(text, "echo:hi");
}

#[tokio::test]
async fn openai_drop_in_model_routing_and_misc_endpoints() {
    let gw = gateway().await;
    // Bare model → default provider `openai`.
    let (s, body) = post_json(
        &format!("{gw}/openai/v1/chat/completions"),
        json!({"model":"gpt-x","messages":[{"role":"user","content":"a"}]}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["model"],
        "gpt-x"
    );
    // Bare model listed on a key of a custom provider → that provider.
    let (s, body) = post_json(
        &format!("{gw}/openai/chat/completions"),
        json!({"model":"listed-model","messages":[{"role":"user","content":"b"}]}),
    )
    .await;
    assert_eq!(s, 200, "{body}");

    let (s, body) = post_json(
        &format!("{gw}/v1/embeddings"),
        json!({"model":"vllm/emb","input":"hello"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["data"][0]["embedding"][1],
        0.2
    );

    let (s, body) = post_json(
        &format!("{gw}/v1/completions"),
        json!({"model":"vllm/m1","prompt":"complete me"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["object"], "text_completion");
    assert_eq!(v["choices"][0]["text"], "echo:complete me");

    let r = client()
        .get(format!("{gw}/v1/models"))
        .send()
        .await
        .unwrap();
    let v: Value = r.json().await.unwrap();
    let ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"vllm/mock-model"), "{ids:?}");
    assert!(ids.contains(&"local/listed-model"), "{ids:?}");

    let r = client()
        .get(format!("{gw}/anthropic/v1/models"))
        .send()
        .await
        .unwrap();
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["data"][0]["type"], "model");

    let r = client()
        .get(format!("{gw}/genai/v1beta/models"))
        .send()
        .await
        .unwrap();
    let v: Value = r.json().await.unwrap();
    assert!(
        v["models"][0]["name"]
            .as_str()
            .unwrap()
            .starts_with("models/")
    );
}

#[tokio::test]
async fn decisions_neutral_map_form_multipart_and_emulation() {
    let gw = gateway().await;
    // Neutral form on vLLM's /v1/systemone.
    let (s, body) = post_json(
        &format!("{gw}/v1/decisions"),
        json!({"model":"vllm/judge","input":"hi there","questions":[
            {"type":"predicate","name":"inj","instructions":"Injection?"},
            {"type":"choice","name":"pol","choices":[{"value":"allow"},{"value":"deny"}]},
            {"type":"span","name":"sec","instructions":"secrets"}]}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["answers"][0]["probability"], json!(0.8));
    assert_eq!(v["answers"][1]["choice"], json!("allow"));
    assert_eq!(v["answers"][2]["spans"][0]["text"], json!("hi"));
    assert_eq!(v["extra_fields"]["provider"], json!("vllm"));
    assert_eq!(v["extra_fields"]["request_type"], json!("decisions"));
    assert_eq!(v["usage"]["prompt_tokens"], json!(9));

    // Deprecated map form, answered in the map form.
    let (s, body) = post_json(
        &format!("{gw}/v1/decisions"),
        json!({"model":"vllm/judge","state":{"a":1},"questions":{"q":{"kind":"noul"}}}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["answers"]["q"],
        json!({"kind":"noul","value":0.8,"probabilities":{"no":0.2,"yes":0.8}})
    );

    // Validation.
    for bad in [
        json!({"model":"vllm/j","questions":[{"type":"predicate"}]}),
        json!({"model":"vllm/j","input":"x","questions":[]}),
        json!({"model":"vllm/j","input":"x","questions":[{"type":"predicate","name":"a"},{"type":"predicate","name":"a"}]}),
    ] {
        let (s, _) = post_json(&format!("{gw}/v1/decisions"), bad).await;
        assert_eq!(s, 400);
    }

    // A chat-only provider without emulation is unsupported; with the
    // x-ogr-compat header it is emulated through a forced function call.
    let req =
        json!({"model":"openai/gpt-4o","input":"hi","questions":[{"type":"predicate","name":"q"}]});
    let (s, body) = post_json(&format!("{gw}/v1/decisions"), req.clone()).await;
    assert_eq!(s, 400, "{body}");
    assert!(body.contains("unsupported_operation"));
    let r = client()
        .post(format!("{gw}/v1/decisions"))
        .header("x-ogr-compat", "convert_decision_to_responses")
        .json(&req)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["answers"][0]["probability"], json!(0.3));
    assert_eq!(v["extra_fields"]["decision_emulated"], json!(true));

    // Multipart: a file part bound to an input_image sent by reference.
    let boundary = "XBOUNDARY";
    let request = json!({"model":"typesafe/jev","input":[{"role":"user","content":[
        {"type":"input_text","text":"look"},
        {"type":"input_image","id":"img","name":"f1"}]}],
        "questions":[{"type":"predicate","name":"q"}]});
    let mut mp = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"request\"\r\nContent-Type: application/json\r\n\r\n{request}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"f1\"; filename=\"f1\"\r\nContent-Type: image/png\r\n\r\n").into_bytes();
    mp.extend_from_slice(b"\x89PNG\r\n\x1a\nxx");
    mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let r = client()
        .post(format!("{gw}/v1/decisions"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(mp)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
}

#[tokio::test]
async fn typesafe_route_native_shape_and_errors() {
    let gw = gateway().await;
    // Bare model → typesafe; a TypeSafe-wire reply is relayed verbatim.
    let (s, body) = post_json(
        &format!("{gw}/typesafe/v1/systemone"),
        json!({"model":"jev-latest","state":"hi","questions":{"q":{"type":"noul"}}}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["id"], "dec-1");
    assert_eq!(v["object"], "structured_decision");
    assert_eq!(v["answers"]["q"]["noul"], json!(0.8));

    // Another provider's answer is converted to the native shape.
    let (s, body) = post_json(
        &format!("{gw}/typesafe/v1/systemone"),
        json!({"model":"vllm/judge","state":{"x":1},"questions":{"c":{"type":"choice","criteria":{"no":null,"yes":"y"}}}}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["object"], "structured_decision");
    assert_eq!(
        v["answers"]["c"],
        json!({"type":"choice","choice":"no","confidence":0.6})
    );
    assert_eq!(v["usage"]["input_tokens"], json!(9));

    // Errors in TypeSafe's shape: local validation and upstream bodies.
    let (s, body) = post_json(
        &format!("{gw}/typesafe/v1/systemone"),
        json!({"model":"jev","questions":{"q":{"type":"noul"}}}),
    )
    .await;
    assert_eq!(s, 400);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["detail"]["message"], "state is required");
    let (s, body) = post_json(
        &format!("{gw}/typesafe/v1/systemone"),
        json!({"model":"typesafe/broken","state":"x","questions":{"q":{"type":"noul"}}}),
    )
    .await;
    assert_eq!(s, 422, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["detail"][0]["msg"], "unknown model");

    // Native multipart with an asset file part.
    let boundary = "B0";
    let request = json!({"model":"jev","state":"see img","questions":{"q":{"type":"noul"}},
                         "assets":{"img":{"type":"image","part":"p1"}}});
    let mut mp = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"request\"\r\n\r\n{request}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"p1\"; filename=\"p1\"\r\n\r\n").into_bytes();
    mp.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0]);
    mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let r = client()
        .post(format!("{gw}/typesafe/v1/systemone"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(mp)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["has_assets"], json!(true));

    // Native model listing (the mock serves an OpenAI-shaped list).
    let v: Value = client()
        .get(format!("{gw}/typesafe/v1/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["models"][0]["name"], "mock-model");
}

// ------------------------------------------------ caller's subscription token

type Seen = Arc<std::sync::Mutex<Vec<(axum::http::HeaderMap, Value)>>>;

/// Records what reaches an upstream that speaks Anthropic and OpenAI.
async fn recording_upstream() -> (String, Seen) {
    let seen = Seen::default();
    let s = seen.clone();
    let h = move |headers: axum::http::HeaderMap, body: Bytes| async move {
        s.lock()
            .unwrap()
            .push((headers, serde_json::from_slice(&body).unwrap()));
        Json(
            json!({"type":"message","role":"assistant","model":"claude-x",
            "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn", "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
            "id":"m","object":"chat.completion","created":1,
            "usage":{"input_tokens":1,"output_tokens":1}}),
        )
    };
    let url = spawn(Router::new().fallback(post(h))).await;
    (url, seen)
}

/// Edits every request, as a redaction would.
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

async fn subscription_gateway() -> (String, crate::state::SharedState, Seen) {
    let (up, seen) = recording_upstream().await;
    let state = crate::state::test_state(None).await;
    let mut reg = ProviderRegistry::default();
    for (name, ty) in [("anthropic", "anthropic"), ("other", "openai")] {
        let mut cfg = json!({"keys":[{"id":name,"value":"STORED-KEY","models":["claude-x"]}],
                             "network_config":{"base_url": up}});
        if name == "other" {
            cfg["custom_provider_config"] = json!({"base_provider_type": ty});
        }
        let cfg: ProviderConfig = serde_json::from_value(cfg).unwrap();
        reg.insert(name, ogr_providers::create(name, &cfg).unwrap(), cfg);
    }
    state.engine.set_providers(reg);
    let url = spawn(crate::server::router(state.clone())).await;
    (url, state, seen)
}

/// Claude Code signed in with a subscription: its token is the upstream
/// credential (Bifrost `BifrostContextKeySkipKeySelection`), its body goes out
/// as it came, and no stored key or gateway header is added.
#[tokio::test]
async fn claude_subscription_token_is_the_upstream_credential() {
    let (gw, state, seen) = subscription_gateway().await;
    let send = |model: &str, api_key: Option<&str>| {
        let mut r = client()
            .post(format!("{gw}/anthropic/v1/messages?beta=true"))
            .header("authorization", "Bearer sk-ant-oat01-mine")
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("x-ogr-vk", "sk-ogr-vk")
            .header("cookie", "c=1")
            .json(
                &json!({"model": model, "max_tokens": 5, "vendor_only_field": {"a": 1},
                "messages":[{"role":"user","content":"secret"}]}),
            );
        if let Some(k) = api_key {
            r = r.header("x-api-key", k.to_string());
        }
        async move { r.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(send("claude-x", None).await, 200);
    let (h, b) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(h["authorization"], "Bearer sk-ant-oat01-mine");
    assert_eq!(h["anthropic-beta"], "oauth-2025-04-20");
    for k in ["x-api-key", "x-ogr-vk", "cookie"] {
        assert!(!h.contains_key(k), "{k}");
    }
    assert_eq!(b["vendor_only_field"]["a"], 1);
    assert_eq!(b["model"], "claude-x");

    // Routed elsewhere: that provider's own key, and the token stays behind
    // (Bifrost `isKeySkippingAllowed`).
    assert_eq!(send("other/claude-x", None).await, 200);
    let (h, _) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(h["authorization"], "Bearer STORED-KEY");
    assert!(!format!("{h:?}").contains("sk-ant-oat"));

    // An API key alongside means API mode: the stored key serves it.
    assert_eq!(send("anthropic/claude-x", Some("sk-ant-api")).await, 200);
    let (h, _) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(h["x-api-key"], "STORED-KEY");
    assert!(!h.contains_key("authorization"));

    // A plugin's edit wins over the raw body.
    state.engine.add_plugin(Arc::new(Redact));
    assert_eq!(send("claude-x", None).await, 200);
    let (h, b) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(h["authorization"], "Bearer sk-ant-oat01-mine");
    assert!(b.to_string().contains("[REDACTED]") && !b.to_string().contains("secret"));
}

// Bifrost #10823: a clean EOF is still a provider failure without message_stop.
#[tokio::test]
async fn bifrost_anthropic_missing_stop() {
    let gw = gateway().await;
    let (_, body) = post_json(
        &format!("{gw}/v1/chat/completions"),
        json!({"model":"claude/claude-x","stream":true,"messages":[{"role":"user","content":"truncate-after-usage"}]}),
    )
    .await;
    assert!(body.contains("ended before message_stop"), "{body}");
}
