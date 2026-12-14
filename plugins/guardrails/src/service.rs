//! Guardrail service: persistence + hot reload + management operations used
//! by the HTTP API, and gateway registration.

use std::sync::Arc;

use ogr_framework::db::{SqlitePool, sqlx};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::cel::{CelVars, Identity};
use crate::config::{GuardrailsConfig, Phase, ProfileConfig, RuleConfig, Target};
use crate::content::{self, Segment};
use crate::engine::{EvalOutcome, Evaluation, GuardrailEngine};
use crate::findings::FindingStore;
use crate::judge::{EngineDecider, EngineJudge};
use crate::plugin::GuardrailPlugin;
use crate::policy::Policy;
use crate::providers::ToolCallRef;
use crate::store;

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("{0} not found")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Existing /guardrails clients can still operate on both kinds. Scoped
/// endpoints enforce ownership at the same lock as the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    Legacy,
    Content,
    Permissions,
}

impl Domain {
    pub fn accepts(self, p: &Policy) -> bool {
        self == Self::Legacy
            || (self == Self::Permissions) == (p.detect.provider() == Ok("agent-action"))
    }
    fn check(self, p: &Policy) -> Result<(), ServiceError> {
        if !self.accepts(p) {
            return Err(ServiceError::Invalid(
                "policy belongs to a different module".into(),
            ));
        }
        if self == Self::Permissions {
            if p.template.as_deref().is_some_and(|t| t != "agent_action") {
                return Err(ServiceError::Invalid(
                    "unexpected permission template".into(),
                ));
            }
            let mut checked = p.clone();
            checked.detect.kind = "permissions".into();
            checked.validate().map_err(ServiceError::Invalid)?;
        } else if self == Self::Content && p.template.as_deref() == Some("agent_action") {
            return Err(ServiceError::Invalid(
                "permission template requires a permission policy".into(),
            ));
        }
        Ok(())
    }
}

pub struct GuardrailService {
    db: SqlitePool,
    engine: Arc<GuardrailEngine>,
    findings: Arc<FindingStore>,
    pub approvals: Arc<crate::approvals::Approvals>,
    write: Mutex<()>,
}

/// Sample content for the rule test endpoint.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct TestSample {
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub phase: Option<Phase>,
    #[serde(default, alias = "toolName")]
    pub tool_name: Option<String>,
    #[serde(default, alias = "toolInput", alias = "arguments")]
    pub tool_input: Option<Value>,
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Settings key: the default policies were created (once, on first start).
const DEFAULTS_KEY: &str = "default_policies_created";

impl GuardrailService {
    pub fn new(db: SqlitePool) -> Arc<Self> {
        let webhook = std::env::var("OGR_APPROVAL_WEBHOOK_URL")
            .ok()
            .and_then(|s| reqwest::Url::parse(&s).ok())
            .filter(|url| {
                url.scheme() == "https"
                    || matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            });
        let approvals = Arc::new(crate::approvals::Approvals::new(webhook));
        let engine = Arc::new(GuardrailEngine::new());
        engine.set_approver(approvals.clone());
        Arc::new(Self {
            approvals,
            findings: Arc::new(FindingStore::new(db.clone())),
            db,
            engine,
            write: Mutex::new(()),
        })
    }

    pub fn engine(&self) -> &Arc<GuardrailEngine> {
        &self.engine
    }

    /// The findings kept for review.
    pub fn findings(&self) -> &Arc<FindingStore> {
        &self.findings
    }

    /// Create the findings table, drop expired findings and have the engine
    /// record what it flags. Part of [`Self::bootstrap`].
    pub async fn enable_findings(&self) -> Result<(), ServiceError> {
        crate::findings::ensure_schema(&self.db).await?;
        self.findings.purge().await?;
        self.engine.set_finding_sink(self.findings.clone());
        Ok(())
    }

    /// Create tables, seed from `config.json` (`guardrails_config`), load, and
    /// register the LLM + MCP plugin on the gateway engine.
    pub async fn bootstrap(
        &self,
        config_json: Option<&Value>,
        core: &Arc<ogr_core::Engine>,
    ) -> anyhow::Result<()> {
        store::ensure_schema(&self.db).await?;
        self.enable_findings().await?;
        if let Some(section) = config_json.and_then(|c| c.get("guardrails_config")) {
            match serde_json::from_value::<GuardrailsConfig>(section.clone()) {
                Ok(cfg) => {
                    if store::seed_if_empty(&self.db, &cfg).await? {
                        tracing::info!(
                            policies = cfg.policies.len(),
                            profiles = cfg.guardrail_providers.len(),
                            rules = cfg.guardrail_rules.len(),
                            "seeded guardrails from config.json"
                        );
                    }
                }
                Err(e) => tracing::warn!(error = %e, "ignoring invalid guardrails_config"),
            }
        }
        // After the config.json seed, which only runs on an empty store.
        let added = self.ensure_defaults().await?;
        if !added.is_empty() {
            tracing::info!(policies = ?added, "created the default guardrail policies");
        }
        self.engine
            .set_judge(Arc::new(EngineJudge::new(Arc::downgrade(core))));
        let decider = Arc::new(EngineDecider::new(Arc::downgrade(core)));
        self.engine.set_decider(decider.clone());
        self.engine.set_profiler(Arc::new(
            crate::profiling::Profiles::new(self.db.clone(), decider).await?,
        ));
        crate::bundles::start(self.db.clone(), self.engine.risk_db()).await?;
        self.reload().await?;
        let plugin = Arc::new(GuardrailPlugin::new(
            self.engine.clone(),
            Arc::downgrade(core),
        ));
        core.add_plugin(plugin.clone());
        core.add_mcp_plugin(plugin);
        Ok(())
    }

    /// Reload the live configuration from the database.
    pub async fn reload(&self) -> Result<Vec<String>, ServiceError> {
        let cfg = store::load(&self.db).await?;
        Ok(self.engine.load(cfg))
    }

    pub fn config(&self) -> GuardrailsConfig {
        self.engine.config()
    }

    // ---------------------------------------------------------- policies

    pub fn policies(&self) -> Vec<Policy> {
        self.config().policies
    }

    pub fn policy(&self, name: &str) -> Result<Policy, ServiceError> {
        self.policies()
            .into_iter()
            .find(|p| p.name == name)
            .ok_or_else(|| ServiceError::NotFound(format!("policy {name}")))
    }

    /// Install defaults once, including separate policies for LLM and
    /// MCP permissions. A default the user deletes
    /// stays deleted. Returns the names added.
    pub async fn ensure_defaults(&self) -> Result<Vec<String>, ServiceError> {
        let _g = self.write.lock().await;
        if store::get_setting(&self.db, DEFAULTS_KEY).await?.is_some() {
            return Ok(Vec::new());
        }
        let stored = store::load(&self.db).await?.policies;
        let mut added = Vec::new();
        let mut changed = false;
        for p in ogr_guardrails::policy::default_policies() {
            if let Some(old) = stored
                .iter()
                .find(|x| x.template.is_some() && x.template == p.template)
            {
                // The privacy vault used to look for personal data by pattern;
                // it now swaps the user's own values for stand-ins.
                if p.template.as_deref() == Some("privacy_vault") && old.detect.kind == "privacy" {
                    let mut next = old.clone();
                    next.detect = p.detect.clone();
                    next.description = p.description.clone();
                    next.enabled = true;
                    store::upsert_policy(&self.db, &next).await?;
                    changed = true;
                }
                continue;
            }
            if stored.iter().any(|x| x.name == p.name) {
                tracing::warn!(
                    policy = %p.name,
                    "a policy of your own has a default policy's name; the default one is not added"
                );
                continue;
            }
            store::upsert_policy(&self.db, &p).await?;
            added.push(p.name);
        }
        store::set_setting(&self.db, DEFAULTS_KEY, "1").await?;
        if changed || !added.is_empty() {
            self.reload().await?;
        }
        Ok(added)
    }

    /// Create or replace the policy of this name. Returns whether it is new.
    pub async fn put_policy(&self, p: Policy) -> Result<bool, ServiceError> {
        self.put_policy_in(Domain::Legacy, p).await
    }

    pub async fn put_policy_in(&self, domain: Domain, mut p: Policy) -> Result<bool, ServiceError> {
        let _g = self.write.lock().await;
        let existing = self.policies().into_iter().find(|x| x.name == p.name);
        if existing.as_ref().is_some_and(|old| !domain.accepts(old)) {
            return Err(ServiceError::Invalid(
                "a policy with this name already exists in another module".into(),
            ));
        }
        let created = existing.is_none();
        // Saved without the marker: it was still made from its template.
        if p.template.is_none() {
            p.template = existing.and_then(|x| x.template);
        }
        domain.check(&p)?;
        self.validate_policy(&p)?;
        store::upsert_policy(&self.db, &p).await?;
        self.reload().await?;
        Ok(created)
    }

    fn validate_policy(&self, p: &Policy) -> Result<(), ServiceError> {
        if let Some(t) = &p.template
            && ogr_guardrails::policy::template(t).is_none()
        {
            return Err(ServiceError::Invalid(format!("unknown template {t}")));
        }
        self.engine
            .validate_policy(p)
            .map_err(ServiceError::Invalid)
    }

    pub async fn rename_policy(
        &self,
        original_name: &str,
        p: Policy,
    ) -> Result<Policy, ServiceError> {
        self.rename_policy_in(Domain::Legacy, original_name, p)
            .await
    }

    pub async fn rename_policy_in(
        &self,
        domain: Domain,
        original_name: &str,
        mut p: Policy,
    ) -> Result<Policy, ServiceError> {
        let _g = self.write.lock().await;
        let original = self.policy(original_name)?;
        if !domain.accepts(&original) {
            return Err(ServiceError::NotFound(format!("policy {original_name}")));
        }
        if let Some(template) = original.template {
            p.template = Some(template);
        }
        domain.check(&p)?;
        self.validate_policy(&p)?;
        match store::rename_policy(&self.db, original_name, &p).await {
            Ok(true) => {}
            Ok(false) => return Err(ServiceError::NotFound(format!("policy {original_name}"))),
            Err(sqlx::Error::Database(err)) if err.is_unique_violation() => {
                return Err(ServiceError::Invalid(format!(
                    "policy {} already exists",
                    p.name
                )));
            }
            Err(err) => return Err(err.into()),
        }
        self.reload().await?;
        Ok(p)
    }

    pub async fn delete_policy(&self, name: &str) -> Result<(), ServiceError> {
        self.delete_policy_in(Domain::Legacy, name).await
    }

    pub async fn delete_policy_in(&self, domain: Domain, name: &str) -> Result<(), ServiceError> {
        let _g = self.write.lock().await;
        if !domain.accepts(&self.policy(name)?) || !store::delete_policy(&self.db, name).await? {
            return Err(ServiceError::NotFound(format!("policy {name}")));
        }
        self.reload().await?;
        Ok(())
    }

    // ------------------------------------------------------------- rules

    pub fn rules(&self) -> Vec<RuleConfig> {
        self.config().guardrail_rules
    }

    pub fn rule(&self, id: i64) -> Result<RuleConfig, ServiceError> {
        self.rules()
            .into_iter()
            .find(|r| r.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("rule {id}")))
    }

    fn check_rule(&self, r: &RuleConfig) -> Result<(), ServiceError> {
        self.engine
            .validate_rule(r)
            .map_err(ServiceError::Invalid)?;
        let cfg = self.config();
        for id in &r.provider_config_ids {
            if !cfg.guardrail_providers.iter().any(|p| p.id == *id) {
                return Err(ServiceError::Invalid(format!(
                    "profile {id} does not exist"
                )));
            }
        }
        Ok(())
    }

    pub async fn create_rule(&self, mut r: RuleConfig) -> Result<RuleConfig, ServiceError> {
        let _g = self.write.lock().await;
        self.check_rule(&r)?;
        if r.id > 0 && self.rule(r.id).is_ok() {
            return Err(ServiceError::Invalid(format!(
                "rule {} already exists",
                r.id
            )));
        }
        if r.id < 0 {
            r.id = 0;
        }
        let saved = store::upsert_rule(&self.db, &r).await?;
        self.reload().await?;
        Ok(saved)
    }

    pub async fn update_rule(
        &self,
        id: i64,
        mut r: RuleConfig,
    ) -> Result<RuleConfig, ServiceError> {
        let _g = self.write.lock().await;
        self.rule(id)?;
        r.id = id;
        self.check_rule(&r)?;
        let saved = store::upsert_rule(&self.db, &r).await?;
        self.reload().await?;
        Ok(saved)
    }

    pub async fn delete_rule(&self, id: i64) -> Result<(), ServiceError> {
        let _g = self.write.lock().await;
        if !store::delete_rule(&self.db, id).await? {
            return Err(ServiceError::NotFound(format!("rule {id}")));
        }
        self.reload().await?;
        Ok(())
    }

    // ---------------------------------------------------------- profiles

    pub fn profiles(&self) -> Vec<ProfileConfig> {
        self.config().guardrail_providers
    }

    pub fn profile(&self, id: i64) -> Result<ProfileConfig, ServiceError> {
        self.profiles()
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| ServiceError::NotFound(format!("profile {id}")))
    }

    pub async fn create_profile(
        &self,
        mut p: ProfileConfig,
    ) -> Result<ProfileConfig, ServiceError> {
        let _g = self.write.lock().await;
        self.engine
            .validate_profile(&p)
            .map_err(ServiceError::Invalid)?;
        if p.id > 0 && self.profile(p.id).is_ok() {
            return Err(ServiceError::Invalid(format!(
                "profile {} already exists",
                p.id
            )));
        }
        if p.id < 0 {
            p.id = 0;
        }
        let saved = store::upsert_profile(&self.db, &p).await?;
        self.reload().await?;
        Ok(saved)
    }

    /// Update a profile. `config` keys the request omits are kept (Bifrost
    /// semantics); `name` / `enabled` / `timeout` are replaced when given.
    pub async fn update_profile(
        &self,
        id: i64,
        policy_name: Option<String>,
        enabled: Option<bool>,
        timeout: Option<Option<u64>>,
        config: Option<Map<String, Value>>,
        replace_config: bool,
    ) -> Result<ProfileConfig, ServiceError> {
        let _g = self.write.lock().await;
        let mut p = self.profile(id)?;
        if let Some(n) = policy_name {
            p.policy_name = n;
        }
        if let Some(e) = enabled {
            p.enabled = e;
        }
        if let Some(t) = timeout {
            p.timeout = t;
        }
        if let Some(mut c) = config {
            // Masked secrets echoed back from a GET keep the stored value.
            c.retain(|k, v| v.as_str() != Some("********") || !p.config.contains_key(k));
            if replace_config {
                for (k, v) in &p.config {
                    if !c.contains_key(k)
                        && (k.contains("api_key") || k.contains("secret") || k == "token")
                    {
                        c.insert(k.clone(), v.clone());
                    }
                }
                p.config = c;
            } else {
                p.config.extend(c);
            }
        }
        self.engine
            .validate_profile(&p)
            .map_err(ServiceError::Invalid)?;
        let saved = store::upsert_profile(&self.db, &p).await?;
        self.reload().await?;
        Ok(saved)
    }

    /// Delete a profile and unlink it from every rule.
    pub async fn delete_profile(&self, id: i64) -> Result<(), ServiceError> {
        let _g = self.write.lock().await;
        if !store::delete_profile(&self.db, id).await? {
            return Err(ServiceError::NotFound(format!("profile {id}")));
        }
        for mut r in self.rules() {
            if r.provider_config_ids.contains(&id) {
                r.provider_config_ids.retain(|x| *x != id);
                store::upsert_rule(&self.db, &r).await?;
            }
        }
        self.reload().await?;
        Ok(())
    }

    /// Live judge verification for a `prompt-guardrail` profile config.
    pub async fn verify_judge(&self, p: &ProfileConfig) -> Result<Value, String> {
        self.engine.verify_prompt_guardrail(p).await
    }

    // ---------------------------------------------------------- settings

    // -------------------------------------------------------------- test

    /// Evaluate sample content against one rule (ignores enabled / CEL / sampling).
    pub async fn test_rule(
        &self,
        id: i64,
        sample: TestSample,
    ) -> Result<(EvalOutcome, Vec<Segment>), ServiceError> {
        let rule = self.rule(id)?;
        let phase = sample.phase.unwrap_or(match rule.apply_to {
            crate::config::ApplyTo::Output => Phase::Output,
            _ => Phase::Input,
        });
        let mut segments = Vec::new();
        if let Some(c) = &sample.content {
            segments.push(Segment::plain(c.clone()));
        }
        let mut calls = vec![];
        if let Some(input) = &sample.tool_input {
            segments.extend(content::json_segments(input));
        }
        if let Some(name) = &sample.tool_name {
            calls.push(ToolCallRef::agent(
                name,
                sample.tool_input.clone().unwrap_or(Value::Null),
            ));
        }
        let vars = CelVars::llm(&Identity::default(), "", "", &Map::new());
        let outcome = self
            .engine
            .evaluate(Evaluation {
                target: rule.target,
                phase,
                matchers: vec![(rule.target, vars)],
                segments: &mut segments,
                tool_calls: calls,
                cwd: sample.cwd.clone(),
                request_key: "test".into(),
                only_rule: Some(id),
                shared_answers: None,
                answer: None,
                origin: None,
            })
            .await;
        Ok((outcome, segments))
    }
}

/// Target names accepted by the API.
pub fn parse_target(s: &str) -> Option<Target> {
    match s {
        "llm" => Some(Target::Llm),
        "mcp" => Some(Target::Mcp),
        "agent_tool" => Some(Target::AgentTool),
        _ => None,
    }
}
