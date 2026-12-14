//! HTTP-level async inference tests: the gateway runs against a mock
//! OpenAI-compatible upstream; webhook deliveries go to a mock receiver.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use ogr_core::{ProviderConfig, ProviderRegistry};
use serde_json::{Value, json};

use crate::state::SharedState;

async fn mock_chat(body: Bytes) -> Response {
    let req: Value = serde_json::from_slice(&body).unwrap();
    let model = req["model"].as_str().unwrap_or_default().to_string();
    if model == "fail" {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":{"message":"slow down","type":"rate_limit"}})),
        )
            .into_response();
    }
    if model == "slow" {
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    Json(json!({"id":"chatcmpl-1","object":"chat.completion","created":1,"model":model,
        "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}))
    .into_response()
}

async fn mock_embeddings(body: Bytes) -> Json<Value> {
    let req: Value = serde_json::from_slice(&body).unwrap();
    Json(
        json!({"object":"list","model":req["model"],"data":[{"object":"embedding","index":0,"embedding":[0.5]}],
               "usage":{"prompt_tokens":1,"total_tokens":1}}),
    )
}

pub(crate) async fn spawn(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

/// A gateway with an `openai` provider pointing at the mock upstream.
pub(crate) async fn gateway() -> (String, SharedState) {
    let upstream = spawn(
        Router::new()
            .route("/v1/chat/completions", axum::routing::post(mock_chat))
            .route("/v1/embeddings", axum::routing::post(mock_embeddings)),
    )
    .await;
    let state = crate::state::test_state(None).await;
    let mut reg = ProviderRegistry::default();
    let cfg: ProviderConfig = serde_json::from_value(
        json!({"keys":[{"id":"k1","value":"sk-test","models":[]}],"network_config":{"base_url": upstream}}),
    )
    .unwrap();
    reg.insert(
        "openai",
        ogr_providers::create("openai", &cfg).unwrap(),
        cfg,
    );
    state.engine.set_providers(reg);
    state.engine.add_plugin(state.governance.clone());
    state.webhooks.bootstrap(None).await.unwrap();
    state.async_jobs.ensure_schema().await.unwrap();
    let url = spawn(crate::server::router(state.clone())).await;
    (url, state)
}

fn http() -> reqwest::Client {
    reqwest::Client::new()
}

async fn post(url: &str, body: Value, headers: &[(&str, &str)]) -> (u16, Value) {
    let mut r = http().post(url).json(&body);
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.send().await.unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

async fn get(url: &str, headers: &[(&str, &str)]) -> (u16, Value) {
    let mut r = http().get(url);
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.send().await.unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

fn chat(model: &str) -> Value {
    json!({"model": model, "messages": [{"role":"user","content":"hello"}]})
}

async fn until_terminal(url: &str, headers: &[(&str, &str)]) -> Value {
    for _ in 0..200 {
        let (code, v) = get(url, headers).await;
        if code == 200 {
            return v;
        }
        assert_eq!(code, 202, "{v}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job did not finish");
}

fn secs_between(a: &Value, b: &Value) -> i64 {
    let p = |v: &Value| chrono::DateTime::parse_from_rfc3339(v.as_str().unwrap()).unwrap();
    (p(b) - p(a)).num_seconds()
}

#[tokio::test]
async fn chat_submit_poll_complete() {
    let (gw, _) = gateway().await;
    let (code, sub) = post(
        &format!("{gw}/v1/async/chat/completions"),
        chat("openai/slow"),
        &[],
    )
    .await;
    assert_eq!(code, 202, "{sub}");
    assert_eq!(sub["status"], "pending");
    let id = sub["id"].as_str().unwrap().to_string();
    assert_eq!(id.split('-').count(), 5);
    assert!(sub["created_at"].is_string());

    let poll = format!("{gw}/v1/async/chat/completions/{id}");
    let (code, v) = get(&poll, &[]).await;
    assert_eq!(code, 202);
    assert!(matches!(
        v["status"].as_str(),
        Some("pending" | "processing")
    ));

    let done = until_terminal(&poll, &[]).await;
    assert_eq!(done["status"], "completed");
    assert_eq!(done["status_code"], 200);
    assert_eq!(done["result"]["choices"][0]["message"]["content"], "hi");
    assert_eq!(
        secs_between(&done["completed_at"], &done["expires_at"]),
        3600
    );

    // Another request type, or an unknown id: 404.
    let (code, _) = get(&format!("{gw}/v1/async/embeddings/{id}"), &[]).await;
    assert_eq!(code, 404);
    let (code, v) = get(
        &format!("{gw}/v1/async/chat/completions/00000000-0000-0000-0000-000000000000"),
        &[],
    )
    .await;
    assert_eq!(code, 404);
    assert_eq!(v["error"]["message"], "job not found or expired");
    // POST on a poll path is not routed.
    let (code, _) = post(&poll, json!({}), &[]).await;
    assert!(code == 404 || code == 405, "{code}");
}

#[tokio::test]
async fn failed_job_carries_upstream_error() {
    let (gw, _) = gateway().await;
    let (_, sub) = post(
        &format!("{gw}/v1/async/chat/completions"),
        chat("openai/fail"),
        &[],
    )
    .await;
    let done = until_terminal(
        &format!(
            "{gw}/v1/async/chat/completions/{}",
            sub["id"].as_str().unwrap()
        ),
        &[],
    )
    .await;
    assert_eq!(done["status"], "failed");
    assert_eq!(done["status_code"], 429);
    assert!(
        done["error"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("slow down")
    );
    assert!(done.get("result").is_none());
}

#[tokio::test]
async fn other_operations_and_ttl_header() {
    let (gw, _) = gateway().await;
    // Custom TTL.
    let (code, sub) = post(
        &format!("{gw}/v1/async/embeddings"),
        json!({"model":"openai/text-embedding-3-small","input":"hi"}),
        &[("x-ogr-async-job-result-ttl", "120")],
    )
    .await;
    assert_eq!(code, 202, "{sub}");
    let done = until_terminal(
        &format!("{gw}/v1/async/embeddings/{}", sub["id"].as_str().unwrap()),
        &[],
    )
    .await;
    assert_eq!(done["result"]["data"][0]["embedding"][0], 0.5);
    assert_eq!(
        secs_between(&done["completed_at"], &done["expires_at"]),
        120
    );

    // Invalid, zero and negative TTLs fall back to the default.
    for ttl in ["abc", "0", "-5"] {
        let (_, sub) = post(
            &format!("{gw}/v1/async/completions"),
            json!({"model":"openai/gpt-3.5-turbo-instruct","prompt":"hi"}),
            &[("x-ogr-async-job-result-ttl", ttl)],
        )
        .await;
        let done = until_terminal(
            &format!("{gw}/v1/async/completions/{}", sub["id"].as_str().unwrap()),
            &[],
        )
        .await;
        assert_eq!(done["result"]["object"], "text_completion");
        assert_eq!(
            secs_between(&done["completed_at"], &done["expires_at"]),
            3600
        );
    }

    let (code, sub) = post(
        &format!("{gw}/v1/async/responses"),
        json!({"model":"openai/gpt-4o-mini","input":"hi"}),
        &[],
    )
    .await;
    assert_eq!(code, 202);
    let done = until_terminal(
        &format!("{gw}/v1/async/responses/{}", sub["id"].as_str().unwrap()),
        &[],
    )
    .await;
    assert_eq!(done["status"], "completed");
    assert_eq!(done["result"]["object"], "response");
}

#[tokio::test]
async fn validation_rejects_before_queueing() {
    let (gw, state) = gateway().await;
    let cases = [
        (
            "/v1/async/chat/completions",
            json!({"model":"openai/x","messages":[{"role":"user","content":"a"}],"stream":true}),
        ),
        (
            "/v1/async/responses",
            json!({"model":"openai/x","input":"a","stream":true}),
        ),
        (
            "/v1/async/completions",
            json!({"model":"openai/x","prompt":"a","stream":true}),
        ),
        (
            "/v1/async/chat/completions",
            json!({"messages":[{"role":"user","content":"a"}]}),
        ),
        ("/v1/async/embeddings", json!({"input":"a"})),
        ("/v1/async/chat/completions", json!({"model":"openai/x"})),
    ];
    for (path, body) in cases {
        let (code, v) = post(&format!("{gw}{path}"), body, &[]).await;
        assert_eq!(code, 400, "{path}: {v}");
    }
    let r = http()
        .post(format!("{gw}/v1/async/chat/completions"))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    let (_, total) = state
        .async_jobs
        .list(&ogr_webhooks::JobFilter {
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(total, 0);
}

#[tokio::test]
async fn virtual_key_scoping() {
    let (gw, _) = gateway().await;
    let mk = |name: &'static str| {
        let gw = gw.clone();
        async move {
            let (code, v) = post(
                &format!("{gw}/api/governance/virtual-keys"),
                json!({"name": name, "allow_all_providers": true}),
                &[],
            )
            .await;
            assert!(code == 200 || code == 201, "{v}");
            v["virtual_key"]["value"].as_str().unwrap().to_string()
        }
    };
    let vk1 = mk("one").await;
    let vk2 = mk("two").await;

    let (code, v) = post(
        &format!("{gw}/v1/async/chat/completions"),
        chat("openai/gpt"),
        &[("x-ogr-vk", "sk-ogr-nonexistent")],
    )
    .await;
    assert_eq!(code, 400, "{v}");

    let (_, sub) = post(
        &format!("{gw}/v1/async/chat/completions"),
        chat("openai/gpt"),
        &[("x-ogr-vk", &vk1)],
    )
    .await;
    let poll = format!(
        "{gw}/v1/async/chat/completions/{}",
        sub["id"].as_str().unwrap()
    );
    let bearer = format!("Bearer {vk1}");
    let done = until_terminal(&poll, &[("authorization", &bearer)]).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(get(&poll, &[("x-ogr-vk", &vk2)]).await.0, 404);
    assert_eq!(get(&poll, &[]).await.0, 404);
    assert_eq!(get(&poll, &[("x-api-key", &vk1)]).await.0, 200);

    // A job submitted without a key can be polled by anyone.
    let (_, sub) = post(
        &format!("{gw}/v1/async/chat/completions"),
        chat("openai/gpt"),
        &[],
    )
    .await;
    let poll = format!(
        "{gw}/v1/async/chat/completions/{}",
        sub["id"].as_str().unwrap()
    );
    let (code, _) = get(&poll, &[("x-ogr-vk", &vk2)]).await;
    assert!(code == 200 || code == 202);
}

#[derive(Clone, Default)]
struct Hits(Arc<Mutex<Vec<(HeaderMap, Bytes)>>>);

async fn receive(State(h): State<Hits>, headers: HeaderMap, body: Bytes) -> StatusCode {
    h.0.lock().unwrap().push((headers, body));
    StatusCode::NO_CONTENT
}

#[tokio::test]
async fn webhook_fires_on_completion_with_valid_signature() {
    let (gw, state) = gateway().await;
    let hits = Hits::default();
    let rx = spawn(
        Router::new()
            .route("/hook", axum::routing::post(receive))
            .with_state(hits.clone()),
    )
    .await;
    // Private-network endpoints need dashboard auth over the API; the service
    // is the config.json path.
    let req: ogr_webhooks::EndpointRequest = serde_json::from_value(json!({
        "name": "order-events", "url": format!("{rx}/hook"),
        "events": ["async_job.completed", "async_job.failed"], "allow_private_network": true,
        "include_response": true
    }))
    .unwrap();
    let (ep, secret) = state.webhooks.create(&req).await.unwrap();

    let (code, v) = post(
        &format!("{gw}/v1/async/chat/completions"),
        chat("openai/gpt"),
        &[("x-ogr-async-webhook", "nope")],
    )
    .await;
    assert_eq!(code, 400);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown webhook endpoint")
    );

    let (code, sub) = post(
        &format!("{gw}/v1/async/chat/completions"),
        chat("openai/gpt"),
        &[("x-ogr-async-webhook", "order-events")],
    )
    .await;
    assert_eq!(code, 202);
    let job_id = sub["id"].as_str().unwrap().to_string();
    for _ in 0..200 {
        if !hits.0.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let (h, body) = hits
        .0
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("no delivery");
    let ts: i64 = h["webhook-timestamp"].to_str().unwrap().parse().unwrap();
    assert!(ogr_webhooks::signer::verify(
        &secret,
        h["webhook-id"].to_str().unwrap(),
        ts,
        &body,
        h["webhook-signature"].to_str().unwrap(),
    ));
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["event"], "async_job.completed");
    assert_eq!(v["data"]["job_id"], job_id);
    assert_eq!(v["data"]["request_type"], "chat_completion");
    assert_eq!(
        v["data"]["result_url"],
        format!("/v1/async/chat/completions/{job_id}")
    );
    assert_eq!(v["data"]["response"]["id"], "chatcmpl-1");

    // Delivery history over the management API.
    let mut found = Value::Null;
    for _ in 0..100 {
        let (_, d) = get(&format!("{gw}/api/webhooks/{}/deliveries", ep.id), &[]).await;
        if d["deliveries"].as_array().is_some_and(|a| !a.is_empty()) {
            found = d;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found["deliveries"][0]["outcome"], "delivered");
    assert_eq!(found["deliveries"][0]["async_job_id"], job_id);
    assert_eq!(found["pagination"]["total_count"], 1);
}

#[tokio::test]
async fn admin_api_lists_gets_and_deletes_jobs() {
    let (gw, _) = gateway().await;
    let (_, sub) = post(
        &format!("{gw}/v1/async/chat/completions"),
        chat("openai/gpt"),
        &[],
    )
    .await;
    let id = sub["id"].as_str().unwrap();
    until_terminal(&format!("{gw}/v1/async/chat/completions/{id}"), &[]).await;
    let (code, list) = get(&format!("{gw}/api/async-jobs?status=completed"), &[]).await;
    assert_eq!(code, 200);
    assert_eq!(list["total_count"], 1);
    assert_eq!(list["jobs"][0]["request_type"], "chat_completion");
    assert!(list["jobs"][0].get("result").is_none());
    let (code, one) = get(&format!("{gw}/api/async-jobs/{id}"), &[]).await;
    assert_eq!(code, 200);
    assert_eq!(one["result"]["id"], "chatcmpl-1");
    let r = http()
        .delete(format!("{gw}/api/async-jobs/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(get(&format!("{gw}/api/async-jobs/{id}"), &[]).await.0, 404);
}
