//! Owners, groups and access profiles (docs/design/governance.md "Who pays").

use super::*;
use ogr_framework::configstore::VkProviderConfig;
use ogr_framework::configstore::org::{
    AccessProfile, BusinessUnit, Membership, ProfileBudgetLine, ProfilePolicy,
    ProfileProviderConfig, User, holder, new_copy, source,
};
use ogr_schemas::{ChatMessage, RequestType};
use serde_json::Map;

async fn store() -> Arc<ConfigStore> {
    let pool = ogr_framework::db::open_memory().await.unwrap();
    let s = ConfigStore::new(pool).await.unwrap();
    for p in ["openai", "qwen"] {
        s.upsert_provider(p, &Map::new()).await.unwrap();
    }
    for (id, prov) in [("k-openai", "openai"), ("k-qwen", "qwen")] {
        let k = json!({"id": id, "name": id, "value": "sk-x"});
        s.insert_key(prov, k.as_object().unwrap()).await.unwrap();
    }
    s
}

fn req(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![ChatMessage::default()],
        ..Default::default()
    }
}

fn ctx(vk: &str) -> Context {
    let mut c = Context::new(RequestType::ChatCompletion);
    c.virtual_key = Some(vk.into());
    c
}

fn budget(id: &str, limit: f64, used: f64, owner: impl Fn(&mut Budget)) -> Budget {
    let mut b = Budget {
        id: id.into(),
        max_limit: limit,
        reset_duration: "1M".into(),
        current_usage: used,
        last_reset: Utc::now().to_rfc3339(),
        ..Default::default()
    };
    owner(&mut b);
    b
}

fn profile(id: &str, provider: &str, models: &[&str], limit: f64) -> AccessProfile {
    AccessProfile {
        id: id.into(),
        name: id.into(),
        is_active: true,
        policy: ProfilePolicy {
            provider_configs: vec![ProfileProviderConfig {
                provider_name: provider.into(),
                allowed_models: models.iter().map(|m| m.to_string()).collect(),
                ..Default::default()
            }],
            budgets: vec![ProfileBudgetLine {
                max_limit: limit,
                reset_duration: "1M".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Give `holder` a copy of `p` whose global budget has already spent `used`.
/// Returns the copy's global budget id.
async fn hold(s: &ConfigStore, p: &AccessProfile, kind: &str, id: &str, used: f64) -> String {
    let (mut copy, mut c) = new_copy(p, kind, id, source::MANUAL);
    // Distinct, ordered creation times (the oldest personal profile pays first).
    copy.created_at = format!("{}-{}", Utc::now().to_rfc3339(), p.id);
    for b in &mut c.put_budgets {
        b.current_usage = used;
    }
    s.save_copy(&copy, &c).await.unwrap();
    copy.budget_ids["global"][0].clone()
}

fn user(id: &str, teams: &[&str], bus: &[&str]) -> User {
    let m = |ids: &[&str]| {
        ids.iter()
            .map(|i| Membership {
                id: i.to_string(),
                source: source::MANUAL.into(),
                ..Default::default()
            })
            .collect()
    };
    User {
        id: id.into(),
        name: id.into(),
        email: format!("{id}@example.com"),
        active: true,
        teams: m(teams),
        business_units: m(bus),
        ..Default::default()
    }
}

fn user_key(id: &str, user_id: &str, pcs: Vec<VkProviderConfig>) -> VirtualKey {
    VirtualKey {
        id: id.into(),
        name: id.into(),
        value: format!("sk-ogr-{id}"),
        is_active: true,
        user_id: Some(user_id.into()),
        provider_configs: pcs,
        ..Default::default()
    }
}

fn pc(provider: &str, models: &[&str]) -> VkProviderConfig {
    VkProviderConfig {
        id: 1,
        provider: provider.into(),
        allowed_models: models.iter().map(|m| m.to_string()).collect(),
        key_ids: vec!["*".into()],
        ..Default::default()
    }
}

fn ids(chain: &[(String, String)]) -> Vec<&str> {
    chain.iter().map(|(_, id)| id.as_str()).collect()
}

fn chain_of_ctx(c: &Context) -> Chain {
    stored_chain(c).expect("authorize stores the chain")
}

/// Platform (team, $100) and EMEA (business unit, $50) both belong to Acme
/// ($1000). A user's request is charged to all three, Acme once.
#[tokio::test]
async fn spend_rolls_up_to_teams_business_units_and_customers_once() {
    let s = store().await;
    s.put_customer(&Customer {
        id: "acme".into(),
        name: "Acme".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut t = Team {
        id: "platform".into(),
        name: "Platform".into(),
        ..Default::default()
    };
    t.set_customer_ids(vec!["acme".into()]);
    s.put_team(&t).await.unwrap();
    s.put_business_unit(&BusinessUnit {
        id: "emea".into(),
        name: "EMEA".into(),
        customer_ids: vec!["acme".into()],
        ..Default::default()
    })
    .await
    .unwrap();
    for b in [
        budget("b-team", 100.0, 0.0, |b| {
            b.team_id = Some("platform".into())
        }),
        budget("b-bu", 50.0, 0.0, |b| {
            b.business_unit_id = Some("emea".into())
        }),
        budget("b-acme", 1000.0, 0.0, |b| {
            b.customer_id = Some("acme".into())
        }),
        budget("b-key", 10.0, 0.0, |b| b.virtual_key_id = Some("vk".into())),
    ] {
        s.put_budget(&b).await.unwrap();
    }
    s.put_user(&user("priya", &["platform"], &["emea"]))
        .await
        .unwrap();
    s.put_virtual_key(&user_key("vk", "priya", vec![pc("openai", &["gpt-4o"])]))
        .await
        .unwrap();
    let g = Governance::new(s.clone()).await.unwrap();
    let mut c = ctx("sk-ogr-vk");
    g.evaluate(&mut c, &mut req("openai/gpt-4o")).unwrap();
    let chain = chain_of_ctx(&c);
    assert_eq!(
        ids(&chain.budgets),
        vec!["b-key", "b-team", "b-bu", "b-acme"]
    );
    // Identity for logs.
    assert_eq!(c.user.as_deref(), Some("priya"));
    assert_eq!(c.team.as_deref(), Some("platform"));
    assert_eq!(c.customer.as_deref(), Some("acme"));
    assert_eq!(c.values["business_unit_id"], json!("emea"));

    // The business unit is spent: the user is blocked although their key has room.
    g.charge(
        &Chain {
            budgets: vec![("business_unit".into(), "b-bu".into())],
            rate_limits: vec![],
        },
        0,
        50.0,
    );
    let e = g
        .evaluate(&mut ctx("sk-ogr-vk"), &mut req("openai/gpt-4o"))
        .unwrap_err();
    assert_eq!(e.error.kind.as_deref(), Some(decision::BUDGET_EXCEEDED));
    assert!(
        e.error.message.contains("business unit budget exceeded"),
        "{}",
        e.error.message
    );
}

/// Rule 2: the oldest personal profile that allows the model and has room
/// pays; a spent one is skipped; the group profile is always charged.
#[tokio::test]
async fn one_personal_profile_pays_and_group_profiles_are_charged() {
    let s = store().await;
    s.put_team(&Team {
        id: "platform".into(),
        name: "Platform".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_user(&user("priya", &["platform"], &[]))
        .await
        .unwrap();
    let eng = profile("Engineering", "openai", &["gpt-4o"], 1.0);
    let research = profile("Research", "openai", &["*"], 10.0);
    let pool = profile("Team Pool", "openai", &["*"], 100.0);
    let b_eng = hold(&s, &eng, holder::USER, "priya", 0.0).await;
    let b_research = hold(&s, &research, holder::USER, "priya", 0.0).await;
    let b_pool = hold(&s, &pool, holder::TEAM, "platform", 0.0).await;
    // The key's own policy is locked away: it allows only qwen.
    s.put_virtual_key(&user_key("vk", "priya", vec![pc("qwen", &["*"])]))
        .await
        .unwrap();
    let g = Governance::new(s.clone()).await.unwrap();

    let mut c = ctx("sk-ogr-vk");
    g.evaluate(&mut c, &mut req("openai/gpt-4o")).unwrap();
    assert_eq!(
        ids(&chain_of_ctx(&c).budgets),
        vec![b_eng.as_str(), b_pool.as_str()]
    );

    // A model only Research allows: Research pays, Engineering is untouched.
    let mut c = ctx("sk-ogr-vk");
    g.evaluate(&mut c, &mut req("openai/o3")).unwrap();
    assert_eq!(
        ids(&chain_of_ctx(&c).budgets),
        vec![b_research.as_str(), b_pool.as_str()]
    );

    // Engineering is spent: Research takes over.
    g.charge(
        &Chain {
            budgets: vec![("x".into(), b_eng.clone())],
            rate_limits: vec![],
        },
        0,
        1.0,
    );
    let mut c = ctx("sk-ogr-vk");
    g.evaluate(&mut c, &mut req("openai/gpt-4o")).unwrap();
    assert_eq!(
        ids(&chain_of_ctx(&c).budgets),
        vec![b_research.as_str(), b_pool.as_str()]
    );

    // The key is locked to the profiles: its own qwen grant no longer applies.
    let e = g
        .evaluate(&mut ctx("sk-ogr-vk"), &mut req("qwen/qwen-max"))
        .unwrap_err();
    assert_eq!(e.error.kind.as_deref(), Some(decision::PROVIDER_BLOCKED));
    assert!(
        e.error.message.contains("access profiles"),
        "{}",
        e.error.message
    );

    // The team pool is spent: refused, naming the profile, although Research has room.
    g.charge(
        &Chain {
            budgets: vec![("x".into(), b_pool.clone())],
            rate_limits: vec![],
        },
        0,
        100.0,
    );
    let e = g
        .evaluate(&mut ctx("sk-ogr-vk"), &mut req("openai/gpt-4o"))
        .unwrap_err();
    assert_eq!(e.error.kind.as_deref(), Some(decision::BUDGET_EXCEEDED));
    assert!(
        e.error
            .message
            .starts_with("team access profile 'Team Pool' budget exceeded"),
        "{}",
        e.error.message
    );
}

/// A user whose own profiles do not allow the model is still served by their
/// team's profile, and only the group is charged.
#[tokio::test]
async fn group_profile_adds_access_when_personal_does_not_allow() {
    let s = store().await;
    s.put_team(&Team {
        id: "data".into(),
        name: "Data".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    s.put_user(&user("ana", &["data"], &[])).await.unwrap();
    hold(
        &s,
        &profile("Engineering", "openai", &["gpt-4o"], 5.0),
        holder::USER,
        "ana",
        0.0,
    )
    .await;
    let b_team = hold(
        &s,
        &profile("Data Pool", "qwen", &["*"], 50.0),
        holder::TEAM,
        "data",
        0.0,
    )
    .await;
    s.put_virtual_key(&user_key("vk", "ana", vec![]))
        .await
        .unwrap();
    let g = Governance::new(s.clone()).await.unwrap();
    let mut c = ctx("sk-ogr-vk");
    let mut r = req("qwen-max");
    g.evaluate(&mut c, &mut r).unwrap();
    assert_eq!(
        r.model, "qwen/qwen-max",
        "a bare model routes to the profile's provider"
    );
    assert_eq!(ids(&chain_of_ctx(&c).budgets), vec![b_team.as_str()]);
}

/// A key owned by a team that holds a profile is governed by it (and by its
/// customers' profiles); its own limits are not used.
#[tokio::test]
async fn entity_owned_key_is_governed_by_the_entity_profile() {
    let s = store().await;
    s.put_customer(&Customer {
        id: "acme".into(),
        name: "Acme".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut t = Team {
        id: "platform".into(),
        name: "Platform".into(),
        ..Default::default()
    };
    t.set_customer_ids(vec!["acme".into()]);
    s.put_team(&t).await.unwrap();
    let b_team = hold(
        &s,
        &profile("Pool", "openai", &["*"], 10.0),
        holder::TEAM,
        "platform",
        0.0,
    )
    .await;
    let b_acme = hold(
        &s,
        &profile("Contract", "openai", &["*"], 100.0),
        holder::CUSTOMER,
        "acme",
        0.0,
    )
    .await;
    s.put_budget(&budget("b-key", 1.0, 1.0, |b| {
        b.virtual_key_id = Some("vk".into())
    }))
    .await
    .unwrap();
    s.put_virtual_key(&VirtualKey {
        id: "vk".into(),
        name: "ci".into(),
        value: "sk-ogr-vk".into(),
        is_active: true,
        team_id: Some("platform".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let g = Governance::new(s.clone()).await.unwrap();
    let mut c = ctx("sk-ogr-vk");
    // The key's own (spent) budget is not charged: the profile governs it.
    g.evaluate(&mut c, &mut req("openai/gpt-4o")).unwrap();
    assert_eq!(
        ids(&chain_of_ctx(&c).budgets),
        vec![b_team.as_str(), b_acme.as_str()]
    );
}

/// The chain authorize picked is the one charged after the response.
#[tokio::test]
async fn record_charges_the_chain_authorize_checked() {
    let s = store().await;
    s.put_user(&user("u", &[], &[])).await.unwrap();
    let b = hold(
        &s,
        &profile("Solo", "openai", &["*"], 10.0),
        holder::USER,
        "u",
        0.0,
    )
    .await;
    s.put_virtual_key(&user_key("vk", "u", vec![]))
        .await
        .unwrap();
    let g = Governance::new(s.clone()).await.unwrap();
    let mut c = ctx("sk-ogr-vk");
    g.evaluate(&mut c, &mut req("openai/gpt-4o")).unwrap();
    let chain = chain_of_ctx(&c);
    g.charge(&chain, 10, 2.5);
    let mut d = s.load_governance().await.unwrap();
    g.overlay(&mut d);
    assert_eq!(d.budget(&b).unwrap().current_usage, 2.5);
}
