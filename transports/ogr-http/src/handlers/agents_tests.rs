//! HTTP-level Agent Gateway tests against a fake A2A agent (JSON-RPC upstream)
//! running on a loopback port.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::SharedState;

#[derive(Default)]
struct Seen {
    headers: Vec<(String, String)>,
    methods: Vec<String>,
    push_token: Option<String>,
    push_url: Option<String>,
    callbacks: Vec<(Option<String>, Option<String>, String)>,
}

fn task(state: &str) -> Value {
    json!({"id": "task-1", "contextId": "ctx-1", "status": {"state": state},
           "artifacts": [{"artifactId": "a1", "name": "answer", "parts": [{"text": "42"}]}]})
}

/// Fake agent: card + JSON-RPC endpoint + a callback receiver for push tests.
async fn fake_agent() -> (String, Arc<Mutex<Seen>>) {
    use axum::routing::{get, post};
    let seen = Arc::new(Mutex::new(Seen::default()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let card_base = base.clone();
    let s1 = seen.clone();
    let s2 = seen.clone();
    let app = Router::new()
        .route(
            "/.well-known/agent-card.json",
            get(move || {
                let b = card_base.clone();
                async move {
                    axum::Json(json!({
                        "name": "Research", "description": "test agent", "version": "1.0.0",
                        "supportedInterfaces": [{"url": format!("{b}/rpc"), "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}],
                        "capabilities": {"streaming": true, "pushNotifications": true},
                        "securitySchemes": {"agentKey": {"type": "apiKey", "in": "header", "name": "X-Agent-Key"}},
                        "security": [{"agentKey": []}],
                        "skills": [{"id": "s", "name": "Search"}],
                        "signatures": [{"protected": "x", "signature": "y"}]
                    }))
                }
            }),
        )
        .route(
            "/rpc",
            post(move |headers: axum::http::HeaderMap, body: String| {
                let seen = s1.clone();
                async move {
                    let req: Value = serde_json::from_str(&body).unwrap();
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap_or_default().to_string();
                    {
                        let mut s = seen.lock().unwrap();
                        s.headers = headers
                            .iter()
                            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                            .collect();
                        s.methods.push(method.clone());
                    }
                    use axum::response::IntoResponse;
                    let ok = |r: Value| axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": r})).into_response();
                    match method.as_str() {
                        "SendMessage" => ok(json!({"task": task("completed")})),
                        "GetTask" if req["params"]["id"] == "task-1" => ok(task("completed")),
                        "GetTask" => axum::Json(json!({"jsonrpc": "2.0", "id": id,
                            "error": {"code": -32001, "message": "task not found"}})).into_response(),
                        "CreateTaskPushNotificationConfig" => {
                            let p = req["params"].clone();
                            let mut s = seen.lock().unwrap();
                            s.push_token = p["token"].as_str().map(String::from);
                            s.push_url = p["url"].as_str().map(String::from);
                            ok(p)
                        }
                        "DeleteTaskPushNotificationConfig" => ok(json!({})),
                        "SendStreamingMessage" => {
                            let mut body = String::new();
                            for ev in [
                                json!({"task": {"id": "task-2", "contextId": "ctx-2", "status": {"state": "submitted"}}}),
                                json!({"artifactUpdate": {"taskId": "task-2", "contextId": "ctx-2", "artifact": {"artifactId": "a", "parts": [{"text": "hi"}]}}}),
                                json!({"statusUpdate": {"taskId": "task-2", "contextId": "ctx-2", "status": {"state": "completed"}}}),
                            ] {
                                body.push_str(&format!("data: {}\n\n", json!({"jsonrpc": "2.0", "id": id, "result": ev})));
                            }
                            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                        }
                        _ => axum::Json(json!({"jsonrpc": "2.0", "id": id,
                            "error": {"code": -32601, "message": "method not found"}})).into_response(),
                    }
                }
            }),
        )
        .route(
            "/callback",
            post(move |headers: axum::http::HeaderMap, body: String| {
                let seen = s2.clone();
                async move {
                    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(String::from);
                    seen.lock().unwrap().callbacks.push((h("a2a-notification-token"), h("authorization"), body));
                    StatusCode::OK
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, seen)
}

async fn setup() -> (Router, SharedState) {
    let logs = ogr_framework::logstore::LogStore::open_memory()
        .await
        .unwrap();
    let state = crate::state::test_state(Some(logs)).await;
    state
        .store
        .update_client_config(&json!({
            "a2a_external_client_url": {"value": "http://gw.test/", "type": "plain_text"},
            "a2a_private_allowlist": ["127.0.0.1"],
        }))
        .await
        .unwrap();
    (crate::server::router(state.clone()), state)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> (StatusCode, Value, String) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 22).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::Null),
        text,
    )
}

async fn make_vk(app: &Router, state: &SharedState, name: &str) -> (String, String) {
    let (s, v, _) = call(
        app,
        "POST",
        "/api/governance/virtual-keys",
        Some(json!({"name": name})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["virtual_key"]["id"].as_str().unwrap().to_string();
    state.governance.reload().await.unwrap();
    let data = state.store.load_governance().await.unwrap();
    let value = data
        .virtual_keys
        .iter()
        .find(|k| k.id == id)
        .unwrap()
        .value
        .clone();
    (id, value)
}

async fn wait_for<F: Fn(&Value) -> bool>(app: &Router, uri: &str, f: F) -> Value {
    for _ in 0..100 {
        let (_, v, _) = call(app, "GET", uri, None, &[]).await;
        if f(&v) {
            return v;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("condition not met for {uri}");
}

#[tokio::test]
async fn agent_gateway_end_to_end() {
    let (base, seen) = fake_agent().await;
    let (app, state) = setup().await;
    let (vk1_id, vk1) = make_vk(&app, &state, "granted").await;
    let (_, vk2) = make_vk(&app, &state, "other").await;
    let card_url = format!("{base}/.well-known/agent-card.json");

    // Inspect.
    let (s, insp, _) = call(
        &app,
        "POST",
        "/api/agents/inspect",
        Some(json!({"agent_card_url": card_url})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{insp}");
    assert_eq!(insp["name"], "Research");
    assert_eq!(insp["security_schemes"][0]["header"], "X-Agent-Key");
    assert_eq!(insp["signature_count"], 1);

    // Validation errors.
    let (s, _, _) = call(
        &app,
        "POST",
        "/api/agents",
        Some(json!({"name": "Bad Name", "agent_card_url": card_url})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _, _) = call(
        &app,
        "POST",
        "/api/agents",
        Some(json!({"name": "x", "agent_card_url": card_url, "virtual_key_ids": ["nope"]})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Register with runtime auth and a VK grant.
    let (s, created, _) = call(&app, "POST", "/api/agents", Some(json!({
        "name": "research", "agent_card_url": card_url, "allow_by_default": false,
        "forward_accepted_credential": false, "forward_accepted_credential_overrides_auth": false,
        "virtual_key_ids": [vk1_id],
        "runtime_auth": {"type": "headers", "headers": {"X-Agent-Key": {"value": "agent-secret-123", "type": "plain_text"}}, "security_schemes": ["agentKey"]}
    })), &[]).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    assert_eq!(
        created["runtime_auth"]["headers"]["X-Agent-Key"]["value"],
        "********"
    );
    let (s, _, _) = call(&app, "POST", "/api/agents", Some(created.clone()), &[]).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (_, list, _) = call(&app, "GET", "/api/agents", None, &[]).await;
    assert_eq!(list["count"], 1);

    // Served card points at the gateway.
    let (s, card, _) = call(
        &app,
        "GET",
        "/agents/a2a/research/.well-known/agent-card.json",
        None,
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{card}");
    assert_eq!(
        card["supportedInterfaces"][0]["url"],
        "http://gw.test/agents/a2a/research/json-rpc"
    );
    assert!(card.get("signatures").is_none());
    assert!(card["securitySchemes"]["ogrVirtualKey"].is_object());

    // JSON-RPC SendMessage proxied with runtime auth; caller VK stripped.
    let send = json!({"jsonrpc": "2.0", "id": "r1", "method": "SendMessage",
        "params": {"message": {"messageId": "m1", "role": "user", "parts": [{"text": "hello"}]}}});
    let (s, r, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(send.clone()),
        &[("x-ogr-vk", &vk1), ("A2A-Version", "1.0")],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["id"], "r1");
    assert_eq!(r["result"]["task"]["status"]["state"], "completed");
    {
        let s = seen.lock().unwrap();
        assert!(
            s.headers
                .iter()
                .any(|(k, v)| k == "x-agent-key" && v == "agent-secret-123")
        );
        assert!(!s.headers.iter().any(|(k, _)| k == "x-ogr-vk"));
    }

    // Access control: other VK denied (-31403), invalid VK 401, version check.
    let (s, r, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(send.clone()),
        &[("x-ogr-vk", &vk2)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["error"]["code"], -31403);
    let (s, r, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(send.clone()),
        &[("x-ogr-vk", "sk-ogr-bogus")],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(r["error"]["code"], -31401);
    let (_, r, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(send.clone()),
        &[("x-ogr-vk", &vk1), ("A2A-Version", "0.3")],
    )
    .await;
    assert_eq!(r["error"]["code"], -32009);
    let (s, _, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/rest/message:send",
        Some(json!({"message": {}})),
        &[("x-ogr-vk", &vk2)],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // REST client → JSON-RPC agent bridging, including a mapped error.
    let (s, t, _) = call(
        &app,
        "GET",
        "/agents/a2a/research/rest/tasks/task-1",
        None,
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{t}");
    assert_eq!(t["id"], "task-1");
    let (s, e, _) = call(
        &app,
        "GET",
        "/agents/a2a/research/rest/tasks/nope",
        None,
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{e}");
    assert_eq!(e["error"]["status"], "NOT_FOUND");

    // Streaming over JSON-RPC.
    let stream = json!({"jsonrpc": "2.0", "id": 9, "method": "SendStreamingMessage",
        "params": {"message": {"messageId": "m2", "role": "user", "parts": [{"text": "stream"}]}}});
    let (s, _, text) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(stream),
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let events: Vec<Value> = text
        .split("\n\n")
        .filter_map(|b| b.strip_prefix("data: "))
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    assert_eq!(events.len(), 3, "{text}");
    assert_eq!(
        events[2]["result"]["statusUpdate"]["status"]["state"],
        "completed"
    );
    assert_eq!(events[0]["id"], 9);

    // Agent logs: operations with stream events, stats, filters.
    let ops = wait_for(
        &app,
        "/api/agents/history?hydrate=true&operation=SendStreamingMessage",
        |v| v["logs"].as_array().is_some_and(|a| !a.is_empty()),
    )
    .await;
    let op = &ops["logs"][0];
    assert_eq!(op["agent_name"], "research");
    assert_eq!(op["task_state"], "completed");
    assert_eq!(op["context_id"], "ctx-2");
    assert_eq!(op["events"].as_array().unwrap().len(), 3);
    assert_eq!(op["virtual_key_id"], vk1_id.as_str());
    let (_, hist, _) = call(
        &app,
        "GET",
        "/api/agents/history?record_kind=request&agent_name=research",
        None,
        &[],
    )
    .await;
    assert!(
        hist["pagination"]["total_count"].as_i64().unwrap() >= 4,
        "{hist}"
    );
    let id = hist["logs"][0]["id"].as_str().unwrap().to_string();
    let (s, detail, _) = call(&app, "GET", &format!("/api/agents/history/{id}"), None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(detail["id"], id.as_str());
    let (_, stats, _) = call(&app, "GET", "/api/agents/history/stats", None, &[]).await;
    assert!(stats["error_count"].as_i64().unwrap() >= 1);
    let (_, top, _) = call(&app, "GET", "/api/agents/history/top-agents", None, &[]).await;
    assert_eq!(top["agents"][0]["agent_name"], "research");
    let (_, fd, _) = call(
        &app,
        "GET",
        "/api/agents/history/filterdata?dimensions=virtual_keys",
        None,
        &[],
    )
    .await;
    assert!(
        fd["virtual_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "granted")
    );
    let (s, _, _) = call(&app, "GET", "/api/agents/history/histogram?start_time=2026-01-01T00:00:00Z&end_time=2026-01-01T01:00:00Z", None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = call(
        &app,
        "DELETE",
        "/api/agents/history",
        Some(json!({"ids": [id]})),
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Push relay: create through the gateway, agent pushes, gateway delivers.
    let gw = super::gateway(&state).await.unwrap();
    gw.set_allow_private_push_callbacks(true);
    let create = json!({"jsonrpc": "2.0", "id": "p1", "method": "CreateTaskPushNotificationConfig",
        "params": {"taskId": "task-1", "id": "cfg-1", "url": format!("{base}/callback"), "token": "client-token",
                   "authentication": {"scheme": "Bearer", "credentials": "cb-secret"}}});
    let (_, r, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(create),
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    assert_eq!(r["result"]["url"], format!("{base}/callback"), "{r}");
    assert!(r["result"].get("token").is_none());
    let (ingress, upstream_url) = {
        let s = seen.lock().unwrap();
        (s.push_token.clone().unwrap(), s.push_url.clone().unwrap())
    };
    assert_eq!(
        upstream_url,
        "http://gw.test/agents/a2a/research/push/callback"
    );
    let (_, pc, _) = call(
        &app,
        "GET",
        "/api/agents/push-configs?agent_names=research",
        None,
        &[],
    )
    .await;
    assert_eq!(pc["total_count"], 1);
    let get = json!({"jsonrpc": "2.0", "id": "g", "method": "GetTaskPushNotificationConfig", "params": {"taskId": "task-1", "id": "cfg-1"}});
    let (_, r, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(get),
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    assert_eq!(r["result"]["authentication"]["scheme"], "Bearer");

    let event = json!({"statusUpdate": {"taskId": "task-1", "contextId": "ctx-1", "status": {"state": "completed"}}});
    let (s, _, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/push/callback",
        Some(event.clone()),
        &[("A2A-Notification-Token", "wrong")],
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/push/callback",
        Some(event),
        &[("A2A-Notification-Token", &ingress)],
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    // The background worker picks the delivery up.
    for _ in 0..200 {
        if !seen.lock().unwrap().callbacks.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    {
        let s = seen.lock().unwrap();
        assert_eq!(s.callbacks.len(), 1);
        assert_eq!(s.callbacks[0].0.as_deref(), Some("client-token"));
        assert_eq!(s.callbacks[0].1.as_deref(), Some("Bearer cb-secret"));
    }
    wait_for(&app, "/api/agents/history?operation=push_delivery", |v| {
        v["logs"].as_array().is_some_and(|a| !a.is_empty())
    })
    .await;

    let del = json!({"jsonrpc": "2.0", "id": "d", "method": "DeleteTaskPushNotificationConfig", "params": {"taskId": "task-1", "id": "cfg-1"}});
    let (_, r, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(del),
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    assert!(r.get("result").is_some(), "{r}");
    let (_, pc, _) = call(&app, "GET", "/api/agents/push-configs", None, &[]).await;
    assert_eq!(pc["total_count"], 0);

    // Update (masked secret kept), disable, delete.
    let mut upd = created.clone();
    upd["enabled"] = json!(false);
    let (s, u, _) = call(&app, "PUT", "/api/agents/research", Some(upd), &[]).await;
    assert_eq!(s, StatusCode::OK, "{u}");
    assert_eq!(u["enabled"], false);
    let stored = gw.get("research").await.unwrap();
    assert_eq!(
        stored.runtime_auth.unwrap().headers["X-Agent-Key"].resolve(),
        "agent-secret-123"
    );
    let (s, _, _) = call(
        &app,
        "POST",
        "/agents/a2a/research/json-rpc",
        Some(send.clone()),
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = call(&app, "DELETE", "/api/agents/research", None, &[]).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _, _) = call(&app, "GET", "/api/agents/research", None, &[]).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn gateway_disabled_without_external_url() {
    let logs = ogr_framework::logstore::LogStore::open_memory()
        .await
        .unwrap();
    let state = crate::state::test_state(Some(logs)).await;
    let app = crate::server::router(state);
    let (s, _, _) = call(
        &app,
        "GET",
        "/agents/a2a/x/.well-known/agent-card.json",
        None,
        &[],
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    let (s, v, _) = call(&app, "GET", "/api/agents", None, &[]).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["count"], 0);
}
