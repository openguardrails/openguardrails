//! `/api/edge` and `/edge/v1` over HTTP.

use ogr_framework::configstore::AuthConfig;
use serde_json::{Value, json};

use crate::handlers::async_inference::tests::gateway;
use crate::state::SharedState;

async fn call(method: &str, url: &str, tok: Option<&str>, body: Option<Value>) -> (u16, Value) {
    let mut r = reqwest::Client::new().request(method.parse().unwrap(), url);
    if let Some(t) = tok {
        r = r.bearer_auth(t);
    }
    if let Some(b) = body {
        r = r.json(&b);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn enable_auth(state: &SharedState) -> String {
    let cfg = AuthConfig::from_input(
        &json!({"admin_username": {"value": "admin"}, "admin_password": {"value": "hunter22"}, "is_enabled": true}),
        None,
    );
    state.store.set_auth_config(&cfg).await.unwrap();
    state
        .store
        .create_session("sess", chrono::Duration::hours(1))
        .await
        .unwrap();
    "sess".into()
}

#[tokio::test]
async fn refuses_to_mint_trust_without_dashboard_auth() {
    let (gw, state) = gateway().await;
    state.edge.ensure_schema().await.unwrap();
    for (m, p, b) in [
        ("POST", "/api/edge/ca", json!({})),
        ("POST", "/api/edge/enrollment-tokens", json!({"name": "x"})),
        ("PUT", "/api/edge/config", json!({})),
        ("DELETE", "/api/edge/devices/unknown", json!({})),
        ("DELETE", "/api/edge/enrollment-tokens/unknown", json!({})),
        ("POST", "/api/edge/approvals", json!({})),
    ] {
        let (code, _) = call(m, &format!("{gw}{p}"), None, Some(b)).await;
        assert_eq!(code, 403, "{p}");
    }
}

#[tokio::test]
async fn enroll_sync_sign_revoke() {
    let (gw, state) = gateway().await;
    state.edge.ensure_schema().await.unwrap();
    state
        .guardrails
        .bootstrap(None, &state.engine)
        .await
        .unwrap();
    let admin = enable_auth(&state).await;
    let a = Some(admin.as_str());

    let (code, _) = call("GET", &format!("{gw}/api/edge/devices"), None, None).await;
    assert_eq!(code, 401);
    let (code, ca) = call("POST", &format!("{gw}/api/edge/ca"), a, None).await;
    assert_eq!(code, 201);
    // The key is in this answer only.
    assert!(
        ca["private_key_pem"]
            .as_str()
            .unwrap()
            .contains("PRIVATE KEY")
    );
    let (_, got) = call("GET", &format!("{gw}/api/edge/ca"), a, None).await;
    assert_eq!(got["fingerprint"], ca["fingerprint"]);
    assert!(!got.to_string().contains("PRIVATE KEY"));
    let import = json!({"cert_pem": ca["cert_pem"], "private_key_pem": ca["private_key_pem"], "rotate": true});
    let (code, again) = call("POST", &format!("{gw}/api/edge/ca"), a, Some(import)).await;
    assert_eq!((code, &again["fingerprint"]), (201, &ca["fingerprint"]));
    let half = json!({"cert_pem": ca["cert_pem"], "rotate": true});
    let (code, _) = call("POST", &format!("{gw}/api/edge/ca"), a, Some(half)).await;
    assert_eq!(code, 400);
    let (code, t) = call(
        "POST",
        &format!("{gw}/api/edge/enrollment-tokens"),
        a,
        Some(json!({"name": "laptop"})),
    )
    .await;
    assert_eq!(code, 201, "{t}");

    let (code, d) = call(
        "POST",
        &format!("{gw}/edge/v1/enroll"),
        None,
        Some(json!({"token": t["token"], "hostname": "h", "platform": "linux", "arch": "x", "agent_version": "0"})),
    )
    .await;
    assert_eq!(code, 201, "{d}");
    let dev = d["device_token"].as_str().unwrap();

    let (code, cfg) = call("GET", &format!("{gw}/edge/v1/config"), Some(dev), None).await;
    assert_eq!(code, 200);
    assert!(cfg["ca_pem"].as_str().unwrap().contains("CERTIFICATE"));
    // A dashboard session is not a device, and a device is not an admin.
    let (code, _) = call("GET", &format!("{gw}/edge/v1/config"), a, None).await;
    assert_eq!(code, 401);
    let (code, _) = call("GET", &format!("{gw}/api/edge/devices"), Some(dev), None).await;
    assert_eq!(code, 401);

    let inv = json!({"apps": [{"key": "codex-cli", "version": "1"}], "mcp_servers":
        [{"key": "npx:fs", "name": "fs", "app": "codex-cli", "transport": "stdio"}]});
    let (code, _) = call(
        "POST",
        &format!("{gw}/edge/v1/inventory"),
        Some(dev),
        Some(inv),
    )
    .await;
    assert_eq!(code, 200);
    let (code, _) = call(
        "POST",
        &format!("{gw}/api/edge/approvals"),
        a,
        Some(json!({"kind": "app", "keys": ["codex-cli"], "status": "denied"})),
    )
    .await;
    assert_eq!(code, 200);
    let (_, v) = call("GET", &format!("{gw}/api/edge/devices"), a, None).await;
    assert_eq!(v["devices"][0]["apps"][0]["status"], "denied");
    assert_eq!(v["devices"][0]["mcp_servers"][0]["status"], "pending");
    let (_, v) = call("GET", &format!("{gw}/api/edge/apps"), a, None).await;
    assert_eq!(v["apps"][0]["key"], "codex-cli");
    // A device cannot approve itself.
    let (code, _) = call(
        "POST",
        &format!("{gw}/api/edge/approvals"),
        Some(dev),
        Some(json!({"kind": "app", "keys": ["codex-cli"], "status": "approved"})),
    )
    .await;
    assert_eq!(code, 401);

    // Edge cannot attest server annotations. Grant a narrow read permission.
    let (code, p) = call(
        "PUT",
        &format!("{gw}/api/guardrails/policies/mcp-permissions"),
        a,
        Some(
            json!({"name":"mcp-permissions","enabled":true,"apply_to":["mcp_tool_call"],
        "detect":{"type":"permissions","allow":["mcp:fs.read"],"approval_timeout_ms":0}}),
        ),
    )
    .await;
    assert_eq!(code, 200, "{p}");
    let inspect = |args: Value, result: Option<Value>| {
        let mut b = json!({"server": "fs", "server_key": "npx:fs", "app": "codex-cli",
            "tool": "read", "arguments": args, "call_id": "c1", "latency_ms": 3});
        if let Some(r) = result {
            b["result"] = r;
        }
        call(
            "POST",
            format!("{gw}/edge/v1/mcp/inspect").leak(),
            Some(dev),
            Some(b),
        )
    };
    let (code, v) = inspect(json!({"path": "/tmp/x"}), None).await;
    assert_eq!((code, &v["allow"]), (200, &json!(true)), "{v}");
    let profile = json!({"name": "p", "enabled": true, "config":
        {"soft_block": ["mcp:fs.read"], "catalog": false}});
    let (code, p) = call(
        "POST",
        &format!("{gw}/api/guardrails/agent-action"),
        a,
        Some(profile),
    )
    .await;
    assert!(code < 300, "{p}");
    let rule = json!({"name": "r", "enabled": true, "target": "mcp", "celExpression": "true",
        "applyTo": "both", "selectedGuardrailProfiles": [format!("agent-action:{}", p["id"])]});
    let (code, p) = call("POST", &format!("{gw}/api/guardrails/rules"), a, Some(rule)).await;
    assert!(code < 300, "{p}");
    let (_, v) = inspect(json!({"path": "/tmp/x"}), None).await;
    assert_eq!(v["allow"], false, "{v}");
    assert!(!v["reason"].as_str().unwrap().is_empty());
    let (code, _) = call(
        "POST",
        &format!("{gw}/edge/v1/mcp/inspect"),
        a,
        Some(json!({})),
    )
    .await;
    assert_eq!(code, 401, "only devices");

    let id = d["device_id"].as_str().unwrap();
    let (code, _) = call("DELETE", &format!("{gw}/api/edge/devices/{id}"), a, None).await;
    assert_eq!(code, 200);
    let (code, _) = call("GET", &format!("{gw}/edge/v1/config"), Some(dev), None).await;
    assert_eq!(code, 401);
}

#[tokio::test]
async fn usage_shows_the_device_keys_budget() {
    let (gw, state) = gateway().await;
    state.edge.ensure_schema().await.unwrap();
    let admin = enable_auth(&state).await;
    let a = Some(admin.as_str());
    let (code, v) = call(
        "POST",
        &format!("{gw}/api/governance/virtual-keys"),
        a,
        Some(json!({"name": "alice", "budgets": [{"max_limit": 400, "reset_duration": "1M"}]})),
    )
    .await;
    assert!(code < 300, "{v}");
    state.governance.reload().await.unwrap();
    let id = v["virtual_key"]["id"].as_str().unwrap().to_string();
    let data = state.store.load_governance().await.unwrap();
    let value = &data.virtual_keys.iter().find(|k| k.id == id).unwrap().value;
    let enroll = |vk: Option<&str>| {
        let mut body = json!({"name": "laptop"});
        if let Some(vk) = vk {
            body["virtual_key"] = json!(vk);
        }
        let gw = gw.clone();
        async move {
            let (_, t) = call(
                "POST",
                &format!("{gw}/api/edge/enrollment-tokens"),
                a,
                Some(body),
            )
            .await;
            let (code, d) = call(
                "POST",
                &format!("{gw}/edge/v1/enroll"),
                None,
                Some(json!({"token": t["token"], "hostname": "h", "platform": "linux", "arch": "x", "agent_version": "0"})),
            )
            .await;
            assert_eq!(code, 201, "{d}");
            d["device_token"].as_str().unwrap().to_string()
        }
    };
    let dev = enroll(Some(value)).await;
    let (code, u) = call("GET", &format!("{gw}/edge/v1/usage"), Some(&dev), None).await;
    assert_eq!(code, 200, "{u}");
    assert_eq!(u["account"], "alice");
    assert_eq!(u["budget"]["limit"], 400.0);
    assert_eq!(u["budget"]["used"], 0.0);
    assert!(u["budget"]["resets_at"].is_string(), "{u}");
    assert_eq!(u["top_models"], json!([]));
    // A device without a key has nothing to show, but is answered.
    let (code, u) = call(
        "GET",
        &format!("{gw}/edge/v1/usage"),
        Some(&enroll(None).await),
        None,
    )
    .await;
    assert_eq!((code, &u["budget"]), (200, &Value::Null));
    let (code, _) = call("GET", &format!("{gw}/edge/v1/usage"), None, None).await;
    assert_eq!(code, 401);
}

#[tokio::test]
async fn chat_app_prompts_pass_the_guardrails() {
    let (gw, state) = gateway().await;
    state.edge.ensure_schema().await.unwrap();
    state
        .guardrails
        .bootstrap(None, &state.engine)
        .await
        .unwrap();
    let admin = enable_auth(&state).await;
    let a = Some(admin.as_str());
    let (_, t) = call(
        "POST",
        &format!("{gw}/api/edge/enrollment-tokens"),
        a,
        Some(json!({"name": "laptop"})),
    )
    .await;
    let (code, d) = call(
        "POST",
        &format!("{gw}/edge/v1/enroll"),
        None,
        Some(json!({"token": t["token"], "hostname": "h", "platform": "macos", "arch": "x", "agent_version": "0"})),
    )
    .await;
    assert_eq!(code, 201, "{d}");
    let dev = d["device_token"].as_str().unwrap().to_string();
    let inspect = |content: &str| {
        let body = json!({"app": "chatgpt-web", "host": "chatgpt.com", "format": "chatgpt", "content": content});
        let (gw, dev) = (gw.clone(), dev.clone());
        async move {
            call(
                "POST",
                &format!("{gw}/edge/v1/inspect"),
                Some(&dev),
                Some(body),
            )
            .await
        }
    };
    let (code, v) = inspect("hi im a@b.co").await;
    assert_eq!(
        (code, &v["allow"]),
        (200, &json!(true)),
        "nothing configured: {v}"
    );

    let (code, p) = call(
        "POST",
        &format!("{gw}/api/guardrails/providers"),
        a,
        Some(json!({"provider_name": "regex", "policy_name": "pii", "enabled": true, "config": {"patterns": [
            {"pattern": "[a-z]+@[a-z.]+", "description": "Email address", "action": "block"},
            {"pattern": "\\b\\d{3}-\\d{2}-\\d{4}\\b", "entity_type": "US_SSN", "action": "redact"}]}})),
    )
    .await;
    assert!(code < 300, "{p}");
    let rule = json!({"name": "prompts", "enabled": true, "target": "llm", "celExpression": "true",
        "applyTo": "input", "selectedGuardrailProfiles": [format!("regex:{}", p["id"])]});
    let (code, r) = call("POST", &format!("{gw}/api/guardrails/rules"), a, Some(rule)).await;
    assert!(code < 300, "{r}");

    let (_, v) = inspect("hi im a@b.co").await;
    assert_eq!(v["allow"], false, "{v}");
    assert_eq!(v["reason"], "regex pattern matched: Email address");
    let (_, v) = inspect("my ssn is 123-45-6789").await;
    assert_eq!(v["allow"], true, "{v}");
    let replaced = v["replace"].as_str().unwrap();
    assert!(!replaced.contains("123-45-6789"), "{v}");
    let (_, v) = inspect("hello").await;
    assert_eq!(v, json!({"allow": true, "reason": ""}));
    let (code, _) = call("POST", &format!("{gw}/edge/v1/inspect"), a, Some(json!({}))).await;
    assert_eq!(code, 401, "only devices");

    // Answers: the device is told what the output rules need, and an answer
    // is checked against them, not against the input rules.
    let responses = || {
        let (gw, dev) = (gw.clone(), dev.clone());
        async move {
            call("GET", &format!("{gw}/edge/v1/config"), Some(&dev), None)
                .await
                .1["responses"]
                .clone()
        }
    };
    let answer = |content: &str| {
        let body = json!({"app": "chatgpt-web", "host": "chatgpt.com", "format": "chatgpt", "content": content, "output": true});
        let (gw, dev) = (gw.clone(), dev.clone());
        async move {
            call(
                "POST",
                &format!("{gw}/edge/v1/inspect"),
                Some(&dev),
                Some(body),
            )
            .await
            .1
        }
    };
    assert_eq!(responses().await, "off", "input rules only");
    assert_eq!(answer("write to a@b.co").await["allow"], true);
    let rule = |mode: &str| {
        json!({"name": format!("answers-{mode}"), "enabled": true, "target": "llm", "celExpression": "true",
        "applyTo": "output", "outputMode": mode, "selectedGuardrailProfiles": [format!("regex:{}", p["id"])]})
    };
    let (code, r) = call(
        "POST",
        &format!("{gw}/api/guardrails/rules"),
        a,
        Some(rule("monitor")),
    )
    .await;
    assert!(code < 300, "{r}");
    assert_eq!(responses().await, "monitor");
    let (code, r) = call(
        "POST",
        &format!("{gw}/api/guardrails/rules"),
        a,
        Some(rule("enforce")),
    )
    .await;
    assert!(code < 300, "{r}");
    assert_eq!(responses().await, "hold");
    let v = answer("write to a@b.co").await;
    assert_eq!(v["allow"], false, "{v}");
    assert_eq!(v["reason"], "regex pattern matched: Email address");
    assert_eq!(answer("all good").await["allow"], true);
}

#[tokio::test]
async fn devices_see_the_models_their_key_allows() {
    use ogr_core::ProviderConfig;
    let (gw, state) = gateway().await;
    state.edge.ensure_schema().await.unwrap();
    // Nothing listens upstream: the models are the ones listed on the keys.
    let mut reg = ogr_core::ProviderRegistry::default();
    for (name, models) in [
        ("openai", json!(["gpt-4o", "gpt-5"])),
        ("anthropic", json!(["claude-sonnet-4-5"])),
    ] {
        let cfg: ProviderConfig = serde_json::from_value(json!({
            "keys": [{"id": name, "value": "sk-x", "models": models}],
            "network_config": {"base_url": "http://127.0.0.1:9"}}))
        .unwrap();
        reg.insert(name, ogr_providers::create(name, &cfg).unwrap(), cfg);
    }
    state.engine.set_providers(reg);
    let admin = enable_auth(&state).await;
    let a = Some(admin.as_str());
    let (code, v) = call(
        "POST",
        &format!("{gw}/api/governance/virtual-keys"),
        a,
        Some(json!({"name": "bob", "provider_configs": [
            {"provider": "openai", "allowed_models": ["gpt-4o"]}]})),
    )
    .await;
    assert!(code < 300, "{v}");
    state.governance.reload().await.unwrap();
    let id = v["virtual_key"]["id"].as_str().unwrap().to_string();
    let data = state.store.load_governance().await.unwrap();
    let value = data
        .virtual_keys
        .iter()
        .find(|k| k.id == id)
        .unwrap()
        .value
        .clone();
    let models_for = |vk: Option<String>| {
        let gw = gw.clone();
        async move {
            let mut body = json!({"name": "laptop"});
            if let Some(vk) = vk {
                body["virtual_key"] = json!(vk);
            }
            let (_, t) = call(
                "POST",
                &format!("{gw}/api/edge/enrollment-tokens"),
                a,
                Some(body),
            )
            .await;
            let (_, d) = call(
                "POST",
                &format!("{gw}/edge/v1/enroll"),
                None,
                Some(json!({"token": t["token"], "hostname": "h", "platform": "linux", "arch": "x", "agent_version": "0"})),
            )
            .await;
            let dev = d["device_token"].as_str().unwrap().to_string();
            let (code, m) = call("GET", &format!("{gw}/edge/v1/models"), Some(&dev), None).await;
            assert_eq!(code, 200, "{m}");
            let mut ids: Vec<String> = m["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_string())
                .collect();
            ids.sort();
            (ids, m)
        }
    };
    let (ids, m) = models_for(Some(value)).await;
    assert_eq!(ids, ["openai/gpt-4o"]);
    assert_eq!(m["models"][0]["provider"], "openai");
    let (ids, _) = models_for(None).await;
    assert_eq!(
        ids,
        [
            "anthropic/claude-sonnet-4-5",
            "openai/gpt-4o",
            "openai/gpt-5"
        ]
    );
    let (code, _) = call("GET", &format!("{gw}/edge/v1/models"), a, None).await;
    assert_eq!(code, 401, "only devices");
}

#[tokio::test]
async fn browser_sign_in_hands_edge_a_token_for_the_users_key() {
    use ogr_framework::configstore::VirtualKey;
    use ogr_framework::configstore::org::User;
    let (gw, state) = gateway().await;
    state.edge.ensure_schema().await.unwrap();
    enable_auth(&state).await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let go = |path: &str, cookie: Option<&str>| {
        let mut r = http.get(format!("{gw}{path}"));
        if let Some(c) = cookie {
            r = r.header("cookie", format!("token={c}"));
        }
        async move {
            let r = r.send().await.unwrap();
            let loc = r
                .headers()
                .get("location")
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default();
            (r.status().as_u16(), loc)
        }
    };
    let state_param = "abcdefghijklmnop0123";
    let q = format!("port=49152&state={state_param}");
    // Bad links are refused; without SSO, Edge is told why.
    assert_eq!(
        go("/api/edge/signin?port=80&state=abcdefghijklmnop", None)
            .await
            .0,
        400
    );
    let (code, loc) = go(&format!("/api/edge/signin?{q}"), None).await;
    assert_eq!(code, 303);
    assert!(
        loc.starts_with("http://127.0.0.1:49152/callback?error=User+provisioning"),
        "{loc}"
    );
    assert!(loc.ends_with(&format!("state={state_param}")));

    // A signed-in user with a key.
    state
        .store
        .put_user(&User {
            id: "u1".into(),
            email: "ann@example.com".into(),
            active: true,
            ..Default::default()
        })
        .await
        .unwrap();
    state
        .store
        .create_user_session("usess", chrono::Duration::hours(1), Some("u1"))
        .await
        .unwrap();
    let (_, loc) = go(&format!("/api/edge/signin/complete?{q}"), Some("usess")).await;
    assert!(loc.contains("error=No+virtual+key"), "{loc}");
    let mut vk = VirtualKey {
        id: "vk1".into(),
        name: "ann".into(),
        value: "sk-ogr-ann".into(),
        is_active: true,
        ..Default::default()
    };
    vk.user_id = Some("u1".into());
    state.store.put_virtual_key(&vk).await.unwrap();
    // Already signed in: straight to the token.
    let (_, loc) = go(&format!("/api/edge/signin?{q}"), Some("usess")).await;
    assert_eq!(loc, format!("/api/edge/signin/complete?{q}"));
    let (_, loc) = go(&format!("/api/edge/signin/complete?{q}"), Some("usess")).await;
    let url = url::Url::parse(&loc).unwrap();
    let p: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(p["user"], "ann@example.com");
    assert_eq!(p["state"], state_param);
    // Edge enrolls with it; the device is Ann's, on Ann's key.
    let (code, v) = call(
        "POST",
        &format!("{gw}/edge/v1/enroll"),
        None,
        Some(json!({"token": p["token"], "hostname": "mac", "platform": "macos", "arch": "arm64", "agent_version": "1"})),
    )
    .await;
    assert_eq!(code, 201, "{v}");
    let dt = v["device_token"].as_str().unwrap().to_string();
    let cfg = state.edge.agent_config(&dt).await.unwrap();
    assert_eq!(cfg.virtual_key.as_deref(), Some("sk-ogr-ann"));
    let (_, v) = call("GET", &format!("{gw}/api/edge/devices"), Some("sess"), None).await;
    assert_eq!(v["devices"][0]["owner"], "ann@example.com");

    // Ann has a second key and switches to it from the tray.
    let mut vk2 = VirtualKey {
        id: "vk2".into(),
        name: "ann-research".into(),
        value: "sk-ogr-ann2".into(),
        is_active: true,
        created_at: "2099-01-01T00:00:00Z".into(),
        ..Default::default()
    };
    vk2.user_id = Some("u1".into());
    state.store.put_virtual_key(&vk2).await.unwrap();
    // Someone else's key is not hers to pick.
    let mut bob = vk2.clone();
    bob.id = "vk3".into();
    bob.value = "sk-ogr-bob".into();
    bob.user_id = Some("u2".into());
    state.store.put_virtual_key(&bob).await.unwrap();
    let (_, v) = call("GET", &format!("{gw}/edge/v1/usage"), Some(&dt), None).await;
    let keys = v["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2, "{v}");
    assert_eq!(keys[0]["name"], "ann");
    assert_eq!(keys[0]["current"], true);
    assert_eq!(keys[1]["current"], false);
    let key_url = format!("{gw}/edge/v1/key");
    for (id, code) in [("vk3", 404), ("vk2", 200)] {
        let r = call("POST", &key_url, Some(&dt), Some(json!({"id": id}))).await;
        assert_eq!(r.0, code, "{id}");
    }
    let cfg = state.edge.agent_config(&dt).await.unwrap();
    assert_eq!(cfg.virtual_key.as_deref(), Some("sk-ogr-ann2"));
    // The local admin's session is not a user's.
    let (_, loc) = go(&format!("/api/edge/signin/complete?{q}"), Some("sess")).await;
    assert!(loc.contains("error=Sign+in+with"), "{loc}");
}

#[tokio::test]
async fn a_user_without_a_key_signs_in_with_a_team_or_business_unit_key() {
    use ogr_framework::configstore::VirtualKey;
    use ogr_framework::configstore::org::{Membership, User};
    let (gw, state) = gateway().await;
    state.edge.ensure_schema().await.unwrap();
    enable_auth(&state).await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let q = "port=49152&state=abcdefghijklmnop0123";
    let sign_in = || {
        let r = http
            .get(format!("{gw}/api/edge/signin/complete?{q}"))
            .header("cookie", "token=usess");
        async move {
            let r = r.send().await.unwrap();
            let loc = r.headers()["location"].to_str().unwrap().to_string();
            let url = url::Url::parse(&loc).unwrap();
            url.query_pairs()
                .into_owned()
                .collect::<std::collections::HashMap<_, _>>()
        }
    };
    let member = |id: &str| Membership {
        id: id.into(),
        ..Default::default()
    };
    state
        .store
        .put_user(&User {
            id: "u1".into(),
            email: "ann@example.com".into(),
            active: true,
            teams: vec![member("t1")],
            business_units: vec![member("bu1")],
            ..Default::default()
        })
        .await
        .unwrap();
    state
        .store
        .create_user_session("usess", chrono::Duration::hours(1), Some("u1"))
        .await
        .unwrap();
    let key = |id: &str, value: &str| VirtualKey {
        id: id.into(),
        name: id.into(),
        value: value.into(),
        is_active: true,
        ..Default::default()
    };
    // Another team's key is not hers.
    let mut other = key("other", "sk-ogr-other");
    other.team_id = Some("t2".into());
    state.store.put_virtual_key(&other).await.unwrap();
    assert!(sign_in().await.contains_key("error"));
    // Her business unit's key, then her team's, which comes first.
    let mut unit = key("unit", "sk-ogr-unit");
    unit.business_unit_id = Some("bu1".into());
    state.store.put_virtual_key(&unit).await.unwrap();
    let mut team = key("team", "sk-ogr-team");
    team.team_id = Some("t1".into());
    state.store.put_virtual_key(&team).await.unwrap();
    let p = sign_in().await;
    let (code, v) = call(
        "POST",
        &format!("{gw}/edge/v1/enroll"),
        None,
        Some(json!({"token": p["token"], "hostname": "mac", "platform": "macos", "arch": "arm64", "agent_version": "1"})),
    )
    .await;
    assert_eq!(code, 201, "{v}");
    let dt = v["device_token"].as_str().unwrap().to_string();
    let cfg = state.edge.agent_config(&dt).await.unwrap();
    assert_eq!(cfg.virtual_key.as_deref(), Some("sk-ogr-team"));
    // The tray offers both, and she may switch to the unit's.
    let (_, v) = call("GET", &format!("{gw}/edge/v1/usage"), Some(&dt), None).await;
    let names: Vec<&str> = v["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["team", "unit"]);
    let r = call(
        "POST",
        &format!("{gw}/edge/v1/key"),
        Some(&dt),
        Some(json!({"id": "unit"})),
    )
    .await;
    assert_eq!(r.0, 200);
    let r = call(
        "POST",
        &format!("{gw}/edge/v1/key"),
        Some(&dt),
        Some(json!({"id": "other"})),
    )
    .await;
    assert_eq!(r.0, 404);
}
