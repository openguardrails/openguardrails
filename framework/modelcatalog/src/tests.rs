use super::*;
use ogr_schemas::Usage;

fn usage(prompt: u64, completion: u64) -> Usage {
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        extra: Map::new(),
    }
}

fn q(provider: &str, model: &str) -> CostQuery {
    CostQuery {
        provider: provider.into(),
        model: model.into(),
        mode: "chat".into(),
        scopes: Scopes {
            provider: provider.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-12
}

#[test]
fn embedded_datasheet_parses() {
    let c = ModelCatalog::embedded();
    let r = c.lookup("openai", "gpt-4o", &["chat"], None).unwrap();
    assert_eq!(r.f("input_cost_per_token"), Some(2.5e-6));
    assert!(
        c.lookup("gemini", "gemini-2.5-pro", &["chat"], None)
            .is_some()
    );
    assert!(
        c.lookup("deepseek", "deepseek-chat", &["chat"], None)
            .is_some()
    );
    assert!(
        c.lookup("openrouter", "qwen/qwen3-coder", &["chat"], None)
            .is_some()
    );
    assert!(
        c.providers_for_model("gpt-4o")
            .contains(&"openai".to_string())
    );
    assert!(c.base_models().contains(&"claude-sonnet-4-5".to_string()));
}

#[test]
fn lookup_tolerates_dates_bases_and_aggregators() {
    let c = ModelCatalog::embedded();
    // dated snapshot
    assert_eq!(
        c.lookup("openai", "gpt-4o-2024-08-06", &["chat"], None)
            .unwrap()
            .model,
        "gpt-4o"
    );
    // base model name → dated row
    assert_eq!(
        c.lookup("anthropic", "claude-sonnet-4-5", &["chat"], None)
            .unwrap()
            .model,
        "claude-sonnet-4-5-20250929"
    );
    // aggregator id falls back to the vendor row
    assert_eq!(
        c.lookup("openrouter", "openai/gpt-4o-mini", &["chat"], None)
            .unwrap()
            .provider,
        "openai"
    );
    // custom provider borrows the base provider's row
    assert!(
        c.lookup("my-openai", "gpt-4o", &["chat"], Some("openai"))
            .is_some()
    );
    // unknown provider borrows any row; known provider without the model does not
    assert!(c.lookup("azure", "gpt-4o", &["chat"], None).is_some());
    assert!(c.lookup("anthropic", "gpt-4o", &["chat"], None).is_none());
}

#[test]
fn text_cost_with_cache_and_tiers() {
    let c = ModelCatalog::embedded();
    // gpt-4o: $2.5/M in, $10/M out
    let cost = c.cost(&q("openai", "gpt-4o"), &usage(1000, 500)).unwrap();
    assert!(close(cost, 1000.0 * 2.5e-6 + 500.0 * 10e-6));

    // anthropic with cache read/write
    let mut u = usage(1000, 100);
    u.extra.insert(
        "prompt_tokens_details".into(),
        json!({"cached_tokens": 600, "cache_creation_tokens": 200}),
    );
    let cost = c
        .cost(&q("anthropic", "claude-sonnet-4-5-20250929"), &u)
        .unwrap();
    let want = 200.0 * 3e-6 + 600.0 * 0.3e-6 + 200.0 * 3.75e-6 + 100.0 * 15e-6;
    assert!(close(cost, want), "{cost} vs {want}");

    // above 200k prompt tokens → long-context rates
    let cost = c
        .cost(
            &q("anthropic", "claude-sonnet-4-5-20250929"),
            &usage(250_000, 10),
        )
        .unwrap();
    assert!(close(cost, 250_000.0 * 6e-6 + 10.0 * 22.5e-6));

    // embeddings bill prompt only
    let mut eq = q("openai", "text-embedding-3-small");
    eq.mode = "embedding".into();
    let cost = c.cost(&eq, &usage(1_000_000, 0)).unwrap();
    assert!(close(cost, 0.02));

    // unpriced model
    assert!(
        c.cost(&q("openai", "no-such-model"), &usage(10, 10))
            .is_none()
    );
}

#[test]
fn pricing_override_scopes() {
    let c = ModelCatalog::embedded();
    c.set_pricing_overrides(&[
        json!({"id": "g", "name": "g", "scope_kind": "global", "match_type": "wildcard",
               "pattern": "gpt-4*", "pricing_patch": "{\"input_cost_per_token\": 1e-6}"}),
        json!({"id": "p", "name": "p", "scope_kind": "provider", "provider_id": "openai",
               "match_type": "exact", "pattern": "gpt-4o", "pricing_patch": "{\"input_cost_per_token\": 2e-6}"}),
        json!({"id": "v", "name": "v", "scope_kind": "virtual_key", "virtual_key_id": "vk1",
               "match_type": "exact", "pattern": "gpt-4o", "request_types": ["chat_completion"],
               "pricing_patch": {"input_cost_per_token": 3e-6, "output_cost_per_token": 0}}),
        json!({"id": "new", "name": "n", "scope_kind": "global", "match_type": "exact",
               "pattern": "my-model", "pricing_patch": "{\"input_cost_per_token\": 1e-6, \"output_cost_per_token\": 1e-6}"}),
    ]);
    // provider scope beats global
    let cost = c.cost(&q("openai", "gpt-4o"), &usage(1000, 0)).unwrap();
    assert!(close(cost, 1000.0 * 2e-6));
    // global wildcard
    let cost = c.cost(&q("openai", "gpt-4.1"), &usage(1000, 0)).unwrap();
    assert!(close(cost, 1000.0 * 1e-6));
    // virtual key scope beats provider
    let mut vq = q("openai", "gpt-4o");
    vq.scopes.virtual_key_id = Some("vk1".into());
    let cost = c.cost(&vq, &usage(1000, 1000)).unwrap();
    assert!(close(cost, 1000.0 * 3e-6));
    // ...but only for its request types
    vq.mode = "embedding".into();
    let (_, applied) = c.pricing_for(&vq).unwrap_or_default();
    assert_ne!(applied.as_deref(), Some("v"));
    // an override can price a model missing from the datasheet
    let cost = c.cost(&q("custom", "my-model"), &usage(10, 10)).unwrap();
    assert!(close(cost, 20.0 * 1e-6));
    // catalog view: applied with provider only, matching lists all
    let (applied, matching) = c.catalog_overrides("gpt-4o", "openai", "chat");
    assert_eq!(applied.unwrap().id, "p");
    assert_eq!(
        matching.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
        vec!["v", "p", "g"]
    );
}

#[tokio::test]
async fn datasheet_overrides_patch_and_persist() {
    let db = ogr_framework::db::open_memory().await.unwrap();
    let store = ConfigStore::new(db).await.unwrap();
    let c = ModelCatalog::new(Some(store.clone()), None);
    c.load().await.unwrap();

    let saved = c
        .save_override(SaveOverrideRequest {
            provider: "openai".into(),
            model: "gpt-4o".into(),
            mode: "chat".into(),
            pricing_patch: Some(json!({"input_cost_per_token": 5e-6})),
            params_patch: Some(json!({"max_tokens": 100})),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.baseline.as_ref().unwrap().pricing["input_cost_per_token"],
        json!(2.5e-6)
    );
    let cost = c.cost(&q("openai", "gpt-4o"), &usage(1000, 0)).unwrap();
    assert!(close(cost, 1000.0 * 5e-6));

    // listing marks it overridden; detail exposes both param blobs
    let (entries, total) = c.list_entries(&EntryQuery {
        overridden_only: true,
        ..Default::default()
    });
    assert_eq!(total, 1);
    assert_eq!(entries[0]["effective"]["input_cost_per_token"], json!(5e-6));
    assert_eq!(
        entries[0]["upstream"]["input_cost_per_token"],
        json!(2.5e-6)
    );
    let d = c.entry_detail("openai", "gpt-4o", "chat").unwrap();
    assert_eq!(d["effective_params"]["max_tokens"], json!(100));

    // survives a reload from the store
    let c2 = ModelCatalog::new(Some(store.clone()), None);
    c2.load().await.unwrap();
    let cost = c2.cost(&q("openai", "gpt-4o"), &usage(1000, 0)).unwrap();
    assert!(close(cost, 1000.0 * 5e-6));

    // custom entry
    c.save_override(SaveOverrideRequest {
        provider: "ollama".into(),
        model: "llama3".into(),
        mode: "chat".into(),
        is_custom: true,
        pricing_patch: Some(json!({"input_cost_per_token": 0, "output_cost_per_token": 0})),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(c.cost(&q("ollama", "llama3"), &usage(10, 10)), Some(0.0));
    let (entries, _) = c.list_entries(&EntryQuery {
        provider: "ollama".into(),
        ..Default::default()
    });
    assert_eq!(entries[0]["is_custom"], json!(true));

    // empty patches on a non-custom target remove the override
    let removed = c
        .save_override(SaveOverrideRequest {
            provider: "openai".into(),
            model: "gpt-4o".into(),
            mode: "chat".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(removed.is_none());
    let cost = c.cost(&q("openai", "gpt-4o"), &usage(1000, 0)).unwrap();
    assert!(close(cost, 1000.0 * 2.5e-6));

    // validation
    assert!(
        c.save_override(SaveOverrideRequest {
            provider: "openai".into(),
            model: "gpt-4o".into(),
            pricing_patch: Some(json!({"model": "x"})),
            ..Default::default()
        })
        .await
        .is_err()
    );
    assert!(c.delete_override("nope").await.is_err());
}

#[tokio::test]
async fn upstream_sync_keeps_overrides() {
    let c = ModelCatalog::embedded();
    c.save_override(SaveOverrideRequest {
        provider: "openai".into(),
        model: "gpt-4o".into(),
        mode: String::new(),
        pricing_patch: Some(json!({"output_cost_per_token": 1e-6})),
        ..Default::default()
    })
    .await
    .unwrap();
    let sheet = r#"{"gpt-4o": {"provider": "openai", "mode": "chat", "input_cost_per_token": 1e-6, "output_cost_per_token": 9e-6},
                    "vertex_ai/gemini-2.5-pro": {"provider": "vertex_ai-language-models", "mode": "chat", "input_cost_per_token": 1e-6}}"#;
    // the two synced rows plus the built-in Ngila-Judge and Xiangxin rows
    assert_eq!(c.replace_upstream(sheet, None).unwrap(), 4);
    let r = c.lookup("openai", "gpt-4o", &["chat"], None).unwrap();
    assert_eq!(r.f("input_cost_per_token"), Some(1e-6));
    assert_eq!(r.f("output_cost_per_token"), Some(1e-6));
    assert!(
        c.lookup("vertex", "gemini-2.5-pro", &["chat"], None)
            .is_some()
    );
    // drift is reported against the new upstream
    let (entries, _) = c.list_entries(&EntryQuery {
        overridden_only: true,
        ..Default::default()
    });
    assert_eq!(
        entries[0]["drifted_fields"],
        json!(["pricing.output_cost_per_token"])
    );
}

#[test]
fn model_parameters_resolve() {
    let c = ModelCatalog::embedded();
    let p = c.model_parameters("openai/gpt-4o").unwrap();
    assert_eq!(p["provider"], json!("openai"));
    assert!(p["model_parameters"].as_array().unwrap().len() > 3);
    assert!(c.model_parameters("claude-haiku-4-5-20251001").is_some());
    assert!(c.model_parameters("nope-model").is_none());
}

#[test]
fn date_suffix() {
    assert_eq!(strip_date_suffix("gpt-4o-2024-08-06"), Some("gpt-4o"));
    assert_eq!(
        strip_date_suffix("claude-3-haiku-20240307"),
        Some("claude-3-haiku")
    );
    assert_eq!(strip_date_suffix("gpt-4o"), None);
}

#[test]
fn ngila_judge_price_is_built_in() {
    let c = ModelCatalog::embedded();
    let mut dq = q("ngila", "ngila-judge");
    dq.mode = "decisions".into();
    let cost = c.cost(&dq, &usage(1_000_000, 500)).unwrap();
    assert!((cost - 0.042).abs() < 1e-12, "{cost}");
    // a synced datasheet that does not list it keeps the price
    c.replace_upstream(
        r#"{"gpt-4o":{"provider":"openai","mode":"chat","input_cost_per_token":1e-6}}"#,
        None,
    )
    .unwrap();
    assert!((c.cost(&dq, &usage(2_000_000, 0)).unwrap() - 0.084).abs() < 1e-12);
    let mut xq = q("xiangxin", "xiangxin");
    xq.mode = "decisions".into();
    assert!((c.cost(&xq, &usage(1_000_000, 900)).unwrap() - 0.006).abs() < 1e-12);
    // a datasheet of nothing is still rejected
    assert!(c.replace_upstream("{}", None).is_err());
}
