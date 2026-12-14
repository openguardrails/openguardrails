//! The guardrail engine: turns policies into rules and profiles
//! ([`crate::policy`]), matches rules (target, phase, sampling, CEL), runs
//! their profiles in order, resolves `ask`, aggregates decisions and applies
//! redaction. Surface-specific handling (plugin, MCP, agent hooks) builds on
//! [`GuardrailEngine::evaluate`] and [`GuardrailEngine::resolve_ask`].

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cel::{CelProgram, CelVars};
use crate::config::{GuardrailsConfig, Phase, ProfileConfig, RuleConfig, Target};
use crate::content::{Segment, TextView, first_selected_turn};
use crate::decision::{Decision, JudgeCall, ProfileResult, ProviderError, RuleResult, Verdict};
use crate::providers::{self, EvalInput, GuardrailProvider, Judge, ProviderDeps, ToolCallRef};
use crate::redact::{self, Finding, RedactionMode, RedactionReport};

struct CompiledRule {
    cfg: RuleConfig,
    cel: Result<CelProgram, String>,
}

struct CompiledProfile {
    cfg: ProfileConfig,
    provider: Arc<dyn GuardrailProvider>,
}

#[derive(Default)]
struct Compiled {
    config: GuardrailsConfig,
    rules: Vec<CompiledRule>,
    profiles: HashMap<i64, CompiledProfile>,
    /// Signals the enabled LLM rules' conditions read.
    signals: Vec<String>,
    /// Content facts (`ogr_core::facts`) the enabled LLM rules' conditions read.
    facts: Vec<&'static str>,
    /// Whether an enabled LLM output rule uses a profile with answer-side
    /// detectors (hallucination, refusal).
    answer_detectors: bool,
}

/// One evaluation request.
/// Which rules an evaluation runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleFilter {
    All,
    /// Skip output rules in monitor mode.
    EnforceOnly,
    /// Only output rules in monitor mode.
    MonitorOnly,
}

pub struct Evaluation<'a> {
    /// Primary target (decides soft vs hard block semantics).
    pub target: Target,
    pub phase: Phase,
    /// Rule targets and CEL variables for this enforcement point.
    pub matchers: Vec<(Target, CelVars)>,
    /// Content; redaction rewrites it in place.
    pub segments: &'a mut Vec<Segment>,
    pub tool_calls: Vec<ToolCallRef>,
    pub cwd: Option<String>,
    /// Stable per-request key for sampling.
    pub request_key: String,
    /// Test mode: evaluate exactly this rule, ignoring enabled / CEL / sampling.
    pub only_rule: Option<i64>,
    /// System-1 answers the request's signals call obtained
    /// (`ogr_schemas::system_one::ANSWERS_KEY`); `system-one` profiles use them.
    pub shared_answers: Option<serde_json::Map<String, Value>>,
    /// The request and the answer, for answer-side detectors (LLM output).
    pub answer: Option<ogr_schemas::system_one::AnswerContext>,
    /// Where the evaluation came from: findings record it. `None` records
    /// no finding (tests of a rule, background re-checks).
    pub origin: Option<crate::findings::Origin>,
}

/// Result of an evaluation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvalOutcome {
    pub target: Target,
    pub phase: Phase,
    /// Final decision. Never `ask`: the guardrail gives the final answer.
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub results: Vec<RuleResult>,
    pub redaction: RedactionReport,
    pub judge_calls: Vec<JudgeCall>,
}

pub struct GuardrailEngine {
    state: ArcSwap<Compiled>,
    deps: RwLock<ProviderDeps>,
    sink: RwLock<Option<crate::findings::SharedSink>>,
    reviews: crate::review::Reviews,
}

impl Default for GuardrailEngine {
    fn default() -> Self {
        Self {
            state: ArcSwap::from_pointee(Compiled::default()),
            deps: RwLock::new(ProviderDeps::default()),
            sink: RwLock::new(None),
            reviews: Default::default(),
        }
    }
}

/// Deterministic sampling: the same request always gets the same answer.
pub fn sampled(key: &str, rule: &RuleConfig) -> bool {
    match rule.sampling_rate {
        None => true,
        Some(r) if r >= 100 => true,
        Some(0) => false,
        Some(r) => {
            let mut h: u64 = 0xcbf29ce484222325;
            for b in key.bytes().chain(rule.id.to_le_bytes()) {
                h ^= b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
            (h % 100) < r as u64
        }
    }
}

impl GuardrailEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn risk_db(&self) -> Arc<crate::risk::RiskDb> {
        self.deps.read().unwrap().risks.clone()
    }

    pub fn set_profiler(&self, p: Arc<dyn crate::permissions::Profiler>) {
        self.deps.write().unwrap().profiler = Some(p);
        self.load(self.config());
    }

    pub fn set_approver(&self, backend: Arc<dyn crate::review::Approver>) {
        *self.reviews.backend.write().unwrap() = Some(backend);
    }

    /// Where findings go (see [`crate::findings`]).
    pub fn set_finding_sink(&self, sink: crate::findings::SharedSink) {
        *self.sink.write().unwrap() = Some(sink);
    }

    /// Install the judge used by `prompt-guardrail` profiles and rebuild them.
    pub fn set_judge(&self, judge: Arc<dyn Judge>) {
        self.deps.write().unwrap().judge = Some(judge);
        let cfg = self.config();
        self.load(cfg);
    }

    /// Where `system-one` profiles without a model read the gateway's
    /// System-1 model; rebuilds them.
    pub fn set_system_one_model(&self, source: providers::ModelSource) {
        self.deps.write().unwrap().system_one_model = Some(source);
        let cfg = self.config();
        self.load(cfg);
    }

    /// The System-1 requests the enforced LLM input rules that match would
    /// make (one per `system-one` profile), so the signals stage can ask their
    /// questions on its own call. Per-turn rules are left out.
    pub fn plan_input(
        &self,
        vars: &CelVars,
        segments: &[Segment],
        request_key: &str,
    ) -> Vec<ogr_schemas::system_one::PlannedCall> {
        let st = self.state.load();
        let matchers = [(Target::Llm, vars.clone())];
        let mut out: Vec<ogr_schemas::system_one::PlannedCall> = Vec::new();
        for rule in st.rules.iter().filter(|r| {
            r.cfg.target == Target::Llm
                && r.cfg.evaluation_mode != crate::config::EvaluationMode::PerTurn
                && Self::rule_matches(r, &matchers, Phase::Input, request_key)
        }) {
            let first_turn = first_selected_turn(&rule.cfg, segments);
            let input = EvalInput {
                target: Target::Llm,
                phase: Phase::Input,
                view: TextView::select(segments, |s| s.turn >= first_turn),
                tool_calls: &[],
                cwd: None,
                escalation: false,
                escalation_reason: None,
                shared: None,
                answer: None,
            };
            for id in &rule.cfg.provider_config_ids {
                let Some(p) = st.profiles.get(id).filter(|p| p.cfg.enabled) else {
                    continue;
                };
                if let Some(call) = p.provider.plan(&input)
                    && !out.contains(&call)
                {
                    out.push(call);
                }
            }
        }
        out
    }

    /// Whether an enabled LLM output rule asks answer-side questions.
    pub fn has_answer_detectors(&self) -> bool {
        self.state.load().answer_detectors
    }

    /// The System-1 requests the enforced LLM output rules that match would
    /// make about an answer (the answer-side detectors), so the answer side
    /// (`ogr-looper`) can ask them on its own call.
    pub fn plan_output(
        &self,
        vars: &CelVars,
        answer: &ogr_schemas::system_one::AnswerContext,
        request_key: &str,
    ) -> Vec<ogr_schemas::system_one::PlannedCall> {
        let st = self.state.load();
        let matchers = [(Target::Llm, vars.clone())];
        let mut out: Vec<ogr_schemas::system_one::PlannedCall> = Vec::new();
        let segments: Vec<Segment> = Vec::new();
        let input = EvalInput {
            target: Target::Llm,
            phase: Phase::Output,
            view: TextView::all(&segments),
            tool_calls: &[],
            cwd: None,
            escalation: false,
            escalation_reason: None,
            shared: None,
            answer: Some(answer),
        };
        for rule in st.rules.iter().filter(|r| {
            r.cfg.target == Target::Llm
                && !r.cfg.monitors_output()
                && Self::rule_matches(r, &matchers, Phase::Output, request_key)
        }) {
            for id in &rule.cfg.provider_config_ids {
                let Some(p) = st.profiles.get(id).filter(|p| p.cfg.enabled) else {
                    continue;
                };
                if let Some(call) = p.provider.plan(&input)
                    && !out.contains(&call)
                {
                    out.push(call);
                }
            }
        }
        out
    }

    /// Install the decision runner used by `system-one` profiles and rebuild them.
    pub fn set_decider(&self, decider: Arc<dyn providers::Decider>) {
        self.deps.write().unwrap().decider = Some(decider);
        let cfg = self.config();
        self.load(cfg);
    }

    pub fn config(&self) -> GuardrailsConfig {
        self.state.load().config.clone()
    }

    /// Validate a profile config by building its provider.
    pub fn validate_profile(&self, p: &ProfileConfig) -> Result<(), String> {
        if !crate::config::PROVIDER_NAMES.contains(&p.provider_name.as_str()) {
            return Err(format!(
                "unsupported guardrail provider '{}'",
                p.provider_name
            ));
        }
        let deps = self.deps.read().unwrap().clone();
        providers::build(p, &deps).map(|_| ())
    }

    /// Live judge check for a `prompt-guardrail` profile (evaluates `"test"`).
    pub async fn verify_prompt_guardrail(&self, p: &ProfileConfig) -> Result<Value, String> {
        let judge = self.deps.read().unwrap().judge.clone();
        let pg = providers::prompt_guardrail::PromptGuardrail::from_config(&p.config, judge)?;
        let (blocked, reason, call) = pg.judge_text("test").await.map_err(|e| e.to_string())?;
        Ok(json!({
            "valid": true,
            "action": if blocked { "BLOCK" } else { "ALLOW" },
            "reason": reason,
            "judge_call": call,
        }))
    }

    /// Validate a policy: its settings, its detector's and its condition.
    pub fn validate_policy(&self, p: &crate::policy::Policy) -> Result<(), String> {
        let lowered = p.lower(0)?;
        let deps = self.deps.read().unwrap().clone();
        for profile in &lowered.profiles {
            providers::build(profile, &deps)?;
        }
        for r in &lowered.rules {
            CelProgram::compile(&r.cel_expression)?;
        }
        Ok(())
    }

    pub fn validate_rule(&self, r: &RuleConfig) -> Result<(), String> {
        r.validate()?;
        CelProgram::compile(&r.cel_expression)?;
        Ok(())
    }

    /// Replace the live configuration (hot reload). Invalid profiles and rules
    /// are skipped with a warning; returns the problems found.
    pub fn load(&self, config: GuardrailsConfig) -> Vec<String> {
        let deps = self.deps.read().unwrap().clone();
        let mut problems = Vec::new();
        let mut profiles = HashMap::new();
        for p in &config.guardrail_providers {
            match providers::build(p, &deps) {
                Ok(provider) => {
                    profiles.insert(
                        p.id,
                        CompiledProfile {
                            cfg: p.clone(),
                            provider,
                        },
                    );
                }
                Err(e) => problems.push(format!("profile {} ({}): {e}", p.id, p.policy_name)),
            }
        }
        // Policies run as one profile and one rule per target each.
        let mut rule_cfgs: Vec<RuleConfig> = config.guardrail_rules.clone();
        for (i, policy) in config.policies.iter().enumerate() {
            let built = policy.lower(i).and_then(|l| {
                let compiled = l
                    .profiles
                    .iter()
                    .map(|p| {
                        providers::build(p, &deps).map(|provider| CompiledProfile {
                            cfg: p.clone(),
                            provider: policy.enforce(provider),
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                Ok((l.rules, compiled))
            });
            match built {
                Ok((rules, compiled)) => {
                    for c in compiled {
                        profiles.insert(c.cfg.id, c);
                    }
                    rule_cfgs.extend(rules);
                }
                Err(e) => problems.push(format!("policy {}: {e}", policy.name)),
            }
        }
        let rules = rule_cfgs
            .iter()
            .map(|r| {
                let cel = CelProgram::compile(&r.cel_expression);
                if let Err(e) = &cel {
                    problems.push(format!("rule {} ({}): {e}", r.id, r.name));
                }
                CompiledRule {
                    cfg: r.clone(),
                    cel,
                }
            })
            .collect();
        for p in &problems {
            tracing::warn!(problem = %p, "guardrail config problem");
        }
        let mut signals = std::collections::BTreeSet::new();
        let mut facts = std::collections::BTreeSet::new();
        for r in rule_cfgs
            .iter()
            .filter(|r| r.enabled && r.target == Target::Llm)
        {
            signals.extend(ogr_signals::expr::signals_referenced(&r.cel_expression));
            facts.extend(ogr_signals::expr::referenced(&r.cel_expression));
        }
        let mut answer_detectors = false;
        for r in rule_cfgs
            .iter()
            .filter(|r| r.enabled && r.target == Target::Llm && r.apply_to.covers(Phase::Output))
        {
            for p in r
                .provider_config_ids
                .iter()
                .filter_map(|id| profiles.get(id))
                .filter(|p| p.cfg.enabled)
            {
                answer_detectors |= p.provider.answer_side();
                signals.extend(p.provider.signals_read());
            }
        }
        self.state.store(Arc::new(Compiled {
            config,
            rules,
            profiles,
            signals: signals.into_iter().collect(),
            facts: facts.into_iter().collect(),
            answer_detectors,
        }));
        problems
    }

    fn rule_matches(
        rule: &CompiledRule,
        target_vars: &[(Target, CelVars)],
        phase: Phase,
        key: &str,
    ) -> bool {
        if !rule.cfg.enabled || !rule.cfg.apply_to.covers(phase) || !sampled(key, &rule.cfg) {
            return false;
        }
        let Some((_, vars)) = target_vars.iter().find(|(t, _)| *t == rule.cfg.target) else {
            return false;
        };
        match &rule.cel {
            Ok(p) => match p.matches(vars) {
                Ok(b) => b,
                Err(e) => {
                    tracing::debug!(rule = rule.cfg.id, error = %e, "rule CEL did not evaluate");
                    false
                }
            },
            Err(_) => false,
        }
    }

    /// Whether a streamed LLM response must be held until the end because a
    /// matched output rule can deny, ask or rewrite it.
    pub fn needs_stream_buffer(&self, vars: &CelVars, request_key: &str) -> bool {
        let st = self.state.load();
        let matchers = [(Target::Llm, vars.clone())];
        st.rules.iter().any(|r| {
            !r.cfg.monitors_output()
                && Self::rule_matches(r, &matchers, Phase::Output, request_key)
                && r.cfg.provider_config_ids.iter().any(|id| {
                    st.profiles.get(id).is_some_and(|p| {
                        p.cfg.enabled && (p.provider.can_block() || p.provider.runtime_redacts())
                    })
                })
        })
    }

    /// Signals the enabled LLM rules' conditions read.
    pub fn signals_read(&self) -> Vec<String> {
        self.state.load().signals.clone()
    }

    /// Content facts the enabled LLM rules' conditions read.
    pub fn facts_read(&self) -> Vec<&'static str> {
        self.state.load().facts.clone()
    }

    /// Whether any enabled rule exists for a target (cheap pre-check).
    /// Whether any rule targets `target`, enabled or not (a conservative gate).
    pub fn has_any_rules_for(&self, target: Target) -> bool {
        self.state
            .load()
            .rules
            .iter()
            .any(|r| r.cfg.target == target)
    }

    /// Only agent tool proposals require buffering the model's answer.
    pub fn has_tool_call_rules(&self) -> bool {
        self.has_agent_rules(Phase::Input)
    }

    pub fn has_agent_rules(&self, phase: Phase) -> bool {
        self.state.load().rules.iter().any(|r| {
            r.cfg.enabled && r.cfg.target == Target::AgentTool && r.cfg.apply_to.covers(phase)
        })
    }

    pub fn has_rules_for(&self, target: Target) -> bool {
        self.state
            .load()
            .rules
            .iter()
            .any(|r| r.cfg.enabled && r.cfg.target == target)
    }

    /// Evaluate all matching rules and apply redaction to `ev.segments`.
    pub async fn evaluate(&self, ev: Evaluation<'_>) -> EvalOutcome {
        self.evaluate_filtered(ev, RuleFilter::All).await
    }

    /// Whether any enabled output rule runs in monitor mode (evaluated in the
    /// background at the gateway so it never delays the response).
    /// Output rules on LLM answers, regardless of their conditions: whether
    /// any exists, and whether one can block or rewrite an answer (so an
    /// answer has to be held until it is checked).
    pub fn llm_output_rules(&self) -> (bool, bool) {
        let st = self.state.load();
        let output: Vec<_> = st
            .rules
            .iter()
            .filter(|r| {
                r.cfg.enabled && r.cfg.target == Target::Llm && r.cfg.apply_to.covers(Phase::Output)
            })
            .collect();
        let holds = output.iter().any(|r| {
            !r.cfg.monitors_output()
                && r.cfg.provider_config_ids.iter().any(|id| {
                    st.profiles.get(id).is_some_and(|p| {
                        p.cfg.enabled && (p.provider.can_block() || p.provider.runtime_redacts())
                    })
                })
        });
        (!output.is_empty(), holds)
    }

    pub fn has_monitor_output_rules(&self) -> bool {
        self.state
            .load()
            .rules
            .iter()
            .any(|r| r.cfg.enabled && r.cfg.monitors_output())
    }

    pub async fn evaluate_filtered(&self, ev: Evaluation<'_>, filter: RuleFilter) -> EvalOutcome {
        self.evaluate_with_placeholders(ev, filter, &mut redact::Placeholders::default())
            .await
    }

    pub async fn evaluate_with_placeholders(
        &self,
        ev: Evaluation<'_>,
        filter: RuleFilter,
        placeholders: &mut redact::Placeholders,
    ) -> EvalOutcome {
        let st = self.state.load_full();
        let monitor = |r: &CompiledRule| ev.phase == Phase::Output && r.cfg.monitors_output();
        let matched: Vec<&CompiledRule> = st
            .rules
            .iter()
            .filter(|r| match filter {
                RuleFilter::All => true,
                RuleFilter::EnforceOnly => !monitor(r),
                RuleFilter::MonitorOnly => monitor(r),
            })
            .filter(|r| match ev.only_rule {
                Some(id) => r.cfg.id == id,
                None => Self::rule_matches(r, &ev.matchers, ev.phase, &ev.request_key),
            })
            .collect();

        let segments: &[Segment] = ev.segments;
        let shared = ev.shared_answers.as_ref();
        let answer = ev.answer.as_ref();
        let futs = matched.iter().map(|rule| {
            run_rule(
                &st,
                rule,
                (ev.target, ev.phase),
                segments,
                &ev.tool_calls,
                ev.cwd.as_deref(),
                shared,
                answer,
            )
        });
        let ran = futures::future::join_all(futs).await;
        let (mut results, verdicts): (Vec<_>, Vec<_>) = ran.into_iter().unzip();
        self.reviews
            .resolve(&ev, &mut results, |id| {
                let config = matched.iter().find(|r| r.cfg.id == id).and_then(|r| {
                    r.cfg
                        .provider_config_ids
                        .iter()
                        .filter_map(|id| st.profiles.get(id))
                        .find(|p| p.cfg.provider_name == "agent-action")
                });
                let Some(p) = config else {
                    return (0, Duration::ZERO);
                };
                let budget = p
                    .cfg
                    .config
                    .get("classifier")
                    .and_then(|c| c.get("denial_budget"))
                    .and_then(Value::as_u64)
                    .unwrap_or(3);
                let timeout = p
                    .cfg
                    .config
                    .get("approval_timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(30000);
                (budget as u16, Duration::from_millis(timeout.min(300000)))
            })
            .await;

        let mut out = EvalOutcome {
            target: ev.target,
            phase: ev.phase,
            ..Default::default()
        };
        let mut findings: Vec<Finding> = Vec::new();
        for (result, verdict) in results.into_iter().zip(verdicts) {
            out.judge_calls.extend(verdict.judge_calls);
            if result.enforced {
                if result.decision > out.decision {
                    out.decision = result.decision;
                    out.reason = result.reason.clone();
                }
                findings.extend(verdict.findings);
            } else {
                // Monitor: record what enforcement would have redacted, in logs only.
                findings.extend(verdict.findings.into_iter().map(|mut f| {
                    f.mode = RedactionMode::LogsOnly;
                    f
                }));
            }
            out.results.push(result);
        }
        // A finding for a person to review, from the content as it was.
        let sink = self.sink.read().unwrap().clone();
        let finding = match (sink, ev.origin.clone()) {
            (Some(sink), Some(origin))
                if ev.only_rule.is_none()
                    && (crate::findings::notable(&out)
                        || (sink.include_routine_permissions() && !ev.tool_calls.is_empty())) =>
            {
                let builtins: Vec<(String, String)> = self
                    .state
                    .load()
                    .config
                    .policies
                    .iter()
                    .filter_map(|p| p.template.clone().map(|b| (p.name.clone(), b)))
                    .collect();
                let rows = crate::findings::records(
                    origin,
                    &builtins,
                    &out,
                    ev.segments,
                    &findings,
                    &ev.tool_calls,
                    sink.include_routine_permissions(),
                );
                Some((sink, rows))
            }
            _ => None,
        };
        if !out.decision.is_deny() && !findings.is_empty() {
            out.redaction = redact::apply_with(ev.segments, findings, placeholders);
        }
        if let Some((sink, rows)) = finding {
            for row in rows {
                sink.record(row).await;
            }
        }
        out
    }
}

/// Added to the reason when a flagged action was refused because Ngila is
/// not set up to judge it.
pub const NGILA_HINT: &str = "This action needs approval. Configure a reviewer for auto mode or enable manual approval in the gateway.";

/// `system-one` profiles (and the legacy `openguardrails` name) answer
/// escalated asks.
fn is_system_one(provider: &str) -> bool {
    provider == providers::system_one::PROVIDER_NAME
        || provider == providers::system_one::LEGACY_NAME
}

async fn run_profile(
    profile: &CompiledProfile,
    input: &EvalInput<'_>,
    per_turn: bool,
    segments: &[Segment],
    budget: Duration,
) -> Result<Verdict, ProviderError> {
    let timeout = profile
        .cfg
        .timeout()
        .map(|t| t.min(budget))
        .unwrap_or(budget);
    let fut = async {
        if per_turn && input.view.items.len() > 1 {
            let mut merged = Verdict::allow();
            for view in input.view.per_turn(segments) {
                let sub = EvalInput {
                    view,
                    ..input.clone()
                };
                let v = profile.provider.evaluate(&sub).await?;
                let stop = v.decision.is_deny();
                merged.merge(v);
                if stop {
                    break;
                }
            }
            Ok(merged)
        } else {
            profile.provider.evaluate(input).await
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| ProviderError::Timeout)?
}

#[allow(clippy::too_many_arguments)]
async fn run_rule(
    st: &Compiled,
    rule: &CompiledRule,
    (target, phase): (Target, Phase),
    segments: &[Segment],
    tool_calls: &[ToolCallRef],
    cwd: Option<&str>,
    shared: Option<&serde_json::Map<String, Value>>,
    answer: Option<&ogr_schemas::system_one::AnswerContext>,
) -> (RuleResult, Verdict) {
    let started = Instant::now();
    let cfg = &rule.cfg;
    let first_turn = if target == Target::Llm && phase == Phase::Input {
        first_selected_turn(cfg, segments)
    } else {
        0
    };
    let view = TextView::select(segments, |s| s.turn >= first_turn);
    let input = EvalInput {
        target,
        phase,
        view,
        tool_calls,
        cwd,
        escalation: false,
        escalation_reason: None,
        shared,
        answer,
    };
    let per_turn = cfg.evaluation_mode == crate::config::EvaluationMode::PerTurn;
    let deadline = started + cfg.timeout();
    let mut merged = Verdict::allow();
    let mut profiles = Vec::new();
    let mut system_one: Option<&CompiledProfile> = None;
    for id in &cfg.provider_config_ids {
        let Some(p) = st.profiles.get(id) else {
            continue;
        };
        if !p.cfg.enabled {
            continue;
        }
        if is_system_one(&p.cfg.provider_name) {
            system_one.get_or_insert(p);
        }
        let t0 = Instant::now();
        let budget = deadline.saturating_duration_since(t0);
        let res = if budget.is_zero() {
            Err(ProviderError::Timeout)
        } else {
            run_profile(p, &input, per_turn, segments, budget).await
        };
        let latency_ms = t0.elapsed().as_millis() as u64;
        match res {
            Ok(v) => {
                let stop = v.decision.is_deny();
                profiles.push(ProfileResult {
                    profile_id: p.cfg.id,
                    profile_name: p.cfg.policy_name.clone(),
                    provider: p.cfg.provider_name.clone(),
                    decision: v.decision,
                    reason: v.reason.clone(),
                    error: None,
                    detections: v.detections.clone(),
                    latency_ms,
                });
                merged.merge(v);
                if stop {
                    break;
                }
            }
            Err(e) => {
                let failure = if p.cfg.provider_name == "agent-action" {
                    merged.merge(Verdict::with(
                        Decision::HardBlock,
                        "Permission check failed",
                    ));
                    Decision::HardBlock
                } else {
                    Decision::Allow
                };
                tracing::warn!(rule = cfg.id, profile = p.cfg.id, error = %e, "guardrail provider failed");
                profiles.push(ProfileResult {
                    profile_id: p.cfg.id,
                    profile_name: p.cfg.policy_name.clone(),
                    provider: p.cfg.provider_name.clone(),
                    decision: failure,
                    reason: None,
                    error: Some(e.to_string()),
                    detections: vec![],
                    latency_ms,
                });
            }
        }
    }

    let enforced = !(phase == Phase::Output && cfg.monitors_output());
    let mut decision = merged.decision;
    let mut reason = merged.reason.clone();
    let mut ask_resolution = None;
    // A local detector flagged something it does not decide (a destructive
    // agent action): the Ngila model judges it, and its answer is final.
    if decision == Decision::Ask && enforced {
        let started_esc = Instant::now();
        let escalated = match system_one {
            Some(p) => {
                let esc = EvalInput {
                    escalation: true,
                    escalation_reason: reason.as_deref(),
                    ..input.clone()
                };
                let budget = deadline.saturating_duration_since(Instant::now());
                if budget.is_zero() {
                    Err(ProviderError::Timeout)
                } else {
                    run_profile(p, &esc, false, segments, budget).await
                }
            }
            None => Err(ProviderError::NotConfigured(
                "the policy does not ask Ngila".into(),
            )),
        };
        // The model's judgement is a result of its own, so what it named
        // (scope creep, exfiltration…) shows with the rest.
        if let Some(p) = system_one {
            profiles.push(ProfileResult {
                profile_id: p.cfg.id,
                profile_name: p.cfg.policy_name.clone(),
                provider: p.cfg.provider_name.clone(),
                decision: escalated.as_ref().map_or(Decision::Allow, |v| v.decision),
                reason: escalated.as_ref().ok().and_then(|v| v.reason.clone()),
                error: escalated.as_ref().err().map(|e| e.to_string()),
                detections: escalated
                    .as_ref()
                    .map(|v| v.detections.clone())
                    .unwrap_or_default(),
                latency_ms: started_esc.elapsed().as_millis() as u64,
            });
        }
        let flagged = reason.clone().unwrap_or_else(|| "flagged".into());
        match escalated {
            Ok(v) if v.decision != Decision::Ask => {
                decision = v.decision;
                if v.reason.is_some() {
                    reason = v.reason.clone();
                }
                ask_resolution = Some("ngila".into());
                merged.findings.extend(v.findings);
                merged.judge_calls.extend(v.judge_calls);
            }
            // An inconclusive answer does not authorize execution.
            Ok(v) => {
                decision = Decision::HardBlock;
                reason = Some(format!("{flagged}. Permission review was inconclusive."));
                ask_resolution = Some("ngila_unsure_block".into());
                merged.judge_calls.extend(v.judge_calls);
            }
            // Nobody to answer the ask: block, and say how to have it answered.
            Err(ProviderError::NotConfigured(_)) => {
                decision = Decision::HardBlock;
                reason = Some(format!("{flagged}. {NGILA_HINT}"));
                ask_resolution = Some("ngila_not_configured".into());
            }
            // Fail closed unless the live reviewer explicitly approves.
            Err(e) => {
                tracing::warn!(rule = cfg.id, error = %e, "Ngila could not judge a flagged action");
                decision = Decision::HardBlock;
                reason = Some(format!("{flagged}. Permission review unavailable."));
                ask_resolution = Some("ngila_unavailable_block".into());
            }
        }
    }
    // An `ask` never leaves a rule.
    if decision == Decision::Ask {
        decision = Decision::Allow;
    }
    // An LLM response that proposes tool calls is an agent action, so soft
    // deny keeps its tool meaning there (the gateway rewrites the response).
    let effective_target = if tool_calls.is_empty() {
        target
    } else {
        Target::AgentTool
    };
    let decision = if cfg.soft_block_llm {
        decision
    } else {
        decision.for_target(effective_target)
    };
    if decision == Decision::Allow {
        reason = None;
    }
    let result = RuleResult {
        rule_id: cfg.id,
        rule_name: cfg.name.clone(),
        target: cfg.target,
        phase,
        decision,
        reason,
        enforced,
        ask_resolution,
        human_resolution: None,
        profiles,
        latency_ms: started.elapsed().as_millis() as u64,
    };
    (result, merged)
}

// ------------------------------------------------------------ debug record

/// Key in `Context::values` where results are recorded for the logging plugin.
pub const DEBUG_KEY: &str = "guardrail_debug";
/// Key holding redaction mappings (`{"input": {...}, "output": {...}, "log_replacements": [...]}`).
pub const REDACTION_KEY: &str = "guardrail_redaction";

/// Append an outcome to `guardrail_debug` (Bifrost shape: `detections`,
/// `interventions`, `judge_calls`; plus our `results`) and store redaction
/// mappings for the logging plugin.
pub fn record(values: &mut HashMap<String, Value>, outcome: &EvalOutcome) {
    if outcome.results.is_empty() && outcome.judge_calls.is_empty() {
        return;
    }
    let dbg = values
        .entry(DEBUG_KEY.to_string())
        .or_insert_with(|| json!({}));
    if !dbg.is_object() {
        *dbg = json!({});
    }
    let obj = dbg.as_object_mut().unwrap();
    let phase = outcome.phase.as_str();
    for r in &outcome.results {
        for p in &r.profiles {
            let base = |action: &str, enforced: bool| {
                json!({
                    "phase": phase,
                    "rule_id": r.rule_id,
                    "rule_name": r.rule_name,
                    "guardrail_name": p.profile_name,
                    "guardrail_provider": p.provider,
                    "reason": p.reason.clone().or_else(|| p.error.clone()),
                    "assessments": p.detections.iter().map(|d| d.category.clone()).collect::<Vec<_>>(),
                    "action": action,
                    "enforced": enforced,
                    "decision": p.decision,
                    "latency_ms": p.latency_ms,
                })
            };
            for d in &p.detections {
                let action = match d.action {
                    crate::decision::DetectAction::Detect => "detect",
                    crate::decision::DetectAction::Block => "block",
                    crate::decision::DetectAction::Redact => "redact",
                    crate::decision::DetectAction::Ask => "ask",
                    crate::decision::DetectAction::Allow => "allow",
                };
                let mut m = base(action, r.enforced);
                m["assessments"] = json!([d.category]);
                push(obj, "detections", m);
            }
            if r.enforced && p.decision >= Decision::Ask {
                push(obj, "interventions", base(p.decision.as_str(), true));
            }
        }
    }
    for j in &outcome.judge_calls {
        let mut v = serde_json::to_value(j).unwrap_or_default();
        v["phase"] = json!(phase);
        push(obj, "judge_calls", v);
    }
    for r in &outcome.results {
        push(obj, "results", serde_json::to_value(r).unwrap_or_default());
    }
    obj.insert(
        format!("{phase}_decision"),
        json!({"decision": outcome.decision, "reason": outcome.reason}),
    );

    let red = &outcome.redaction;
    if !red.mapping.is_empty() || !red.log_replacements.is_empty() {
        let entry = values
            .entry(REDACTION_KEY.to_string())
            .or_insert_with(|| json!({}));
        if let Some(o) = entry.as_object_mut() {
            o.insert(phase.into(), json!(red.mapping));
            let reps = o.entry("log_replacements").or_insert_with(|| json!([]));
            if let Some(a) = reps.as_array_mut() {
                for (raw, ph) in &red.log_replacements {
                    a.push(json!([raw, ph]));
                }
            }
        }
    }
}

fn push(obj: &mut serde_json::Map<String, Value>, key: &str, v: Value) {
    let arr = obj.entry(key).or_insert_with(|| json!([]));
    if let Some(a) = arr.as_array_mut() {
        a.push(v);
    }
}
