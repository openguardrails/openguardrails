//! Routing rules engine (Bifrost `plugins/routing/rules`).
//!
//! Rules are CEL expressions over request metadata, scoped to a virtual key,
//! user, team, customer or globally. Evaluation walks the scope chain
//! (virtual key → user → team → customer → global), rules within a scope in
//! ascending `priority`; the first match wins and picks one of its weighted
//! targets. A matched rule with `chain_rule: true` makes its target the new
//! provider/model and re-evaluates from the top (each chain rule fires at
//! most once; the chain stops on a terminal rule, no further match, or
//! `routing_chain_max_depth`).
//!
//! CEL variables: `model`, `provider`, `request_type`, `headers` (lower-cased
//! keys), `params`, `virtual_key_id`, `virtual_key_name`, `user_id`,
//! `team_id`, `team_name`, `customer_id`, `customer_name`, `budget_used`,
//! `tokens_used`, `request` (capacity in percent, 0–100+),
//! `complexity_tier`, `signals` (the answers of the signals rules mention,
//! see [`crate::signals`]; an unknown signal is absent), the content facts
//! (`input_tokens`, `turns`, `has_image`, `has_audio`, `has_tools`,
//! `in_tool_loop`, `language`, `last_user_text`; see `ogr_core::facts`),
//! computed only when a rule in the request's scope reads them, and
//! `projections` ([`crate::projections`]), computed only when a rule in the
//! request's scope reads one. An expression that fails to compile does not
//! match; an empty expression always matches. A rule that references
//! `complexity_tier` does not match while no tier is known.
//!
//! **Unknown.** An expression that cannot be evaluated because a value it
//! reads is absent (an unknown signal or projection, a missing header) is
//! *unknown*. CEL's `&&` and `||` absorb errors (`false && x` is false,
//! `true || x` is true, whatever `x`), so a rule condition is three-valued,
//! like vLLM Semantic Router's decision engine (`pkg/decision/engine.go`,
//! `engine_unknown.go`): the rule's `on_unknown` decides, `no_match` (the
//! default), `match`, or `reject` (the request is refused with HTTP 503,
//! vllm-sr's `fail_request`).
//!
//! **Actions** ([`crate::actions`]): a matched rule's `actions` change the
//! request (system prompt, headers, parameters, tools) or answer it
//! (`fast_response`). A rule with actions and no targets keeps the route.
//! The actions of every rule that fired (chain rules included) apply, in
//! order.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use rand::RngExt;
use serde_json::{Map, Value, json};

use crate::actions::{self, Action};
use crate::projections::{self, Projections};

/// Scopes in evaluation order (most specific first).
pub const SCOPE_ORDER: &[&str] = &["virtual_key", "user", "team", "customer", "global"];

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub key_id: Option<String>,
    pub weight: f64,
}

/// A rule fallback: `"provider/model"` or `{provider, model, key_id}`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Fallback {
    pub provider: String,
    pub model: String,
    pub key_id: Option<String>,
}

impl Fallback {
    pub fn parse(v: &Value) -> Option<Self> {
        let s = |x: Option<&Value>| {
            x.and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        match v {
            Value::String(text) => {
                let text = text.trim();
                let (p, m) = text.split_once('/').unwrap_or((text, ""));
                (!p.is_empty()).then(|| Self {
                    provider: p.to_string(),
                    model: m.to_string(),
                    key_id: None,
                })
            }
            Value::Object(o) => Some(Self {
                provider: s(o.get("provider"))?,
                model: s(o.get("model")).unwrap_or_default(),
                key_id: s(o.get("key_id")),
            }),
            _ => None,
        }
    }
}

/// What an unknown rule condition does (vllm-sr `rules.on_unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnUnknown {
    #[default]
    NoMatch,
    Match,
    Reject,
}

impl OnUnknown {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "" | "no_match" => Some(Self::NoMatch),
            "match" => Some(Self::Match),
            "reject" | "fail_request" => Some(Self::Reject),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoMatch => "no_match",
            Self::Match => "match",
            Self::Reject => "reject",
        }
    }
}

pub struct CompiledRule {
    pub id: String,
    pub name: String,
    pub scope: String,
    pub scope_id: String,
    pub priority: i64,
    pub chain_rule: bool,
    pub expression: String,
    program: Result<Option<cel::Program>, String>,
    /// Text functions (`ogr_signals::cel`) the expression calls, compiled with it.
    lexicon: Option<Arc<ogr_signals::cel::Lexicon>>,
    pub targets: Vec<Target>,
    pub fallbacks: Vec<Fallback>,
    pub references_complexity: bool,
    /// Signals the expression reads, its projections' included.
    pub signals: Vec<String>,
    /// Content facts the expression reads (`ogr_core::facts`), its
    /// projections' included.
    pub facts: Vec<&'static str>,
    /// `projections.<name>` the expression reads.
    pub projections: Vec<String>,
    pub on_unknown: OnUnknown,
    pub actions: Vec<Action>,
}

impl std::fmt::Debug for CompiledRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledRule")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("scope", &self.scope)
            .field("priority", &self.priority)
            .finish()
    }
}

pub use ogr_core::facts::references_identifier;

/// Run a compiled CEL program over the rule variables.
pub fn execute(
    program: &cel::Program,
    lexicon: Option<&Arc<ogr_signals::cel::Lexicon>>,
    vars: &Map<String, Value>,
) -> Result<cel::Value, String> {
    let mut ctx = cel::Context::default();
    for (k, v) in vars {
        ctx.add_variable(k.as_str(), v.clone())
            .map_err(|e| format!("binding {k}: {e}"))?;
    }
    if let Some(l) = lexicon {
        l.register(&mut ctx);
    }
    program
        .execute(&ctx)
        .map_err(|e| format!("eval error: {e}"))
}

/// How a rule's condition came out.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Match,
    NoMatch,
    /// The condition could not be evaluated (a value it reads is absent).
    Unknown(String),
    /// It does not compile, or does not return a bool.
    Invalid(String),
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::NoMatch => "no_match",
            Self::Unknown(_) => "unknown",
            Self::Invalid(_) => "invalid",
        }
    }
}

/// Validate a CEL expression (management API).
pub fn validate_expression(expr: &str) -> Result<(), String> {
    if expr.trim().is_empty() {
        return Ok(());
    }
    cel::Program::compile(expr)
        .map(|_| ())
        .map_err(|e| format!("invalid CEL expression: {e}"))
}

impl CompiledRule {
    pub fn from_doc(d: &Value) -> Option<Self> {
        Self::from_doc_with(d, &Projections::default())
    }

    /// Build from a stored document; the signals and facts of the
    /// projections the expression reads count as the rule's. A rule whose
    /// actions do not validate is not served.
    pub fn from_doc_with(d: &Value, projections: &Projections) -> Option<Self> {
        if !d.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
            return None;
        }
        let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let expression = s("cel_expression");
        let program = if expression.trim().is_empty() {
            Ok(None)
        } else {
            cel::Program::compile(&expression)
                .map(Some)
                .map_err(|e| e.to_string())
        };
        let targets = d
            .get("targets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|t| {
                let ts = |k: &str| {
                    t.get(k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                };
                Target {
                    provider: ts("provider"),
                    model: ts("model"),
                    key_id: ts("key_id"),
                    weight: t.get("weight").and_then(Value::as_f64).unwrap_or(1.0),
                }
            })
            .collect();
        let fallbacks = d
            .get("fallbacks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Fallback::parse)
            .collect();
        let scope = match s("scope").as_str() {
            "" => "global".to_string(),
            other => other.to_string(),
        };
        let actions = match actions::compile(d.get("actions")) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(rule = %s("name"), error = %e, "routing rule actions are invalid; the rule is not served");
                return None;
            }
        };
        let projected = ogr_core::facts::fields_referenced(&expression, projections::VAR);
        let mut signals: BTreeSet<String> = crate::signals::referenced(&expression)
            .into_iter()
            .collect();
        let mut facts: BTreeSet<&'static str> = ogr_core::facts::referenced(&expression)
            .into_iter()
            .collect();
        if !projected.is_empty() {
            let (ps, pf) = projections.needs(&projected);
            signals.extend(ps);
            facts.extend(pf);
        }
        Some(Self {
            id: s("id"),
            name: s("name"),
            scope,
            scope_id: s("scope_id"),
            priority: d.get("priority").and_then(Value::as_i64).unwrap_or(0),
            chain_rule: d
                .get("chain_rule")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            references_complexity: references_identifier(&expression, "complexity_tier"),
            signals: signals.into_iter().collect(),
            facts: facts.into_iter().collect(),
            projections: projected,
            on_unknown: d
                .get("on_unknown")
                .and_then(Value::as_str)
                .and_then(OnUnknown::parse)
                .unwrap_or_default(),
            actions,
            lexicon: match &program {
                Ok(Some(p)) => ogr_signals::cel::Lexicon::compile(p),
                _ => None,
            },
            expression,
            program,
            targets,
            fallbacks,
        })
    }

    /// `Ok(true)` on match. Errors (compile/eval/non-bool) mean no match.
    fn matches(&self, vars: &Map<String, Value>) -> Result<bool, String> {
        match self.verdict(vars) {
            Verdict::Match => Ok(true),
            Verdict::NoMatch => Ok(false),
            Verdict::Unknown(e) | Verdict::Invalid(e) => Err(e),
        }
    }

    /// Evaluate the condition (three-valued).
    pub fn verdict(&self, vars: &Map<String, Value>) -> Verdict {
        let program = match &self.program {
            Ok(None) => return Verdict::Match,
            Ok(Some(p)) => p,
            Err(e) => return Verdict::Invalid(format!("compile error: {e}")),
        };
        match execute(program, self.lexicon.as_ref(), vars) {
            Ok(cel::Value::Bool(true)) => Verdict::Match,
            Ok(cel::Value::Bool(false)) => Verdict::NoMatch,
            Ok(other) => Verdict::Invalid(format!("expression returned {other:?}, not a bool")),
            Err(e) => Verdict::Unknown(e),
        }
    }

    /// Whether the rule answers the request itself (`fast_response`).
    pub fn is_terminal(&self) -> bool {
        self.actions.iter().any(Action::is_terminal)
    }
}

/// Weighted random pick; all-zero weights pick uniformly; negatives are ignored.
pub fn select_target(targets: &[Target]) -> Option<&Target> {
    let valid: Vec<&Target> = targets.iter().filter(|t| t.weight >= 0.0).collect();
    if valid.is_empty() {
        return None;
    }
    let total: f64 = valid.iter().map(|t| t.weight).sum();
    let mut rng = rand::rng();
    if total <= 0.0 {
        return Some(valid[rng.random_range(0..valid.len())]);
    }
    let r = rng.random::<f64>() * total;
    let mut acc = 0.0;
    for t in &valid {
        acc += t.weight;
        if r < acc {
            return Some(t);
        }
    }
    valid.last().copied()
}

/// Compiled rule set, grouped by `(scope, scope_id)` and sorted by priority.
#[derive(Default, Debug)]
pub struct RuleSet {
    by_scope: HashMap<(String, String), Vec<CompiledRule>>,
    pub references_complexity: bool,
    /// Whether any rule reads `signals` (its projections' included).
    pub references_signals: bool,
    /// Whether any rule reads a content fact.
    pub references_facts: bool,
    /// Whether any rule reads a projection.
    pub references_projections: bool,
    pub len: usize,
    /// The projections rules read.
    pub projections: Arc<Projections>,
}

/// One rule the evaluation looked at.
#[derive(Debug, Clone)]
pub struct Step<'a> {
    pub rule: &'a CompiledRule,
    pub verdict: Verdict,
    /// The rule's `on_unknown` when it decided the verdict.
    pub on_unknown: Option<OnUnknown>,
}

/// An `on_unknown: reject` rule whose condition was unknown.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejection {
    pub rule_id: String,
    pub rule_name: String,
    pub reason: String,
}

/// The outcome of evaluating the rules for a request, with its trace.
#[derive(Debug, Default)]
pub struct Evaluation<'a> {
    pub decision: Option<Decision>,
    pub rejected: Option<Rejection>,
    pub steps: Vec<Step<'a>>,
    /// The `projections` map and trace, when a rule in scope read one.
    pub projections: Option<(Map<String, Value>, Vec<ogr_signals::projections::Traced>)>,
    /// Actions of the rules that fired, in order.
    pub actions: Vec<&'a Action>,
}

impl Evaluation<'_> {
    /// The decision trace (request logs, `rules/test`).
    pub fn trace(&self) -> Value {
        let steps: Vec<Value> = self
            .steps
            .iter()
            .map(|s| {
                let mut o = Map::new();
                o.insert("rule".into(), json!(s.rule.name));
                o.insert("rule_id".into(), json!(s.rule.id));
                o.insert("verdict".into(), json!(s.verdict.as_str()));
                if let Some(p) = s.on_unknown {
                    o.insert("on_unknown".into(), json!(p.as_str()));
                }
                if let Verdict::Unknown(e) | Verdict::Invalid(e) = &s.verdict {
                    o.insert("reason".into(), json!(e));
                }
                Value::Object(o)
            })
            .collect();
        let mut o = Map::new();
        o.insert("rules".into(), Value::Array(steps));
        if let Some(d) = &self.decision {
            o.insert("matched".into(), json!(d.rule_name));
        }
        if let Some(r) = &self.rejected {
            o.insert("rejected".into(), json!(r.rule_name));
        }
        if let Some((m, t)) = &self.projections {
            o.insert("projections".into(), Value::Object(m.clone()));
            o.insert("projection_trace".into(), projections::trace_json(t));
        }
        if !self.actions.is_empty() {
            o.insert(
                "actions".into(),
                json!(self.actions.iter().map(|a| a.kind()).collect::<Vec<_>>()),
            );
        }
        Value::Object(o)
    }
}

impl RuleSet {
    pub fn compile(docs: &[Value]) -> Self {
        Self::compile_with(docs, Arc::new(Projections::default()))
    }

    /// Compile rules that may read the given projections.
    pub fn compile_with(docs: &[Value], projections: Arc<Projections>) -> Self {
        let mut set = RuleSet {
            projections: projections.clone(),
            ..Default::default()
        };
        for d in docs {
            let Some(r) = CompiledRule::from_doc_with(d, &projections) else {
                continue;
            };
            if let Err(e) = &r.program {
                tracing::warn!(rule = %r.name, error = %e, "routing rule has an invalid CEL expression; it never matches");
            }
            set.references_complexity |= r.references_complexity;
            set.references_signals |= !r.signals.is_empty();
            set.references_facts |= !r.facts.is_empty();
            set.references_projections |= !r.projections.is_empty();
            set.len += 1;
            let scope_id = if r.scope == "global" {
                String::new()
            } else {
                r.scope_id.clone()
            };
            set.by_scope
                .entry((r.scope.clone(), scope_id))
                .or_default()
                .push(r);
        }
        for rules in set.by_scope.values_mut() {
            rules.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.name.cmp(&b.name)));
        }
        set
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether a rule in the given scope chain references `complexity_tier`.
    pub fn chain_references_complexity(&self, chain: &[(String, String)]) -> bool {
        chain.iter().any(|k| {
            self.by_scope
                .get(k)
                .is_some_and(|rs| rs.iter().any(|r| r.references_complexity))
        })
    }

    /// Signals the rules in the given scope chain read.
    pub fn chain_signals(&self, chain: &[(String, String)]) -> BTreeSet<String> {
        chain
            .iter()
            .filter_map(|k| self.by_scope.get(k))
            .flatten()
            .flat_map(|r| r.signals.iter().cloned())
            .collect()
    }

    /// Content facts the rules in the given scope chain read.
    pub fn chain_facts(&self, chain: &[(String, String)]) -> BTreeSet<&'static str> {
        chain
            .iter()
            .filter_map(|k| self.by_scope.get(k))
            .flatten()
            .flat_map(|r| r.facts.iter().copied())
            .collect()
    }

    /// Projection names the rules in the given scope chain read.
    fn chain_projections(&self, scoped: &[&Vec<CompiledRule>]) -> Vec<String> {
        if !self.references_projections {
            return Vec::new();
        }
        let set: BTreeSet<&str> = scoped
            .iter()
            .flat_map(|rs| rs.iter())
            .flat_map(|r| r.projections.iter().map(String::as_str))
            .collect();
        set.into_iter().map(String::from).collect()
    }

    /// Every signal any rule reads, with the names of the rules reading it.
    pub fn signal_users(&self) -> Vec<(String, String)> {
        self.by_scope
            .values()
            .flatten()
            .flat_map(|r| r.signals.iter().map(|s| (s.clone(), r.name.clone())))
            .collect()
    }

    /// Every rule, in no particular order.
    pub fn rules(&self) -> impl Iterator<Item = &CompiledRule> {
        self.by_scope.values().flatten()
    }

    /// Add the `projections` variable when `names` is not empty.
    fn project(
        &self,
        names: &[String],
        vars: &mut Map<String, Value>,
    ) -> Option<(Map<String, Value>, Vec<ogr_signals::projections::Traced>)> {
        if names.is_empty() {
            return None;
        }
        let (m, t) = self.projections.evaluate(names, vars);
        vars.insert(projections::VAR.into(), Value::Object(m.clone()));
        Some((m, t))
    }

    /// The first rule in the scope chain whose condition holds. One that fails
    /// to evaluate is logged and skipped.
    pub fn first_match(
        &self,
        input: &EvalInput,
        capacity: (f64, f64, f64),
        log: &mut Vec<String>,
    ) -> Option<&CompiledRule> {
        let mut vars = input.variables(&input.provider, &input.model, capacity);
        let chain = input.scope_chain();
        let scoped: Vec<&Vec<CompiledRule>> =
            chain.iter().filter_map(|k| self.by_scope.get(k)).collect();
        let names = self.chain_projections(&scoped);
        self.project(&names, &mut vars);
        for rules in scoped {
            for rule in rules {
                match rule.matches(&vars) {
                    Ok(true) => return Some(rule),
                    Ok(false) => {}
                    Err(e) => log.push(format!("'{}' skipped: {e}", rule.name)),
                }
            }
        }
        None
    }

    /// Evaluate the rules. `capacity(provider, model)` returns
    /// `(budget_used, tokens_used, request)` percentages.
    pub fn evaluate<'a>(
        &'a self,
        input: &EvalInput,
        capacity: &dyn Fn(&str, &str) -> (f64, f64, f64),
        log: &mut Vec<String>,
    ) -> Evaluation<'a> {
        let mut out = Evaluation::default();
        let chain = input.scope_chain();
        let scoped: Vec<&Vec<CompiledRule>> =
            chain.iter().filter_map(|k| self.by_scope.get(k)).collect();
        if scoped.is_empty() {
            return out;
        }
        let projected = self.chain_projections(&scoped);
        log.push(format!(
            "Evaluating routing rules for model={}, provider={}, requestType={}",
            input.model, input.provider, input.request_type
        ));
        let mut provider = input.provider.clone();
        let mut model = input.model.clone();
        let mut fired: Vec<&str> = Vec::new();
        for step in 0.. {
            if step >= input.max_depth.max(1) {
                log.push(format!(
                    "Chain exceeded max depth ({}), stopping",
                    input.max_depth
                ));
                break;
            }
            let mut vars = input.variables(&provider, &model, capacity(&provider, &model));
            let p = self.project(&projected, &mut vars);
            if p.is_some() {
                out.projections = p;
            }
            let mut matched: Option<(&CompiledRule, Option<&Target>)> = None;
            'outer: for rules in &scoped {
                for rule in rules.iter() {
                    if fired.contains(&rule.id.as_str()) {
                        continue;
                    }
                    if rule.references_complexity && input.complexity_tier.is_none() {
                        log.push(format!(
                            "Rule '{}' skipped: complexity tier unknown",
                            rule.name
                        ));
                        continue;
                    }
                    let verdict = rule.verdict(&vars);
                    let decided = match &verdict {
                        Verdict::Match => true,
                        Verdict::NoMatch => false,
                        Verdict::Invalid(e) => {
                            log.push(format!("Rule '{}' skipped: {e}", rule.name));
                            false
                        }
                        Verdict::Unknown(e) => match rule.on_unknown {
                            OnUnknown::NoMatch => {
                                log.push(format!("Rule '{}' skipped: {e}", rule.name));
                                false
                            }
                            OnUnknown::Match => {
                                log.push(format!(
                                    "Rule '{}' unknown ({e}); on_unknown: match",
                                    rule.name
                                ));
                                true
                            }
                            OnUnknown::Reject => {
                                log.push(format!(
                                    "Rule '{}' unknown ({e}); on_unknown: reject",
                                    rule.name
                                ));
                                out.steps.push(Step {
                                    rule,
                                    verdict: verdict.clone(),
                                    on_unknown: Some(OnUnknown::Reject),
                                });
                                out.rejected = Some(Rejection {
                                    rule_id: rule.id.clone(),
                                    rule_name: rule.name.clone(),
                                    reason: e.clone(),
                                });
                                out.decision = None;
                                out.actions.clear();
                                return out;
                            }
                        },
                    };
                    out.steps.push(Step {
                        rule,
                        on_unknown: matches!(verdict, Verdict::Unknown(_))
                            .then_some(rule.on_unknown),
                        verdict,
                    });
                    if !decided {
                        continue;
                    }
                    let target = select_target(&rule.targets);
                    if target.is_none() && rule.actions.is_empty() {
                        log.push(format!(
                            "Rule '{}' matched but has no valid targets",
                            rule.name
                        ));
                        continue;
                    }
                    matched = Some((rule, target));
                    break 'outer;
                }
            }
            let Some((rule, target)) = matched else { break };
            let next_provider = target
                .and_then(|t| t.provider.clone())
                .unwrap_or_else(|| provider.clone());
            let next_model = target
                .and_then(|t| t.model.clone())
                .unwrap_or_else(|| model.clone());
            log.push(format!(
                "Rule '{}' [{}] matched → provider={}, model={}{}{}",
                rule.name,
                rule.expression,
                next_provider,
                next_model,
                if rule.chain_rule { " [chain]" } else { "" },
                if rule.actions.is_empty() {
                    String::new()
                } else {
                    format!(
                        " actions={}",
                        rule.actions
                            .iter()
                            .map(Action::kind)
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                }
            ));
            out.actions.extend(rule.actions.iter());
            out.decision = Some(Decision {
                provider: next_provider.clone(),
                model: next_model.clone(),
                key_id: target.and_then(|t| t.key_id.clone()),
                fallbacks: rule.fallbacks.clone(),
                rule_id: rule.id.clone(),
                rule_name: rule.name.clone(),
            });
            // A chain rule fires at most once per evaluation, so a rule whose
            // target equals the current route lets later rules run instead of looping.
            if !rule.chain_rule || rule.is_terminal() {
                break;
            }
            fired.push(rule.id.as_str());
            provider = next_provider;
            model = next_model;
        }
        out
    }
}

/// The routing outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    /// Empty when the request had no provider and no target set one.
    pub provider: String,
    pub model: String,
    pub key_id: Option<String>,
    pub fallbacks: Vec<Fallback>,
    pub rule_id: String,
    pub rule_name: String,
}

/// Request metadata rules are evaluated against.
#[derive(Debug, Clone, Default)]
pub struct EvalInput {
    pub provider: String,
    pub model: String,
    pub request_type: String,
    pub headers: HashMap<String, String>,
    pub params: HashMap<String, String>,
    pub virtual_key_id: String,
    pub virtual_key_name: String,
    pub user_id: String,
    pub team_id: String,
    pub team_ids: Vec<String>,
    pub team_name: String,
    pub customer_id: String,
    pub customer_ids: Vec<String>,
    pub customer_name: String,
    pub complexity_tier: Option<String>,
    /// The id of the routing rule that routed the request (`routing_rule`;
    /// `""` while the rules themselves are evaluated). Model router
    /// conditions read it to refine a rule's choice (an imported vLLM
    /// Semantic Router decision's selection algorithm).
    pub routing_rule: String,
    /// The `signals` CEL map; `None` when no rule reads signals.
    pub signals: Option<Map<String, Value>>,
    /// The content facts the rules read (`ogr_core::facts`), bound as
    /// top-level variables.
    pub facts: Map<String, Value>,
    pub max_depth: usize,
}

impl EvalInput {
    pub fn scope_chain(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        // Primary first. Keep the scalar CEL identity stable while expanding eligibility.
        for (scope, primary, others) in [
            ("virtual_key", &self.virtual_key_id, &[][..]),
            ("user", &self.user_id, &[][..]),
            ("team", &self.team_id, self.team_ids.as_slice()),
            ("customer", &self.customer_id, self.customer_ids.as_slice()),
        ] {
            let mut seen = BTreeSet::new();
            for id in std::iter::once(primary).chain(others) {
                if !id.is_empty() && seen.insert(id) {
                    out.push((scope.to_string(), id.clone()));
                }
            }
        }
        out.push(("global".into(), String::new()));
        out
    }

    pub fn variables(
        &self,
        provider: &str,
        model: &str,
        cap: (f64, f64, f64),
    ) -> Map<String, Value> {
        let lower = |m: &HashMap<String, String>| -> Map<String, Value> {
            m.iter()
                .map(|(k, v)| (k.to_lowercase(), json!(v)))
                .collect()
        };
        let mut v = Map::new();
        v.insert("model".into(), json!(model));
        v.insert("provider".into(), json!(provider));
        v.insert("request_type".into(), json!(self.request_type));
        v.insert("headers".into(), Value::Object(lower(&self.headers)));
        v.insert("params".into(), Value::Object(lower(&self.params)));
        v.insert("virtual_key_id".into(), json!(self.virtual_key_id));
        v.insert("virtual_key_name".into(), json!(self.virtual_key_name));
        v.insert("user_id".into(), json!(self.user_id));
        v.insert("team_id".into(), json!(self.team_id));
        v.insert("team_name".into(), json!(self.team_name));
        v.insert("customer_id".into(), json!(self.customer_id));
        v.insert("customer_name".into(), json!(self.customer_name));
        v.insert("budget_used".into(), json!(cap.0));
        v.insert("tokens_used".into(), json!(cap.1));
        v.insert("request".into(), json!(cap.2));
        v.insert(
            "complexity_tier".into(),
            json!(self.complexity_tier.clone().unwrap_or_default()),
        );
        v.insert("routing_rule".into(), json!(self.routing_rule));
        if let Some(s) = &self.signals {
            v.insert("signals".into(), Value::Object(s.clone()));
        }
        for (k, f) in &self.facts {
            v.insert(k.clone(), f.clone());
        }
        v
    }
}

#[cfg(test)]
#[path = "tests_decisions.rs"]
mod tests_decisions;
