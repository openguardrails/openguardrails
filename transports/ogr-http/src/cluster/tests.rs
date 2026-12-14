//! Several gateway nodes in one process, on ephemeral localhost ports.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::config::ClusterConfig;
use super::discovery::Static;
use super::*;

const SECRET: &str = "test-cluster-secret-0123456789";

struct Node {
    state: SharedState,
    app: Router,
    c: Arc<Cluster>,
}

async fn base_state(logs: bool) -> SharedState {
    let logs = if logs {
        Some(
            ogr_framework::logstore::LogStore::open_memory()
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let state = crate::state::test_state(logs).await;
    crate::handlers::rbac::bootstrap(&state).await.unwrap();
    state.governance.reload().await.unwrap();
    state
}

fn cfg(id: &str, region: &str, peers: &[String], extra: Value) -> ClusterConfig {
    let mut v = json!({
        "enabled": true, "node_id": id, "region": region, "secret": SECRET,
        "bind_address": "127.0.0.1", "peers": peers,
        "gossip": {"interval_ms": 50, "config": {"timeout_seconds": 1, "success_threshold": 2, "failure_threshold": 2}},
        "sync": {"usage_interval_ms": 50, "state_interval_seconds": 1, "replicate_interval_ms": 50, "anti_entropy_seconds": 1},
    });
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, x) in e {
            o.insert(k.clone(), x.clone());
        }
    }
    serde_json::from_value(v).unwrap()
}

async fn launch(ids: &[(&str, &str)], extra: Value) -> Vec<Node> {
    launch_with(ids, extra, false).await
}

/// Nodes with a request log store each.
async fn launch_with(ids: &[(&str, &str)], extra: Value, logs: bool) -> Vec<Node> {
    let mut listeners = Vec::new();
    for _ in ids {
        listeners.push(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    }
    let addrs: Vec<String> = listeners
        .iter()
        .map(|l| l.local_addr().unwrap().to_string())
        .collect();
    let mut nodes = Vec::new();
    for (i, ((id, region), l)) in ids.iter().zip(listeners).enumerate() {
        let peers: Vec<String> = addrs
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, a)| a.clone())
            .collect();
        let state = base_state(logs).await;
        let app = crate::server::router(state.clone());
        let raw = cfg(id, region, &peers, extra.clone());
        let s = raw.settings().unwrap();
        let c = Cluster::launch(
            &state,
            app.clone(),
            raw,
            s,
            l,
            vec![Box::new(Static(peers))],
        )
        .await
        .unwrap();
        nodes.push(Node { state, app, c });
    }
    nodes
}

macro_rules! eventually {
    ($what:expr, $cond:expr) => {{
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if $cond {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {}", $what);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }};
}

fn alive(c: &Cluster) -> usize {
    c.members
        .lock()
        .unwrap()
        .members
        .values()
        .filter(|m| m.state == MState::Alive)
        .count()
}

fn state_of(c: &Cluster, id: &str) -> Option<MState> {
    c.members.lock().unwrap().members.get(id).map(|m| m.state)
}

async fn formed(nodes: &[Node]) {
    let n = nodes.len() - 1;
    eventually!("cluster formation", nodes.iter().all(|x| alive(&x.c) == n));
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value, HeaderMap) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        headers,
    )
}

async fn stop_all(nodes: &[Node]) {
    for n in nodes {
        n.c.shutdown(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn static_peers_join_and_elect_a_leader() {
    let nodes = launch(
        &[("node-c", "us"), ("node-a", "eu"), ("node-b", "us")],
        Value::Null,
    )
    .await;
    formed(&nodes).await;
    eventually!(
        "leader agreement",
        nodes.iter().all(|n| n.c.leader() == "node-a")
    );
    assert!(nodes[1].c.is_leader());
    assert!(!nodes[0].c.is_leader() && !nodes[2].c.is_leader());
    // Regional leaders: node-b leads us, node-a leads eu.
    let st = nodes[0].c.status_json();
    assert_eq!(st["regional_leader"], "node-b");
    assert_eq!(st["cluster_health"], "HEALTHY");
    assert_eq!(
        (st["members"].as_u64(), st["healthy_members"].as_u64()),
        (Some(3), Some(3))
    );
    // Addresses were learned from the static list; RTTs are measured.
    let nodes_v = nodes[0].c.nodes_json();
    assert_eq!(nodes_v["nodes"].as_array().unwrap().len(), 3);
    assert!(
        nodes_v["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["node_id"] == "node-a" && n["is_leader"] == true)
    );
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gossip_spreads_membership_from_one_seed() {
    // c knows only a; b knows only a: they find each other through a.
    let la = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_addr = la.local_addr().unwrap().to_string();
    let mut nodes = Vec::new();
    for (id, l, peers) in [
        ("node-a", Some(la), vec!["127.0.0.1:9".to_string()]),
        ("node-b", None, vec![a_addr.clone()]),
        ("node-c", None, vec![a_addr.clone()]),
    ] {
        let l = match l {
            Some(l) => l,
            None => tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        };
        let state = base_state(false).await;
        let app = crate::server::router(state.clone());
        let raw = cfg(id, "x", &peers, Value::Null);
        let c = Cluster::launch(
            &state,
            app.clone(),
            raw.clone(),
            raw.settings().unwrap(),
            l,
            vec![Box::new(Static(peers))],
        )
        .await
        .unwrap();
        nodes.push(Node { state, app, c });
    }
    eventually!(
        "b and c meet",
        state_of(&nodes[1].c, "node-c") == Some(MState::Alive)
            && state_of(&nodes[2].c, "node-b") == Some(MState::Alive)
    );
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failure_detection_failover_and_graceful_leave() {
    let nodes = launch(
        &[("node-a", "eu"), ("node-b", "eu"), ("node-c", "eu")],
        Value::Null,
    )
    .await;
    formed(&nodes).await;
    eventually!("leader a", nodes.iter().all(|n| n.c.leader() == "node-a"));
    // Crash the leader (no leave message).
    let t0 = Instant::now();
    nodes[0].c.shutdown(false).await;
    eventually!(
        "a suspected",
        matches!(
            state_of(&nodes[1].c, "node-a"),
            Some(MState::Suspect | MState::Dead)
        )
    );
    eventually!(
        "a dead on b and c",
        state_of(&nodes[1].c, "node-a") == Some(MState::Dead)
            && state_of(&nodes[2].c, "node-a") == Some(MState::Dead)
    );
    eventually!(
        "failover to b",
        nodes[1].c.is_leader() && nodes[2].c.leader() == "node-b"
    );
    // timeout_seconds is 1: failover well under the 30 s Bifrost quotes.
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(nodes[1].c.health(), "DEGRADED");
    let ev = nodes[1].c.diagnostics_json().await;
    let kinds: Vec<&str> = ev["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(
        kinds.contains(&"node_dead") && kinds.contains(&"leader_changed"),
        "{kinds:?}"
    );
    // A graceful leave is seen at once.
    nodes[2].c.shutdown(true).await;
    assert_eq!(state_of(&nodes[1].c, "node-c"), Some(MState::Left));
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_writes_replicate_with_read_your_writes() {
    let nodes = launch(
        &[("node-a", "eu"), ("node-b", "eu"), ("node-c", "eu")],
        Value::Null,
    )
    .await;
    formed(&nodes).await;
    eventually!("leader a", nodes.iter().all(|n| n.c.leader() == "node-a"));
    // A write on a follower runs on the leader and is everywhere when it returns.
    let (s, v, h) = call(
        &nodes[1].app,
        "POST",
        "/api/governance/virtual-keys",
        json!({"name": "cluster-key", "rate_limit": {"request_max_limit": 5, "request_reset_duration": "1h"}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(h.get(forward::RAN_ON_HEADER).unwrap(), "node-a");
    let value = v["virtual_key"]["value"].as_str().unwrap().to_string();
    for n in &nodes {
        let (_, list, _) = call(&n.app, "GET", "/api/governance/virtual-keys", Value::Null).await;
        assert_eq!(
            list["virtual_keys"][0]["name"],
            "cluster-key",
            "{}: {list}",
            n.c.node_id()
        );
        // In-memory caches reloaded before the write returned, too.
        assert!(
            n.state.governance.find_virtual_key(&value).is_some(),
            "{}",
            n.c.node_id()
        );
    }
    assert!(nodes[1].c.stats.forwarded.load(Ordering::Relaxed) >= 1);

    // Deletes replicate as tombstones.
    let id = v["virtual_key"]["id"].as_str().unwrap().to_string();
    let (s, _, _) = call(
        &nodes[2].app,
        "DELETE",
        &format!("/api/governance/virtual-keys/{id}"),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    for n in &nodes {
        assert!(
            n.state.governance.find_virtual_key(&value).is_none(),
            "{}",
            n.c.node_id()
        );
    }

    // A write made outside the API (not forwarded) still replicates.
    nodes[2]
        .state
        .store
        .kv_set("framework_config", &json!({"marker": "from-c"}))
        .await
        .unwrap();
    for n in &nodes {
        eventually!(
            "kv on every node",
            n.state.store.kv_get("framework_config").await.unwrap()
                == Some(json!({"marker": "from-c"}))
        );
    }
    // Provider config reloads the engine on peers.
    let (s, v, _) = call(
        &nodes[0].app,
        "POST",
        "/api/providers",
        json!({"provider": "qwen", "network_config": {"base_url": "http://localhost:18101/v1"},
               "custom_provider_config": {"base_provider_type": "openai", "is_key_less": true}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for n in &nodes {
        eventually!(
            "provider on every node",
            n.state
                .store
                .list_providers()
                .await
                .unwrap()
                .iter()
                .any(|p| p.name == "qwen")
        );
    }
    eventually!("digests converge", {
        let d: Vec<String> = futures::future::join_all(nodes.iter().map(|n| n.c.repl.digest()))
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        d.iter().all(|x| *x == d[0])
    });
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anti_entropy_repairs_a_missed_change() {
    let nodes = launch(&[("node-a", "eu"), ("node-b", "eu")], Value::Null).await;
    formed(&nodes).await;
    // A versioned row the broadcast never delivered (as if b was partitioned).
    let pool = &nodes[0].state.db;
    let mut tx = pool.begin().await.unwrap();
    for q in [
        "UPDATE cluster_apply SET active = 1",
        "INSERT INTO config_kv (key, value, updated_at) VALUES ('proxy_config', '{\"missed\":true}', 'x')",
    ] {
        ogr_framework::db::sqlx::query(q)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    ogr_framework::db::sqlx::query(
        "INSERT INTO cluster_rows (tbl, pk, hlc, hash, deleted) VALUES ('config_kv', '[\"proxy_config\"]', ?, NULL, 0)",
    )
    .bind(nodes[0].c.repl.clock().now())
    .execute(&mut *tx)
    .await
    .unwrap();
    ogr_framework::db::sqlx::query("UPDATE cluster_apply SET active = 0")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    eventually!(
        "repaired on b",
        nodes[1].state.store.kv_get("proxy_config").await.unwrap() == Some(json!({"missed": true}))
    );
    let d = nodes[1].c.diagnostics_json().await;
    assert!(d["replication"]["anti_entropy_runs"].as_u64().unwrap() > 0);
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rate_limit_and_budget_hold_cluster_wide() {
    let nodes = launch(
        &[("node-a", "eu"), ("node-b", "eu"), ("node-c", "eu")],
        Value::Null,
    )
    .await;
    formed(&nodes).await;
    eventually!("leader a", nodes.iter().all(|n| n.c.leader() == "node-a"));
    let (s, v, _) = call(
        &nodes[1].app,
        "POST",
        "/api/governance/virtual-keys",
        json!({"name": "shared", "rate_limit": {"request_max_limit": 20, "request_reset_duration": "1h"},
               "budgets": [{"max_limit": 1.0, "reset_duration": "1d"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let vk = v["virtual_key"]["id"].as_str().unwrap().to_string();
    // Windows start independently on each node; counter states align them.
    for n in &nodes {
        assert!(!n.state.governance.counter_states().is_empty());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    eventually!("windows aligned", {
        let w: Vec<Vec<String>> = nodes
            .iter()
            .map(|n| {
                n.state
                    .governance
                    .counter_states()
                    .into_iter()
                    .map(|s| s.window)
                    .collect()
            })
            .collect();
        w.iter().all(|x| *x == w[0])
    });
    let chain = |n: &Node| n.state.governance.chain(Some(&vk), None, "gpt-4o");
    // 36 requests round-robin over 3 nodes against a cluster-wide limit of 20.
    let mut admitted = 0;
    for _ in 0..12 {
        for n in &nodes {
            if n.state.governance.admit(&chain(n)).is_ok() {
                admitted += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    // Eventually consistent: at most one sync interval of overshoot (one
    // request per other node here); alone, each node would admit 20.
    assert!((20..=22).contains(&admitted), "admitted {admitted}");
    for n in &nodes {
        let e = n.state.governance.admit(&chain(n)).unwrap_err();
        assert_eq!(e.status(), 429, "{}", n.c.node_id());
    }

    // Budget: spend on two nodes, refused on the third.
    nodes[0].state.governance.charge(&chain(&nodes[0]), 0, 0.6);
    nodes[1].state.governance.charge(&chain(&nodes[1]), 0, 0.5);
    eventually!(
        "spend shared",
        nodes[2]
            .state
            .governance
            .key_budget(&vk)
            .is_some_and(|b| b.0 >= 1.1 - 1e-9)
    );
    // Reset via the API (forwarded to the leader, then sent to peers): every
    // node starts over, and peers' older states do not bring the usage back.
    let (s, v, _) = call(
        &nodes[2].app,
        "POST",
        "/api/governance/usage-reset",
        json!({"virtual_key_id": vk}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    for n in &nodes {
        eventually!(
            "budget reset everywhere",
            n.state
                .governance
                .key_budget(&vk)
                .is_some_and(|b| b.0 < 1e-9)
        );
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    for n in &nodes {
        assert!(
            n.state
                .governance
                .key_budget(&vk)
                .is_some_and(|b| b.0 < 1e-9),
            "{}",
            n.c.node_id()
        );
        assert!(
            n.state.governance.admit(&chain(n)).is_ok(),
            "{}",
            n.c.node_id()
        );
    }
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leader_only_task_runs_once_and_fails_over() {
    let nodes = launch(
        &[("node-a", "eu"), ("node-b", "eu"), ("node-c", "eu")],
        Value::Null,
    )
    .await;
    formed(&nodes).await;
    eventually!("leader a", nodes.iter().all(|n| n.c.leader() == "node-a"));
    let runs: Vec<Arc<AtomicUsize>> = nodes
        .iter()
        .map(|_| Arc::new(AtomicUsize::new(0)))
        .collect();
    for (n, r) in nodes.iter().zip(&runs) {
        let r = r.clone();
        n.c.leader_task("probe", Duration::from_millis(30), move || {
            let r = r.clone();
            async move {
                r.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        });
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let counts = |runs: &[Arc<AtomicUsize>]| {
        runs.iter()
            .map(|r| r.load(Ordering::Relaxed))
            .collect::<Vec<_>>()
    };
    let c = counts(&runs);
    assert!(c[0] > 3 && c[1] == 0 && c[2] == 0, "{c:?}");
    nodes[0].c.shutdown(false).await;
    eventually!("b takes over", runs[1].load(Ordering::Relaxed) > 0);
    let before_c = runs[2].load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        runs[2].load(Ordering::Relaxed),
        before_c,
        "c stays follower"
    );
    let d = nodes[1].c.diagnostics_json().await;
    assert!(d["leader_tasks"]["probe"]["runs"].as_u64().unwrap() > 0);
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standalone_node_api_and_invalid_config() {
    // Clustering not configured: the API reports standalone.
    let state = base_state(false).await;
    let app = crate::server::router(state.clone());
    start_with(&state, app.clone(), None).await.unwrap();
    let (s, v, _) = call(&app, "GET", "/api/cluster/status", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["enabled"], false);
    assert_eq!(v["cluster_health"], "STANDALONE");
    let (s, _, _) = call(&app, "POST", "/api/cluster/diagnostics", Value::Null).await;
    assert_eq!(s, StatusCode::CONFLICT);
    // Invalid cluster config fails startup clearly.
    let bad = json!({"cluster_config": {"enabled": true, "secret": "short"}});
    let e = start_with(&state, app, Some(&bad)).await.unwrap_err();
    assert!(e.to_string().contains("secret"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn management_api_on_a_cluster_node() {
    let nodes = launch(&[("node-a", "eu"), ("node-b", "us")], Value::Null).await;
    formed(&nodes).await;
    let app = &nodes[1].app;
    let (s, v, _) = call(app, "GET", "/api/cluster/status", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["node_id"], "node-b");
    assert_eq!(v["members"], 2);
    let (_, v, _) = call(app, "GET", "/api/cluster/nodes", Value::Null).await;
    assert_eq!(v["nodes"].as_array().unwrap().len(), 2);
    let (s, v, _) = call(app, "POST", "/api/cluster/diagnostics", Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["summary"]["acked"], 1, "{v}");
    assert!(v["results"][0]["config_in_sync"].is_boolean());
    let (_, v, _) = call(app, "GET", "/api/cluster/diagnostics", Value::Null).await;
    assert!(
        v["replication"]["tables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "governance_docs")
    );
    assert_eq!(v["last_run"]["summary"]["acked"], 1);
    let (_, v, _) = call(app, "GET", "/api/cluster/config", Value::Null).await;
    assert_eq!(v["config"]["secret"], "<redacted>");
    assert_eq!(v["effective"]["node_id"], "node-b");
    assert!(
        v["supported_discovery"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "kubernetes")
    );
    let (_, v, _) = call(app, "GET", "/health", Value::Null).await;
    assert_eq!(v["cluster_health"], "HEALTHY");
    // The cluster port's health check needs no signature.
    let r = reqwest::get(format!(
        "http://{}/cluster/v1/health",
        nodes[0].c.local_addr()
    ))
    .await
    .unwrap();
    assert_eq!(r.status(), 200);
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_versions_and_peer_auth() {
    // The old node's address does not answer, so node-a's own heartbeats to
    // it fail and reset its success streak. This test sends its heartbeats by
    // hand, so node-a's wait a minute; only its first round, which may start
    // after the first heartbeat below, can still get in between.
    let nodes = launch(
        &[("node-a", "eu")],
        json!({
            "peers": ["127.0.0.1:9"],
            "gossip": {"interval_ms": 60000, "config": {"timeout_seconds": 60, "success_threshold": 2, "failure_threshold": 2}},
        }),
    )
    .await;
    let a = &nodes[0].c;
    let addr = a.local_addr().to_string();
    let old = PeerClient::new("old-node", SECRET, Duration::from_secs(1), None).unwrap();
    // An older/newer node: fewer capabilities, a higher protocol number and
    // fields this build does not know.
    let hb = json!({
        "proto": 99,
        "from": {"node_id": "old-node", "region": "eu", "version": "v0.0.1", "capabilities": ["heartbeat:v1"],
                 "addr": "127.0.0.1:9", "instance": "i1", "from_the_future": true},
        "members": [], "leader": "old-node", "unknown_field": {"x": 1}
    });
    // Accepted: it answers, and two heartbeats in a row make the node alive.
    eventually!("old-node alive", {
        let r: Value = old
            .post(&addr, P_HEARTBEAT, &hb, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(r["from"]["node_id"], "node-a");
        a.live_peers("heartbeat:v1")
            .iter()
            .any(|p| p.node_id == "old-node")
    });
    assert!(
        a.live_peers("usage:v1").is_empty(),
        "no usage messages to a peer that cannot read them"
    );
    assert!(a.live_peers("replicate:v1").is_empty());
    let d = a.run_diagnostics().await;
    let r = d["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["node_id"] == "old-node")
        .unwrap()
        .clone();
    assert!(r["skipped"].as_str().unwrap().contains("ack:v1"), "{d}");
    // Messages a peer does not know come back as "unsupported", not failures.
    let e = old
        .post::<_, Value>(
            &addr,
            "/cluster/v1/from-the-future",
            &json!({}),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, PeerError::Unsupported), "{e}");
    // A wrong secret is refused.
    let intruder = PeerClient::new(
        "intruder",
        "not-the-cluster-secret",
        Duration::from_secs(1),
        None,
    )
    .unwrap();
    let e = intruder
        .post::<_, Value>(&addr, P_HEARTBEAT, &hb, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(matches!(e, PeerError::Status(401, _)), "{e}");
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mutual_tls_between_nodes() {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    let dir = std::env::temp_dir().join(format!("ogr-cluster-tls-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    std::fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);
    for n in ["a", "b"] {
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec![format!("node-{n}")])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        std::fs::write(dir.join(format!("{n}.pem")), cert.pem()).unwrap();
        std::fs::write(dir.join(format!("{n}.key")), key.serialize_pem()).unwrap();
    }
    let la = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lb = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (aa, ab) = (
        la.local_addr().unwrap().to_string(),
        lb.local_addr().unwrap().to_string(),
    );
    let mut nodes = Vec::new();
    for (id, l, peer, f) in [
        ("node-a", la, ab.clone(), "a"),
        ("node-b", lb, aa.clone(), "b"),
    ] {
        let tls = json!({"tls": {"enabled": true, "cert_file": dir.join(format!("{f}.pem")), "key_file": dir.join(format!("{f}.key")),
                                  "ca_file": dir.join("ca.pem")}});
        let state = base_state(false).await;
        let app = crate::server::router(state.clone());
        let raw = cfg(id, "eu", std::slice::from_ref(&peer), tls);
        let c = Cluster::launch(
            &state,
            app.clone(),
            raw.clone(),
            raw.settings().unwrap(),
            l,
            vec![Box::new(Static(vec![peer]))],
        )
        .await
        .unwrap();
        nodes.push(Node { state, app, c });
    }
    formed(&nodes).await;
    // A client without a certificate cannot get in.
    let plain = PeerClient::new("x", SECRET, Duration::from_secs(1), None).unwrap();
    assert!(
        plain
            .post::<_, Value>(&aa, P_HEARTBEAT, &json!({}), Duration::from_secs(1))
            .await
            .is_err()
    );
    stop_all(&nodes).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn feature_topics_publish_and_seed_joiners() {
    struct Holds {
        seen: Mutex<Vec<(String, Value)>>,
        mine: Vec<Value>,
    }
    impl Topic for Holds {
        fn apply(&self, from: &str, msg: Value) {
            self.seen.lock().unwrap().push((from.to_string(), msg));
        }
        fn snapshot(&self) -> Option<Vec<Value>> {
            Some(self.mine.clone())
        }
    }
    let nodes = launch(&[("node-a", "eu"), ("node-b", "eu")], Value::Null).await;
    let ha = Arc::new(Holds {
        seen: Mutex::new(Vec::new()),
        mine: vec![json!({"held": "key-1"})],
    });
    let hb = Arc::new(Holds {
        seen: Mutex::new(Vec::new()),
        mine: vec![],
    });
    nodes[0].c.register_topic("test_holds", ha.clone());
    nodes[1].c.register_topic("test_holds", hb.clone());
    // Joining: b is seeded with a's snapshot.
    formed(&nodes).await;
    eventually!(
        "snapshot seeded",
        hb.seen
            .lock()
            .unwrap()
            .iter()
            .any(|(f, m)| f == "node-a" && m["held"] == "key-1")
    );
    nodes[1]
        .c
        .publish("test_holds", json!({"released": "key-1"}));
    nodes[1].c.publish("not_registered_anywhere", json!({}));
    eventually!(
        "published",
        ha.seen
            .lock()
            .unwrap()
            .iter()
            .any(|(f, m)| f == "node-b" && m["released"] == "key-1")
    );
    assert!(nodes[0].state.cluster.is_leader() && !nodes[1].state.cluster.is_leader());
    stop_all(&nodes).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adaptive_routing_holds_are_shared() {
    use ogr_core::FailureClass;
    let nodes = launch(&[("node-a", "eu"), ("node-b", "eu")], Value::Null).await;
    let (a, b) = (&nodes[0].state.adaptive, &nodes[1].state.adaptive);
    // Held before the nodes know each other: b gets it from a's snapshot (or the publish).
    a.hold(
        "openai",
        "k0",
        "early",
        "gpt-4o",
        FailureClass::Credential,
        "bad key",
        None,
    );
    formed(&nodes).await;
    eventually!(
        "joiner seeded",
        b.hold_for("openai", "k0", "gpt-4o").is_some()
    );

    a.hold(
        "openai",
        "k1",
        "prod-1",
        "gpt-4o",
        FailureClass::Credential,
        "bad key",
        None,
    );
    eventually!(
        "hold shared",
        b.hold_for("openai", "k1", "gpt-4o").is_some()
    );
    let rec = b
        .hold_records()
        .into_iter()
        .find(|r| r.key_id == "k1")
        .unwrap();
    assert_eq!(
        (rec.provider.as_str(), rec.key_name.as_str()),
        ("openai", "prod-1")
    );
    // Released on a: released on both, and b does not echo it back.
    assert_eq!(
        a.release(Some("openai"), Some("k1"), None, "operator", true),
        1
    );
    assert!(a.hold_for("openai", "k1", "gpt-4o").is_none());
    eventually!(
        "release shared",
        b.hold_for("openai", "k1", "gpt-4o").is_none()
    );
    // And the other way round.
    assert_eq!(
        b.release(Some("openai"), Some("k0"), None, "operator", true),
        1
    );
    eventually!(
        "release from b",
        a.hold_for("openai", "k0", "gpt-4o").is_none()
    );
    assert!(a.holds_now().is_empty() && b.holds_now().is_empty());
    stop_all(&nodes).await;
}

/// Request logs are node-local: an outcome posted to any node runs on the node that holds
/// the log, and its learning counts reach every node. Reading it back works anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn routing_outcomes_run_where_the_log_is() {
    let nodes = launch_with(
        &[("node-a", "eu"), ("node-b", "eu"), ("node-c", "eu")],
        Value::Null,
        true,
    )
    .await;
    formed(&nodes).await;
    eventually!("leader a", nodes.iter().all(|n| n.c.leader() == "node-a"));
    let (s, v, _) = call(
        &nodes[0].app,
        "POST",
        "/api/governance/routing-rules",
        json!({"name": "pick", "cel_expression": "model == \"auto\"",
               "targets": [{"provider": "openai", "model": "gpt-4o-mini", "weight": 1},
                           {"provider": "openai", "model": "gpt-4o", "weight": 1}],
               "learning": {"mode": "observe"}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let subject = format!("rule:{}", v["rule"]["id"].as_str().unwrap());
    for n in &nodes {
        eventually!(
            "subject on every node",
            n.state.governance.learning().subject(&subject).is_some()
        );
    }
    // The log is on node c only.
    let logs = nodes[2]
        .state
        .observability
        .get()
        .and_then(|o| o.store.clone())
        .unwrap();
    logs.insert_log(&ogr_framework::logstore::Log {
        id: "log-c".into(),
        provider: "openai".into(),
        model: "gpt-4o".into(),
        status: "success".into(),
        metadata: Some(json!({"ogr_learning": {"subject": subject,
            "candidates": ["openai/gpt-4o-mini", "openai/gpt-4o"]}})),
        timestamp: chrono::Utc::now(),
        created_at: chrono::Utc::now(),
        ..Default::default()
    })
    .await
    .unwrap();

    let body = json!({"log_id": "log-c", "outcome": "success"});
    let (s, v, h) = call(&nodes[1].app, "POST", "/api/routing/outcomes", body.clone()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["duplicate"], false);
    assert_eq!(h.get(forward::RAN_ON_HEADER).unwrap(), "node-c");
    for n in &nodes {
        eventually!(
            "counts on every node",
            n.state
                .governance
                .learning()
                .counts(&subject, "openai/gpt-4o", 0.0)
                .successes
                == 1.0
        );
    }
    // Read back, and posted again, from a node without the log.
    let (s, v, h) = call(
        &nodes[0].app,
        "GET",
        "/api/routing/outcomes/log-c",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["outcome"]["route"], "openai/gpt-4o");
    assert_eq!(h.get(forward::RAN_ON_HEADER).unwrap(), "node-c");
    let (s, v, _) = call(&nodes[0].app, "POST", "/api/routing/outcomes", body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["duplicate"], true);
    let (s, _, _) = call(
        &nodes[0].app,
        "POST",
        "/api/routing/outcomes",
        json!({"log_id": "log-c", "outcome": "failure"}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    // A log no node holds.
    let (s, v, _) = call(
        &nodes[1].app,
        "POST",
        "/api/routing/outcomes",
        json!({"log_id": "nowhere", "outcome": "success"}),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, _, _) = call(
        &nodes[1].app,
        "GET",
        "/api/routing/outcomes/nowhere",
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    stop_all(&nodes).await;
}
