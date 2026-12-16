//! Governance plugin (Bifrost `plugins/governance`).
//!
//! Pre-hook: resolves the virtual key (`x-ogr-vk`, `Authorization: Bearer sk-ogr-…`,
//! `x-api-key`), enforces `enforce_governance_header`, active/expiry state,
//! allowed providers/models/keys (weighted provider selection for bare models,
//! like Bifrost's load balancing), hierarchical budgets (virtual key → provider
//! config → team → customer, plus model configs) and rate limits (requests and
//! tokens per window).
//!
//! Routing rules (CEL, see [`routing`]) run after the virtual key is resolved
//! and before the virtual key's weighted provider selection, which they can
//! override; the complexity router ([`complexity`]) feeds `complexity_tier`.
//! Signals ([`signals`]) the rules or model routers mention are asked first,
//! in one System-1 call per model and input window; a request whose rules
//! mention no signal pays one atomic flag check.
//!
//! Post-hook / stream end: computes the response cost from the model catalog
//! (datasheet × usage, patched by scoped pricing overrides), publishes it as
//! `ctx.values["cost"]` for logs and metrics, and charges tokens to rate
//! limits and cost to budgets. Usage counters live in memory and are flushed
//! to the config store periodically.

pub mod access;
pub mod actions;
pub mod admission;
pub mod affinity;
pub mod answers;
pub mod complexity;
/// Human turns and tool loops (moved to `ogr_core` for the guardrails' use).
pub use ogr_core::extract;
pub mod import_vllm_sr;
pub mod learning;
pub mod modelrouter;
pub mod projections;
pub mod projects;
pub mod reservation;
pub mod routing;
pub mod shared_usage;
pub mod signals;
pub mod signals_session;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use chrono::Utc;
use ogr_core::{Context, Engine, Plugin, PreHookOutcome, StreamDecision};
use ogr_framework::configstore::governance::parse_time;
use ogr_framework::configstore::org::{BusinessUnit, OrgData, ProfileCopy, User};
use ogr_framework::configstore::{
    Budget, ConfigStore, Customer, GovernanceData, ModelConfig, RateLimit, Team, VirtualKey,
};
use ogr_modelcatalog::{CostQuery, ModelCatalog, Scopes};
use ogr_schemas::{ChatRequest, ChatResponse, OgrError, Usage, split_model};
use rand::RngExt;
use serde_json::{Value, json};

pub const PLUGIN_NAME: &str = "governance";

/// Governance decisions (Bifrost `Decision`), used as the error `type`.
pub mod decision {
    pub const ACCESS_NOT_FOUND: &str = "access_not_found";
    pub const ACCESS_BLOCKED: &str = "access_blocked";
    pub const MODEL_BLOCKED: &str = "model_blocked";
    pub const PROVIDER_BLOCKED: &str = "provider_blocked";
    pub const BUDGET_EXCEEDED: &str = "budget_exceeded";
    pub const TOKEN_LIMITED: &str = "token_limited";
    pub const REQUEST_LIMITED: &str = "request_limited";
}

fn refuse(status: u16, decision: &str, message: impl Into<String>) -> OgrError {
    OgrError::gateway(status, decision, message).with_code(decision)
}

#[derive(Default)]
struct Snapshot {
    vks_by_value: HashMap<String, VirtualKey>,
    vks_by_id: HashMap<String, VirtualKey>,
    teams: HashMap<String, Team>,
    customers: HashMap<String, Customer>,
    vk_budgets: HashMap<String, Vec<String>>,
    team_budgets: HashMap<String, Vec<String>>,
    customer_budgets: HashMap<String, Vec<String>>,
    pc_budgets: HashMap<i64, Vec<String>>,
    mc_budgets: HashMap<String, Vec<String>>,
    bu_budgets: HashMap<String, Vec<String>>,
    users: HashMap<String, User>,
    business_units: HashMap<String, BusinessUnit>,
    /// Profile copies by holder `(kind, id)`, oldest first.
    copies: HashMap<(String, String), Vec<ProfileCopy>>,
    model_configs: Vec<ModelConfig>,
    /// Configured provider names → key ids.
    provider_keys: HashMap<String, Vec<String>>,
    /// Enabled keys of the providers where some key has aliases.
    alias_keys: HashMap<String, Vec<AliasKey>>,
    /// Custom provider name → built-in provider type it speaks.
    base_types: HashMap<String, String>,
    pricing: Vec<Value>,
    /// Projects and their rosters.
    projects: projects::Index,
}

/// What deciding a key alias needs to know about one provider key.
struct AliasKey {
    id: String,
    models: Vec<String>,
    aliases: serde_json::Map<String, Value>,
}

impl Snapshot {
    /// What each key of `provider` that can serve `model` makes of the name
    /// (`None`: sends it as written), among the keys `pc` lets a caller use.
    fn alias_targets(
        &self,
        provider: &str,
        model: &str,
        pc: Option<&ogr_framework::configstore::VkProviderConfig>,
    ) -> Vec<Option<ogr_core::provider::Alias>> {
        let mut targets = Vec::new();
        for k in self.alias_keys.get(provider).into_iter().flatten() {
            if pc.is_some_and(|pc| !pc.allows_all_keys() && !pc.key_ids.contains(&k.id)) {
                continue;
            }
            let target = ogr_core::provider::resolve_alias(&k.aliases, model);
            if target.is_some()
                || k.models.is_empty()
                || ogr_core::provider::lists_model(&k.models, model)
            {
                targets.push(target);
            }
        }
        targets
    }

    /// Whether a virtual key's provider policy allows `model`, seeing through
    /// key aliases. Key selection may use any of the policy's keys, and one
    /// without the alias sends the name as written. So an alias is allowed only
    /// when every key that can serve the name maps it to an allowed model, and
    /// refused when any maps it to a blacklisted one.
    fn allows_model(&self, pc: &ogr_framework::configstore::VkProviderConfig, model: &str) -> bool {
        if !self.alias_keys.contains_key(&pc.provider) {
            return pc.allows_model(model);
        }
        let listed = |list: &[String], m: &str| list.iter().any(|x| x == "*" || x == m);
        let targets = self.alias_targets(&pc.provider, model, Some(pc));
        let is = |list: &[String], a: &ogr_core::provider::Alias| {
            listed(list, &a.model_id) || a.model_name.as_ref().is_some_and(|c| listed(list, c))
        };
        if targets
            .iter()
            .flatten()
            .any(|t| is(&pc.blacklisted_models, t))
        {
            return false;
        }
        pc.allows_model(model)
            || (!listed(&pc.blacklisted_models, model)
                && !targets.is_empty()
                && targets
                    .iter()
                    .all(|t| t.as_ref().is_some_and(|t| is(&pc.allowed_models, t))))
    }
}

#[derive(Default)]
struct UsageState {
    budgets: HashMap<String, Budget>,
    rate_limits: HashMap<String, RateLimit>,
    dirty_budgets: HashSet<String>,
    dirty_rate_limits: HashSet<String>,
    /// Local usage to share with cluster peers (`None`: not clustered).
    outbox: Option<shared_usage::Outbox>,
}

/// `(used, limit, window start, resets at)`.
pub type KeyBudget = (
    f64,
    f64,
    Option<chrono::DateTime<Utc>>,
    Option<chrono::DateTime<Utc>>,
);

/// Which counters a request answers to.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Chain {
    /// `(level, budget_id)`
    pub budgets: Vec<(String, String)>,
    /// `(level, rate_limit_id)`
    pub rate_limits: Vec<(String, String)>,
}

pub struct Governance {
    store: Arc<ConfigStore>,
    snap: ArcSwap<Snapshot>,
    org: ArcSwap<OrgData>,
    usage: Mutex<UsageState>,
    catalog: ArcSwap<ModelCatalog>,
    rules: ArcSwap<routing::RuleSet>,
    complexity: Arc<complexity::Complexity>,
    routers: ArcSwap<modelrouter::Routers>,
    signals: ArcSwap<signals::SignalSet>,
    /// Whether a rule or model router reads signals (or `complexity_tier`
    /// while a `complexity` signal exists): the signals stage's only cost on
    /// requests that need none.
    signals_live: AtomicBool,
    /// Whether a response-stage signal exists: the answer side's only cost on
    /// requests when none does.
    response_live: AtomicBool,
    /// What each session (per agent) remembers of its signals: the current
    /// human turn's answers, `sticky`/`max` values, the route that served it.
    signal_memory: Mutex<complexity::Sessions<signals::Memory>>,
    /// System-1 answers the signals stage reuses (same model, state, question).
    answers: Arc<signals::AnswerCache>,
    /// Guardrail questions the signals stage can ask on its call.
    planner: OnceLock<Arc<dyn ogr_core::system_one::QuestionPlanner>>,
    engine: OnceLock<Weak<Engine>>,
    /// Serializes reloads from store read to install, so an older read never
    /// installs last (and brings back a rotated virtual key).
    reload_lock: tokio::sync::Mutex<()>,
    /// Told about API usage resets (clustering forwards them to peers).
    reset_hook: OnceLock<shared_usage::ResetHook>,
    /// Router learning: outcomes and Thompson sampling per rule or router.
    learning: Arc<learning::Learning>,
    /// Spend reserved by requests in flight, per budget.
    reserved: Arc<reservation::Ledger>,
}

impl Governance {
    /// Create and load from the store.
    pub async fn new(store: Arc<ConfigStore>) -> anyhow::Result<Arc<Self>> {
        let g = Arc::new(Self {
            store,
            snap: ArcSwap::from_pointee(Snapshot::default()),
            org: ArcSwap::from_pointee(OrgData::default()),
            usage: Mutex::new(UsageState::default()),
            catalog: ArcSwap::new(ModelCatalog::embedded()),
            rules: ArcSwap::from_pointee(routing::RuleSet::default()),
            complexity: Arc::new(complexity::Complexity::default()),
            routers: ArcSwap::from_pointee(modelrouter::Routers::default()),
            signals: ArcSwap::from_pointee(signals::SignalSet::default()),
            signals_live: AtomicBool::new(false),
            response_live: AtomicBool::new(false),
            signal_memory: Mutex::default(),
            answers: Arc::new(signals::answer_cache()),
            planner: OnceLock::new(),
            engine: OnceLock::new(),
            reload_lock: tokio::sync::Mutex::new(()),
            reset_hook: OnceLock::new(),
            learning: Arc::default(),
            reserved: Arc::default(),
        });
        g.learning
            .attach(ogr_framework::learningstore::LearningStore::new(g.store.pool().clone()).await?)
            .await;
        g.reload().await?;
        Ok(g)
    }

    /// Reload configuration from the store (after any management change).
    /// In-memory usage of existing budgets/rate limits is kept (it is authoritative).
    pub async fn reload(&self) -> anyhow::Result<()> {
        let _reloading = self.reload_lock.lock().await;
        let data = self.store.load_governance().await?;
        let org = self.store.load_org().await?;
        let projects = self.store.load_projects().await?;
        let providers = self.store.list_providers().await?;
        let keys = self.store.list_keys(None).await?;
        let mut provider_keys: HashMap<String, Vec<String>> = providers
            .iter()
            .map(|p| (p.name.clone(), Vec::new()))
            .collect();
        for k in &keys {
            provider_keys
                .entry(k.provider.clone())
                .or_default()
                .push(k.id.clone());
        }
        let mut alias_keys: HashMap<String, Vec<AliasKey>> = HashMap::new();
        for k in keys.iter().filter(|k| k.enabled()) {
            alias_keys
                .entry(k.provider.clone())
                .or_default()
                .push(AliasKey {
                    id: k.id.clone(),
                    models: k.models(),
                    aliases: k
                        .data
                        .get("aliases")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                });
        }
        alias_keys.retain(|_, keys| keys.iter().any(|k| !k.aliases.is_empty()));
        let base_types = providers
            .iter()
            .filter_map(|p| {
                let b = p
                    .config
                    .get("custom_provider_config")?
                    .get("base_provider_type")?
                    .as_str()?;
                (!b.is_empty()).then(|| (p.name.clone(), b.to_string()))
            })
            .collect();
        let mut snap = build_snapshot(&data, &org, provider_keys);
        snap.base_types = base_types;
        snap.alias_keys = alias_keys;
        snap.projects = projects::Index::build(projects);
        self.catalog()
            .set_pricing_overrides(&data.pricing_overrides);
        let projections = Arc::new(projections::Projections::compile(&data.routing_projections));
        self.rules.store(Arc::new(routing::RuleSet::compile_with(
            &data.routing_rules,
            projections,
        )));
        self.reload_complexity().await;
        let routers = modelrouter::Routers::load(
            &data.model_routers,
            &self.routers.load(),
            self.engine.get(),
        );
        let mut set = signals::SignalSet::compile(&data.routing_signals);
        for s in &routers.signals {
            set.add(s.clone());
        }
        self.apply_routing_input();
        let rules = self.rules.load_full();
        let live = rules.references_signals
            || routers.references_signals
            || (rules.references_complexity && set.get(signals::COMPLEXITY_ALIAS).is_some());
        drop(rules);
        let answers_live = !set.response_signals().is_empty();
        self.learning.configure(
            learning::subjects_of(&data.routing_rules, &routers),
            learning::feedback_of(&data.routing_signals),
        );
        self.routers.store(Arc::new(routers));
        self.signals.store(Arc::new(set));
        self.signals_live.store(live, Ordering::Relaxed);
        self.response_live.store(answers_live, Ordering::Relaxed);
        {
            let mut u = self.usage.lock().unwrap();
            let mut budgets = HashMap::new();
            for mut b in data.budgets {
                if let Some(cur) = u.budgets.get(&b.id) {
                    b.current_usage = cur.current_usage;
                    b.last_reset = cur.last_reset.clone();
                }
                budgets.insert(b.id.clone(), b);
            }
            let mut rls = HashMap::new();
            for mut r in data.rate_limits {
                if let Some(cur) = u.rate_limits.get(&r.id) {
                    r.token_current_usage = cur.token_current_usage;
                    r.token_last_reset = cur.token_last_reset.clone();
                    r.request_current_usage = cur.request_current_usage;
                    r.request_last_reset = cur.request_last_reset.clone();
                }
                rls.insert(r.id.clone(), r);
            }
            u.dirty_budgets.retain(|id| budgets.contains_key(id));
            u.dirty_rate_limits.retain(|id| rls.contains_key(id));
            u.budgets = budgets;
            u.rate_limits = rls;
        }
        self.snap.store(Arc::new(snap));
        self.org.store(Arc::new(org));
        Ok(())
    }

    /// The organization (users, business units, roles, access profiles and
    /// copies) as of the last reload.
    pub fn org(&self) -> Arc<OrgData> {
        self.org.load_full()
    }

    /// Use `catalog` for cost calculation (and push the pricing overrides to it).
    pub fn set_catalog(&self, catalog: Arc<ModelCatalog>) {
        catalog.set_pricing_overrides(&self.snap.load().pricing);
        self.catalog.store(catalog);
    }

    pub fn catalog(&self) -> Arc<ModelCatalog> {
        self.catalog.load_full()
    }

    /// Give the complexity classifier access to the engine (embeddings and
    /// decision/LLM calls bypass the plugin chain).
    pub fn set_engine(&self, engine: Weak<Engine>) {
        let _ = self.engine.set(engine.clone());
        self.complexity.set_engine(engine.clone());
        self.complexity.warm();
        for r in self.routers.load().iter() {
            r.classifier.set_engine(engine.clone());
            r.classifier.warm();
        }
    }

    /// The served model routers.
    pub fn routers(&self) -> Arc<modelrouter::Routers> {
        self.routers.load_full()
    }

    pub fn complexity(&self) -> &Arc<complexity::Complexity> {
        &self.complexity
    }

    /// The served signals.
    pub fn signals(&self) -> Arc<signals::SignalSet> {
        self.signals.load_full()
    }

    /// Let the signals stage ask other plugins' System-1 questions on its call.
    pub fn set_question_planner(&self, planner: Arc<dyn ogr_core::system_one::QuestionPlanner>) {
        let _ = self.planner.set(planner);
    }

    /// The gateway's System-1 model (`client_config.system_one.default_model`).
    pub fn system_one_model(&self) -> String {
        signals::system_one_model(&self.store.client_config())
    }

    /// Forget the System-1 answers the signals stage cached.
    pub fn clear_signal_answers(&self) {
        self.answers.clear();
    }

    /// Install `client_config.routing_input` (which user text routing reads,
    /// `ogr_core::extract`). Called on reload and after `PUT /api/config`; an
    /// invalid stored value (validated on write) routes on everything.
    pub fn apply_routing_input(&self) {
        let cc = self.store.client_config();
        let v = cc.get("routing_input").cloned().unwrap_or(Value::Null);
        match ogr_signals::routing_input::Selector::from_config(&v) {
            Ok(s) => ogr_core::extract::set_routing_input(s),
            Err(e) => {
                tracing::warn!(error = %e, "routing_input is invalid; routing reads every user message");
                ogr_core::extract::set_routing_input(None);
            }
        }
    }

    /// Number of enabled routing rules loaded.
    pub fn routing_rule_count(&self) -> usize {
        self.rules.load().len
    }

    /// Load the complexity analyzer config from the store (when it changed).
    async fn reload_complexity(&self) {
        let stored = match self.store.kv_get(complexity::KV_KEY).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "loading complexity analyzer config failed");
                return;
            }
        };
        let cfg = match stored {
            Some(v) => match complexity::normalize(v) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "stored complexity analyzer config is invalid; using defaults");
                    complexity::default_config()
                }
            },
            None => complexity::default_config(),
        };
        if *self.complexity.config() != cfg {
            self.complexity.set_config(cfg);
        }
    }

    /// Persist dirty usage counters.
    pub async fn flush(&self) -> anyhow::Result<()> {
        if let Err(e) = self.learning.flush().await {
            tracing::warn!(error = %e, "router learning flush failed");
        }
        let (budgets, rls) = {
            let mut u = self.usage.lock().unwrap();
            let b: Vec<Budget> = u
                .dirty_budgets
                .drain()
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|id| u.budgets.get(&id).cloned())
                .collect();
            let r: Vec<RateLimit> = u
                .dirty_rate_limits
                .drain()
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|id| u.rate_limits.get(&id).cloned())
                .collect();
            (b, r)
        };
        if budgets.is_empty() && rls.is_empty() {
            return Ok(());
        }
        let _w = self.store.write_lock.lock().await;
        for b in budgets {
            self.store
                .save_budget_usage(&b.id, b.current_usage, &b.last_reset)
                .await?;
        }
        for r in rls {
            self.store.save_rate_limit_usage(&r).await?;
        }
        Ok(())
    }

    /// Flush usage every `every` in the background.
    pub fn spawn_flusher(self: &Arc<Self>, every: Duration) {
        let g = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            loop {
                tick.tick().await;
                let Some(g) = g.upgrade() else { break };
                if let Err(e) = g.flush().await {
                    tracing::warn!(error = %e, "governance usage flush failed");
                }
            }
        });
    }

    /// Replace usage fields with the live in-memory counters (for API reads).
    pub fn overlay(&self, data: &mut GovernanceData) {
        let now = Utc::now();
        let mut u = self.usage.lock().unwrap();
        for b in &mut data.budgets {
            if let Some(cur) = u.budgets.get_mut(&b.id) {
                if cur.maybe_reset(now) {
                    u.dirty_budgets.insert(b.id.clone());
                }
                let cur = &u.budgets[&b.id];
                b.current_usage = cur.current_usage;
                b.last_reset = cur.last_reset.clone();
            }
        }
        for r in &mut data.rate_limits {
            if let Some(cur) = u.rate_limits.get_mut(&r.id) {
                if cur.maybe_reset(now) {
                    u.dirty_rate_limits.insert(r.id.clone());
                }
                let cur = &u.rate_limits[&r.id];
                r.token_current_usage = cur.token_current_usage;
                r.token_last_reset = cur.token_last_reset.clone();
                r.request_current_usage = cur.request_current_usage;
                r.request_last_reset = cur.request_last_reset.clone();
            }
        }
    }

    /// Zero the usage of the given budgets and rate limits (window unchanged).
    pub fn reset_usage(&self, budget_ids: &[String], rate_limit_ids: &[String]) {
        self.reset_usage_local(budget_ids, rate_limit_ids);
        self.notify_reset(budget_ids, rate_limit_ids);
    }

    /// [`Self::reset_usage`] without telling cluster peers (a peer's reset).
    pub fn reset_usage_local(&self, budget_ids: &[String], rate_limit_ids: &[String]) {
        let mut u = self.usage.lock().unwrap();
        for id in budget_ids {
            if let Some(b) = u.budgets.get_mut(id) {
                b.current_usage = 0.0;
                u.dirty_budgets.insert(id.clone());
            }
        }
        for id in rate_limit_ids {
            if let Some(r) = u.rate_limits.get_mut(id) {
                r.token_current_usage = 0;
                r.request_current_usage = 0;
                u.dirty_rate_limits.insert(id.clone());
            }
        }
    }

    /// Drop the in-memory usage of these counters so the next reload takes
    /// their stored usage and window (after an edit rewrote them on purpose:
    /// a reset, a new window, a realignment).
    pub fn forget_usage(&self, budget_ids: &[String], rate_limit_ids: &[String]) {
        let mut u = self.usage.lock().unwrap();
        for id in budget_ids {
            u.budgets.remove(id);
            u.dirty_budgets.remove(id);
        }
        for id in rate_limit_ids {
            u.rate_limits.remove(id);
            u.dirty_rate_limits.remove(id);
        }
    }

    /// Find a virtual key by its value (current value, or the pre-rotation
    /// value while its grace period lasts).
    pub fn find_virtual_key(&self, value: &str) -> Option<VirtualKey> {
        let snap = self.snap.load();
        let vk = snap.vks_by_value.get(value)?;
        if vk.value != value {
            let ok = vk
                .previous_value_expires_at
                .as_deref()
                .and_then(parse_time)
                .is_some_and(|t| t > Utc::now());
            if !ok {
                return None;
            }
        }
        Some(vk.clone())
    }

    /// The budget a key's owner sees: the key's own, else its team's, else its
    /// customer's. `(used, limit, window start, resets at)` as of now.
    pub fn key_budget(&self, vk_id: &str) -> Option<KeyBudget> {
        use ogr_framework::configstore::governance::{parse_period, window_end};
        let chain = self.chain(Some(vk_id), None, "");
        let u = self.usage.lock().unwrap();
        ["virtual_key", "team", "customer"]
            .iter()
            .find_map(|level| {
                let id = chain.budgets.iter().find(|(l, _)| l == level)?.1.clone();
                let mut b = u.budgets.get(&id)?.clone();
                // Not saved: only what the counters would show after a due reset.
                b.maybe_reset(Utc::now());
                let start = parse_time(&b.last_reset);
                let end = start
                    .zip(parse_period(&b.reset_duration))
                    .map(|(s, p)| window_end(s, p));
                Some((b.current_usage, b.effective_limit(), start, end))
            })
    }

    /// Whether a request for `provider/model` passes the key's provider and
    /// model policy (the same test a request makes, seeing through aliases).
    pub fn vk_allows(&self, vk: &VirtualKey, provider: &str, model: &str) -> bool {
        let snap = self.snap.load();
        match vk
            .provider_configs
            .iter()
            .find(|pc| pc.provider == provider)
        {
            Some(pc) => snap.allows_model(pc, model),
            None => vk.allow_all_providers,
        }
    }

    /// Budgets and rate limits that govern a request.
    pub fn chain(&self, vk_id: Option<&str>, provider: Option<&str>, model: &str) -> Chain {
        self.chain_of(vk_id, provider, &[model])
    }

    /// [`Self::chain`] of a request whose model goes by several names: the one
    /// asked for and what key aliases make of it. Limits on any of them apply.
    fn chain_of(&self, vk_id: Option<&str>, provider: Option<&str>, models: &[&str]) -> Chain {
        let snap = self.snap.load();
        let vk = vk_id.and_then(|id| snap.vks_by_id.get(id));
        let owned = vk.map(|vk| snap.principal_of_vk(vk)).unwrap_or_default();
        self.chain_for(&snap, vk, &owned, provider, models)
    }

    /// The counters a request answers to: the key's own (unless its owner's
    /// profiles govern it), the personal profile that pays, every group above
    /// the owner (legacy limits and profile copies), and model configs.
    fn chain_for(
        &self,
        snap: &Snapshot,
        vk: Option<&VirtualKey>,
        owned: &access::PrincipalOwned,
        provider: Option<&str>,
        models: &[&str],
    ) -> Chain {
        let p = snap.resolve(owned);
        let mut c = Chain::default();
        if let Some(vk) = vk
            && !p.governed
        {
            for id in snap.vk_budgets.get(&vk.id).into_iter().flatten() {
                c.budgets.push(("virtual_key".into(), id.clone()));
            }
            c.rate_limits
                .extend(vk.rate_limit_id.clone().map(|r| ("virtual_key".into(), r)));
            if let Some(prov) = provider
                && let Some(pc) = vk.provider_configs.iter().find(|pc| pc.provider == prov)
            {
                for id in snap.pc_budgets.get(&pc.id).into_iter().flatten() {
                    c.budgets.push(("provider_config".into(), id.clone()));
                }
                c.rate_limits.extend(
                    pc.rate_limit_id
                        .clone()
                        .map(|r| ("provider_config".into(), r)),
                );
            }
        }
        let paying = {
            let mut u = self.usage.lock().unwrap();
            access::paying_personal(snap, &p, provider, models, &mut u)
        };
        if let Some(cp) = paying {
            access::copy_counters(
                ogr_framework::configstore::org::holder::USER,
                cp,
                provider,
                models,
                &mut c,
            );
        }
        access::group_counters(snap, &p, provider, models, &mut c);
        let vk_id = vk.map(|v| v.id.as_str());
        for mc in &snap.model_configs {
            let scoped = match mc.scope.as_str() {
                "global" | "" => true,
                "virtual_key" => vk_id.is_some() && mc.scope_id.as_deref() == vk_id,
                _ => false,
            };
            if !scoped {
                continue;
            }
            let matches = models.iter().any(|model| match provider {
                Some(p) => mc.matches(p, model),
                None => {
                    mc.provider.as_deref().is_none_or(str::is_empty)
                        && (mc.model_name == "*" || mc.model_name == *model)
                }
            });
            if matches {
                for id in snap.mc_budgets.get(&mc.id).into_iter().flatten() {
                    c.budgets.push(("model_config".into(), id.clone()));
                }
                c.rate_limits
                    .extend(mc.rate_limit_id.clone().map(|r| ("model_config".into(), r)));
            }
        }
        c
    }

    /// Refuse a virtual key whose own, team or customer budget or rate limit is
    /// spent, before a classifier call is paid for it. Counts nothing: the
    /// request is counted when it is authorized.
    fn check_before_classifying(&self, vk_id: Option<&str>) -> Result<(), OgrError> {
        let chain = self.chain_of(vk_id, None, &[]);
        check_limits_with(
            &mut self.usage.lock().unwrap(),
            &chain,
            Some(&self.reserved),
            0.0,
        )
    }

    /// Charge classifier calls to the caller's budgets (recorded only: they do
    /// not refuse the request they classified).
    fn charge_classifier(&self, ctx: &mut Context, engine: &str, spend: &[complexity::Spend]) {
        for s in spend {
            let vk = ctx.virtual_key_id.clone();
            let q = self.cost_query(
                vk.as_deref(),
                ctx.user.as_deref(),
                s.key_id.as_deref(),
                &s.provider,
                &s.model,
                s.mode,
                None,
            );
            let cost = billed_cost(&s.usage)
                .or_else(|| self.cost_for(&q, &s.usage))
                .unwrap_or(0.0);
            if cost <= 0.0 {
                continue;
            }
            self.charge(
                &self.chain_of(vk.as_deref(), Some(&s.provider), &[&s.model]),
                0,
                cost,
            );
            affinity::push_log(
                ctx,
                engine,
                format!(
                    "Classification by {}/{} cost ${cost:.6}, charged to budgets",
                    s.provider, s.model
                ),
            );
        }
    }

    /// Check budgets and rate limits; on success count one request.
    fn check_and_count(&self, chain: &Chain) -> Result<(), OgrError> {
        self.check_and_reserve(chain, 0.0).map(drop)
    }

    /// Check budgets and rate limits with `estimate` reserved on the budgets (spend
    /// reservation, [`reservation`]); on success count one request and hold the
    /// reservation (`None` when nothing is reserved).
    fn check_and_reserve(
        &self,
        chain: &Chain,
        estimate: f64,
    ) -> Result<Option<reservation::Hold>, OgrError> {
        let mut g = self.usage.lock().unwrap();
        let u = &mut *g;
        check_limits_with(u, chain, Some(&self.reserved), estimate)?;
        let hold = (estimate > 0.0 && !chain.budgets.is_empty()).then(|| {
            let ids = chain
                .budgets
                .iter()
                .filter(|(_, id)| u.budgets.contains_key(id))
                .map(|(_, id)| id.clone())
                .collect();
            self.reserved.hold(ids, estimate)
        });
        for (_, id) in &chain.rate_limits {
            if let Some(r) = u.rate_limits.get_mut(id) {
                r.request_current_usage += 1;
                u.dirty_rate_limits.insert(id.clone());
                if let Some(o) = u.outbox.as_mut() {
                    o.add(shared_usage::CounterKind::Requests, id, 1.0);
                }
            }
        }
        Ok(hold)
    }

    /// The estimated cost of a request to `provider/model` for spend reservation: its
    /// input (about 4 bytes a token) plus the output it asks for at most (`max_tokens`;
    /// none: [`reservation::DEFAULT_OUTPUT_TOKENS`]), at the catalog price. 0 when unpriced.
    fn estimate_cost(
        &self,
        ctx: &Context,
        req: &ChatRequest,
        provider: Option<&str>,
        model: &str,
    ) -> f64 {
        let Some(provider) = provider.filter(|p| !p.is_empty()) else {
            return 0.0;
        };
        let output = reservation::output_tokens(&req.extra);
        let input = answers::estimate_input_tokens(req);
        let q = self.cost_query(
            ctx.virtual_key_id.as_deref(),
            ctx.user.as_deref(),
            None,
            provider,
            model,
            "chat",
            None,
        );
        let usage = Usage {
            prompt_tokens: input,
            completion_tokens: output,
            total_tokens: input + output,
            ..Default::default()
        };
        self.cost_for(&q, &usage).unwrap_or(0.0).max(0.0)
    }

    /// Spend reserved on a budget by requests in flight on this node.
    pub fn reserved_spend(&self, budget_id: &str) -> f64 {
        self.reserved.held(budget_id)
    }

    /// Check a chain's budgets and rate limits and count one request (for
    /// callers outside the LLM pipeline, e.g. relays).
    pub fn admit(&self, chain: &Chain) -> Result<(), OgrError> {
        self.check_and_count(chain)
    }

    /// Charge tokens and cost to a chain.
    pub fn charge(&self, chain: &Chain, tokens: u64, cost: f64) {
        let mut g = self.usage.lock().unwrap();
        let u = &mut *g;
        for (_, id) in &chain.rate_limits {
            if tokens > 0
                && let Some(r) = u.rate_limits.get_mut(id)
            {
                r.token_current_usage += tokens as i64;
                u.dirty_rate_limits.insert(id.clone());
                if let Some(o) = u.outbox.as_mut() {
                    o.add(shared_usage::CounterKind::Tokens, id, tokens as f64);
                }
            }
        }
        if cost > 0.0 {
            for (_, id) in &chain.budgets {
                if let Some(b) = u.budgets.get_mut(id) {
                    b.current_usage += cost;
                    u.dirty_budgets.insert(id.clone());
                    if let Some(o) = u.outbox.as_mut() {
                        o.add(shared_usage::CounterKind::Budget, id, cost);
                    }
                }
            }
        }
    }

    /// Cost of a response: the model catalog's datasheet rates (datasheet
    /// overrides applied) patched by the most specific matching pricing
    /// override. `None` when the model is unpriced.
    pub fn cost_for(&self, q: &CostQuery, usage: &Usage) -> Option<f64> {
        self.catalog().cost(q, usage)
    }

    /// Cost of a chat response (0 when the model is unpriced).
    pub fn cost(&self, vk_id: Option<&str>, provider: &str, model: &str, usage: &Usage) -> f64 {
        let q = self.cost_query(vk_id, None, None, provider, model, "chat", None);
        self.cost_for(&q, usage).unwrap_or(0.0)
    }

    #[allow(clippy::too_many_arguments)]
    fn cost_query(
        &self,
        vk_id: Option<&str>,
        user: Option<&str>,
        key_id: Option<&str>,
        provider: &str,
        model: &str,
        mode: &str,
        service_tier: Option<&str>,
    ) -> CostQuery {
        CostQuery {
            provider: provider.to_string(),
            model: model.to_string(),
            mode: mode.to_string(),
            base_provider: self.snap.load().base_types.get(provider).cloned(),
            service_tier: service_tier.map(String::from),
            scopes: Scopes {
                virtual_key_id: vk_id.map(String::from),
                user_id: user.map(String::from),
                provider: provider.to_string(),
                selected_key_id: key_id.map(String::from),
            },
        }
    }

    fn record(&self, ctx: &mut Context, result: &Result<ChatResponse, OgrError>) {
        let Ok(resp) = result else { return };
        let Some(usage) = &resp.usage else { return };
        let provider = ctx.provider.clone().unwrap_or_default();
        let model = ctx.model.clone().unwrap_or_else(|| resp.model.clone());
        // Static aliases price under their canonical model name.
        let pricing_model = ctx
            .values
            .get("pricing_model")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| model.clone());
        let tokens = if usage.total_tokens > 0 {
            usage.total_tokens
        } else {
            usage.prompt_tokens + usage.completion_tokens
        };
        let vk = ctx.virtual_key_id.clone();
        let key_id = ctx
            .values
            .get("selected_key_id")
            .and_then(Value::as_str)
            .map(String::from);
        let mode = match ctx.request_type {
            ogr_schemas::RequestType::Responses | ogr_schemas::RequestType::ResponsesStream => {
                "responses"
            }
            ogr_schemas::RequestType::TextCompletion => "completion",
            ogr_schemas::RequestType::Embedding => "embedding",
            ogr_schemas::RequestType::Decision => "decisions",
            _ => "chat",
        };
        let tier = resp.extra.get("service_tier").and_then(Value::as_str);
        let q = self.cost_query(
            vk.as_deref(),
            ctx.user.as_deref(),
            key_id.as_deref(),
            &provider,
            &pricing_model,
            mode,
            tier,
        );
        // A provider-billed cost (OpenRouter decisions) wins over an estimate.
        let cost = billed_cost(usage).or_else(|| self.cost_for(&q, usage));
        if let Some(c) = cost
            && !ctx.values.contains_key("cost")
        {
            ctx.values.insert("cost".into(), json!(c));
        }
        // What the alias of the key that ran became.
        let mut models = vec![model.as_str()];
        if ctx.values.contains_key("alias") {
            models.extend(
                ["resolved_model", "pricing_model"]
                    .iter()
                    .filter_map(|k| ctx.values.get(*k)?.as_str()),
            );
        }
        // The chain authorize checked (so the personal profile that was picked
        // is the one charged); recomputed for requests that bypassed it.
        let chain = stored_chain(ctx).unwrap_or_else(|| {
            self.chain_of(
                vk.as_deref(),
                (!provider.is_empty()).then_some(provider.as_str()),
                &models,
            )
        });
        self.charge(&chain, tokens, cost.unwrap_or(0.0));
        release_reservation(ctx);
    }

    /// Capacity used for `provider/model` as percentages
    /// `(budget_used, tokens_used, request)`: the highest across the model
    /// config, provider governance and virtual key provider config limits.
    pub fn capacity(&self, vk_id: Option<&str>, provider: &str, model: &str) -> (f64, f64, f64) {
        let chain = self.chain(vk_id, (!provider.is_empty()).then_some(provider), model);
        let counted = |level: &str| matches!(level, "model_config" | "provider_config");
        let u = self.usage.lock().unwrap();
        let mut out = (0.0f64, 0.0f64, 0.0f64);
        for (level, id) in &chain.budgets {
            if let Some(b) = u.budgets.get(id).filter(|_| counted(level)) {
                let limit = b.effective_limit();
                if limit > 0.0 {
                    out.0 = out.0.max(b.current_usage / limit * 100.0);
                }
            }
        }
        for (level, id) in &chain.rate_limits {
            if let Some(r) = u.rate_limits.get(id).filter(|_| counted(level)) {
                if let Some(max) = r.token_max_limit.filter(|m| *m > 0) {
                    out.1 = out.1.max(r.token_current_usage as f64 / max as f64 * 100.0);
                }
                if let Some(max) = r.request_max_limit.filter(|m| *m > 0) {
                    out.2 = out
                        .2
                        .max(r.request_current_usage as f64 / max as f64 * 100.0);
                }
            }
        }
        out
    }

    /// What routing rules and model router conditions see of a request.
    fn eval_input(&self, ctx: &Context, req: &ChatRequest, snap: &Snapshot) -> routing::EvalInput {
        let (provider, model) = match split_model(&req.model) {
            (Some(p), m) if snap.provider_keys.contains_key(p) => (p.to_string(), m.to_string()),
            _ => (String::new(), req.model.clone()),
        };
        let name_of = |key: &str| {
            ctx.values
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let memberships = |key: &str| {
            ctx.values
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        };
        let team_id = ctx.team.clone().unwrap_or_default();
        let customer_id = ctx.customer.clone().unwrap_or_default();
        let params = ctx
            .values
            .get("query_params")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                    .collect()
            })
            .unwrap_or_default();
        routing::EvalInput {
            provider,
            model,
            request_type: serde_json::to_value(ctx.request_type)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default(),
            headers: ctx.headers.clone(),
            params,
            virtual_key_id: ctx.virtual_key_id.clone().unwrap_or_default(),
            virtual_key_name: name_of("virtual_key_name"),
            user_id: ctx.user.clone().unwrap_or_default(),
            team_name: snap
                .teams
                .get(&team_id)
                .map(|t| t.name.clone())
                .unwrap_or_default(),
            customer_name: snap
                .customers
                .get(&customer_id)
                .map(|c| c.name.clone())
                .unwrap_or_default(),
            team_id,
            team_ids: memberships("team_ids"),
            customer_id,
            customer_ids: memberships("customer_ids"),
            complexity_tier: ctx
                .values
                .get("complexity_tier")
                .and_then(Value::as_str)
                .map(String::from),
            routing_rule: name_of("routing_rule_id"),
            facts: ctx
                .values
                .get(ogr_core::facts::CTX_KEY)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            signals: self.signals_live.load(Ordering::Relaxed).then(|| {
                ctx.values
                    .get(signals::CTX_KEY)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default()
            }),
            max_depth: self
                .store
                .client_config()
                .get("routing_chain_max_depth")
                .and_then(Value::as_u64)
                .unwrap_or(10) as usize,
        }
    }

    /// Evaluate routing rules and apply the decision to the request: the
    /// route, then the matched rules' actions. `Ok(Some(response))` when an
    /// action answers the request; `Err` when a rule refuses it
    /// (`on_unknown: reject`, a blocking `fast_response`).
    fn apply_routing_rules(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
        snap: &Snapshot,
    ) -> Result<Option<ChatResponse>, OgrError> {
        let rules = self.rules.load_full();
        if rules.is_empty() {
            return Ok(None);
        }
        let input = self.eval_input(ctx, req, snap);
        let model = input.model.clone();
        let vk_id = ctx.virtual_key_id.clone();
        let capacity = |p: &str, m: &str| self.capacity(vk_id.as_deref(), p, m);
        let mut log = Vec::new();
        let evaluation = rules.evaluate(&input, &capacity, &mut log);
        for l in log {
            affinity::push_log(ctx, "routing-rule", l);
        }
        record_decision(ctx, &evaluation);
        if let Some(r) = &evaluation.rejected {
            ctx.values
                .insert("routing_rule_id".into(), json!(r.rule_id));
            ctx.values
                .insert("routing_rule_name".into(), json!(r.rule_name));
            return Err(refuse(
                503,
                "routing_unresolved",
                format!(
                    "routing rule {:?} could not be resolved because a value it reads is unknown ({}); its on_unknown is reject",
                    r.rule_name, r.reason
                ),
            ));
        }
        let acts: Vec<&actions::Action> = evaluation.actions.clone();
        let Some(d) = evaluation.decision.clone() else {
            return Ok(None);
        };
        let d = self.learn_rule(ctx, &evaluation, d, &input.provider, &input.model);
        req.model = if d.provider.is_empty() {
            d.model.clone()
        } else {
            format!("{}/{}", d.provider, d.model)
        };
        let mut pins = serde_json::Map::new();
        if let Some(k) = &d.key_id
            && !d.provider.is_empty()
        {
            pins.insert(format!("{}/{}", d.provider, d.model), json!(k));
        }
        if !d.fallbacks.is_empty() {
            let mut fbs = Vec::new();
            for f in &d.fallbacks {
                let m = if f.model.is_empty() {
                    model.clone()
                } else {
                    f.model.clone()
                };
                let route = format!("{}/{m}", f.provider);
                if let Some(k) = &f.key_id {
                    pins.insert(route.clone(), json!(k));
                }
                fbs.push(route);
            }
            req.fallbacks = Some(fbs);
        }
        if !pins.is_empty() {
            ctx.values.insert("pinned_keys".into(), Value::Object(pins));
        }
        ctx.values
            .insert("routing_rule_id".into(), json!(d.rule_id));
        ctx.values
            .insert("routing_rule_name".into(), json!(d.rule_name));
        affinity::push_engine_used(ctx, "routing-rule");
        if acts.is_empty() {
            return Ok(None);
        }
        match actions::apply(&acts, ctx, req) {
            actions::Applied::Continue => Ok(None),
            actions::Applied::Respond(r) => Ok(Some(*r)),
            actions::Applied::Refuse(e) => Err(e),
        }
    }

    /// Compute the content facts the rules and model router conditions in
    /// the request's scope chain read (`ogr_core::facts`). Nothing when none
    /// reads one.
    fn publish_facts(&self, ctx: &mut Context, req: &ChatRequest, snap: &Snapshot) {
        let rules = self.rules.load_full();
        let routers = self.routers.load_full();
        if !rules.references_facts && !routers.routes.references_facts {
            return;
        }
        let chain = self.eval_input(ctx, req, snap).scope_chain();
        let mut names = rules.chain_facts(&chain);
        names.extend(routers.routes.chain_facts(&chain));
        if !names.is_empty() {
            let names: Vec<&str> = names.into_iter().collect();
            ogr_core::facts::ensure(ctx, req, &names);
        }
    }

    /// Classify for the routing rules, when a rule in the request's scope chain
    /// references `complexity_tier`.
    async fn classify_for_rules(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        snap: &Snapshot,
    ) -> Result<(), OgrError> {
        let rules = self.rules.load_full();
        if !rules.references_complexity || ctx.values.contains_key("complexity_tier") {
            return Ok(());
        }
        // The `complexity` signal answers for complexity_tier when it exists.
        if self.signals.load().get(signals::COMPLEXITY_ALIAS).is_some() {
            return Ok(());
        }
        let input = self.eval_input(ctx, req, snap);
        if !rules.chain_references_complexity(&input.scope_chain()) {
            return Ok(());
        }
        self.check_before_classifying(ctx.virtual_key_id.as_deref())?;
        let out = self.complexity.classify(ctx, req).await;
        if self.publish_tier(ctx, "complexity", out).is_some() {
            affinity::push_engine_used(ctx, "complexity");
        }
        Ok(())
    }

    /// The signals the request's rules and model routers read: those of the
    /// rules and router conditions in its scope chain, `complexity` for rules
    /// using `complexity_tier`, and the signal of the `signal` router that
    /// would take the request as it is now.
    fn needed_signals(&self, ctx: &Context, req: &ChatRequest, snap: &Snapshot) -> Vec<String> {
        let set = self.signals.load_full();
        if set.is_empty() {
            return Vec::new();
        }
        // Guardrail conditions reading signals: asked here, in the same call.
        let guarded = self.guardrail_signals();
        let rules = self.rules.load_full();
        let routers = self.routers.load_full();
        let input = self.eval_input(ctx, req, snap);
        let chain = input.scope_chain();
        let mut names = rules.chain_signals(&chain);
        if set.get(signals::COMPLEXITY_ALIAS).is_some() && rules.chain_references_complexity(&chain)
        {
            names.insert(signals::COMPLEXITY_ALIAS.to_string());
        }
        names.extend(routers.routes.chain_signals(&chain));
        if !req.model.is_empty() && routers.iter().any(|r| r.signal.is_some()) {
            let cap = self.capacity(ctx.virtual_key_id.as_deref(), &input.provider, &input.model);
            if let Some(s) = routers
                .routes
                .first_match(&input, cap, &mut Vec::new())
                .and_then(|r| routers.get(&r.id))
                .and_then(|r| r.signal.clone())
            {
                names.insert(s);
            }
        }
        names.extend(guarded);
        // Feedback on the previous turn, for router learning (`learning.ask_feedback`).
        if self.wants_feedback(ctx, req) {
            names.extend(self.learning.feedback_signals());
        }
        // Response-stage signals are asked about the answer, not here.
        names
            .into_iter()
            .filter(|n| set.request_stage(n).is_some())
            .collect()
    }

    /// Signals guardrail rule conditions read (through the question planner).
    fn guardrail_signals(&self) -> Vec<String> {
        self.planner.get().map(|p| p.signals()).unwrap_or_default()
    }

    /// The signals stage, before the routing rules: ask what the rules and
    /// routers read, charged to the caller like a classifier.
    async fn signals_for_rules(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        snap: &Snapshot,
    ) -> Result<(), OgrError> {
        if !self.signals_live.load(Ordering::Relaxed)
            && (self.signals.load().is_empty() || self.guardrail_signals().is_empty())
            && !self.learning.asks_feedback()
        {
            return Ok(());
        }
        let names = self.needed_signals(ctx, req, snap);
        if names.is_empty() {
            return Ok(());
        }
        self.check_before_classifying(ctx.virtual_key_id.as_deref())?;
        if let Some(plan) = signals_session::Plan::of(ctx, req) {
            ctx.values
                .insert(signals_session::PLAN_KEY.into(), plan.to_value());
        }
        self.ask_signals(ctx, req, &names, true).await;
        Ok(())
    }

    /// After the routing rules and model routers of a request the signals
    /// stage planned for: a tool loop whose human turn's answers are unknown
    /// keeps the route serving it, and a route that would carry
    /// provider-bound reasoning state to another provider keeps the provider
    /// that produced it (the hard lock).
    fn settle_signal_route(&self, ctx: &mut Context, req: &mut ChatRequest) {
        // A Responses request continued from the gateway's store: the stored
        // response's route produced its history.
        let stored = ctx
            .values
            .get(signals_session::PREVIOUS_ROUTE_KEY)
            .and_then(|v| {
                Some((
                    v["route"].as_str()?.to_string(),
                    v["model"].as_str()?.to_string(),
                ))
            });
        let switch_policy = signals_session::SwitchPolicy::of(&self.store.client_config());
        let mut plan = signals_session::Plan::from_ctx(ctx);
        // The switch margin needs the session even when no signal was asked.
        if plan.is_none()
            && switch_policy.is_some()
            && let Some(p) = signals_session::Plan::of(ctx, req)
        {
            ctx.values
                .insert(signals_session::PLAN_KEY.into(), p.to_value());
            plan = Some(p);
        }
        if plan.is_none() && stored.is_none() {
            return;
        }
        let keep = |ctx: &mut Context, req: &mut ChatRequest, route: &str| {
            let proposed = std::mem::replace(&mut req.model, route.to_string());
            req.fallbacks = signals_session::same_provider(req.fallbacks.take(), route);
            if let Some(Value::Object(pins)) = ctx.values.get_mut("pinned_keys") {
                pins.remove(&proposed);
            }
            proposed
        };
        if let Some(route) = ctx
            .values
            .remove(signals_session::KEEP_ROUTE_KEY)
            .and_then(|v| v.as_str().map(String::from))
        {
            if req.model != route {
                let proposed = keep(ctx, req, &route);
                affinity::push_log(
                    ctx,
                    signals::ENGINE,
                    format!("Tool loop kept on {route} (routing proposed {proposed})"),
                );
            }
            return;
        }
        let requested = ctx
            .values
            .get("requested_model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let memory = plan
            .as_ref()
            .and_then(|p| p.anchor.as_deref())
            .and_then(|k| self.signal_memory.lock().unwrap().get(k));
        let Some(state) = signals::provider_bound_state(req) else {
            if let (Some(policy), Some(p), Some(m)) = (&switch_policy, &plan, &memory) {
                self.hold_session_route(ctx, req, policy, p, m, &requested);
            }
            return;
        };
        let route = memory.and_then(|m| m.route).or(stored);
        let Some((served, asked_for)) = route else {
            affinity::push_log(
                ctx,
                signals::ENGINE,
                format!(
                    "Request carries {state}, but which provider produced it is unknown, so the route stands"
                ),
            );
            return;
        };
        // The client changing models is its own decision.
        if asked_for != requested || !signals_session::moves_provider(&served, &req.model) {
            return;
        }
        let proposed = keep(ctx, req, &served);
        let reason = format!(
            "request carries {state} that only the provider of {served} accepts; routing proposed {proposed}"
        );
        affinity::push_log(
            ctx,
            signals::ENGINE,
            format!("Route locked to {served}: {reason}"),
        );
        let meta = ctx
            .values
            .entry("log_metadata".to_string())
            .or_insert_with(|| json!({}));
        if let Some(m) = meta.as_object_mut() {
            m.insert(
                signals_session::LOCK_LOG_KEY.into(),
                json!({"kept": served, "proposed": proposed, "state": state, "reason": reason}),
            );
        }
    }

    /// Remember the route that served a request the signals stage planned
    /// for: the hard lock's anchor and a tool loop's fallback.
    fn remember_signal_route(&self, ctx: &Context, ok: bool) {
        if !ok {
            return;
        }
        let Some(plan) = signals_session::Plan::from_ctx(ctx) else {
            return;
        };
        let (Some(p), Some(m)) = (&ctx.provider, &ctx.model) else {
            return;
        };
        let requested = ctx
            .values
            .get("requested_model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut mem = self.signal_memory.lock().unwrap();
        let e = mem.entry(&plan.key, complexity::SESSION_TTL);
        e.route = Some((format!("{p}/{m}"), requested));
        e.served_at = Some(std::time::Instant::now());
    }

    /// The session switch margin (`client_config.session_routing`): a new
    /// human turn in a session whose routing proposes another route than the
    /// one serving it keeps the current route unless the proposed one's
    /// score ([`signals_session::ROUTE_SCORES_KEY`]) wins by the margin.
    fn hold_session_route(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
        policy: &signals_session::SwitchPolicy,
        plan: &signals_session::Plan,
        memory: &signals::Memory,
        requested: &str,
    ) {
        if !plan.session || plan.tool_loop || !plan.reuse {
            return;
        }
        let Some((current, asked_for)) = &memory.route else {
            return;
        };
        // The client changing models is its own decision.
        if asked_for != requested || *current == req.model {
            return;
        }
        let idle = memory.served_at.map(|t| t.elapsed());
        let scores = ctx
            .values
            .get(signals_session::ROUTE_SCORES_KEY)
            .and_then(Value::as_object);
        let v = signals_session::switch_verdict(policy, current, &req.model, scores, idle);
        let proposed = req.model.clone();
        if v.switch {
            if v.advantage.is_some() {
                affinity::push_log(
                    ctx,
                    signals::ENGINE,
                    format!(
                        "Session switches from {current} to {proposed}: {}",
                        v.reason
                    ),
                );
            }
        } else {
            req.model = current.clone();
            if let Some(f) = req.fallbacks.as_mut() {
                f.retain(|r| r != current);
            }
            if let Some(Value::Object(pins)) = ctx.values.get_mut("pinned_keys") {
                pins.remove(&proposed);
            }
            affinity::push_log(
                ctx,
                signals::ENGINE,
                format!("Session stays on {current}: {}", v.reason),
            );
        }
        if v.advantage.is_none() {
            return;
        }
        let meta = ctx
            .values
            .entry("log_metadata".to_string())
            .or_insert_with(|| json!({}));
        if let Some(m) = meta.as_object_mut() {
            m.insert(
                signals_session::SWITCH_LOG_KEY.into(),
                json!({
                    "current": current,
                    "proposed": proposed,
                    "switched": v.switch,
                    "advantage": v.advantage,
                    "reason": v.reason,
                }),
            );
        }
    }

    /// Context-window admission (`client_config.context_admission`, see
    /// [`admission`]): drop the routes whose window cannot hold the request,
    /// refuse it when none can.
    fn admit_context(&self, ctx: &mut Context, req: &mut ChatRequest) -> Result<(), OgrError> {
        let Some(settings) = admission::Settings::of(&self.store.client_config()) else {
            return Ok(());
        };
        if req.model.is_empty() {
            return Ok(());
        }
        let input = ogr_core::facts::input_tokens(req);
        let output = admission::max_output(&req.extra);
        let tokens = input.saturating_add(output);
        let catalog = self.catalog();
        let window_of = |route: &str| {
            let (p, m) = split_model(route);
            catalog
                .capability_row(p.unwrap_or_default(), m)
                .and_then(|r| r.u("max_input_tokens"))
        };
        let fallbacks = req.fallbacks.clone().unwrap_or_default();
        let (outcome, checked) = admission::admit(
            &req.model,
            &fallbacks,
            input,
            output,
            settings.margin,
            window_of,
        );
        if checked.iter().all(|c| c.window.is_none()) {
            return Ok(());
        }
        let record = admission::record(&checked, input, output, settings.margin);
        let meta = ctx
            .values
            .entry("log_metadata".to_string())
            .or_insert_with(|| json!({}));
        if let Some(m) = meta.as_object_mut() {
            m.insert(admission::LOG_KEY.into(), record);
        }
        match outcome {
            admission::Outcome::Unchanged => Ok(()),
            admission::Outcome::Rerouted { model, fallbacks } => {
                let dropped: Vec<&str> = checked
                    .iter()
                    .filter(|c| c.verdict == admission::Verdict::Exceeds)
                    .map(|c| c.route.as_str())
                    .collect();
                affinity::push_log(
                    ctx,
                    "context-admission",
                    format!(
                        "About {tokens} tokens do not fit the context window of {}; routed to {model}",
                        dropped.join(", ")
                    ),
                );
                req.model = model;
                req.fallbacks = (!fallbacks.is_empty()).then_some(fallbacks);
                Ok(())
            }
            admission::Outcome::Refused { window } => Err(OgrError::gateway(
                400,
                "invalid_request_error",
                admission::refusal_message(window, tokens, input, output),
            )
            .with_code("context_length_exceeded")),
        }
    }

    /// Ask the named signals not asked yet: one decision request per
    /// `(model, input window)`, with the matching guardrail questions, all in
    /// parallel. Publishes `ctx.values["signals"]`, the log record
    /// (`log_metadata.ogr_signals`), the guardrails' answers and the trail.
    /// Fails open.
    pub async fn ask_signals(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        names: &[String],
        charge: bool,
    ) {
        let set = self.signals.load_full();
        let asked = |ctx: &Context, n: &str| {
            ctx.values
                .get("log_metadata")
                .and_then(|m| m.get(signals::LOG_KEY))
                .is_some_and(|m| m.get(n).is_some())
        };
        let mut wanted: Vec<Arc<signals::Signal>> = Vec::new();
        for n in names {
            if let Some(s) = set.request_stage(n)
                && !asked(ctx, n)
                && !wanted.iter().any(|w| w.name == *n)
            {
                wanted.push(s.clone());
            }
        }
        if wanted.is_empty() {
            return;
        }
        let default = self.system_one_model();
        // Tool loops and sessions: what this request need not ask.
        let plan = signals_session::Plan::from_ctx(ctx);
        let memory = plan
            .as_ref()
            .and_then(|p| self.signal_memory.lock().unwrap().get(&p.key));
        let requested = ctx
            .values
            .get("requested_model")
            .and_then(Value::as_str)
            .unwrap_or(&req.model)
            .to_string();
        let triage =
            signals_session::triage(plan.as_ref(), memory.as_ref(), wanted, &default, &requested);
        let mut trail = Vec::new();
        if let Some(route) = &triage.keep_route {
            trail.push(format!(
                "Tool loop continues on {route}: the signal answers of its human turn are unknown, so nothing is asked and the loop keeps its route"
            ));
            ctx.values
                .insert(signals_session::KEEP_ROUTE_KEY.into(), json!(route));
        }
        let mut outcomes = triage.reused;
        let mut spend = Vec::new();
        if !triage.ask.is_empty() {
            let mut groups = signals::group(&triage.ask, req, &default);
            for g in &mut groups {
                g.cache = Some(self.answers.clone());
            }
            if let Some(p) = self.planner.get() {
                let planned = p.plan(ctx, req);
                if !planned.is_empty() {
                    for g in &mut groups {
                        g.absorb(&planned);
                    }
                }
            }
            let engine = self.engine.get().and_then(Weak::upgrade);
            let called = futures::future::join_all(
                groups.into_iter().map(|g| signals::call(engine.clone(), g)),
            )
            .await;
            for c in called {
                let model = c.group.model.as_str();
                let shared = match c.group.shared.len() + c.group.merged.len() {
                    0 => String::new(),
                    n => format!(" and {n} guardrail question(s)"),
                };
                let asked = |s: &Arc<signals::Signal>, answer, error: Option<&String>| {
                    signals_session::Outcome {
                        signal: s.clone(),
                        kept: signals::Kept {
                            answer,
                            model: model.to_string(),
                        },
                        latency_ms: c.latency_ms,
                        error: error.cloned(),
                        reuse: None,
                        answered: None,
                    }
                };
                let extra = {
                    let mut x = String::new();
                    if let Some((read, total)) = c.scan {
                        x.push_str(&format!(
                            ", long input read in {read} of {total} scan window(s)"
                        ));
                    }
                    if c.cached > 0 {
                        x.push_str(&format!(", {} answer(s) from the cache", c.cached));
                    }
                    x
                };
                match &c.response {
                    Ok(resp) => {
                        trail.push(format!(
                            "Signals call to {model}: {} signal(s){shared}{}{extra} in {} ms",
                            c.group.signals.len(),
                            match (c.group.media.len(), c.media_skipped) {
                                (0, _) => String::new(),
                                (n, 0) => format!(" with {n} media item(s)"),
                                (n, k) => format!(
                                    " with {} media item(s) ({k} remote image(s) not sent: the provider takes inline images only)",
                                    n - k
                                ),
                            },
                            c.latency_ms
                        ));
                        for s in &c.group.signals {
                            outcomes.push(asked(s, signals::read(s, resp), None));
                        }
                        for (name, fp, _) in &c.group.shared {
                            if let Some(a) = resp.answer(name) {
                                ogr_core::system_one::put_answer(
                                    &mut ctx.values,
                                    name,
                                    model,
                                    fp,
                                    a,
                                );
                            }
                        }
                        // Guardrail questions a signal asked word for word.
                        for (name, fp, qname) in &c.group.merged {
                            if let Some(a) = resp.answer(qname) {
                                let mut a = a.clone();
                                a.name = Some(name.clone());
                                ogr_core::system_one::put_answer(
                                    &mut ctx.values,
                                    name,
                                    model,
                                    fp,
                                    &a,
                                );
                            }
                        }
                    }
                    Err(e) => {
                        trail.push(format!(
                            "Signals call to {model} failed after {} ms, signals unknown (fail open): {e}",
                            c.latency_ms
                        ));
                        for s in &c.group.signals {
                            outcomes.push(asked(s, Default::default(), Some(e)));
                        }
                    }
                }
                spend.extend(c.spend);
            }
        }
        for o in &mut outcomes {
            signals_session::hold(plan.as_ref(), memory.as_ref(), o);
        }
        if let Some(p) = &plan {
            let mut mem = self.signal_memory.lock().unwrap();
            let m = mem.entry(&p.key, complexity::SESSION_TTL);
            signals_session::remember(p, m, &outcomes);
        }
        let mut map = ctx
            .values
            .get(signals::CTX_KEY)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut records = serde_json::Map::new();
        for o in &outcomes {
            signals::publish(&mut map, &o.signal, &o.kept.answer);
            trail.push(o.trail());
            records.insert(o.signal.name.clone(), o.record());
        }
        // `complexity_tier` aliases the `complexity` signal.
        if let Some(t) = map.get(signals::COMPLEXITY_ALIAS).and_then(Value::as_str)
            && !ctx.values.contains_key("complexity_tier")
        {
            ctx.values
                .insert("complexity_tier".into(), json!(t.to_ascii_uppercase()));
            ctx.values
                .insert("complexity_mechanism".into(), json!("signal"));
        }
        ctx.values
            .insert(signals::CTX_KEY.into(), Value::Object(map));
        let meta = ctx
            .values
            .entry("log_metadata".to_string())
            .or_insert_with(|| json!({}));
        if !meta.is_object() {
            *meta = json!({});
        }
        let slot = meta
            .as_object_mut()
            .unwrap()
            .entry(signals::LOG_KEY)
            .or_insert_with(|| json!({}));
        if let Some(o) = slot.as_object_mut() {
            o.extend(records);
        }
        for line in trail {
            affinity::push_log(ctx, signals::ENGINE, line);
        }
        affinity::push_engine_used(ctx, signals::ENGINE);
        if charge {
            self.charge_classifier(ctx, signals::ENGINE, &spend);
        }
    }

    /// Ask one signal about a request (`POST /api/routing/signals/…/test`):
    /// nothing is published or charged.
    pub async fn test_signal(&self, sig: &signals::Signal, req: &ChatRequest) -> Value {
        let default = self.system_one_model();
        let group = signals::group(&[Arc::new(sig.clone())], req, &default)
            .into_iter()
            .next()
            .expect("one signal makes one group");
        // Tuning a question wants a fresh answer: no cache.
        let engine = self.engine.get().and_then(Weak::upgrade);
        let c = signals::call(engine, group).await;
        let model = c.group.model.clone();
        let (answer, error) = match &c.response {
            Ok(resp) => (signals::read(sig, resp), None),
            Err(e) => (signals::Answer::default(), Some(e.clone())),
        };
        let mut v = signals::record(&answer, &model, c.latency_ms, error.as_deref());
        v["name"] = json!(sig.name);
        v["known"] = json!(answer.value.is_some());
        v
    }

    /// Evaluate the routing rules for a request without sending it
    /// (`POST /api/routing/rules/test`): the signals they read are asked
    /// (not charged); limits are neither checked nor counted, and model
    /// routers and the complexity classifier do not run.
    pub async fn test_routing(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
    ) -> Result<Value, OgrError> {
        let snap = self.snap.load_full();
        self.admit_caller(ctx, req, &snap)?;
        self.publish_facts(ctx, req, &snap);
        if self.signals_live.load(Ordering::Relaxed) {
            let names = self.needed_signals(ctx, req, &snap);
            self.ask_signals(ctx, req, &names, false).await;
        }
        let outcome = self.apply_routing_rules(ctx, req, &snap);
        let v = |k: &str| ctx.values.get(k).cloned().unwrap_or(Value::Null);
        let trace: Vec<Value> = ctx
            .values
            .get("routing_engine_logs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|l| json!({"engine": l["engine"], "message": l["message"]}))
            .collect();
        let decision = ctx
            .values
            .get("log_metadata")
            .and_then(|m| m.get(DECISION_LOG_KEY))
            .cloned()
            .unwrap_or_else(|| json!({}));
        // What the request would look like upstream after the rules' actions.
        let mut preview = json!({
            "messages": req.messages,
            "tools": req.tools,
            "params": req.extra,
            "headers": v(actions::OUTBOUND_HEADERS),
            "actions": v(actions::CTX_KEY),
        });
        match &outcome {
            Ok(Some(answer)) => {
                preview["fast_response"] =
                    json!(answer.choices.first().map(|c| c.message.text_content()));
            }
            Err(e) => {
                preview["refused"] = json!({"status": e.status(), "message": e.error.message});
            }
            Ok(None) => {}
        }
        Ok(json!({
            "model": req.model,
            "fallbacks": req.fallbacks,
            "rule_id": v("routing_rule_id"),
            "rule_name": v("routing_rule_name"),
            "matched": ctx.values.contains_key("routing_rule_id") && outcome.is_ok(),
            "signals": ctx.values.get(signals::CTX_KEY).cloned().unwrap_or_else(|| json!({})),
            "signal_details": ctx.values.get("log_metadata").and_then(|m| m.get(signals::LOG_KEY)).cloned().unwrap_or_else(|| json!({})),
            "projections": decision.get("projections").cloned().unwrap_or_else(|| json!({})),
            "decision": decision,
            "request": preview,
            "complexity_tier": v("complexity_tier"),
            "facts": ctx.values.get(ogr_core::facts::CTX_KEY).cloned().unwrap_or_else(|| json!({})),
            "trace": trace,
        }))
    }

    /// Publish a classification on the context, replacing an earlier one, and
    /// charge what it cost.
    fn publish_tier(
        &self,
        ctx: &mut Context,
        engine: &str,
        out: complexity::Outcome,
    ) -> Option<String> {
        self.charge_classifier(ctx, engine, &out.spend);
        for k in [
            "complexity_tier",
            "complexity_mechanism",
            "complexity_score",
        ] {
            ctx.values.remove(k);
        }
        for line in out.trail {
            affinity::push_log(ctx, engine, line);
        }
        let Some(c) = out.result else {
            ctx.values
                .insert("complexity_mechanism".into(), json!("skipped"));
            return None;
        };
        ctx.values.insert("complexity_tier".into(), json!(c.tier));
        ctx.values
            .insert("complexity_mechanism".into(), json!(c.mechanism));
        if let Some(s) = c.score {
            ctx.values.insert("complexity_score".into(), json!(s));
        }
        Some(c.tier)
    }

    /// The model router step, after the routing rules and before the virtual
    /// key's allowlist and load balancing: the first enabled router whose
    /// routing matches classifies the request and sends it to its tier's model.
    async fn apply_model_routers(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
        snap: &Snapshot,
    ) -> Result<(), OgrError> {
        let routers = self.routers.load_full();
        if routers.routes.is_empty() || req.model.is_empty() {
            return Ok(());
        }
        let input = self.eval_input(ctx, req, snap);
        let capacity = self.capacity(ctx.virtual_key_id.as_deref(), &input.provider, &input.model);
        let mut log = Vec::new();
        let taken = routers
            .routes
            .first_match(&input, capacity, &mut log)
            .and_then(|r| routers.get(&r.id));
        for l in log {
            affinity::push_log(ctx, modelrouter::ENGINE, format!("Model router {l}"));
        }
        let Some(router) = taken else {
            return Ok(());
        };
        self.check_before_classifying(ctx.virtual_key_id.as_deref())?;
        ctx.values
            .insert("model_router_id".into(), json!(router.id));
        ctx.values
            .insert("model_router_name".into(), json!(router.name));
        affinity::push_engine_used(ctx, modelrouter::ENGINE);
        let keeping = format!("keeping provider={}, model={}", input.provider, input.model);
        let picked = match &router.selector {
            modelrouter::Selector::MultiFactor {
                config,
                expected_output_tokens,
            } => Some(self.select_multi_factor(
                ctx,
                req,
                router,
                config,
                *expected_output_tokens,
                &input.provider,
            )?),
            modelrouter::Selector::Escalate { config, block } => {
                Some(self.plan_escalation(ctx, req, router, config, block, &input.provider, snap))
            }
            _ => None,
        };
        let tier = match (picked, &router.signal) {
            (Some(Some(key)), _) => key,
            (Some(None), _) => {
                affinity::push_log(
                    ctx,
                    modelrouter::ENGINE,
                    format!("Model router '{}' has no candidate; {keeping}", router.name),
                );
                return Ok(());
            }
            (None, Some(name)) => {
                self.ask_signals(ctx, req, std::slice::from_ref(name), true)
                    .await;
                if router.selector == modelrouter::Selector::Targets {
                    self.publish_choice_scores(ctx, router, name, &input.provider);
                }
                let key = ctx
                    .values
                    .get(signals::CTX_KEY)
                    .and_then(|m| m.get(name))
                    .and_then(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        Value::Bool(b) => Some(b.to_string()),
                        _ => None,
                    });
                match key {
                    Some(k) => k,
                    None => {
                        affinity::push_log(
                            ctx,
                            modelrouter::ENGINE,
                            format!(
                                "Model router '{}': signal {name} is unknown; {keeping}",
                                router.name
                            ),
                        );
                        return Ok(());
                    }
                }
            }
            (None, None) => {
                let out = router.classifier.classify(ctx, req).await;
                match self.publish_tier(ctx, modelrouter::ENGINE, out) {
                    Some(t) => t,
                    None => {
                        affinity::push_log(
                            ctx,
                            modelrouter::ENGINE,
                            format!("Model router '{}' produced no tier; {keeping}", router.name),
                        );
                        return Ok(());
                    }
                }
            }
        };
        let tier = self.learn_router(ctx, router, tier, &input.provider);
        if matches!(router.selector, modelrouter::Selector::MultiFactor { .. })
            && let Some(c) = router.candidate(&tier)
        {
            answers::track_inflight(ctx, c);
        }
        let Some((target, fallbacks)) = router.target(&tier) else {
            affinity::push_log(
                ctx,
                modelrouter::ENGINE,
                format!(
                    "Model router '{}' has no model for tier={tier}; {keeping}",
                    router.name
                ),
            );
            return Ok(());
        };
        let provider = target.provider.clone().unwrap_or(input.provider.clone());
        let model = target.model.clone().unwrap_or(input.model.clone());
        let before = std::mem::take(&mut req.model);
        req.model = if provider.is_empty() {
            model.clone()
        } else {
            format!("{provider}/{model}")
        };
        let mut pins = match ctx.values.remove("pinned_keys") {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        // A key a rule pinned belongs to the rule's provider: it follows the
        // request to another model there, and is dropped elsewhere.
        if req.model != before {
            let in_chain = req.fallbacks.iter().flatten().any(|f| *f == before);
            let pin = match in_chain {
                true => pins.get(&before).cloned(),
                false => pins.remove(&before),
            };
            if let Some(k) = pin.filter(|_| provider == input.provider) {
                pins.insert(req.model.clone(), k);
            }
        }
        if !fallbacks.is_empty() {
            // The replaced chain's pins go with it.
            pins.retain(|route, _| *route == req.model);
            let mut chain = Vec::new();
            for f in fallbacks {
                let m = match f.model.as_str() {
                    "" => &input.model,
                    m => m,
                };
                let route = format!("{}/{m}", f.provider);
                if let Some(k) = &f.key_id {
                    pins.insert(route.clone(), json!(k));
                }
                chain.push(route);
            }
            req.fallbacks = Some(chain);
        }
        if let Some(k) = &target.key_id {
            pins.insert(req.model.clone(), json!(k));
        }
        if !pins.is_empty() {
            ctx.values.insert("pinned_keys".into(), Value::Object(pins));
        }
        affinity::push_log(
            ctx,
            modelrouter::ENGINE,
            format!(
                "Model router '{}' tier={tier} → provider={provider}, model={model}",
                router.name
            ),
        );
        Ok(())
    }

    /// The virtual key presented on the request (`None` when there is none and
    /// none is required). Unknown keys and a missing required key are refused.
    fn resolve_vk(&self, ctx: &Context) -> Result<Option<VirtualKey>, OgrError> {
        match ctx.virtual_key.as_deref() {
            Some(v) => Ok(Some(self.find_virtual_key(v).ok_or_else(|| {
                refuse(401, decision::ACCESS_NOT_FOUND, "virtual key not found")
            })?)),
            None => {
                if self
                    .store
                    .client_config()
                    .get("enforce_governance_header")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    return Err(refuse(
                        401,
                        decision::ACCESS_NOT_FOUND,
                        "virtual key is required: set the x-ogr-vk header or Authorization: Bearer sk-ogr-…",
                    ));
                }
                Ok(None)
            }
        }
    }

    /// Admit an MCP request (`/mcp`, `/v1/mcp/tool/execute`): resolve the
    /// virtual key, refuse inactive or expired keys, and stamp the key's MCP
    /// grant on the context for the MCP manager to enforce (Bifrost
    /// `AdmitMCPGatewayRequest`). A request without a key (allowed unless
    /// `enforce_governance_header`) is not restricted by governance.
    pub fn authorize_mcp(&self, ctx: &mut Context) -> Result<(), OgrError> {
        let vk = self.resolve_vk(ctx)?;
        let snap = self.snap.load();
        if let Some(vk) = &vk {
            check_vk_usable(vk)?;
            stamp_identity(ctx, &snap, vk);
        }
        // A project the request names composes with the key's MCP grant.
        projects::admit(ctx, &snap, vk.as_ref())
    }

    /// Resolve virtual key, enforce access, select provider, check limits.
    /// Model routers, which classify, run only in the chat pre-hook.
    pub fn evaluate(&self, ctx: &mut Context, req: &mut ChatRequest) -> Result<(), OgrError> {
        let snap = self.snap.load_full();
        let vk = self.admit_caller(ctx, req, &snap)?;
        self.publish_facts(ctx, req, &snap);
        // A decision request is not answered by a rule's fast_response.
        self.apply_routing_rules(ctx, req, &snap)?;
        self.authorize(ctx, req, &snap, vk)
    }

    /// Resolve the virtual key and note what the caller asked for.
    fn admit_caller(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
        snap: &Snapshot,
    ) -> Result<Option<VirtualKey>, OgrError> {
        let vk = self.resolve_vk(ctx)?;
        if let Some(vk) = &vk {
            check_vk_usable(vk)?;
            stamp_identity(ctx, snap, vk);
        }
        // The project the request names, resolved once for everything downstream.
        projects::admit(ctx, snap, vk.as_ref())?;
        // What the caller asked for, before routing rewrites it.
        if !ctx.values.contains_key("requested_model") {
            ctx.values
                .insert("requested_model".into(), json!(req.model));
            if let (Some(p), _) = split_model(&req.model)
                && snap.provider_keys.contains_key(p)
            {
                ctx.values.insert("requested_provider".into(), json!(p));
            }
        }
        Ok(vk)
    }

    /// Enforce access to the routed model, select the provider, check limits.
    fn authorize(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
        snap: &Snapshot,
        vk: Option<VirtualKey>,
    ) -> Result<(), OgrError> {
        let (prefix, bare) = {
            let (p, m) = split_model(&req.model);
            match p {
                Some(p) if snap.provider_keys.contains_key(p) => {
                    (Some(p.to_string()), m.to_string())
                }
                _ => (None, req.model.clone()),
            }
        };
        let mut target = prefix.clone();
        let owned = vk
            .as_ref()
            .map(|vk| snap.principal_of_vk(vk))
            .unwrap_or_default();
        let principal = snap.resolve(&owned);
        let project = projects::of_ctx(snap, ctx);
        if let Some(r) = project {
            // A project composes its own access with the caller's.
            let own: &[ogr_framework::configstore::VkProviderConfig] = match &vk {
                Some(vk) if !principal.governed => &vk.provider_configs,
                _ => &[],
            };
            let from_profiles = principal.profile_provider_configs();
            let caller = projects::CallerAccess {
                unrestricted: vk.is_none(),
                pcs: own.iter().chain(from_profiles.iter()).collect(),
                own,
                profile_providers: from_profiles.iter().map(|pc| pc.provider.clone()).collect(),
                allow_all: vk
                    .as_ref()
                    .is_some_and(|vk| !principal.governed && vk.allow_all_providers)
                    || principal.any_allow_all_providers(),
                profile_all: principal.any_allow_all_providers(),
                vk_allow_all: vk.as_ref().is_some_and(|vk| vk.allow_all_providers),
            };
            target = projects::authorize_access(ctx, req, snap, r, &caller, prefix.clone(), &bare)?;
        } else if let Some(vk) = &vk {
            // Access adds up: the key's own policy (unless its owner's profiles
            // lock it) and every profile the request answers to. The key's own
            // configs come first so their weights lead provider selection.
            let own: &[ogr_framework::configstore::VkProviderConfig] = if principal.governed {
                &[]
            } else {
                &vk.provider_configs
            };
            let from_profiles = principal.profile_provider_configs();
            let pcs: Vec<&ogr_framework::configstore::VkProviderConfig> =
                own.iter().chain(from_profiles.iter()).collect();
            let allow_all = (!principal.governed && vk.allow_all_providers)
                || principal.any_allow_all_providers();
            let who = if principal.governed {
                "this virtual key's access profiles"
            } else {
                "this virtual key"
            };
            match &prefix {
                Some(p) => {
                    let matching: Vec<_> = pcs.iter().filter(|pc| &pc.provider == p).collect();
                    let profile_all = principal.any_allow_all_providers();
                    if !matching.is_empty()
                        && !matching.iter().any(|pc| snap.allows_model(pc, &bare))
                        && !profile_all
                    {
                        return Err(refuse(
                            403,
                            decision::MODEL_BLOCKED,
                            format!("model {bare} is not allowed for provider {p} on {who}"),
                        ));
                    }
                    if matching.is_empty() && !allow_all {
                        return Err(refuse(
                            403,
                            decision::PROVIDER_BLOCKED,
                            format!("provider {p} is not allowed for {who}"),
                        ));
                    }
                }
                None => {
                    let mut candidates: Vec<&&ogr_framework::configstore::VkProviderConfig> =
                        Vec::new();
                    for pc in pcs.iter().filter(|pc| snap.allows_model(pc, &bare)) {
                        if !candidates.iter().any(|c| c.provider == pc.provider) {
                            candidates.push(pc);
                        }
                    }
                    if candidates.is_empty() {
                        if !allow_all {
                            return Err(refuse(
                                403,
                                decision::MODEL_BLOCKED,
                                format!("model {bare} is not allowed for {who}"),
                            ));
                        }
                    } else {
                        let weights: Vec<f64> = candidates
                            .iter()
                            .map(|pc| pc.weight.unwrap_or(1.0).max(0.0))
                            .collect();
                        let idx = weighted_pick(&weights);
                        let chosen = candidates[idx].provider.clone();
                        req.model = format!("{chosen}/{bare}");
                        if req.fallbacks.is_none() && candidates.len() > 1 {
                            req.fallbacks = Some(
                                candidates
                                    .iter()
                                    .enumerate()
                                    .filter(|(i, _)| *i != idx)
                                    .map(|(_, pc)| format!("{}/{bare}", pc.provider))
                                    .collect(),
                            );
                        }
                        target = Some(chosen);
                    }
                }
            }
            if !allow_all {
                let mut allowed: Vec<String> = Vec::new();
                for pc in pcs.iter().filter(|pc| snap.allows_model(pc, &bare)) {
                    if !allowed.contains(&pc.provider) {
                        allowed.push(pc.provider.clone());
                    }
                }
                ctx.allowed_providers = Some(allowed);
            }
            // Key restrictions: only when the key's own configs narrow keys and
            // no profile opens the provider's keys.
            if own.iter().any(|pc| !pc.allows_all_keys()) {
                let mut ids: Vec<String> = Vec::new();
                for (prov, keys) in &snap.provider_keys {
                    let opened = from_profiles.iter().any(|pc| &pc.provider == prov)
                        || principal.any_allow_all_providers();
                    match own.iter().find(|pc| &pc.provider == prov) {
                        _ if opened => ids.extend(keys.iter().cloned()),
                        Some(pc) if pc.allows_all_keys() => ids.extend(keys.iter().cloned()),
                        Some(pc) => ids.extend(pc.key_ids.iter().cloned()),
                        None if vk.allow_all_providers => ids.extend(keys.iter().cloned()),
                        None => {}
                    }
                }
                // Intersect with a key the caller pinned (x-ogr-api-key-id): a
                // virtual key may narrow, never widen, the selection.
                ctx.allowed_key_ids = Some(match ctx.allowed_key_ids.take() {
                    Some(pinned) => pinned.into_iter().filter(|k| ids.contains(k)).collect(),
                    None => ids,
                });
            }
        }
        // Which key runs is not known yet: limits on every model an eligible
        // key's alias maps the name to are checked.
        let aliases = match &target {
            Some(p) => {
                let pc = vk
                    .as_ref()
                    .filter(|_| !principal.governed)
                    .and_then(|vk| vk.provider_configs.iter().find(|pc| &pc.provider == p));
                snap.alias_targets(p, &bare, pc)
            }
            None => Vec::new(),
        };
        let mut models = vec![bare.as_str()];
        for a in aliases.iter().flatten() {
            models.push(&a.model_id);
            models.extend(a.model_name.as_deref());
        }
        let mut chain = self.chain_for(snap, vk.as_ref(), &owned, target.as_deref(), &models);
        if let Some(r) = project {
            chain = projects::scoped_chain(chain, r, target.as_deref(), &models);
        }
        ctx.values.insert(
            CTX_CHAIN.into(),
            json!({ "budgets": chain.budgets, "rate_limits": chain.rate_limits }),
        );
        let estimate = if chain.budgets.is_empty() {
            0.0
        } else {
            self.estimate_cost(ctx, req, target.as_deref(), &bare)
        };
        if let Some(hold) = self.check_and_reserve(&chain, estimate)? {
            ctx.values.insert(
                RESERVED_KEY.into(),
                json!(reservation::round(hold.amount())),
            );
            ctx.guards.push(Arc::new(hold));
        }
        Ok(())
    }
}

/// `Context::values` key carrying the virtual key's MCP grant for the MCP
/// manager (same string as `ogr_mcp::manager::CTX_VK_MCP_ACCESS`):
/// `{"virtual_key_id": "...", "mcp_configs": [{"mcp_client_name"|"mcp_client_id", "tools_to_execute"}]}`.
/// Its presence means the request is governed by that key: MCP clients the key
/// does not configure are hidden unless marked `allow_by_default`, and Virtual
/// MCPs attached to the key add their tools.
pub const CTX_VK_MCP_ACCESS: &str = "mcp-vk-access";

/// `Context::values` key carrying the chain of counters authorize checked.
pub const CTX_CHAIN: &str = "governance_chain";

/// `log_metadata` key of the decision trace (rules looked at and their
/// verdicts, projections, actions).
pub const DECISION_LOG_KEY: &str = "ogr_decision";
/// `Context::values` key of the routing outcome metrics read:
/// `{"rule": name, "outcome": matched | unknown_match | fast_response | rejected | no_match}`.
pub const DECISION_CTX_KEY: &str = "routing_decision";

/// Record a rule evaluation's trace in the request log and its outcome for metrics.
fn record_decision(ctx: &mut Context, e: &routing::Evaluation<'_>) {
    if e.steps.is_empty() && e.decision.is_none() && e.rejected.is_none() {
        return;
    }
    let (rule, outcome) = if let Some(r) = &e.rejected {
        (r.rule_name.clone(), "rejected")
    } else if let Some(d) = &e.decision {
        let unknown = e
            .steps
            .iter()
            .rev()
            .find(|s| s.rule.id == d.rule_id)
            .is_some_and(|s| s.on_unknown.is_some());
        let outcome = if e.actions.iter().any(|a| a.is_terminal()) {
            "fast_response"
        } else if unknown {
            "unknown_match"
        } else {
            "matched"
        };
        (d.rule_name.clone(), outcome)
    } else {
        (String::new(), "no_match")
    };
    ctx.values.insert(
        DECISION_CTX_KEY.into(),
        json!({"rule": rule, "outcome": outcome}),
    );
    let meta = ctx
        .values
        .entry("log_metadata".to_string())
        .or_insert_with(|| json!({}));
    if !meta.is_object() {
        *meta = json!({});
    }
    meta.as_object_mut()
        .expect("an object")
        .insert(DECISION_LOG_KEY.into(), e.trace());
}

fn stored_chain(ctx: &Context) -> Option<Chain> {
    let v = ctx.values.get(CTX_CHAIN)?;
    let pairs = |k: &str| -> Option<Vec<(String, String)>> {
        serde_json::from_value(v.get(k)?.clone()).ok()
    };
    Some(Chain {
        budgets: pairs("budgets")?,
        rate_limits: pairs("rate_limits")?,
    })
}

/// A chain level for messages: `team_access_profile 'Pool'` → `team access profile 'Pool'`
/// (the quoted name is kept as written).
fn level_label(level: &str) -> String {
    match level.split_once(' ') {
        Some((kind, name)) => format!("{} {name}", kind.replace('_', " ")),
        None => level.replace('_', " "),
    }
}

/// `Context::values` key of the spend a request reserved on its budgets.
pub const RESERVED_KEY: &str = "reserved_spend";

/// Give back the spend a request reserved (its actual cost was just charged).
fn release_reservation(ctx: &Context) {
    for g in &ctx.guards {
        if let Ok(h) = g.clone().downcast::<reservation::Hold>() {
            h.release();
        }
    }
}

/// Refuse when a budget or rate limit in the chain is spent.
fn check_limits(u: &mut UsageState, chain: &Chain) -> Result<(), OgrError> {
    check_limits_with(u, chain, None, 0.0)
}

/// [`check_limits`] counting the spend requests in flight reserved (`held`) and this
/// request's `estimate`: a budget admits it only when what is left covers the estimate.
fn check_limits_with(
    u: &mut UsageState,
    chain: &Chain,
    held: Option<&reservation::Ledger>,
    estimate: f64,
) -> Result<(), OgrError> {
    let now = Utc::now();
    for (level, id) in &chain.budgets {
        if let Some(b) = u.budgets.get_mut(id) {
            if b.maybe_reset(now) {
                u.dirty_budgets.insert(id.clone());
            }
            let b = &u.budgets[id];
            if b.exhausted() {
                return Err(refuse(
                    402,
                    decision::BUDGET_EXCEEDED,
                    format!(
                        "{} budget exceeded: {:.4} of {:.4} used (resets every {})",
                        level_label(level),
                        b.current_usage,
                        b.effective_limit(),
                        b.reset_duration
                    ),
                ));
            }
            let room = reservation::Room {
                limit: b.effective_limit(),
                spent: b.current_usage,
                held: held.map_or(0.0, |h| h.held(id)),
            };
            if let Some(in_flight) = reservation::refuses(room, estimate) {
                let retry = if in_flight {
                    ": retry once they finish"
                } else {
                    ""
                };
                return Err(refuse(
                    402,
                    decision::BUDGET_EXCEEDED,
                    format!(
                        "{} budget exceeded: {:.4} of {:.4} used and {:.4} reserved by requests in flight; this request is estimated at {:.4} (resets every {}){retry}",
                        level_label(level),
                        b.current_usage,
                        b.effective_limit(),
                        room.held,
                        estimate,
                        b.reset_duration
                    ),
                ));
            }
        }
    }
    for (level, id) in &chain.rate_limits {
        if let Some(r) = u.rate_limits.get_mut(id) {
            if r.maybe_reset(now) {
                u.dirty_rate_limits.insert(id.clone());
            }
            let r = &u.rate_limits[id];
            let lvl = level_label(level);
            if r.requests_exhausted() {
                return Err(refuse(
                    429,
                    decision::REQUEST_LIMITED,
                    format!(
                        "{lvl} request rate limit exceeded: {} of {} requests per {}",
                        r.request_current_usage,
                        r.request_max_limit.unwrap_or(0),
                        r.request_reset_duration.as_deref().unwrap_or("")
                    ),
                ));
            }
            if r.tokens_exhausted() {
                return Err(refuse(
                    429,
                    decision::TOKEN_LIMITED,
                    format!(
                        "{lvl} token rate limit exceeded: {} of {} tokens per {}",
                        r.token_current_usage,
                        r.token_max_limit.unwrap_or(0),
                        r.token_reset_duration.as_deref().unwrap_or("")
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The cost the provider billed (OpenRouter decisions), if it says.
fn billed_cost(usage: &Usage) -> Option<f64> {
    usage
        .extra
        .get("cost")
        .and_then(|c| c.get("total_cost").or(Some(c)))
        .and_then(Value::as_f64)
        .filter(|c| *c > 0.0)
}

fn check_vk_usable(vk: &VirtualKey) -> Result<(), OgrError> {
    if !vk.is_active {
        return Err(refuse(
            403,
            decision::ACCESS_BLOCKED,
            "virtual key is inactive",
        ));
    }
    if vk.is_expired(Utc::now()) {
        return Err(refuse(
            403,
            decision::ACCESS_BLOCKED,
            "virtual key has expired",
        ));
    }
    Ok(())
}

/// Record who is asking (key, team, customer) and the key's MCP grant.
fn stamp_identity(ctx: &mut Context, snap: &Snapshot, vk: &VirtualKey) {
    ctx.virtual_key_id = Some(vk.id.clone());
    ctx.team = vk.team_id.clone();
    ctx.customer = vk
        .team_id
        .as_ref()
        .and_then(|t| snap.teams.get(t))
        .and_then(|t| t.customer_id.clone())
        .or_else(|| vk.customer_id.clone());
    ctx.values.insert("virtual_key_name".into(), json!(vk.name));
    if let Some(t) = vk.team_id.as_ref().and_then(|t| snap.teams.get(t)) {
        ctx.values.insert("team_name".into(), json!(t.name));
    }
    if let Some(c) = ctx.customer.as_ref().and_then(|c| snap.customers.get(c)) {
        ctx.values.insert("customer_name".into(), json!(c.name));
    }
    let owned = snap.principal_of_vk(vk);
    let p = snap.resolve(&owned);
    access::stamp_user(ctx, &p);
    // A key locked to its owner's profiles takes its MCP grant from them;
    // otherwise group profiles add to the key's own grant.
    let mut mcp: Vec<Value> = if p.governed {
        Vec::new()
    } else {
        vk.mcp_configs.clone()
    };
    mcp.extend(p.profile_mcp_configs());
    ctx.values.insert(
        CTX_VK_MCP_ACCESS.into(),
        json!({"virtual_key_id": vk.id, "mcp_configs": mcp}),
    );
}

fn weighted_pick(weights: &[f64]) -> usize {
    let total: f64 = weights.iter().sum();
    if total <= 0.0 {
        return 0;
    }
    let mut r = rand::rng().random::<f64>() * total;
    for (i, w) in weights.iter().enumerate() {
        r -= w;
        if r <= 0.0 {
            return i;
        }
    }
    weights.len() - 1
}

fn build_snapshot(
    data: &GovernanceData,
    org: &OrgData,
    provider_keys: HashMap<String, Vec<String>>,
) -> Snapshot {
    let mut s = Snapshot {
        provider_keys,
        model_configs: data.model_configs.clone(),
        pricing: data.pricing_overrides.clone(),
        copies: access::index_copies(&org.profile_copies),
        ..Default::default()
    };
    for u in org.users.iter().filter(|u| u.active) {
        s.users.insert(u.id.clone(), u.clone());
    }
    for b in &org.business_units {
        s.business_units.insert(b.id.clone(), b.clone());
    }
    for vk in &data.virtual_keys {
        s.vks_by_value.insert(vk.value.clone(), vk.clone());
        if let Some(prev) = &vk.previous_value {
            s.vks_by_value.insert(prev.clone(), vk.clone());
        }
        s.vks_by_id.insert(vk.id.clone(), vk.clone());
    }
    for t in &data.teams {
        s.teams.insert(t.id.clone(), t.clone());
    }
    for c in &data.customers {
        s.customers.insert(c.id.clone(), c.clone());
    }
    for b in &data.budgets {
        if b.profile_copy_id.is_some() {
            // Indexed by the copy (`ProfileCopy::budget_ids`).
            continue;
        }
        if let Some(id) = &b.business_unit_id {
            s.bu_budgets
                .entry(id.clone())
                .or_default()
                .push(b.id.clone());
        } else if let Some(id) = &b.virtual_key_id {
            s.vk_budgets
                .entry(id.clone())
                .or_default()
                .push(b.id.clone());
        } else if let Some(id) = &b.team_id {
            s.team_budgets
                .entry(id.clone())
                .or_default()
                .push(b.id.clone());
        } else if let Some(id) = &b.customer_id {
            s.customer_budgets
                .entry(id.clone())
                .or_default()
                .push(b.id.clone());
        } else if let Some(id) = b.provider_config_id {
            s.pc_budgets.entry(id).or_default().push(b.id.clone());
        } else if let Some(id) = &b.model_config_id {
            s.mc_budgets
                .entry(id.clone())
                .or_default()
                .push(b.id.clone());
        }
    }
    s
}

#[async_trait]
impl Plugin for Governance {
    fn name(&self) -> &str {
        PLUGIN_NAME
    }

    fn stream_use(&self, _ctx: &Context, _req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        // Usage and model, for budgets and cost.
        ogr_core::StreamUse::Summary
    }

    async fn pre_hook(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
    ) -> anyhow::Result<PreHookOutcome> {
        let snap = self.snap.load_full();
        let admitted = async {
            let vk = self.admit_caller(ctx, req, &snap)?;
            self.publish_facts(ctx, req, &snap);
            self.signals_for_rules(ctx, req, &snap).await?;
            self.learn_from_feedback(ctx);
            self.classify_for_rules(ctx, req, &snap).await?;
            if let Some(answer) = self.apply_routing_rules(ctx, req, &snap)? {
                // A rule's fast_response: no model is called.
                return Ok(Some(answer));
            }
            self.apply_model_routers(ctx, req, &snap).await?;
            self.settle_signal_route(ctx, req);
            self.admit_context(ctx, req)?;
            self.authorize(ctx, req, &snap, vk).map(|()| None)
        }
        .await;
        Ok(match admitted {
            Ok(None) => PreHookOutcome::Continue,
            Ok(Some(answer)) => PreHookOutcome::ShortCircuit(answer),
            Err(e) => PreHookOutcome::Deny(e),
        })
    }

    async fn post_hook(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        // Governance refusals never reached a provider: nothing to charge.
        self.record(ctx, result);
        self.remember_signal_route(ctx, result.is_ok());
        self.remember_learning_turn(ctx, req, result.is_ok());
        Ok(())
    }

    /// Decisions go through the same access checks, routing rules, rate
    /// limits and budgets as chat (on a chat-shaped stand-in); a routing rule
    /// may rewrite the model and fallbacks. Complexity classification does not
    /// apply to decisions.
    async fn pre_decision_hook(
        &self,
        ctx: &mut Context,
        req: &mut ogr_schemas::DecisionRequest,
    ) -> anyhow::Result<ogr_core::DecisionPreOutcome> {
        let mut proxy = req.chat_proxy();
        Ok(match self.evaluate(ctx, &mut proxy) {
            Ok(()) => {
                req.model = proxy.model;
                req.fallbacks = proxy.fallbacks;
                ogr_core::DecisionPreOutcome::Continue
            }
            Err(e) => ogr_core::DecisionPreOutcome::Deny(e),
        })
    }

    async fn post_decision_hook(
        &self,
        ctx: &mut Context,
        _req: &ogr_schemas::DecisionRequest,
        result: &mut Result<ogr_schemas::DecisionResponse, OgrError>,
    ) -> anyhow::Result<()> {
        let proxy = result
            .as_ref()
            .map(ogr_schemas::DecisionResponse::chat_proxy)
            .map_err(Clone::clone);
        self.record(ctx, &proxy);
        Ok(())
    }

    async fn on_stream_end(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<StreamDecision> {
        self.record(ctx, result);
        self.remember_signal_route(ctx, result.is_ok());
        self.remember_learning_turn(ctx, req, result.is_ok());
        Ok(StreamDecision::Pass)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_access;
#[cfg(test)]
mod tests_learning;
#[cfg(test)]
mod tests_projects;
#[cfg(test)]
mod tests_routing_state;
#[cfg(test)]
mod tests_signals;
