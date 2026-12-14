//! Seed an empty config store from `config.json` (Bifrost semantics for the
//! `providers`, `client`, `framework`, `auth_config` and `governance` sections).
//!
//! Seeding runs only when the store is empty; afterwards the database is the
//! source of truth and every change goes through the management API.

use serde_json::{Value, json};

use super::governance::*;
use super::providers::{normalize_key, normalize_provider_config};
use super::{AuthConfig, ConfigStore, Result, now_rfc3339, secret};

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn id_of(v: &Value) -> String {
    v.get("id")
        .and_then(|x| {
            x.as_str()
                .map(String::from)
                .or_else(|| x.as_i64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(new_id)
}

fn str_field(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Summary of what was seeded.
#[derive(Debug, Default, PartialEq)]
pub struct SeedReport {
    pub providers: usize,
    pub keys: usize,
    pub virtual_keys: usize,
}

impl ConfigStore {
    /// Seed from a parsed config.json when the store is empty. Returns `None`
    /// when the store already had data.
    pub async fn seed_if_empty(&self, cfg: &Value) -> Result<Option<SeedReport>> {
        if !self.is_empty().await? {
            return Ok(None);
        }
        let report = match self.seed(cfg).await {
            Ok(r) => r,
            Err(e) => {
                // Seeding is all-or-nothing: undo partial writes so the next
                // start (with a fixed config.json) seeds again instead of
                // running with half a configuration.
                for stmt in [
                    "DELETE FROM config_kv",
                    "DELETE FROM config_keys",
                    "DELETE FROM config_providers",
                    "DELETE FROM governance_docs",
                ] {
                    let _ = sqlx::query(stmt).execute(&self.pool).await;
                }
                let _ = self.refresh_caches().await;
                return Err(e);
            }
        };
        self.kv_set("seeded", &json!({ "at": now_rfc3339() }))
            .await?;
        self.refresh_caches().await?;
        Ok(Some(report))
    }

    async fn seed(&self, cfg: &Value) -> Result<SeedReport> {
        let mut report = SeedReport::default();
        let mut client = cfg.get("client").filter(|c| c.is_object()).cloned();
        // Top-level `system_one` (the gateway's System-1 model) lives in the client config.
        if let Some(s1) = cfg.get("system_one").filter(|c| c.is_object()) {
            let c = client.get_or_insert_with(|| json!({}));
            c["system_one"] = s1.clone();
        }
        if let Some(c) = &client {
            self.kv_set("client_config", c).await?;
        }
        if let Some(f) = cfg.get("framework").filter(|c| c.is_object()) {
            self.kv_set("framework_config", f).await?;
        }
        let auth = cfg
            .get("auth_config")
            .or_else(|| cfg.pointer("/governance/auth_config"));
        if let Some(a) = auth.filter(|a| a.is_object()) {
            let ac = AuthConfig::from_input(a, None);
            self.kv_set("auth_config", &serde_json::to_value(ac)?)
                .await?;
        }
        if let Some(Value::Object(providers)) = cfg.get("providers") {
            for (name, pcfg) in providers {
                let Some(obj) = pcfg.as_object() else {
                    continue;
                };
                self.upsert_provider(name, &normalize_provider_config(obj))
                    .await?;
                report.providers += 1;
                let keys = obj
                    .get("keys")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for (i, k) in keys.iter().enumerate() {
                    let mut data = normalize_key(k, None);
                    if !data
                        .get("name")
                        .is_some_and(|n| n.as_str().is_some_and(|s| !s.is_empty()))
                    {
                        data.insert("name".into(), json!(format!("{name}-key-{}", i + 1)));
                    }
                    data.entry("weight").or_insert(json!(1.0));
                    data.entry("enabled").or_insert(json!(true));
                    self.insert_key(name, &data).await?;
                    report.keys += 1;
                }
            }
        }
        if let Some(g) = cfg.get("governance").filter(|g| g.is_object()) {
            report.virtual_keys = self.seed_governance(g).await?;
        }
        self.seed_model_routers(cfg).await?;
        self.seed_signals(cfg).await?;
        Ok(report)
    }

    /// `routing.signals`: signal documents keyed by their `name`. An entry
    /// without a name is skipped; governance validates the rest when it
    /// serves them.
    async fn seed_signals(&self, cfg: &Value) -> Result<()> {
        let now = now_rfc3339();
        for entry in cfg
            .pointer("/routing/signals")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(name), Some(mut doc)) =
                (str_field(entry, "name"), entry.as_object().cloned())
            else {
                tracing::warn!("config.json routing.signals: skipped an entry without a name");
                continue;
            };
            doc.entry("created_at").or_insert(json!(now));
            doc.entry("updated_at").or_insert(json!(now));
            self.doc_put(KIND_ROUTING_SIGNAL, &name, &name, &doc)
                .await?;
        }
        for entry in cfg
            .pointer("/routing/projections")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(name), Some(mut doc)) =
                (str_field(entry, "name"), entry.as_object().cloned())
            else {
                tracing::warn!("config.json routing.projections: skipped an entry without a name");
                continue;
            };
            doc.entry("updated_at").or_insert(json!(now));
            self.doc_put(KIND_ROUTING_PROJECTION, &name, &name, &doc)
                .await?;
        }
        Ok(())
    }

    /// Top-level `model_routers`. An entry without an id or a name is skipped;
    /// governance checks the rest when it serves them.
    async fn seed_model_routers(&self, cfg: &Value) -> Result<()> {
        let mut priority = 0;
        for entry in cfg
            .get("model_routers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(id), Some(name), Some(mut doc)) = (
                str_field(entry, "id"),
                str_field(entry, "name"),
                entry.as_object().cloned(),
            ) else {
                tracing::warn!("config.json model_routers: skipped an entry without id or name");
                continue;
            };
            // A router without routing starts off, global, after the others.
            doc.entry("routing").or_insert_with(
                || json!({"enabled": false, "scope": "global", "priority": priority}),
            );
            let r = &doc["routing"];
            if r.get("scope").and_then(Value::as_str).unwrap_or("global") == "global" {
                let p = r.get("priority").and_then(Value::as_i64).unwrap_or(0);
                priority = priority.max(p + 1);
            }
            self.doc_put(KIND_MODEL_ROUTER, &id, &name, &doc).await?;
        }
        Ok(())
    }

    async fn seed_governance(&self, g: &Value) -> Result<usize> {
        let now = now_rfc3339();
        let arr = |k: &str| {
            g.get(k)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        // Top-level budgets and rate limits (owners referenced by id).
        let mut budgets: Vec<Budget> = Vec::new();
        for b in arr("budgets") {
            let mut b: Budget = serde_json::from_value(b.clone()).unwrap_or_else(|_| Budget {
                id: id_of(&b),
                ..Default::default()
            });
            if b.id.is_empty() {
                b.id = new_id();
            }
            if b.last_reset.is_empty() {
                b.last_reset = now.clone();
            }
            b.created_at = now.clone();
            b.updated_at = now.clone();
            budgets.push(b);
        }
        for r in arr("rate_limits") {
            let mut r: RateLimit = match serde_json::from_value(r.clone()) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if r.token_last_reset.is_empty() {
                r.token_last_reset = now.clone();
            }
            if r.request_last_reset.is_empty() {
                r.request_last_reset = now.clone();
            }
            r.created_at = now.clone();
            r.updated_at = now.clone();
            self.put_rate_limit(&r).await?;
        }
        // Owners pointing at a top-level budget via legacy `budget_id`.
        let mut assign = |budget_id: Option<String>, f: &dyn Fn(&mut Budget)| {
            if let Some(id) = budget_id
                && let Some(b) = budgets.iter_mut().find(|b| b.id == id)
            {
                f(b);
            }
        };
        let mut inline: Vec<Budget> = Vec::new();
        let inline_budgets = |v: &Value, owner: &dyn Fn(&mut Budget), out: &mut Vec<Budget>| {
            for b in v
                .get("budgets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if let Ok(mut b) = serde_json::from_value::<Budget>(b) {
                    if b.id.is_empty() {
                        b.id = new_id();
                    }
                    if b.last_reset.is_empty() {
                        b.last_reset = now_rfc3339();
                    }
                    owner(&mut b);
                    out.push(b);
                }
            }
        };

        for c in arr("customers") {
            let id = id_of(&c);
            let cust = Customer {
                id: id.clone(),
                name: str_field(&c, "name").unwrap_or_else(|| id.clone()),
                rate_limit_id: str_field(&c, "rate_limit_id"),
                calendar_aligned: c
                    .get("calendar_aligned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                created_at: now.clone(),
                updated_at: now.clone(),
                ..Default::default()
            };
            let cid = id.clone();
            assign(str_field(&c, "budget_id"), &|b| {
                b.customer_id = Some(cid.clone())
            });
            inline_budgets(&c, &|b| b.customer_id = Some(id.clone()), &mut inline);
            self.put_customer(&cust).await?;
        }
        for t in arr("teams") {
            let id = id_of(&t);
            let mut team = Team {
                id: id.clone(),
                name: str_field(&t, "name").unwrap_or_else(|| id.clone()),
                rate_limit_id: str_field(&t, "rate_limit_id"),
                calendar_aligned: t
                    .get("calendar_aligned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                created_at: now.clone(),
                updated_at: now.clone(),
                ..Default::default()
            };
            let mut links: Vec<String> = str_field(&t, "customer_id").into_iter().collect();
            links.extend(
                t.get("customer_ids")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c.as_str().map(String::from)),
            );
            team.set_customer_ids(links);
            let tid = id.clone();
            assign(str_field(&t, "budget_id"), &|b| {
                b.team_id = Some(tid.clone())
            });
            inline_budgets(&t, &|b| b.team_id = Some(id.clone()), &mut inline);
            self.put_team(&team).await?;
        }
        let mut next_pc_id = 1i64;
        let mut vk_count = 0;
        for v in arr("virtual_keys") {
            let id = id_of(&v);
            let value = str_field(&v, "value")
                .map(|s| {
                    if secret::is_ref(&s) {
                        secret::resolve(&s)
                    } else {
                        s
                    }
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(generate_vk_value);
            let mut pcs = Vec::new();
            for pc in v
                .get("provider_configs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let mut p: VkProviderConfig = match serde_json::from_value(json!({
                    "id": pc.get("id").and_then(Value::as_i64).unwrap_or(next_pc_id),
                    "provider": pc.get("provider").cloned().unwrap_or(json!("")),
                    "weight": pc.get("weight").cloned().unwrap_or(Value::Null),
                    "allowed_models": pc.get("allowed_models").cloned().unwrap_or(json!([])),
                    "blacklisted_models": pc.get("blacklisted_models").cloned().unwrap_or(json!([])),
                    "key_ids": pc.get("key_ids").cloned().unwrap_or(json!(["*"])),
                    "rate_limit_id": pc.get("rate_limit_id").cloned().unwrap_or(Value::Null),
                })) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                p.virtual_key_id = id.clone();
                next_pc_id = next_pc_id.max(p.id) + 1;
                let pid = p.id;
                assign(str_field(&pc, "budget_id"), &|b| {
                    b.provider_config_id = Some(pid)
                });
                inline_budgets(&pc, &|b| b.provider_config_id = Some(pid), &mut inline);
                pcs.push(p);
            }
            let vk = VirtualKey {
                id: id.clone(),
                name: str_field(&v, "name").unwrap_or_else(|| id.clone()),
                value,
                description: str_field(&v, "description").unwrap_or_default(),
                team_id: str_field(&v, "team_id"),
                customer_id: str_field(&v, "customer_id"),
                business_unit_id: str_field(&v, "business_unit_id"),
                user_id: str_field(&v, "user_id"),
                rate_limit_id: str_field(&v, "rate_limit_id"),
                is_active: v.get("is_active").and_then(Value::as_bool).unwrap_or(true),
                allow_all_providers: v
                    .get("allow_all_providers")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                calendar_aligned: v
                    .get("calendar_aligned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                expires_at: str_field(&v, "expires_at"),
                metadata: v.get("metadata").and_then(Value::as_object).cloned(),
                provider_configs: pcs,
                mcp_configs: v
                    .get("mcp_configs")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                relay_grants: v
                    .get("relay_grants")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                created_at: now.clone(),
                updated_at: now.clone(),
                ..Default::default()
            };
            let vid = id.clone();
            assign(str_field(&v, "budget_id"), &|b| {
                b.virtual_key_id = Some(vid.clone())
            });
            inline_budgets(&v, &|b| b.virtual_key_id = Some(id.clone()), &mut inline);
            self.put_virtual_key(&vk).await?;
            vk_count += 1;
        }
        for m in arr("model_configs") {
            let id = id_of(&m);
            let mc = ModelConfig {
                id: id.clone(),
                model_name: str_field(&m, "model_name").unwrap_or_else(|| "*".into()),
                provider: str_field(&m, "provider"),
                scope: str_field(&m, "scope").unwrap_or_else(|| "global".into()),
                scope_id: str_field(&m, "scope_id"),
                rate_limit_id: str_field(&m, "rate_limit_id"),
                calendar_aligned: m
                    .get("calendar_aligned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            let mut ids: Vec<String> = m
                .get("budget_ids")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            ids.extend(str_field(&m, "budget_id"));
            for bid in ids {
                let mid = id.clone();
                assign(Some(bid), &|b| b.model_config_id = Some(mid.clone()));
            }
            self.put_model_config(&mc).await?;
        }
        for (kind, key) in [
            (KIND_ROUTING_RULE, "routing_rules"),
            (KIND_PRICING_OVERRIDE, "pricing_overrides"),
        ] {
            for mut doc in arr(key) {
                let id = id_of(&doc);
                if let Some(o) = doc.as_object_mut() {
                    o.insert("id".into(), json!(id));
                    o.entry("created_at").or_insert(json!(now));
                    o.entry("updated_at").or_insert(json!(now));
                }
                let name = str_field(&doc, "name").unwrap_or_default();
                self.doc_put(kind, &id, &name, &doc).await?;
            }
        }
        for b in budgets.iter().chain(inline.iter()) {
            self.put_budget(b).await?;
        }
        Ok(vk_count)
    }
}

/// New virtual key value (`sk-ogr-<uuid>`, Bifrost's `sk-bf-<uuid>`).
pub fn generate_vk_value() -> String {
    format!("sk-ogr-{}", uuid::Uuid::new_v4())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn seeds_bifrost_config() {
        let s = super::super::test_store().await;
        let cfg = json!({
            "client": {"drop_excess_requests": true, "allowed_origins": ["http://x"]},
            "auth_config": {"admin_username": "admin", "admin_password": "pw-12345", "is_enabled": true},
            "providers": {
                "openai": {"keys": [{"value": "env.OPENAI_API_KEY", "models": ["gpt-4o"], "weight": 1.0}]},
                "qwen": {
                    "keys": [],
                    "network_config": {"base_url": "http://localhost:18101/v1"},
                    "custom_provider_config": {"base_provider_type": "openai", "is_key_less": true}
                }
            },
            "governance": {
                "budgets": [{"id": "b1", "max_limit": 10, "reset_duration": "1M"}],
                "rate_limits": [{"id": "r1", "request_max_limit": 100, "request_reset_duration": "1m"}],
                "customers": [{"id": "c1", "name": "Acme", "budget_id": "b1"}],
                "teams": [{"id": "t1", "name": "Eng", "customer_id": "c1", "rate_limit_id": "r1"}],
                "virtual_keys": [{
                    "id": "vk1", "name": "agent", "value": "sk-ogr-fixed", "team_id": "t1",
                    "provider_configs": [{"provider": "qwen", "allowed_models": ["*"], "budgets": [{"max_limit": 1, "reset_duration": "1d"}]}]
                }],
                "routing_rules": [{"id": "rr1", "name": "r", "cel_expression": "true", "targets": []}]
            },
            "model_routers": [
                {"id": "support", "name": "Support", "classifier": "decision", "routing": {"enabled": true, "priority": 4}},
                {"id": "later", "name": "Later"},
                {"name": "no id"}
            ],
            "routing": {"signals": [
                {"name": "domain", "question": {"type": "choice", "instructions": "x", "choices": ["code", "chat"]}},
                {"question": {"type": "predicate", "instructions": "no name"}}
            ], "projections": [
                {"name": "risk", "inputs": [{"signal": "domain", "label": "code"}]}
            ]},
            "system_one": {"default_model": "vllm/judge"}
        });
        let rep = s.seed_if_empty(&cfg).await.unwrap().unwrap();
        assert_eq!(
            rep,
            SeedReport {
                providers: 2,
                keys: 1,
                virtual_keys: 1
            }
        );
        assert!(s.seed_if_empty(&cfg).await.unwrap().is_none(), "seeds once");
        assert_eq!(s.client_config()["drop_excess_requests"], true);
        assert!(s.auth_config().unwrap().verify("admin", "pw-12345"));
        let keys = s.list_keys(Some("openai")).await.unwrap();
        assert_eq!(keys[0].data["value"], "env.OPENAI_API_KEY");
        assert_eq!(keys[0].name, "openai-key-1");
        let g = s.load_governance().await.unwrap();
        assert_eq!(g.model_routers.len(), 2);
        assert_eq!(g.routing_signals.len(), 1);
        assert_eq!(g.routing_signals[0]["name"], "domain");
        assert_eq!(g.routing_projections.len(), 1);
        assert_eq!(g.routing_projections[0]["name"], "risk");
        assert_eq!(
            s.client_config()["system_one"]["default_model"],
            "vllm/judge"
        );
        let later = g.model_routers.iter().find(|r| r["id"] == "later").unwrap();
        assert_eq!(
            later["routing"],
            json!({"enabled": false, "scope": "global", "priority": 5})
        );
        assert_eq!(g.budget("b1").unwrap().customer_id.as_deref(), Some("c1"));
        assert_eq!(g.virtual_keys[0].value, "sk-ogr-fixed");
        let pc = &g.virtual_keys[0].provider_configs[0];
        assert!(pc.allows_model("anything") && pc.allows_all_keys());
        assert!(
            g.budgets
                .iter()
                .any(|b| b.provider_config_id == Some(pc.id))
        );
        assert_eq!(g.routing_rules.len(), 1);
    }
}

#[cfg(test)]
mod partial_seed_tests {
    use serde_json::json;

    #[tokio::test]
    async fn failed_seed_leaves_store_empty() {
        let db = crate::db::open_memory().await.unwrap();
        let store = super::ConfigStore::new(db).await.unwrap();
        let bad = json!({"providers": {
            "a": {"keys": [{"name": "dup", "value": "", "models": ["m"]}],
                  "custom_provider_config": {"base_provider_type": "openai", "is_key_less": true}},
            "b": {"keys": [{"name": "dup", "value": "", "models": ["m"]}],
                  "custom_provider_config": {"base_provider_type": "openai", "is_key_less": true}}
        }});
        assert!(store.seed_if_empty(&bad).await.is_err());
        assert!(store.is_empty().await.unwrap());
    }
}
