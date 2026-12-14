//! Projects at request time: header resolution, membership, access rules,
//! accounting modes, member splits and expiry.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use ogr_core::Context;
use ogr_framework::configstore::org::{
    Membership, ProfileBudgetLine, ProfileRateLimit, User, source,
};
use ogr_framework::configstore::{
    Budget, ConfigStore, ModelConfig, Team, VirtualKey, VkProviderConfig,
};
use ogr_framework::projects::{
    Project, ProjectMember, ProjectProviderConfig, accounting, membership, rebuild, rule, split,
};
use ogr_schemas::{ChatMessage, ChatRequest, OgrError, RequestType};
use serde_json::{Map, json};

use super::projects::{CTX_DISABLE_CONTENT_LOGGING, CTX_PROJECT_MCP_ACCESS};
use crate::{Chain, Governance, decision, stored_chain};

async fn store() -> Arc<ConfigStore> {
    let pool = ogr_framework::db::open_memory().await.unwrap();
    let s = ConfigStore::new(pool).await.unwrap();
    for p in ["openai", "anthropic"] {
        s.upsert_provider(p, &Map::new()).await.unwrap();
    }
    for (id, prov) in [
        ("k-openai", "openai"),
        ("k-anthropic", "anthropic"),
        ("k-anthropic-2", "anthropic"),
    ] {
        let k = json!({"id": id, "name": id, "value": "sk-x"});
        s.insert_key(prov, k.as_object().unwrap()).await.unwrap();
    }
    for u in ["alice", "bob", "carol"] {
        s.put_user(&User {
            id: u.into(),
            name: u.into(),
            email: format!("{u}@example.com"),
            active: true,
            teams: vec![Membership {
                id: "platform".into(),
                source: source::MANUAL.into(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();
        // Each user's key allows OpenAI only, with a $10 budget.
        s.put_virtual_key(&VirtualKey {
            id: format!("vk-{u}"),
            name: u.into(),
            value: format!("sk-ogr-{u}"),
            is_active: true,
            user_id: Some(u.into()),
            provider_configs: vec![VkProviderConfig {
                id: 1,
                provider: "openai".into(),
                allowed_models: vec!["*".into()],
                key_ids: vec!["*".into()],
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();
        s.put_budget(&budget(&format!("b-{u}"), 10.0, |b| {
            b.virtual_key_id = Some(format!("vk-{u}"))
        }))
        .await
        .unwrap();
    }
    s.put_team(&Team {
        id: "platform".into(),
        name: "Platform".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_budget(&budget("b-team", 100.0, |b| {
        b.team_id = Some("platform".into())
    }))
    .await
    .unwrap();
    // A key owned by the team (no user behind it).
    s.put_virtual_key(&VirtualKey {
        id: "vk-ci".into(),
        name: "ci".into(),
        value: "sk-ogr-ci".into(),
        is_active: true,
        team_id: Some("platform".into()),
        allow_all_providers: true,
        ..Default::default()
    })
    .await
    .unwrap();
    // A deployment-wide cap.
    s.put_model_config(&ModelConfig {
        id: "mc-global".into(),
        model_name: "*".into(),
        scope: "global".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_budget(&budget("b-global", 1000.0, |b| {
        b.model_config_id = Some("mc-global".into())
    }))
    .await
    .unwrap();
    s
}

fn budget(id: &str, limit: f64, owner: impl Fn(&mut Budget)) -> Budget {
    let mut b = Budget {
        id: id.into(),
        max_limit: limit,
        reset_duration: "1M".into(),
        last_reset: Utc::now().to_rfc3339(),
        ..Default::default()
    };
    owner(&mut b);
    b
}

fn line(max: f64) -> ProfileBudgetLine {
    ProfileBudgetLine {
        max_limit: max,
        reset_duration: "1M".into(),
        ..Default::default()
    }
}

fn provider(name: &str, models: &[&str]) -> ProjectProviderConfig {
    ProjectProviderConfig {
        provider_name: name.into(),
        allowed_models: models.iter().map(|m| m.to_string()).collect(),
        key_ids: vec!["*".into()],
        ..Default::default()
    }
}

fn project(name: &str, access_rule: &str, acct: &str) -> Project {
    Project {
        id: format!("p-{name}"),
        name: name.into(),
        is_active: true,
        membership_mode: membership::EXPLICIT.into(),
        access_rule: access_rule.into(),
        accounting_mode: acct.into(),
        split_policy: split::NONE.into(),
        budgets: vec![line(50.0)],
        ..Default::default()
    }
}

/// Save a project with a roster (counters and slices built as the API does).
async fn put(s: &ConfigStore, mut p: Project, users: &[&str]) -> Project {
    let gov = s.load_governance().await.unwrap();
    let mut members: Vec<ProjectMember> = users
        .iter()
        .map(|u| ProjectMember {
            id: format!("m-{}-{u}", p.id),
            project_id: p.id.clone(),
            user_id: u.to_string(),
            ..Default::default()
        })
        .collect();
    p.validate(members.len()).unwrap();
    let c = rebuild(&mut p, &mut members, &gov, &HashSet::new());
    s.save_counters(&c).await.unwrap();
    for m in &members {
        s.put_project_member(m).await.unwrap();
    }
    s.put_project(&p).await.unwrap();
    p
}

fn req(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![ChatMessage::default()],
        ..Default::default()
    }
}

fn ctx(vk: Option<&str>, headers: &[(&str, &str)]) -> Context {
    let mut c = Context::new(RequestType::ChatCompletion);
    c.virtual_key = vk.map(|v| format!("sk-ogr-{v}"));
    for (k, v) in headers {
        c.headers.insert(k.to_string(), v.to_string());
    }
    c
}

fn run(
    g: &Governance,
    vk: Option<&str>,
    headers: &[(&str, &str)],
    model: &str,
) -> Result<(Context, ChatRequest), OgrError> {
    let mut c = ctx(vk, headers);
    let mut r = req(model);
    g.evaluate(&mut c, &mut r)?;
    Ok((c, r))
}

fn ids(c: &Context) -> Vec<String> {
    stored_chain(c)
        .unwrap()
        .budgets
        .into_iter()
        .map(|(_, id)| id)
        .collect()
}

fn kind(e: &OgrError) -> &str {
    e.error.kind.as_deref().unwrap_or("")
}

const NOT_FOUND: &str = "not found. It does not exist or does not admit this request.";

#[tokio::test]
async fn headers_resolve_once_and_refuse_with_one_answer() {
    let s = store().await;
    put(
        &s,
        project("eval", rule::UNION, accounting::BOTH),
        &["alice"],
    )
    .await;
    let g = Governance::new(s.clone()).await.unwrap();

    // No header: served as today, nothing stamped.
    let (c, _) = run(&g, Some("alice"), &[], "openai/gpt-4o").unwrap();
    assert!(!c.values.contains_key("project_id"));

    // By name and by id (OGR and Bifrost headers).
    for h in [
        ("x-ogr-project-name", "eval"),
        ("x-bf-project-name", "eval"),
        ("x-ogr-project-id", "p-eval"),
        ("x-bf-project-id", "p-eval"),
    ] {
        let (c, _) = run(&g, Some("alice"), &[h], "openai/gpt-4o").unwrap();
        assert_eq!(c.values["project_id"], json!("p-eval"), "{h:?}");
        assert_eq!(c.values["project_name"], json!("eval"));
    }

    // Unknown: 403 access_blocked naming what was sent.
    let e = run(
        &g,
        Some("alice"),
        &[("x-ogr-project-name", "nope")],
        "openai/gpt-4o",
    )
    .unwrap_err();
    assert_eq!(e.status_code, Some(403));
    assert_eq!(kind(&e), decision::ACCESS_BLOCKED);
    assert_eq!(e.error.message, format!("project \"nope\" {NOT_FOUND}"));

    // An id header decides when present, even empty, and wins over the name.
    let e = run(
        &g,
        Some("alice"),
        &[("x-ogr-project-id", ""), ("x-ogr-project-name", "eval")],
        "openai/gpt-4o",
    )
    .unwrap_err();
    assert_eq!(e.error.message, format!("project \"\" {NOT_FOUND}"));
    let e = run(
        &g,
        Some("alice"),
        &[("x-ogr-project-id", "x"), ("x-ogr-project-name", "eval")],
        "openai/gpt-4o",
    )
    .unwrap_err();
    assert_eq!(kind(&e), decision::ACCESS_BLOCKED);
}

#[tokio::test]
async fn membership_explicit_and_open() {
    let s = store().await;
    put(
        &s,
        project("eval", rule::UNION, accounting::BOTH),
        &["alice"],
    )
    .await;
    let mut open = project("batch", rule::UNION, accounting::BOTH);
    open.membership_mode = membership::OPEN.into();
    put(&s, open, &[]).await;
    let mut empty = project("draft", rule::UNION, accounting::BOTH);
    empty.id = "p-draft".into();
    put(&s, empty, &[]).await;
    let g = Governance::new(s.clone()).await.unwrap();

    // Not on the roster: the same answer as a project that does not exist.
    let e = run(
        &g,
        Some("bob"),
        &[("x-ogr-project-name", "eval")],
        "openai/gpt-4o",
    )
    .unwrap_err();
    assert_eq!(e.error.message, format!("project \"eval\" {NOT_FOUND}"));
    // A key with no user behind it never matches a roster.
    let e = run(
        &g,
        Some("ci"),
        &[("x-ogr-project-name", "eval")],
        "openai/gpt-4o",
    )
    .unwrap_err();
    assert_eq!(kind(&e), decision::ACCESS_BLOCKED);
    // An explicit project with an empty roster admits nobody.
    assert!(
        run(
            &g,
            Some("alice"),
            &[("x-ogr-project-name", "draft")],
            "openai/gpt-4o"
        )
        .is_err()
    );
    // Open membership admits every caller, a team key and a keyless one included.
    for vk in [Some("bob"), Some("ci"), None] {
        let (c, _) = run(&g, vk, &[("x-ogr-project-name", "batch")], "openai/gpt-4o").unwrap();
        assert_eq!(c.values["project_name"], json!("batch"));
    }
}

#[tokio::test]
async fn disabled_and_expired_projects_refuse() {
    let s = store().await;
    let mut off = project("off", rule::UNION, accounting::BOTH);
    off.is_active = false;
    put(&s, off, &["alice"]).await;
    let mut old = project("old", rule::UNION, accounting::BOTH);
    old.expires_at = Some((Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
    put(&s, old, &["alice"]).await;
    let mut later = project("later", rule::UNION, accounting::BOTH);
    later.expires_at = Some((Utc::now() + chrono::Duration::days(7)).to_rfc3339());
    put(&s, later, &["alice"]).await;
    let g = Governance::new(s.clone()).await.unwrap();
    let e = run(
        &g,
        Some("alice"),
        &[("x-ogr-project-name", "off")],
        "openai/gpt-4o",
    )
    .unwrap_err();
    assert_eq!(
        (e.status_code, kind(&e)),
        (Some(403), decision::ACCESS_BLOCKED)
    );
    assert_eq!(e.error.message, "project \"off\" is disabled");
    let e = run(
        &g,
        Some("alice"),
        &[("x-ogr-project-name", "old")],
        "openai/gpt-4o",
    )
    .unwrap_err();
    assert_eq!(e.error.message, "project \"old\" has expired");
    // A non-member asking for an expired project still learns nothing.
    let e = run(
        &g,
        Some("bob"),
        &[("x-ogr-project-name", "old")],
        "openai/gpt-4o",
    )
    .unwrap_err();
    assert!(e.error.message.ends_with(NOT_FOUND));
    run(
        &g,
        Some("alice"),
        &[("x-ogr-project-name", "later")],
        "openai/gpt-4o",
    )
    .unwrap();
}

#[tokio::test]
async fn intersect_narrows_and_union_extends() {
    let s = store().await;
    let mut restrict = project("restrict", rule::INTERSECT, accounting::BOTH);
    restrict.provider_configs = vec![
        provider("openai", &["gpt-4o-mini"]),
        provider("anthropic", &["*"]),
    ];
    put(&s, restrict, &["alice"]).await;
    put(
        &s,
        project("nothing", rule::INTERSECT, accounting::BOTH),
        &["alice"],
    )
    .await;
    let mut extend = project("extend", rule::UNION, accounting::BOTH);
    extend.provider_configs = vec![provider("anthropic", &["regex:claude-.*"])];
    put(&s, extend, &["alice"]).await;
    put(
        &s,
        project("cost-center", rule::UNION, accounting::BOTH),
        &["alice"],
    )
    .await;
    let g = Governance::new(s.clone()).await.unwrap();
    let h = |n: &'static str| [("x-ogr-project-name", n)];

    // Restrict: only what both allow.
    let (c, _) = run(&g, Some("alice"), &h("restrict"), "openai/gpt-4o-mini").unwrap();
    assert_eq!(c.allowed_providers, Some(vec!["openai".to_string()]));
    let e = run(&g, Some("alice"), &h("restrict"), "openai/gpt-4o").unwrap_err();
    assert_eq!(kind(&e), decision::MODEL_BLOCKED);
    assert!(
        e.error.message.contains("project 'restrict'"),
        "{}",
        e.error.message
    );
    // The project allows Anthropic but the caller does not: still refused.
    assert!(run(&g, Some("alice"), &h("restrict"), "anthropic/claude-3").is_err());
    // Restrict with no providers permits nothing.
    assert!(run(&g, Some("alice"), &h("nothing"), "openai/gpt-4o").is_err());
    // Without a key the caller is unrestricted: the project alone decides.
    run(&g, None, &h("restrict"), "anthropic/claude-3").unwrap_err(); // not a member
    // Extend: the caller's OpenAI plus the project's Anthropic (regex, case-insensitive).
    run(&g, Some("alice"), &h("extend"), "openai/gpt-4o").unwrap();
    run(&g, Some("alice"), &h("extend"), "anthropic/Claude-Sonnet-4").unwrap();
    let e = run(&g, Some("alice"), &h("extend"), "anthropic/opus").unwrap_err();
    assert_eq!(kind(&e), decision::MODEL_BLOCKED);
    // A bare model is spread over every provider the composition allows.
    let (_, r) = run(&g, Some("alice"), &h("extend"), "claude-haiku").unwrap();
    assert!(r.model.ends_with("/claude-haiku"), "{}", r.model);
    assert_eq!(r.fallbacks.as_ref().map(Vec::len), Some(1));
    // Without the project Anthropic stays closed to her.
    assert!(run(&g, Some("alice"), &[], "anthropic/claude-haiku").is_err());
    // A cost center (union, no providers) leaves access as it was.
    run(&g, Some("alice"), &h("cost-center"), "openai/gpt-4o").unwrap();
    assert!(run(&g, Some("alice"), &h("cost-center"), "anthropic/claude-3").is_err());
}

#[tokio::test]
async fn project_key_ids_compose() {
    let s = store().await;
    let mut p = project("keys", rule::UNION, accounting::BOTH);
    let mut pc = provider("anthropic", &["*"]);
    pc.key_ids = vec!["k-anthropic".into()];
    p.provider_configs = vec![pc];
    put(&s, p, &["alice"]).await;
    let g = Governance::new(s.clone()).await.unwrap();
    let (c, _) = run(
        &g,
        Some("alice"),
        &[("x-ogr-project-name", "keys")],
        "anthropic/claude-3",
    )
    .unwrap();
    let keys = c.allowed_key_ids.unwrap();
    assert!(keys.contains(&"k-anthropic".to_string()) && keys.contains(&"k-openai".to_string()));
    assert!(!keys.contains(&"k-anthropic-2".to_string()), "{keys:?}");
}

#[tokio::test]
async fn accounting_modes_pick_the_ledgers() {
    let s = store().await;
    let both = put(
        &s,
        project("both", rule::UNION, accounting::BOTH),
        &["alice"],
    )
    .await;
    let only = put(
        &s,
        project("only", rule::UNION, accounting::PROJECT_ONLY),
        &["alice"],
    )
    .await;
    let user = put(
        &s,
        project("user", rule::UNION, accounting::PRINCIPAL_ONLY),
        &["alice"],
    )
    .await;
    let g = Governance::new(s.clone()).await.unwrap();
    let pb = |p: &Project| p.budget_ids["global"][0].clone();
    let h = |n: &'static str| [("x-ogr-project-name", n)];

    let (c, _) = run(&g, Some("alice"), &h("both"), "openai/gpt-4o").unwrap();
    let got = ids(&c);
    for want in ["b-alice", "b-team", "b-global", &pb(&both)] {
        assert!(got.iter().any(|x| x == want), "both: {want} in {got:?}");
    }
    let (c, _) = run(&g, Some("alice"), &h("only"), "openai/gpt-4o").unwrap();
    let got = ids(&c);
    assert!(
        got.contains(&pb(&only)) && got.contains(&"b-global".to_string()),
        "{got:?}"
    );
    assert!(
        !got.contains(&"b-alice".to_string()) && !got.contains(&"b-team".to_string()),
        "{got:?}"
    );
    let (c, _) = run(&g, Some("alice"), &h("user"), "openai/gpt-4o").unwrap();
    let got = ids(&c);
    assert!(
        got.contains(&"b-alice".to_string()) && !got.contains(&pb(&user)),
        "{got:?}"
    );

    // The chain authorize stored is what gets charged.
    let chain = stored_chain(&c).unwrap();
    g.charge(&chain, 0, 1.0);
    // Project only: her spent key budget does not stop project work…
    g.charge(
        &Chain {
            budgets: vec![("virtual_key".into(), "b-alice".into())],
            rate_limits: vec![],
        },
        0,
        10.0,
    );
    run(&g, Some("alice"), &h("only"), "openai/gpt-4o").unwrap();
    assert!(run(&g, Some("alice"), &h("both"), "openai/gpt-4o").is_err());
    // …and a spent project stops it whatever the caller holds.
    g.charge(
        &Chain {
            budgets: vec![("x".into(), pb(&only))],
            rate_limits: vec![],
        },
        0,
        50.0,
    );
    let e = run(&g, Some("alice"), &h("only"), "openai/gpt-4o").unwrap_err();
    assert_eq!(kind(&e), decision::BUDGET_EXCEEDED);
    assert!(
        e.error
            .message
            .starts_with("project 'only' budget exceeded"),
        "{}",
        e.error.message
    );
    // Deployment caps always apply.
    g.charge(
        &Chain {
            budgets: vec![("x".into(), "b-global".into())],
            rate_limits: vec![],
        },
        0,
        1000.0,
    );
    let e = run(&g, Some("bob"), &[], "openai/gpt-4o").unwrap_err();
    assert_eq!(kind(&e), decision::BUDGET_EXCEEDED);
}

#[tokio::test]
async fn a_caller_with_no_access_cannot_be_charged() {
    let s = store().await;
    s.put_virtual_key(&VirtualKey {
        id: "vk-empty".into(),
        name: "empty".into(),
        value: "sk-ogr-empty".into(),
        is_active: true,
        user_id: Some("carol".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    for (n, acct) in [
        ("b", accounting::BOTH),
        ("u", accounting::PRINCIPAL_ONLY),
        ("o", accounting::PROJECT_ONLY),
    ] {
        let mut p = project(n, rule::UNION, acct);
        p.provider_configs = vec![provider("anthropic", &["*"])];
        put(&s, p, &["carol"]).await;
    }
    let g = Governance::new(s.clone()).await.unwrap();
    for n in ["b", "u"] {
        let e = run(
            &g,
            Some("empty"),
            &[("x-ogr-project-name", n)],
            "anthropic/claude-3",
        )
        .unwrap_err();
        assert_eq!(kind(&e), decision::ACCESS_BLOCKED, "{n}");
        assert!(
            e.error.message.contains("holds no access"),
            "{}",
            e.error.message
        );
    }
    run(
        &g,
        Some("empty"),
        &[("x-ogr-project-name", "o")],
        "anthropic/claude-3",
    )
    .unwrap();
}

#[tokio::test]
async fn equal_split_caps_each_member_and_tiers_name_themselves() {
    let s = store().await;
    let mut p = project("eval", rule::UNION, accounting::PROJECT_ONLY);
    p.split_policy = split::EQUAL.into();
    p.budgets = vec![line(10.0)];
    let mut pc = provider("anthropic", &["*"]);
    pc.budgets = vec![line(100.0)];
    pc.rate_limit = Some(ProfileRateLimit {
        request_max_limit: Some(4),
        request_reset_duration: Some("1h".into()),
        ..Default::default()
    });
    p.provider_configs = vec![pc];
    let p = put(&s, p, &["alice", "bob"]).await;
    let g = Governance::new(s.clone()).await.unwrap();
    let h = [("x-ogr-project-name", "eval")];

    // Alice spends her half of the project's $10.
    let (c, _) = run(&g, Some("alice"), &h, "anthropic/claude-3").unwrap();
    assert_eq!(
        ids(&c).len(),
        2 + 2 + 1,
        "project + slice at two tiers, and the deployment cap"
    );
    g.charge(&stored_chain(&c).unwrap(), 0, 5.0);
    let e = run(&g, Some("alice"), &h, "anthropic/claude-3").unwrap_err();
    assert_eq!(kind(&e), decision::BUDGET_EXCEEDED);
    assert!(
        e.error
            .message
            .starts_with("project member share 'eval' budget exceeded"),
        "{}",
        e.error.message
    );
    // Bob still has his half; the pot holds $5.
    let (c, _) = run(&g, Some("bob"), &h, "anthropic/claude-3").unwrap();
    g.charge(&stored_chain(&c).unwrap(), 0, 5.0);
    let e = run(&g, Some("bob"), &h, "anthropic/claude-3").unwrap_err();
    assert!(
        e.error.message.contains("budget exceeded"),
        "{}",
        e.error.message
    );

    // Rate limits split too: 4 requests an hour, 2 each (both used one above).
    let p2 = {
        let mut q = project("rl", rule::UNION, accounting::PROJECT_ONLY);
        q.split_policy = split::EQUAL.into();
        q.budgets = vec![];
        let mut pc = provider("anthropic", &["*"]);
        pc.rate_limit = Some(ProfileRateLimit {
            request_max_limit: Some(4),
            request_reset_duration: Some("1h".into()),
            ..Default::default()
        });
        q.provider_configs = vec![pc];
        q
    };
    put(&s, p2, &["alice", "bob"]).await;
    g.reload().await.unwrap();
    let h = [("x-ogr-project-name", "rl")];
    run(&g, Some("alice"), &h, "anthropic/claude-3").unwrap();
    run(&g, Some("alice"), &h, "anthropic/claude-3").unwrap();
    let e = run(&g, Some("alice"), &h, "anthropic/claude-3").unwrap_err();
    assert_eq!(kind(&e), decision::REQUEST_LIMITED);
    assert!(
        e.error.message.starts_with(
            "project member share 'rl' (provider anthropic) request rate limit exceeded"
        ),
        "{}",
        e.error.message
    );
    run(&g, Some("bob"), &h, "anthropic/claude-3").unwrap();
    let _ = p;
}

#[tokio::test]
async fn content_logging_and_mcp_grant_are_stamped() {
    let s = store().await;
    let mut p = project("quiet", rule::INTERSECT, accounting::BOTH);
    p.provider_configs = vec![provider("openai", &["*"])];
    p.disable_content_logging = Some(true);
    p.mcp_configs = vec![json!({"mcp_client_name": "github", "tools_to_execute": ["search"]})];
    put(&s, p, &["alice"]).await;
    let g = Governance::new(s.clone()).await.unwrap();
    let (c, _) = run(
        &g,
        Some("alice"),
        &[("x-ogr-project-name", "quiet")],
        "openai/gpt-4o",
    )
    .unwrap();
    assert_eq!(c.values[CTX_DISABLE_CONTENT_LOGGING], json!(true));
    assert_eq!(
        c.values[CTX_PROJECT_MCP_ACCESS]["access_rule"],
        json!("intersect")
    );
    // MCP admission resolves the same way.
    let mut m = ctx(Some("alice"), &[("x-ogr-project-name", "quiet")]);
    g.authorize_mcp(&mut m).unwrap();
    assert_eq!(
        m.values[CTX_PROJECT_MCP_ACCESS]["mcp_configs"][0]["mcp_client_name"],
        json!("github")
    );
    let mut m = ctx(Some("bob"), &[("x-ogr-project-name", "quiet")]);
    assert!(g.authorize_mcp(&mut m).is_err());
}

#[tokio::test]
async fn relay_grants_compose_with_the_project() {
    let s = store().await;
    let mut p = project("research", rule::UNION, accounting::PROJECT_ONLY);
    p.relay_grants = vec![json!({"relay_name": "web-search"})];
    let p = put(&s, p, &["alice"]).await;
    let mut q = project("locked", rule::INTERSECT, accounting::BOTH);
    q.membership_mode = membership::OPEN.into();
    put(&s, q, &[]).await;
    let g = Governance::new(s.clone()).await.unwrap();
    let vk = g.find_virtual_key("sk-ogr-alice").unwrap();
    let hdr = |n: &str| {
        [("x-ogr-project-name".to_string(), n.to_string())]
            .into_iter()
            .collect()
    };
    let own = Chain {
        budgets: vec![("virtual_key".into(), "b-alice".into())],
        rate_limits: vec![],
    };
    // Union: the project grants a relay the key does not hold; project only pays.
    let scope = g
        .relay_project(
            &hdr("research"),
            Some(&vk),
            "web-search",
            false,
            own.clone(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(scope.project_name, "research");
    let got: Vec<&str> = scope
        .chain
        .budgets
        .iter()
        .map(|(_, id)| id.as_str())
        .collect();
    assert_eq!(got, vec![p.budget_ids["global"][0].as_str()]);
    let e = g
        .relay_project(&hdr("research"), Some(&vk), "other", false, own.clone())
        .unwrap_err();
    assert_eq!(
        e.error.message,
        "Relay 'other' is not allowed for project 'research'"
    );
    // Intersect with no relay grants: even a relay the key holds is refused.
    assert!(
        g.relay_project(&hdr("locked"), Some(&vk), "web-search", true, own.clone())
            .is_err()
    );
    // No header: not scoped.
    assert!(
        g.relay_project(&Default::default(), Some(&vk), "x", true, own)
            .unwrap()
            .is_none()
    );
}
