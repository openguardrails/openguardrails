use super::*;
use ogr_framework::configstore::VkProviderConfig;
use ogr_schemas::{ChatMessage, RequestType};
use serde_json::Map;

async fn store() -> Arc<ConfigStore> {
    let pool = ogr_framework::db::open_memory().await.unwrap();
    ConfigStore::new(pool).await.unwrap()
}

fn req(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![ChatMessage::default()],
        ..Default::default()
    }
}

fn ctx(vk: Option<&str>) -> Context {
    let mut c = Context::new(RequestType::ChatCompletion);
    c.virtual_key = vk.map(String::from);
    c
}

fn now() -> String {
    Utc::now().to_rfc3339()
}

pub(crate) async fn setup() -> (Arc<ConfigStore>, Arc<Governance>) {
    let s = store().await;
    for p in ["openai", "qwen"] {
        s.upsert_provider(p, &Map::new()).await.unwrap();
    }
    let k = json!({"id": "k-openai", "name": "openai-1", "value": "sk-x"});
    s.insert_key("openai", k.as_object().unwrap())
        .await
        .unwrap();
    let k = json!({"id": "k-openai-2", "name": "openai-2", "value": "sk-y"});
    s.insert_key("openai", k.as_object().unwrap())
        .await
        .unwrap();
    s.put_team(&Team {
        id: "t1".into(),
        name: "eng".into(),
        customer_id: Some("c1".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_customer(&Customer {
        id: "c1".into(),
        name: "acme".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_virtual_key(&VirtualKey {
        id: "vk1".into(),
        name: "agent".into(),
        value: "sk-ogr-good".into(),
        is_active: true,
        team_id: Some("t1".into()),
        provider_configs: vec![
            VkProviderConfig {
                id: 1,
                virtual_key_id: "vk1".into(),
                provider: "openai".into(),
                weight: Some(1.0),
                allowed_models: vec!["gpt-4o".into()],
                key_ids: vec!["k-openai".into()],
                ..Default::default()
            },
            VkProviderConfig {
                id: 2,
                virtual_key_id: "vk1".into(),
                provider: "qwen".into(),
                weight: Some(0.0),
                allowed_models: vec!["*".into()],
                blacklisted_models: vec!["bad".into()],
                key_ids: vec!["*".into()],
                ..Default::default()
            },
        ],
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_virtual_key(&VirtualKey {
        id: "vk2".into(),
        name: "off".into(),
        value: "sk-ogr-off".into(),
        is_active: false,
        allow_all_providers: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let g = Governance::new(s.clone()).await.unwrap();
    (s, g)
}

fn err_type(r: Result<(), OgrError>) -> String {
    r.unwrap_err().error.kind.unwrap_or_default()
}

#[tokio::test]
async fn virtual_key_resolution_and_access() {
    let (s, g) = setup().await;
    // No VK: open by default.
    assert!(
        g.evaluate(&mut ctx(None), &mut req("openai/gpt-4o"))
            .is_ok()
    );
    // Unknown VK.
    let e = g.evaluate(&mut ctx(Some("sk-ogr-nope")), &mut req("openai/gpt-4o"));
    assert_eq!(err_type(e), decision::ACCESS_NOT_FOUND);
    // Inactive VK.
    let e = g.evaluate(&mut ctx(Some("sk-ogr-off")), &mut req("openai/gpt-4o"));
    assert_eq!(err_type(e), decision::ACCESS_BLOCKED);
    // Allowed provider/model; identity and key restrictions land on the context.
    let mut c = ctx(Some("sk-ogr-good"));
    g.evaluate(&mut c, &mut req("openai/gpt-4o")).unwrap();
    assert_eq!(c.virtual_key_id.as_deref(), Some("vk1"));
    assert_eq!(c.team.as_deref(), Some("t1"));
    assert_eq!(c.customer.as_deref(), Some("c1"));
    let keys = c.allowed_key_ids.unwrap();
    assert!(keys.contains(&"k-openai".to_string()) && !keys.contains(&"k-openai-2".to_string()));
    // Model not allowed on that provider.
    let e = g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("openai/gpt-3.5"));
    assert_eq!(err_type(e), decision::MODEL_BLOCKED);
    // Blacklisted model.
    let e = g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("qwen/bad"));
    assert_eq!(err_type(e), decision::MODEL_BLOCKED);
    // Bare model: routed to the only provider config allowing it (weight 0 qwen also allows *).
    let mut r = req("gpt-4o");
    let mut c = ctx(Some("sk-ogr-good"));
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(r.model, "openai/gpt-4o");
    assert_eq!(r.fallbacks, Some(vec!["qwen/gpt-4o".to_string()]));
    let mut r = req("qwen3");
    g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut r).unwrap();
    assert_eq!(r.model, "qwen/qwen3");
    // Header enforcement.
    s.update_client_config(&json!({"enforce_governance_header": true}))
        .await
        .unwrap();
    let e = g.evaluate(&mut ctx(None), &mut req("openai/gpt-4o"));
    assert_eq!(err_type(e), decision::ACCESS_NOT_FOUND);
}

#[tokio::test]
async fn provider_not_allowed() {
    let (s, g) = setup().await;
    s.upsert_provider("anthropic", &Map::new()).await.unwrap();
    g.reload().await.unwrap();
    let e = g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("anthropic/claude"));
    assert_eq!(err_type(e), decision::PROVIDER_BLOCKED);
}

#[tokio::test]
async fn request_rate_limit_exhaustion_and_reset() {
    let (s, g) = setup().await;
    s.put_rate_limit(&RateLimit {
        id: "rl".into(),
        request_max_limit: Some(2),
        request_reset_duration: Some("1h".into()),
        request_last_reset: now(),
        token_last_reset: now(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut t: Team = s.doc_get("team", "t1").await.unwrap().unwrap();
    t.rate_limit_id = Some("rl".into());
    s.put_team(&t).await.unwrap();
    g.reload().await.unwrap();
    for _ in 0..2 {
        g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("openai/gpt-4o"))
            .unwrap();
    }
    let e = g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("openai/gpt-4o"));
    let e = e.unwrap_err();
    assert_eq!(e.status(), 429);
    assert_eq!(e.error.kind.as_deref(), Some(decision::REQUEST_LIMITED));
    // Usage survives reload and is persisted by flush.
    g.reload().await.unwrap();
    assert!(
        g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("openai/gpt-4o"))
            .is_err()
    );
    g.flush().await.unwrap();
    let rl: RateLimit = s.doc_get("rate_limit", "rl").await.unwrap().unwrap();
    assert_eq!(rl.request_current_usage, 2);
    // Reset via API path.
    g.reset_usage(&[], &["rl".to_string()]);
    assert!(
        g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("openai/gpt-4o"))
            .is_ok()
    );
    // Other VKs without the team are unaffected.
}

#[tokio::test]
async fn token_limit_and_budget_exhaustion() {
    let (s, g) = setup().await;
    s.put_rate_limit(&RateLimit {
        id: "tok".into(),
        token_max_limit: Some(100),
        token_reset_duration: Some("1m".into()),
        token_last_reset: now(),
        request_last_reset: now(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut vk: VirtualKey = s.doc_get("virtual_key", "vk1").await.unwrap().unwrap();
    vk.rate_limit_id = Some("tok".into());
    s.put_virtual_key(&vk).await.unwrap();
    // Customer budget of $0.01 and pricing $0.0001/token in, $0.0002/token out.
    s.put_budget(&Budget {
        id: "cb".into(),
        max_limit: 0.01,
        reset_duration: "1M".into(),
        last_reset: now(),
        customer_id: Some("c1".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    s.doc_put(
        "pricing_override",
        "po",
        "p",
        &json!({"id": "po", "scope_kind": "global", "match_type": "wildcard", "pattern": "gpt-*",
                "pricing_patch": "{\"input_cost_per_token\":0.0001,\"output_cost_per_token\":0.0002}"}),
    )
    .await
    .unwrap();
    g.reload().await.unwrap();
    // Asking for one output token: a request without a limit reserves 256 (0.0512 here).
    let small = || {
        let mut r = req("openai/gpt-4o");
        r.extra.insert("max_tokens".into(), json!(1));
        r
    };

    let mut c = ctx(Some("sk-ogr-good"));
    let mut r = small();
    g.evaluate(&mut c, &mut r).unwrap();
    c.provider = Some("openai".into());
    c.model = Some("gpt-4o".into());
    let resp = ChatResponse {
        model: "gpt-4o".into(),
        usage: Some(Usage {
            prompt_tokens: 60,
            completion_tokens: 50,
            total_tokens: 110,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut result = Ok(resp);
    g.post_hook(&mut c, &r, &mut result).await.unwrap();
    // 60*0.0001 + 50*0.0002 = 0.016 > 0.01 → budget exceeded (checked before tokens).
    let e = g
        .evaluate(&mut ctx(Some("sk-ogr-good")), &mut small())
        .unwrap_err();
    assert_eq!(e.status(), 402);
    assert_eq!(e.error.kind.as_deref(), Some(decision::BUDGET_EXCEEDED));
    g.reset_usage(&["cb".to_string()], &[]);
    let e = g
        .evaluate(&mut ctx(Some("sk-ogr-good")), &mut small())
        .unwrap_err();
    assert_eq!(e.error.kind.as_deref(), Some(decision::TOKEN_LIMITED));

    // Overlay exposes live usage to the API.
    let mut data = s.load_governance().await.unwrap();
    g.overlay(&mut data);
    assert_eq!(
        data.rate_limit(Some("tok")).unwrap().token_current_usage,
        110
    );
}

#[tokio::test]
async fn model_config_limits_apply_without_vk() {
    let (s, g) = setup().await;
    s.put_rate_limit(&RateLimit {
        id: "mrl".into(),
        request_max_limit: Some(1),
        request_reset_duration: Some("1h".into()),
        request_last_reset: now(),
        token_last_reset: now(),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_model_config(&ModelConfig {
        id: "mc".into(),
        model_name: "gpt-4o".into(),
        provider: Some("openai".into()),
        scope: "global".into(),
        rate_limit_id: Some("mrl".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    g.reload().await.unwrap();
    g.evaluate(&mut ctx(None), &mut req("openai/gpt-4o"))
        .unwrap();
    assert!(
        g.evaluate(&mut ctx(None), &mut req("openai/gpt-4o"))
            .is_err()
    );
    assert!(
        g.evaluate(&mut ctx(None), &mut req("openai/gpt-4.1"))
            .is_ok()
    );
}

pub(crate) async fn put_rule(s: &ConfigStore, id: &str, rule: Value) {
    let mut r = rule;
    r["id"] = json!(id);
    s.doc_put("routing_rule", id, id, &r).await.unwrap();
}

#[tokio::test]
async fn routing_rules_scope_priority_and_chaining() {
    let (s, g) = setup().await;
    put_rule(
        &s,
        "g-low",
        json!({"name": "premium", "cel_expression": "headers[\"x-tier\"] == \"premium\"",
               "targets": [{"provider": "qwen", "model": "qwen-max", "weight": 1}],
               "fallbacks": ["openai/gpt-4o", {"provider": "openai", "key_id": "k-openai-2"}],
               "scope": "global", "priority": 5}),
    )
    .await;
    put_rule(
        &s,
        "team",
        json!({"name": "team eng", "cel_expression": "team_name == \"eng\" && model == \"fast\"",
               "targets": [{"provider": "openai", "model": "gpt-4o", "key_id": "k-openai", "weight": 1}],
               "scope": "team", "scope_id": "t1", "priority": 0}),
    )
    .await;
    put_rule(
        &s,
        "alias",
        json!({"name": "normalize", "cel_expression": "model == \"gpt-4\"", "chain_rule": true,
               "targets": [{"model": "fast", "weight": 1}], "scope": "global", "priority": 0}),
    )
    .await;
    put_rule(
        &s,
        "off",
        json!({"name": "disabled", "enabled": false, "cel_expression": "true",
               "targets": [{"provider": "qwen", "weight": 1}], "scope": "global", "priority": 1}),
    )
    .await;
    put_rule(
        &s,
        "cx",
        json!({"name": "complex", "cel_expression": "complexity_tier == \"COMPLEX\"",
               "targets": [{"provider": "openai", "model": "o3", "weight": 1}], "scope": "global", "priority": 2}),
    )
    .await;
    g.reload().await.unwrap();
    assert_eq!(g.routing_rule_count(), 4);

    // header match, fallbacks with a pinned key; missing header → no match
    let mut c = ctx(None);
    c.headers.insert("x-tier".into(), "premium".into());
    let mut r = req("openai/gpt-4o");
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(r.model, "qwen/qwen-max");
    assert_eq!(
        r.fallbacks,
        Some(vec![
            "openai/gpt-4o".to_string(),
            "openai/gpt-4o".to_string()
        ])
    );
    assert_eq!(c.values["routing_rule_name"], json!("premium"));
    assert_eq!(
        c.values["pinned_keys"]["openai/gpt-4o"],
        json!("k-openai-2")
    );
    assert_eq!(c.values["requested_model"], json!("openai/gpt-4o"));
    assert_eq!(c.values["requested_provider"], json!("openai"));
    let mut c = ctx(None);
    let mut r = req("openai/gpt-4o");
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(r.model, "openai/gpt-4o");

    // chain: gpt-4 → fast (global chain rule) → team rule (vk in team t1) picks openai/gpt-4o
    let mut c = ctx(Some("sk-ogr-good"));
    let mut r = req("gpt-4");
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(r.model, "openai/gpt-4o");
    assert_eq!(c.values["routing_rule_name"], json!("team eng"));
    assert_eq!(c.values["pinned_keys"]["openai/gpt-4o"], json!("k-openai"));
    // without the team scope the chain ends at the bare alias
    let mut c = ctx(None);
    let mut r = req("gpt-4");
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(r.model, "fast");

    // complexity rule matches only with a tier
    let mut c = ctx(None);
    c.values.insert("complexity_tier".into(), json!("COMPLEX"));
    let mut r = req("anything");
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(r.model, "openai/o3");
    assert_eq!(c.values["routing_engines_used"], json!(["routing-rule"]));
}

#[tokio::test]
async fn capacity_feeds_budget_used() {
    let (s, g) = setup().await;
    s.put_model_config(&ModelConfig {
        id: "mc".into(),
        model_name: "gpt-4o".into(),
        provider: Some("openai".into()),
        scope: "global".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_budget(&Budget {
        id: "mb".into(),
        max_limit: 10.0,
        reset_duration: "1M".into(),
        last_reset: now(),
        model_config_id: Some("mc".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    put_rule(
        &s,
        "b",
        json!({"name": "overflow", "cel_expression": "budget_used > 80",
               "targets": [{"provider": "qwen", "weight": 1}], "scope": "global"}),
    )
    .await;
    g.reload().await.unwrap();
    let chain = g.chain(None, Some("openai"), "gpt-4o");
    g.charge(&chain, 0, 9.0);
    assert_eq!(g.capacity(None, "openai", "gpt-4o").0, 90.0);
    let mut c = ctx(None);
    let mut r = req("openai/gpt-4o");
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(r.model, "qwen/gpt-4o");
}

#[tokio::test]
async fn cost_is_published_from_the_catalog() {
    let (_s, g) = setup().await;
    let mut c = ctx(None);
    c.provider = Some("openai".into());
    c.model = Some("gpt-4o".into());
    let resp = ChatResponse {
        usage: Some(Usage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            total_tokens: 1100,
            ..Default::default()
        }),
        ..Default::default()
    };
    g.record(&mut c, &Ok(resp.clone()));
    let cost = c.values["cost"].as_f64().unwrap();
    assert!((cost - (1000.0 * 2.5e-6 + 100.0 * 1e-5)).abs() < 1e-12);
    // alias prices under its canonical name
    let mut c = ctx(None);
    c.provider = Some("openai".into());
    c.model = Some("best".into());
    c.values
        .insert("pricing_model".into(), json!("gpt-4o-mini"));
    g.record(&mut c, &Ok(resp));
    let cost = c.values["cost"].as_f64().unwrap();
    assert!((cost - (1000.0 * 0.15e-6 + 100.0 * 0.6e-6)).abs() < 1e-12);
}

#[test]
fn cel_helpers() {
    assert!(routing::references_identifier(
        "complexity_tier == \"COMPLEX\"",
        "complexity_tier"
    ));
    assert!(!routing::references_identifier(
        "headers[\"complexity_tier\"] == \"x\"",
        "complexity_tier"
    ));
    assert!(routing::validate_expression("model ==").is_err());
    assert!(routing::validate_expression("").is_ok());
    assert_eq!(
        complexity::parse_tier("```json\n{\"tier\": \"medium\", \"confidence\": 0.7}\n```"),
        Some(("MEDIUM".into(), Some(0.7)))
    );
    assert_eq!(
        complexity::parse_tier("I think COMPLEX"),
        Some(("COMPLEX".into(), None))
    );
    assert_eq!(
        complexity::parse_duration("1m30s"),
        Some(std::time::Duration::from_secs(90))
    );
    assert_eq!(
        complexity::parse_duration("1500ms"),
        Some(std::time::Duration::from_millis(1500))
    );
    let cfg = complexity::normalize(json!({})).unwrap();
    assert_eq!(
        cfg["keywords"]["simple_keywords"].as_array().unwrap().len(),
        50
    );
    assert!(complexity::normalize(json!({"classifier": "lexical"})).is_err());
    assert!(
        complexity::normalize(json!({"keywords": {"simple_keywords": ["a"], "medium_keywords": ["A"], "complex_keywords": ["c"]}}))
            .is_err()
    );
}

#[test]
fn session_ids() {
    let mut c = ctx(None);
    assert_eq!(affinity::session_id(&c), None);
    c.headers
        .insert("x-claude-code-session-id".into(), "cc-1".into());
    assert_eq!(affinity::session_id(&c).as_deref(), Some("cc-1"));
    c.headers.insert("x-ogr-session-id".into(), "mine".into());
    assert_eq!(affinity::session_id(&c).as_deref(), Some("mine"));
    c.headers.insert("x-ogr-session-id".into(), "x".repeat(300));
    assert_eq!(affinity::session_id(&c), None);
}

struct Stub {
    fail: bool,
}

#[async_trait]
impl ogr_core::Provider for Stub {
    fn name(&self) -> &str {
        "stub"
    }
    fn requires_key(&self) -> bool {
        false
    }
    async fn chat(
        &self,
        _: &Context,
        _: Option<&ogr_core::Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        if self.fail {
            return Err(OgrError::upstream(503, "down", None));
        }
        Ok(ChatResponse {
            model: req.model.clone(),
            choices: vec![ogr_schemas::Choice {
                message: ChatMessage::text(ogr_schemas::Role::Assistant, "ok"),
                ..Default::default()
            }],
            ..Default::default()
        })
    }
    async fn chat_stream(
        &self,
        ctx: &Context,
        key: Option<&ogr_core::Key>,
        req: &ChatRequest,
    ) -> Result<ogr_core::ChatStream, OgrError> {
        Ok(ogr_core::engine::response_to_stream(
            self.chat(ctx, key, req).await?,
        ))
    }
}

#[tokio::test]
async fn catalog_resolver_and_session_affinity() {
    let mut reg = ogr_core::ProviderRegistry::default();
    reg.insert(
        "openai",
        Arc::new(Stub { fail: true }),
        ogr_core::ProviderConfig::default(),
    );
    reg.insert(
        "b",
        Arc::new(Stub { fail: false }),
        ogr_core::ProviderConfig::default(),
    );
    let engine = Arc::new(Engine::new(reg));
    let plugin = affinity::RoutingPlugin::new(Arc::downgrade(&engine), ModelCatalog::embedded());
    engine.add_plugin(plugin);

    // bare catalog model → its catalog provider
    let mut c = ctx(None);
    let mut r = req("gpt-4o-mini");
    r.fallbacks = Some(vec!["b/gpt-4o-mini".into()]);
    let resp = engine.chat(&mut c, r).await.unwrap();
    assert_eq!(resp.model, "gpt-4o-mini");
    assert_eq!(c.provider.as_deref(), Some("b"));
    assert!(
        c.values["routing_engines_used"]
            .as_array()
            .unwrap()
            .contains(&json!("model-catalog"))
    );

    // session: openai fails, fallback b serves → next turn starts on b
    let session = |c: &mut Context| {
        c.headers.insert("x-ogr-session-id".into(), "s1".into());
    };
    let mut c = ctx(None);
    session(&mut c);
    let mut r = req("openai/m");
    r.fallbacks = Some(vec!["b/m".into()]);
    engine.chat(&mut c, r).await.unwrap();
    assert_eq!(c.fallback_index, 1);
    let mut c = ctx(None);
    session(&mut c);
    let mut r = req("openai/m");
    r.fallbacks = Some(vec!["b/m".into()]);
    engine.chat(&mut c, r).await.unwrap();
    assert_eq!(c.fallback_index, 0);
    assert_eq!(c.provider.as_deref(), Some("b"));
    assert_eq!(c.values["session_id"], json!("s1"));
    // opting out follows the routing decision again
    let mut c = ctx(None);
    session(&mut c);
    c.headers
        .insert("x-ogr-session-affinity".into(), "off".into());
    let mut r = req("openai/m");
    r.fallbacks = Some(vec!["b/m".into()]);
    engine.chat(&mut c, r).await.unwrap();
    assert_eq!(c.fallback_index, 1);
}

#[tokio::test]
async fn mcp_admission_stamps_the_key_grant() {
    let (s, g) = setup().await;
    // No key: nothing stamped, nothing restricted.
    let mut c = ctx(None);
    g.authorize_mcp(&mut c).unwrap();
    assert!(!c.values.contains_key(CTX_VK_MCP_ACCESS));
    // Inactive and unknown keys are refused.
    let e = g.authorize_mcp(&mut ctx(Some("sk-ogr-off")));
    assert_eq!(err_type(e), decision::ACCESS_BLOCKED);
    let e = g.authorize_mcp(&mut ctx(Some("sk-ogr-nope")));
    assert_eq!(err_type(e), decision::ACCESS_NOT_FOUND);
    // A known key stamps identity and its MCP configs (also on the chat path).
    let mut vk = s
        .load_governance()
        .await
        .unwrap()
        .virtual_keys
        .into_iter()
        .find(|v| v.id == "vk1")
        .unwrap();
    vk.mcp_configs = vec![json!({"mcp_client_name": "docs", "tools_to_execute": ["search"]})];
    s.put_virtual_key(&vk).await.unwrap();
    g.reload().await.unwrap();
    let mut c = ctx(Some("sk-ogr-good"));
    g.authorize_mcp(&mut c).unwrap();
    assert_eq!(c.virtual_key_id.as_deref(), Some("vk1"));
    assert_eq!(
        c.values[CTX_VK_MCP_ACCESS]["mcp_configs"][0]["mcp_client_name"],
        "docs"
    );
    let mut c = ctx(Some("sk-ogr-good"));
    g.evaluate(&mut c, &mut req("openai/gpt-4o")).unwrap();
    assert_eq!(c.values[CTX_VK_MCP_ACCESS]["virtual_key_id"], "vk1");
    // A key is required when governance headers are enforced.
    s.update_client_config(&json!({"enforce_governance_header": true}))
        .await
        .unwrap();
    let e = g.authorize_mcp(&mut ctx(None));
    assert_eq!(err_type(e), decision::ACCESS_NOT_FOUND);
}

// Bifrost #10553: a reload reads the store only once the previous one has
// installed, so a rotated-out key value cannot come back.
#[tokio::test]
async fn overlapping_reloads_read_and_install_in_order() {
    let (s, g) = setup().await;
    let in_progress = g.reload_lock.lock().await;
    let g2 = g.clone();
    let waiting = tokio::spawn(async move { g2.reload().await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());

    let mut vk = g.find_virtual_key("sk-ogr-good").unwrap();
    vk.value = "sk-ogr-rotated".into();
    s.put_virtual_key(&vk).await.unwrap();
    drop(in_progress);
    waiting.await.unwrap().unwrap();

    assert!(g.find_virtual_key("sk-ogr-good").is_none());
    assert!(g.find_virtual_key("sk-ogr-rotated").is_some());
}

// Bifrost #8528: allowed_models and blacklists see through key aliases.
#[tokio::test]
async fn model_lists_see_through_key_aliases() {
    let (s, g) = setup().await;
    let key = |id: &str, aliases: Value, models: Value| json!({"id": id, "name": id, "value": "sk", "aliases": aliases, "models": models});
    let allows = |g: &Governance, keys: &[&str], allowed: &[&str], blocked: &[&str], m: &str| {
        let list = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let pc = VkProviderConfig {
            provider: "qwen".into(),
            key_ids: list(keys),
            allowed_models: list(allowed),
            blacklisted_models: list(blocked),
            ..Default::default()
        };
        g.snap.load().allows_model(&pc, m)
    };
    let a = key(
        "a",
        json!({"best": {"model_id": "dep-1", "model_name": "gpt-4o"}}),
        json!(["*"]),
    );
    s.insert_key("qwen", a.as_object().unwrap()).await.unwrap();
    g.reload().await.unwrap();
    assert!(allows(&g, &["*"], &["gpt-4o"], &[], "best"));
    assert!(allows(&g, &["*"], &["dep-1"], &[], "BEST"));
    assert!(!allows(&g, &["*"], &["other"], &[], "best"));
    // One way: a list naming only the alias does not open the model itself.
    assert!(!allows(&g, &["*"], &["best"], &[], "gpt-4o"));
    // An alias does not sidestep the blacklist, of its target or its own name.
    assert!(!allows(&g, &["*"], &["*"], &["gpt-4o"], "best"));
    assert!(!allows(&g, &["*"], &["gpt-4o"], &["best"], "best"));

    // A second key would send the name through as written, so it vetoes...
    let b = key("b", json!({}), json!(["*"]));
    s.insert_key("qwen", b.as_object().unwrap()).await.unwrap();
    g.reload().await.unwrap();
    assert!(!allows(&g, &["*"], &["gpt-4o"], &[], "best"));
    // ...unless the virtual key cannot use it.
    assert!(allows(&g, &["a"], &["gpt-4o"], &[], "best"));
    assert!(!allows(&g, &["b"], &["gpt-4o"], &[], "best"));
    // A key that never serves the name does not veto.
    let c = key("c", json!({}), json!(["titan"]));
    s.insert_key("qwen", c.as_object().unwrap()).await.unwrap();
    g.reload().await.unwrap();
    assert!(allows(&g, &["a", "c"], &["gpt-4o"], &[], "best"));
}

// Bifrost #8528: a limit on a model also holds for a key alias of it.
#[tokio::test]
async fn model_limits_hold_for_key_aliases() {
    let (s, g) = setup().await;
    let k = json!({"id": "a", "name": "a", "value": "sk",
        "aliases": {"best": {"model_id": "dep-1", "model_name": "gpt-4o"}}, "models": ["*"]});
    s.insert_key("qwen", k.as_object().unwrap()).await.unwrap();
    s.put_rate_limit(&RateLimit {
        id: "rl-gpt".into(),
        request_max_limit: Some(1),
        request_reset_duration: Some("1h".into()),
        request_last_reset: now(),
        token_max_limit: Some(1000),
        token_reset_duration: Some("1h".into()),
        token_last_reset: now(),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_model_config(&ModelConfig {
        id: "mc".into(),
        model_name: "gpt-4o".into(),
        rate_limit_id: Some("rl-gpt".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    g.reload().await.unwrap();
    let mut c = ctx(Some("sk-ogr-good"));
    assert!(g.evaluate(&mut c, &mut req("qwen/best")).is_ok());
    let e = g
        .evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("qwen/best"))
        .unwrap_err();
    assert_eq!(e.status(), 429);

    // Tokens are charged to the limit of the model that ran.
    c.provider = Some("qwen".into());
    c.model = Some("best".into());
    c.values.insert("alias".into(), json!("best"));
    c.values.insert("pricing_model".into(), json!("gpt-4o"));
    let resp = ChatResponse {
        usage: Some(Usage {
            total_tokens: 7,
            ..Default::default()
        }),
        ..Default::default()
    };
    g.record(&mut c, &Ok(resp));
    let used = g.usage.lock().unwrap().rate_limits["rl-gpt"].token_current_usage;
    assert_eq!(used, 7);
}

// ------------------------------------------------------- model routers

/// Answers every decision with the tier named in the latest user message.
struct TierModel(std::sync::atomic::AtomicUsize);

#[async_trait]
impl ogr_core::Provider for TierModel {
    fn name(&self) -> &str {
        "s1"
    }
    fn requires_key(&self) -> bool {
        false
    }
    fn decision_native(&self, _: &str) -> bool {
        true
    }
    async fn decision(
        &self,
        _: &Context,
        _: Option<&ogr_core::Key>,
        req: &ogr_schemas::DecisionRequest,
    ) -> Result<ogr_schemas::DecisionResponse, OgrError> {
        use ogr_schemas::decision::*;
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let last = serde_json::to_string(&req.input.messages().last()).unwrap();
        let Some(tier) = complexity::TIERS.iter().find(|t| last.contains(**t)) else {
            return Err(OgrError::bad_request("no tier"));
        };
        Ok(DecisionResponse {
            answers: vec![DecisionAnswer {
                kind: DecisionType::Choice,
                name: req.questions[0].name.clone(),
                choice: Some(DecisionScalar::Str((*tier).into())),
                ..Default::default()
            }],
            usage: Some(Usage {
                extra: json!({"cost": 0.25}).as_object().unwrap().clone(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    async fn chat(
        &self,
        _: &Context,
        _: Option<&ogr_core::Key>,
        _: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        unreachable!()
    }
    async fn chat_stream(
        &self,
        _: &Context,
        _: Option<&ogr_core::Key>,
        _: &ChatRequest,
    ) -> Result<ogr_core::provider::ChunkStream, OgrError> {
        unreachable!()
    }
}

async fn put_router(s: &ConfigStore, id: &str, routing: Value, targets: Value) {
    let doc = json!({
        "id": id, "name": id, "classifier": "decision",
        "decision": {"provider": "s1", "model": "m"},
        "targets": targets, "routing": routing,
    });
    s.doc_put("model_router", id, id, &doc).await.unwrap();
}

async fn with_tier_model(g: &Governance) -> (Arc<Engine>, Arc<TierModel>) {
    let model = Arc::new(TierModel(Default::default()));
    let mut reg = ogr_core::ProviderRegistry::default();
    reg.insert("s1", model.clone(), ogr_core::ProviderConfig::default());
    let engine = Arc::new(Engine::new(reg));
    g.set_engine(Arc::downgrade(&engine));
    (engine, model)
}

async fn route(g: &Governance, c: &mut Context, model: &str, text: &str) -> ChatRequest {
    let mut r = req(model);
    r.messages = vec![ChatMessage::text(ogr_schemas::Role::User, text)];
    match g.pre_hook(c, &mut r).await.unwrap() {
        PreHookOutcome::Continue => {}
        _ => panic!("denied"),
    }
    r
}

#[tokio::test]
async fn model_router_sends_each_tier_to_its_model() {
    let (s, g) = setup().await;
    put_router(
        &s,
        "r1",
        json!({"enabled": true, "cel_expression": "headers['x-app'] == 'a'"}),
        json!([
            {"tier": "SIMPLE", "provider": "qwen", "model": "small", "weight": 1, "key_id": "kq"},
            {"tier": "COMPLEX", "model": "big", "weight": 1, "fallbacks": ["qwen/"]},
        ]),
    )
    .await;
    put_router(&s, "off", json!({"enabled": false}), json!([])).await;
    let (_engine, model) = with_tier_model(&g).await;
    g.reload().await.unwrap();

    let app = || {
        let mut c = ctx(None);
        c.headers.insert("x-app".into(), "a".into());
        c
    };
    let mut c = app();
    let r = route(&g, &mut c, "openai/gpt-4o", "SIMPLE question").await;
    assert_eq!(r.model, "qwen/small");
    assert_eq!(c.values["pinned_keys"]["qwen/small"], json!("kq"));
    assert_eq!(c.values["model_router_id"], json!("r1"));
    assert_eq!(c.values["complexity_tier"], json!("SIMPLE"));
    assert_eq!(c.values["complexity_mechanism"], json!("decision"));

    // a target that leaves the provider empty keeps it; "qwen/" is the model received
    let mut c = app();
    let r = route(&g, &mut c, "openai/gpt-4o", "COMPLEX question").await;
    assert_eq!(r.model, "openai/big");
    assert_eq!(r.fallbacks, Some(vec!["qwen/gpt-4o".to_string()]));

    // no model for the tier, no tier, and no router: the model is kept
    for (text, tier) in [("MEDIUM q", Some("MEDIUM")), ("who knows", None)] {
        let mut c = app();
        let r = route(&g, &mut c, "openai/gpt-4o", text).await;
        assert_eq!(r.model, "openai/gpt-4o");
        assert_eq!(
            c.values.get("complexity_tier").and_then(Value::as_str),
            tier
        );
        assert_eq!(c.values["model_router_id"], json!("r1"));
    }
    let calls = model.0.load(std::sync::atomic::Ordering::SeqCst);
    let mut c = ctx(None);
    let r = route(&g, &mut c, "openai/gpt-4o", "SIMPLE question").await;
    assert_eq!(r.model, "openai/gpt-4o");
    assert!(!c.values.contains_key("model_router_id"));
    assert_eq!(
        model.0.load(std::sync::atomic::Ordering::SeqCst),
        calls,
        "a request no router takes is not classified"
    );
}

#[tokio::test]
async fn model_routers_run_after_rules_and_before_access() {
    let (s, g) = setup().await;
    put_router(
        &s,
        "glob",
        json!({"enabled": true}),
        json!([{"tier": "SIMPLE", "provider": "qwen", "model": "global", "weight": 1}]),
    )
    .await;
    put_router(
        &s,
        "vk",
        json!({"enabled": true, "scope": "virtual_key", "scope_id": "vk1", "cel_expression": "model == 'ruled'"}),
        json!([{"tier": "SIMPLE", "model": "not-allowed-model", "weight": 1}]),
    )
    .await;
    s.doc_put(
        "routing_rule",
        "rr",
        "rr",
        &json!({"id": "rr", "name": "rr", "cel_expression": "model == 'gpt-4o'", "fallbacks": ["qwen/x"],
            "targets": [{"provider": "openai", "model": "ruled", "key_id": "k-openai", "weight": 1}]}),
    )
    .await
    .unwrap();
    let (_engine, model) = with_tier_model(&g).await;
    g.reload().await.unwrap();

    // The rule's key belongs to its provider: gone on another one. The rule's
    // fallbacks stay when the target has none.
    let mut c = ctx(None);
    let r = route(&g, &mut c, "openai/gpt-4o", "SIMPLE").await;
    assert_eq!(r.model, "qwen/global");
    assert_eq!(r.fallbacks, Some(vec!["qwen/x".to_string()]));
    assert!(!c.values.contains_key("pinned_keys"));

    // The narrower router takes a virtual key's request, and the key's
    // allowlist sees the model it chose.
    let mut c = ctx(Some("sk-ogr-good"));
    let mut r = req("openai/gpt-4o");
    r.messages = vec![ChatMessage::text(ogr_schemas::Role::User, "SIMPLE")];
    let out = g.pre_hook(&mut c, &mut r).await.unwrap();
    assert_eq!(c.values["model_router_id"], json!("vk"));
    assert!(matches!(out, PreHookOutcome::Deny(e) if e.status() == 403));

    // An unknown key is refused before anything is classified.
    let calls = model.0.load(std::sync::atomic::Ordering::SeqCst);
    let mut c = ctx(Some("sk-ogr-unknown"));
    let out = g.pre_hook(&mut c, &mut r).await.unwrap();
    assert!(matches!(out, PreHookOutcome::Deny(e) if e.status() == 401));
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), calls);
}

#[tokio::test]
async fn tool_loops_and_sessions_keep_their_tier() {
    let (s, g) = setup().await;
    let targets = json!([
        {"tier": "SIMPLE", "model": "small", "weight": 1},
        {"tier": "COMPLEX", "model": "big", "weight": 1},
    ]);
    put_router(&s, "r", json!({"enabled": true}), targets).await;
    let (_engine, model) = with_tier_model(&g).await;
    g.reload().await.unwrap();
    let calls = || model.0.load(std::sync::atomic::Ordering::SeqCst);
    let sess = |agent: &str| {
        let mut c = ctx(None);
        c.headers.insert("x-ogr-session-id".into(), "s1".into());
        if !agent.is_empty() {
            c.headers
                .insert("x-claude-code-agent-id".into(), agent.into());
        }
        c
    };
    let r = route(&g, &mut sess(""), "openai/m", "COMPLEX task").await;
    assert_eq!((r.model.as_str(), calls()), ("openai/big", 1));
    // Its tool loop is not classified again…
    let tool = |text: &str| {
        let mut r = req("openai/m");
        r.messages = vec![
            ChatMessage::text(ogr_schemas::Role::User, text),
            ChatMessage::text(ogr_schemas::Role::Tool, "output"),
        ];
        r
    };
    let mut r = tool("COMPLEX task");
    let mut c = sess("");
    g.pre_hook(&mut c, &mut r).await.unwrap();
    assert_eq!((r.model.as_str(), calls()), ("openai/big", 1));
    assert_eq!(c.values["complexity_mechanism"], json!("session"));
    // …but a subagent's is its own.
    let mut r = tool("SIMPLE task");
    g.pre_hook(&mut sess("sub"), &mut r).await.unwrap();
    assert_eq!((r.model.as_str(), calls()), ("openai/small", 2));
    // Without session routing a new turn starts over; with it, the tier holds.
    let r = route(&g, &mut sess(""), "openai/m", "SIMPLE thanks").await;
    assert_eq!(r.model, "openai/small");
    let mut doc: Value = s.doc_get("model_router", "r").await.unwrap().unwrap();
    doc["session"] = json!({"enabled": true});
    s.doc_put("model_router", "r", "r", &doc).await.unwrap();
    g.reload().await.unwrap();
    for text in ["COMPLEX task", "SIMPLE thanks"] {
        let r = route(&g, &mut sess(""), "openai/m", text).await;
        assert_eq!(r.model, "openai/big");
    }
    // A reload keeps the session.
    g.reload().await.unwrap();
    let r = route(&g, &mut sess(""), "openai/m", "SIMPLE again").await;
    assert_eq!(r.model, "openai/big");
}

/// A virtual key, its team and its customer each with a $1 budget.
pub(crate) async fn with_budgets(s: &ConfigStore) {
    for (id, vk, team, customer) in [
        ("bv", Some("vk1"), None, None),
        ("bt", None, Some("t1"), None),
        ("bc", None, None, Some("c1")),
    ] {
        s.put_budget(&Budget {
            id: id.into(),
            virtual_key_id: vk.map(String::from),
            team_id: team.map(String::from),
            customer_id: customer.map(String::from),
            max_limit: 1.0,
            reset_duration: "1d".into(),
            last_reset: now(),
            ..Default::default()
        })
        .await
        .unwrap();
    }
}

pub(crate) fn used(g: &Governance, id: &str) -> f64 {
    g.usage.lock().unwrap().budgets[id].current_usage
}

#[tokio::test]
async fn classification_is_charged_and_stops_with_the_budget() {
    let (s, g) = setup().await;
    with_budgets(&s).await;
    let t = json!([{"tier": "SIMPLE", "model": "gpt-4o", "weight": 1}]);
    put_router(&s, "r", json!({"enabled": true}), t).await;
    let (_engine, model) = with_tier_model(&g).await;
    g.reload().await.unwrap();
    let calls = || model.0.load(std::sync::atomic::Ordering::SeqCst);
    let ask = async || {
        let mut c = ctx(Some("sk-ogr-good"));
        let mut r = req("openai/gpt-4o");
        r.messages = vec![ChatMessage::text(ogr_schemas::Role::User, "SIMPLE")];
        match g.pre_hook(&mut c, &mut r).await.unwrap() {
            PreHookOutcome::Continue => (200, c),
            PreHookOutcome::Deny(e) => (e.status(), c),
            _ => panic!(),
        }
    };
    let (status, c) = ask().await;
    assert_eq!((status, calls()), (200, 1));
    for id in ["bv", "bt", "bc"] {
        assert!((used(&g, id) - 0.25).abs() < 1e-9, "{id}");
    }
    assert!(
        c.values["routing_engine_logs"]
            .to_string()
            .contains("charged to budgets")
    );
    assert!(
        !c.values.contains_key("cost"),
        "the request's own cost is its own"
    );
    // The fourth call spends the last of it. That request itself is refused by
    // the ordinary limit check, and the next ones cost nothing.
    assert_eq!(ask().await.0, 200);
    assert_eq!(ask().await.0, 200);
    assert_eq!((ask().await.0, calls()), (402, 4));
    for _ in 0..5 {
        assert_eq!((ask().await.0, calls()), (402, 4));
    }
    // A team's spent budget stops it as well.
    g.reset_usage(&["bv".into(), "bc".into()], &[]);
    assert_eq!((ask().await.0, calls()), (402, 4));
    assert_eq!(used(&g, "bv"), 0.0);
}

#[tokio::test]
async fn rules_classify_only_admitted_callers() {
    let (s, g) = setup().await;
    with_budgets(&s).await;
    s.kv_set(
        complexity::KV_KEY,
        &json!({"classifier": "decision", "decision": {"provider": "s1", "model": "m"}}),
    )
    .await
    .unwrap();
    s.doc_put(
        "routing_rule",
        "rr",
        "rr",
        &json!({"id": "rr", "name": "rr", "scope": "team", "scope_id": "t1", "cel_expression": "complexity_tier == 'SIMPLE'",
            "targets": [{"provider": "qwen", "model": "cheap", "weight": 1}]}),
    )
    .await
    .unwrap();
    let (_engine, model) = with_tier_model(&g).await;
    g.reload().await.unwrap();
    let calls = || model.0.load(std::sync::atomic::Ordering::SeqCst);
    let mut r = req("openai/gpt-4o");
    r.messages = vec![ChatMessage::text(ogr_schemas::Role::User, "SIMPLE")];
    for vk in ["sk-ogr-unknown", "sk-ogr-off"] {
        let out = g
            .pre_hook(&mut ctx(Some(vk)), &mut r.clone())
            .await
            .unwrap();
        assert!(matches!(out, PreHookOutcome::Deny(_)));
    }
    // Not in the rule's scope: nothing to classify.
    g.pre_hook(&mut ctx(None), &mut r.clone()).await.unwrap();
    assert_eq!(calls(), 0);
    let mut routed = r.clone();
    let mut c = ctx(Some("sk-ogr-good"));
    g.pre_hook(&mut c, &mut routed).await.unwrap();
    assert_eq!((routed.model.as_str(), calls()), ("qwen/cheap", 1));
    assert!((used(&g, "bv") - 0.25).abs() < 1e-9);
}

#[tokio::test]
async fn a_rate_limited_key_is_not_classified() {
    let (s, g) = setup().await;
    s.put_rate_limit(&RateLimit {
        id: "rl".into(),
        request_max_limit: Some(1),
        request_reset_duration: Some("1h".into()),
        request_last_reset: now(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut vk: VirtualKey = s.doc_get("virtual_key", "vk1").await.unwrap().unwrap();
    vk.rate_limit_id = Some("rl".into());
    s.put_virtual_key(&vk).await.unwrap();
    put_router(&s, "r", json!({"enabled": true}), json!([])).await;
    let (_engine, model) = with_tier_model(&g).await;
    g.reload().await.unwrap();
    let mut statuses = Vec::new();
    for _ in 0..3 {
        let mut r = req("openai/gpt-4o");
        r.messages = vec![ChatMessage::text(ogr_schemas::Role::User, "SIMPLE")];
        let mut c = ctx(Some("sk-ogr-good"));
        statuses.push(match g.pre_hook(&mut c, &mut r).await.unwrap() {
            PreHookOutcome::Deny(e) => e.status(),
            _ => 200,
        });
    }
    // The check does not count the request twice.
    assert_eq!(statuses, [200, 429, 429]);
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shared_usage_between_nodes() {
    use crate::shared_usage::{CounterKind, UsageDelta};
    async fn node() -> (Arc<ConfigStore>, Arc<Governance>) {
        let (s, g) = setup().await;
        s.put_rate_limit(&RateLimit {
            id: "rl".into(),
            request_max_limit: Some(3),
            request_reset_duration: Some("1h".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        let mut t: Team = s.doc_get("team", "t1").await.unwrap().unwrap();
        t.rate_limit_id = Some("rl".into());
        s.put_team(&t).await.unwrap();
        g.reload().await.unwrap();
        g.share_usage();
        (s, g)
    }
    let (_sa, a) = node().await;
    let (_sb, b) = node().await;
    let ok = |g: &Governance| {
        g.evaluate(&mut ctx(Some("sk-ogr-good")), &mut req("openai/gpt-4o"))
            .is_ok()
    };
    // Windows started independently: states align them on the earlier start.
    a.counter_states();
    std::thread::sleep(std::time::Duration::from_millis(5));
    b.counter_states();
    b.merge_counter_states(&a.counter_states());
    assert_eq!(a.counter_states()[0].window, b.counter_states()[0].window);

    assert!(ok(&a) && ok(&a));
    let d = a.take_usage();
    assert_eq!(
        d,
        vec![UsageDelta {
            kind: CounterKind::Requests,
            id: "rl".into(),
            amount: 2.0
        }]
    );
    assert!(a.take_usage().is_empty(), "drained");
    b.add_remote_usage(Utc::now(), &d);
    assert!(ok(&b), "third request cluster-wide");
    assert!(!ok(&b), "limit holds across nodes");
    // Usage counted before the window started is dropped.
    b.add_remote_usage(Utc::now() - chrono::Duration::hours(2), &d);
    assert_eq!(b.counter_states()[0].usage, 3.0);
    // A lost delta is repaired by state merge (max, never sum).
    a.merge_counter_states(&b.counter_states());
    assert_eq!(a.counter_states()[0].usage, 3.0);
    a.merge_counter_states(&b.counter_states());
    assert_eq!(a.counter_states()[0].usage, 3.0);
    // API resets reach the hook; peers apply them without echoing.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    a.on_usage_reset(move |_, r| s2.lock().unwrap().extend_from_slice(r));
    a.reset_usage(&[], &["rl".into()]);
    assert_eq!(*seen.lock().unwrap(), vec!["rl".to_string()]);
    b.reset_usage_local(&[], &["rl".into()]);
    assert!(ok(&b));
}

// Bifrost #10082 and #10142: exhaust each scope before descending to the next.
#[tokio::test]
async fn bifrost_secondary_memberships() {
    let (s, g) = setup().await;
    for (scope, id) in [
        ("team", "other"),
        ("customer", "secondary"),
        ("team", "primary"),
    ] {
        put_rule(
            &s,
            id,
            json!({"name":id,"scope":scope,"scope_id":id,
            "cel_expression":"true","targets":[{"provider":"openai","model":"gpt-4o","weight":1}]}),
        )
        .await;
    }
    g.reload().await.unwrap();
    for (primary, teams, expected) in [
        ("first", json!(["", "first", "other"]), "other"),
        ("primary", json!(["other", "primary"]), "primary"),
        ("first", json!([]), "secondary"),
    ] {
        let mut c = ctx(None);
        c.team = Some(primary.into());
        c.customer = Some("direct".into());
        c.values.insert("team_ids".into(), teams);
        c.values
            .insert("customer_ids".into(), json!(["direct", "secondary"]));
        g.evaluate(&mut c, &mut req("fast")).unwrap();
        assert_eq!(c.values.get("routing_rule_name"), Some(&json!(expected)));
    }
}
