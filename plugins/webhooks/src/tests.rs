//! Delivery tests against a local mock receiver.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Router, body::Bytes, extract::State, http::HeaderMap, http::StatusCode, routing::post};
use serde_json::{Value, json};

use super::*;

#[derive(Clone, Default)]
struct Receiver {
    hits: Arc<Mutex<Vec<(HeaderMap, Bytes)>>>,
    /// Status codes to answer with, in order; 200 once exhausted.
    script: Arc<Mutex<Vec<u16>>>,
}

async fn receive(State(r): State<Receiver>, headers: HeaderMap, body: Bytes) -> StatusCode {
    r.hits.lock().unwrap().push((headers, body));
    let next = {
        let mut s = r.script.lock().unwrap();
        if s.is_empty() { 200 } else { s.remove(0) }
    };
    StatusCode::from_u16(next).unwrap()
}

async fn receiver(script: Vec<u16>) -> (String, Receiver) {
    let r = Receiver {
        script: Arc::new(Mutex::new(script)),
        ..Default::default()
    };
    let app = Router::new()
        .route("/hook", post(receive))
        .with_state(r.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}/hook"), r)
}

async fn service() -> (Arc<WebhookService>, Arc<AsyncJobs>) {
    let db = ogr_framework::db::open_memory().await.unwrap();
    let s = WebhookService::new(db.clone());
    s.bootstrap(None).await.unwrap();
    (s, AsyncJobs::new(db))
}

fn req(url: &str, extra: Value) -> EndpointRequest {
    let mut v = json!({
        "name": "orders", "url": url, "events": [EVENT_COMPLETED, EVENT_FAILED],
        "allow_private_network": true, "headers": {"Authorization": "Bearer r3c"},
    });
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    serde_json::from_value(v).unwrap()
}

async fn wait_for<F: Fn() -> bool>(f: F) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("condition not met in time");
}

async fn finished_job(jobs: &AsyncJobs, endpoint_id: &str) -> AsyncJob {
    jobs.create(&AsyncJob {
        id: "job-1".into(),
        status: jobs::STATUS_PENDING.into(),
        request_id: "req-1".into(),
        request_type: "chat_completion".into(),
        webhook_endpoint_id: Some(endpoint_id.into()),
        result_ttl: 3600,
        created_at: jobs::now_str(),
        ..Default::default()
    })
    .await
    .unwrap();
    jobs.finish("job-1", true, 200, r#"{"id":"chatcmpl-1"}"#)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn signed_delivery_reaches_receiver() {
    let (url, rx) = receiver(vec![]).await;
    let (svc, jobs) = service().await;
    let (ep, secret) = svc
        .create(&req(&url, json!({"include_response": true})))
        .await
        .unwrap();
    let job = finished_job(&jobs, &ep.id).await;
    svc.enqueue_job_event(&job).await;
    wait_for(|| !rx.hits.lock().unwrap().is_empty()).await;

    let (h, body) = rx.hits.lock().unwrap()[0].clone();
    let id = h["webhook-id"].to_str().unwrap();
    let ts: i64 = h["webhook-timestamp"].to_str().unwrap().parse().unwrap();
    let sig = h["webhook-signature"].to_str().unwrap();
    assert!(signer::verify(&secret, id, ts, &body, sig));
    assert_eq!(h["authorization"], "Bearer r3c");
    assert_eq!(h["x-ogr-event"], EVENT_COMPLETED);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["event"], EVENT_COMPLETED);
    assert_eq!(v["data"]["job_id"], "job-1");
    assert_eq!(v["data"]["status"], "completed");
    assert_eq!(v["data"]["response"]["id"], "chatcmpl-1");
    assert_eq!(v["data"]["result_url"], "/v1/async/chat/completions/job-1");

    // History records the attempt; the endpoint's counters reset.
    let mut hist = vec![];
    for _ in 0..100 {
        hist = svc
            .search_deliveries(&DeliveryFilter::default(), 25, 0)
            .await
            .unwrap()
            .0;
        if !hist.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(hist[0].outcome, OUTCOME_DELIVERED);
    assert_eq!(hist[0].request_id, "req-1");
    assert_eq!(hist[0].webhook_id, id);
}

#[tokio::test]
async fn retries_reuse_webhook_id_then_deliver() {
    let (url, rx) = receiver(vec![503]).await;
    let (svc, jobs) = service().await;
    let (ep, _) = svc
        .create(&req(&url, json!({"retry_backoff_initial_seconds": 1})))
        .await
        .unwrap();
    let job = finished_job(&jobs, &ep.id).await;
    svc.enqueue_job_event(&job).await;
    // The retry is due ~1s later; the 5s poll (or a wake) picks it up.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    svc.wake();
    wait_for(|| rx.hits.lock().unwrap().len() >= 2).await;
    let hits = rx.hits.lock().unwrap().clone();
    assert_eq!(hits[0].0["webhook-id"], hits[1].0["webhook-id"]);

    let filter = DeliveryFilter {
        status_class: vec!["5xx".into()],
        ..Default::default()
    };
    let mut found = vec![];
    for _ in 0..100 {
        let (d, total) = svc.search_deliveries(&filter, 25, 0).await.unwrap();
        if d.len() == 2 {
            assert_eq!(total, 1, "one delivery run");
            found = d;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The whole run is returned (both attempts), newest first.
    assert_eq!(found[0].outcome, OUTCOME_DELIVERED);
    assert_eq!(found[1].outcome, OUTCOME_RETRYABLE);
    assert_eq!(found[1].status_code, 503);
}

#[tokio::test]
async fn permanent_failure_is_not_retried_and_counts() {
    let (url, rx) = receiver(vec![400]).await;
    let (svc, jobs) = service().await;
    let (ep, _) = svc.create(&req(&url, json!({}))).await.unwrap();
    let job = finished_job(&jobs, &ep.id).await;
    svc.enqueue_job_event(&job).await;
    wait_for(|| rx.hits.lock().unwrap().len() == 1).await;
    for _ in 0..100 {
        let ep = svc.get(&ep.id).await.unwrap().unwrap();
        if ep.consecutive_failures == 1 {
            assert!(ep.last_failure_at.is_some());
            let (d, _) = svc
                .search_deliveries(&DeliveryFilter::default(), 25, 0)
                .await
                .unwrap();
            assert_eq!(d[0].outcome, OUTCOME_PERMANENT);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("failure not recorded");
}

#[tokio::test]
async fn unsubscribed_or_disabled_endpoints_get_nothing() {
    let (url, rx) = receiver(vec![]).await;
    let (svc, jobs) = service().await;
    let (ep, _) = svc
        .create(&req(&url, json!({"events": [EVENT_FAILED]})))
        .await
        .unwrap();
    let job = finished_job(&jobs, &ep.id).await;
    svc.enqueue_job_event(&job).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rx.hits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn test_delivery_and_crud() {
    let (url, rx) = receiver(vec![]).await;
    let (svc, _) = service().await;
    let (ep, secret) = svc.create(&req(&url, json!({}))).await.unwrap();
    // Names are unique.
    assert!(matches!(
        svc.create(&req(&url, json!({}))).await,
        Err(WebhookError::Conflict(_))
    ));
    let r = svc.deliver_test(&ep, EVENT_FAILED).await;
    assert_eq!(r.status_code, 200);
    let (h, body) = rx.hits.lock().unwrap()[0].clone();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["data"]["status"], "failed");
    assert!(v["data"]["job_id"].as_str().unwrap().starts_with("test-"));
    let ts: i64 = h["webhook-timestamp"].to_str().unwrap().parse().unwrap();
    assert!(signer::verify(
        &secret,
        h["webhook-id"].to_str().unwrap(),
        ts,
        &body,
        h["webhook-signature"].to_str().unwrap()
    ));

    let (rotated, new_secret) = svc.rotate_secret(&ep.id).await.unwrap();
    assert_ne!(new_secret, secret);
    assert_eq!(rotated.id, ep.id);

    let (list, total) = svc
        .list(&EndpointFilter {
            search: Some("ORD".into()),
            limit: 25,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!((list.len(), total), (1, 1));
    svc.delete(&ep.id).await.unwrap();
    assert!(matches!(
        svc.delete(&ep.id).await,
        Err(WebhookError::NotFound)
    ));
}

#[tokio::test]
async fn http_requires_private_network_flag_and_https_policy() {
    let (svc, _) = service().await;
    let e = svc
        .create(&req(
            "http://127.0.0.1:1/x",
            json!({"allow_private_network": false}),
        ))
        .await;
    assert!(matches!(e, Err(WebhookError::Invalid(m)) if m.contains("https")));
    // A strict endpoint is refused loopback at delivery time.
    let ep = Endpoint {
        url: "https://127.0.0.1:1/x".into(),
        secret: signer::generate_secret(),
        ..Default::default()
    };
    let r = deliver(&ep, EVENT_COMPLETED, "id", b"{}", 1).await;
    assert_eq!(r.status_code, 0);
    assert!(r.error.contains("private"), "{}", r.error);
}

#[tokio::test]
async fn config_json_reconcile_by_name() {
    let db = ogr_framework::db::open_memory().await.unwrap();
    let svc = WebhookService::new(db);
    let cfg = json!({"webhooks": [
        {"name": "cfg", "url": "http://127.0.0.1:9/h", "events": ["async_job.completed"],
         "allow_private_network": true, "secret": "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw"},
        {"name": "bad", "url": "", "events": []}
    ], "client": {"webhook_config": {"delivery_history_retention_days": 7}}});
    svc.bootstrap(Some(&cfg)).await.unwrap();
    let ep = svc.get_by_name("cfg").await.unwrap().unwrap();
    assert_eq!(ep.secret, "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw");
    assert!(svc.get_by_name("bad").await.unwrap().is_none());
    assert_eq!(*svc.retention_days.lock().unwrap(), 7);
    // Re-running is idempotent.
    svc.reconcile_config(cfg["webhooks"].as_array().unwrap())
        .await;
    assert_eq!(svc.get_by_name("cfg").await.unwrap().unwrap(), ep);
}

#[test]
fn classify_matches_bifrost() {
    assert_eq!(classify(204), OUTCOME_DELIVERED);
    assert_eq!(classify(0), OUTCOME_RETRYABLE);
    assert_eq!(classify(408), OUTCOME_RETRYABLE);
    assert_eq!(classify(429), OUTCOME_RETRYABLE);
    assert_eq!(classify(502), OUTCOME_RETRYABLE);
    assert_eq!(classify(404), OUTCOME_PERMANENT);
}
