//! Selection among a model router's candidates and the answer side (design
//! note `docs/design/vllm-sr-port.md`, P3a).
//!
//! - `multi_factor` routers: [`Governance::select_multi_factor`] scores the
//!   candidates on the request path from `ArcSwap` loads and atomics (the
//!   catalog's prices, the adaptive router's latency, the router's in-flight
//!   counters) and the user-set quality.
//! - `escalate` routers: [`Governance::plan_escalation`] orders the
//!   candidates, routes the request to the first and leaves the rest of the
//!   plan in `ctx.values[ESCALATE_KEY]` for the `ogr-looper` plugin.
//! - The response stage: [`Governance::ask_answer`] asks the response-stage
//!   signals about an answer, with any other questions about the same answer
//!   (the escalate check, the `system-one` guardrail's output questions), in
//!   one System-1 call per model.

use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use ogr_core::Context;
use ogr_core::system_one::{AnswerContext, PlannedCall, fingerprint};
use ogr_schemas::decision::{
    DecisionInput, DecisionQuestion, DecisionRequest, DecisionResponse, DecisionText, DecisionType,
};
use ogr_schemas::{ChatRequest, OgrError, RequestType, Usage, split_model};
use serde_json::{Map, Value, json};

use crate::complexity::Spend;
use crate::modelrouter::{self, Router};
use crate::{Governance, Snapshot, affinity, refuse, signals};

/// `log_metadata` key of a `multi_factor` or `escalate` router's choice.
pub const SELECTION_LOG_KEY: &str = "ogr_selection";
/// Name of the escalate check's question.
pub const CHECK_QUESTION: &str = "escalate:check";
/// Routing engine name of the answer side in the trail.
pub const ENGINE: &str = "answers";

/// Decrements a candidate's in-flight count when the request ends (its
/// context is dropped).
struct Inflight(Arc<AtomicI64>);

impl Drop for Inflight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Count a request in a candidate's in-flight load (`multi_factor`) until it ends.
pub(crate) fn track_inflight(ctx: &mut Context, c: &modelrouter::Candidate) {
    c.inflight.fetch_add(1, Ordering::Relaxed);
    ctx.guards.push(Arc::new(Inflight(c.inflight.clone())));
}

/// Input tokens of a request, roughly (4 bytes a token), for pricing it.
pub fn estimate_input_tokens(req: &ChatRequest) -> u64 {
    let bytes: usize = req
        .messages
        .iter()
        .map(|m| match &m.content {
            Some(ogr_schemas::MessageContent::Text(t)) => t.len(),
            Some(ogr_schemas::MessageContent::Parts(p)) => p
                .iter()
                .map(|p| p.text.as_ref().map_or(0, String::len))
                .sum(),
            None => 0,
        })
        .sum();
    (bytes as u64).div_ceil(4).max(1)
}

/// The question the escalate check asks: vLLM Semantic Router's
/// `answer_check` preset, or the refusal predicate.
pub fn check_question(accept: ogr_signals::escalate::Accept) -> DecisionQuestion {
    match accept {
        ogr_signals::escalate::Accept::Refusal => {
            ogr_core::system_one::refusal_question(CHECK_QUESTION)
        }
        ogr_signals::escalate::Accept::AnswerCheck { .. } => {
            let p = ogr_signals::presets::lookup(
                ogr_signals::presets::ANSWER_CHECK,
                ogr_signals::presets::Stage::Response,
            )
            .expect("a catalog preset");
            DecisionQuestion {
                kind: DecisionType::Predicate,
                name: Some(CHECK_QUESTION.into()),
                instructions: Some(DecisionText::new(p.instructions)),
                ..Default::default()
            }
        }
    }
}

fn meta(ctx: &mut Context) -> &mut Map<String, Value> {
    let v = ctx
        .values
        .entry("log_metadata".to_string())
        .or_insert_with(|| json!({}));
    if !v.is_object() {
        *v = json!({});
    }
    v.as_object_mut().unwrap()
}

/// What one answer-side call returned.
#[derive(Debug, Default)]
pub struct Asked {
    /// The answers of the extra questions (the escalate check), when asked.
    pub extra: Option<Result<DecisionResponse, String>>,
}

impl Governance {
    fn engine_arc(&self) -> Option<Arc<ogr_core::Engine>> {
        self.engine.get().and_then(Weak::upgrade)
    }

    /// The request cost of `(provider, model)` at `input` and `output`
    /// tokens, from the catalog (`None`: unpriced).
    fn candidate_cost(
        &self,
        ctx: &Context,
        provider: &str,
        model: &str,
        key_id: Option<&str>,
        input: u64,
        output: u64,
    ) -> Option<f64> {
        let q = self.cost_query(
            ctx.virtual_key_id.as_deref(),
            ctx.user.as_deref(),
            key_id,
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
        self.cost_for(&q, &usage)
    }

    fn candidate_route(c: &modelrouter::Candidate, provider: &str) -> (String, String) {
        let p = c.target.provider.clone().unwrap_or_else(|| provider.into());
        let m = c.target.model.clone().unwrap_or_default();
        (p, m)
    }

    /// Choose a `multi_factor` router's candidate: its key, or `None` without
    /// candidates. Refuses the request (503) when every candidate is excluded
    /// and the router's policy is `fail`.
    pub(crate) fn select_multi_factor(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        router: &Router,
        config: &ogr_signals::selection::Config,
        expected_output_tokens: u64,
        provider: &str,
    ) -> Result<Option<String>, OgrError> {
        if router.candidates.is_empty() {
            return Ok(None);
        }
        let input = estimate_input_tokens(req);
        let engine = self.engine_arc();
        let factors: Vec<ogr_signals::selection::Factors> = router
            .candidates
            .iter()
            .map(|c| {
                let (p, m) = Self::candidate_route(c, provider);
                ogr_signals::selection::Factors {
                    quality: c.quality,
                    latency_ms: engine.as_ref().and_then(|e| e.model_latency_ms(&p, &m)),
                    cost: self.candidate_cost(
                        ctx,
                        &p,
                        &m,
                        c.target.key_id.as_deref(),
                        input,
                        expected_output_tokens,
                    ),
                    load: c.inflight.load(Ordering::Relaxed).max(0) as f64,
                }
            })
            .collect();
        let chosen = match ogr_signals::selection::select(config, &factors) {
            Ok(s) => s,
            Err(e) => {
                affinity::push_log(
                    ctx,
                    modelrouter::ENGINE,
                    format!("Model router '{}': {e}", router.name),
                );
                return Err(refuse(
                    503,
                    "no_eligible_candidates",
                    format!("model router '{}': {e}", router.name),
                ));
            }
        };
        publish_route_scores(
            ctx,
            router,
            provider,
            chosen
                .scores
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.map(|s| (i, s))),
        );
        let c = &router.candidates[chosen.index];
        let scores: Map<String, Value> = router
            .candidates
            .iter()
            .zip(&chosen.scores)
            .zip(&factors)
            .map(|((c, s), f)| {
                (
                    c.route.clone(),
                    json!({"score": s, "quality": f.quality, "latency_ms": f.latency_ms, "cost": f.cost, "load": f.load}),
                )
            })
            .collect();
        affinity::push_log(
            ctx,
            modelrouter::ENGINE,
            format!(
                "Model router '{}' {} → {} (confidence {:.2})",
                router.name, chosen.reason, c.route, chosen.confidence
            ),
        );
        meta(ctx).insert(
            SELECTION_LOG_KEY.into(),
            json!({
                "router": router.name,
                "method": "multi_factor",
                "chosen": c.route,
                "confidence": chosen.confidence,
                "reason": chosen.reason,
                "input_tokens": input,
                "candidates": scores,
            }),
        );
        Ok(Some(c.key.clone()))
    }

    /// Whether the request's virtual key may use `provider/model` (its own
    /// provider policy and its access profiles; a request without a key, or
    /// in a project, is not checked here).
    fn route_allowed(&self, ctx: &Context, snap: &Snapshot, provider: &str, model: &str) -> bool {
        let Some(vk) = ctx
            .virtual_key_id
            .as_deref()
            .and_then(|id| snap.vks_by_id.get(id))
        else {
            return true;
        };
        if crate::projects::of_ctx(snap, ctx).is_some() {
            return true;
        }
        let owned = snap.principal_of_vk(vk);
        let principal = snap.resolve(&owned);
        let from_profiles = principal.profile_provider_configs();
        let own: &[ogr_framework::configstore::VkProviderConfig] = if principal.governed {
            &[]
        } else {
            &vk.provider_configs
        };
        let allow_all =
            (!principal.governed && vk.allow_all_providers) || principal.any_allow_all_providers();
        let pcs: Vec<_> = own.iter().chain(from_profiles.iter()).collect();
        if provider.is_empty() {
            return allow_all || pcs.iter().any(|pc| snap.allows_model(pc, model));
        }
        let matching: Vec<_> = pcs.iter().filter(|pc| pc.provider == provider).collect();
        if matching.is_empty() {
            return allow_all;
        }
        principal.any_allow_all_providers()
            || matching.iter().any(|pc| snap.allows_model(pc, model))
    }

    /// Plan an `escalate` router's escalation: the candidates in order (those
    /// the virtual key may not use left out), the request routed to the
    /// first, the rest in `ctx.values[ESCALATE_KEY]`. Returns the first's key.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_escalation(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        router: &Router,
        config: &ogr_signals::escalate::Config,
        block: &Value,
        provider: &str,
        snap: &Snapshot,
    ) -> Option<String> {
        let input = estimate_input_tokens(req);
        let costs: Vec<Option<f64>> = router
            .candidates
            .iter()
            .map(|c| {
                let (p, m) = Self::candidate_route(c, provider);
                self.candidate_cost(
                    ctx,
                    &p,
                    &m,
                    c.target.key_id.as_deref(),
                    input,
                    modelrouter::DEFAULT_EXPECTED_OUTPUT_TOKENS,
                )
            })
            .collect();
        let mut order = Vec::new();
        for i in ogr_signals::escalate::order(config.order, &costs) {
            let c = &router.candidates[i];
            let (p, m) = Self::candidate_route(c, provider);
            if self.route_allowed(ctx, snap, &p, &m) {
                order.push(i);
            } else {
                affinity::push_log(
                    ctx,
                    modelrouter::ENGINE,
                    format!(
                        "Model router '{}': escalation skips {}: not allowed for this virtual key",
                        router.name, c.route
                    ),
                );
            }
        }
        let (&first, rest) = order.split_first()?;
        let next: Vec<Value> = rest
            .iter()
            .map(|&i| {
                let c = &router.candidates[i];
                let (p, m) = Self::candidate_route(c, provider);
                let route = if p.is_empty() { m } else { format!("{p}/{m}") };
                json!({
                    "key": c.key,
                    "route": route,
                    "key_id": c.target.key_id,
                    "fallbacks": c.fallbacks.iter().map(|f| {
                        json!({"route": format!("{}/{}", f.provider, f.model), "key_id": f.key_id})
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        let model = block
            .get("model")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| self.system_one_model());
        ctx.values.insert(
            modelrouter::ESCALATE_KEY.into(),
            json!({
                "router": router.name,
                "router_id": router.id,
                "first": router.candidates[first].route,
                "next": next,
                "accept": block.get("accept").cloned().unwrap_or(Value::Null),
                "check": config.accept.kind(),
                "on_error": if config.on_error == ogr_signals::escalate::OnError::Fail { "fail" } else { "last_attempt" },
                "model": model,
                "timeout_ms": block.get("timeout_ms").cloned().unwrap_or(Value::Null),
            }),
        );
        affinity::push_log(
            ctx,
            modelrouter::ENGINE,
            format!(
                "Model router '{}' escalates over {} candidate(s), {} first",
                router.name,
                order.len(),
                router.candidates[first].route
            ),
        );
        Some(router.candidates[first].key.clone())
    }

    /// A `targets` router's candidate scores: its choice's probability per
    /// candidate (the signal's record), as route scores.
    pub(crate) fn publish_choice_scores(
        &self,
        ctx: &mut Context,
        router: &Router,
        signal: &str,
        provider: &str,
    ) {
        let Some(probs) = ctx
            .values
            .get("log_metadata")
            .and_then(|m| m.get(signals::LOG_KEY))
            .and_then(|m| m.get(signal))
            .and_then(|r| r.get("probabilities"))
            .and_then(Value::as_object)
            .cloned()
        else {
            return;
        };
        let scores = router
            .candidates
            .iter()
            .enumerate()
            .filter_map(|(i, c)| probs.get(&c.key).and_then(Value::as_f64).map(|p| (i, p)));
        publish_route_scores(ctx, router, provider, scores);
    }

    /// Whether a response-stage signal is to be asked about this request's
    /// answer: one atomic load when none exists.
    pub fn answers_live(&self) -> bool {
        self.response_live.load(Ordering::Relaxed) && !self.answer_signals().is_empty()
    }

    /// The response-stage signals worth asking (lazy, like the request
    /// stage): those an output guardrail reads (a rule condition or a
    /// detector) and those marked `always_ask` (for the logs). Routing never
    /// reads them, and the escalate check asks its own question.
    pub fn answer_signals(&self) -> Vec<Arc<signals::Signal>> {
        if !self.response_live.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let set = self.signals.load_full();
        let read = self.guardrail_signals();
        set.response_signals()
            .iter()
            .filter(|s| s.always_ask || read.iter().any(|n| *n == s.name))
            .cloned()
            .collect()
    }

    /// The question planner (the guardrails), for output-phase sharing.
    pub fn question_planner(&self) -> Option<Arc<dyn ogr_core::system_one::QuestionPlanner>> {
        self.planner.get().cloned()
    }

    /// Charge System-1 or model calls made for a request (escalation
    /// attempts that were not served, answer-side checks) to its budgets.
    pub fn charge_spend(&self, ctx: &mut Context, engine: &str, spend: &[Spend]) {
        self.charge_classifier(ctx, engine, spend);
    }

    /// The response stage: ask the response-stage signals (when `signals` is
    /// set), the guardrails' output questions on the same model and answer,
    /// and `extra` questions on `extra_model`, about one answer: one call per
    /// model. Signal answers are published (`signals.<name>`, the log's
    /// `ogr_signals` with `stage: response`), guardrail answers are shared
    /// (`system_one.answers`), and everything is charged. Fails open.
    pub async fn ask_answer(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        answer: &AnswerContext,
        signals_too: bool,
        extra: Option<(String, Vec<DecisionQuestion>, Duration)>,
    ) -> Asked {
        let default = self.system_one_model();
        let wanted: Vec<Arc<signals::Signal>> = if signals_too {
            self.answer_signals()
        } else {
            Vec::new()
        };
        // One call per model: (model, signals, questions, timeout).
        struct Call {
            model: String,
            signals: Vec<Arc<signals::Signal>>,
            questions: Vec<DecisionQuestion>,
            /// Guardrail questions: (name, fingerprint).
            shared: Vec<(String, String)>,
            /// Guardrail questions a signal asks word for word: (name, fp, signal question).
            merged: Vec<(String, String, String)>,
            timeout: Duration,
        }
        let mut calls: Vec<Call> = Vec::new();
        let call_for = |calls: &mut Vec<Call>, model: &str| -> usize {
            match calls.iter().position(|c| c.model == model) {
                Some(i) => i,
                None => {
                    calls.push(Call {
                        model: model.to_string(),
                        signals: vec![],
                        questions: vec![],
                        shared: vec![],
                        merged: vec![],
                        timeout: Duration::ZERO,
                    });
                    calls.len() - 1
                }
            }
        };
        for s in &wanted {
            let m = s.model_or(&default).to_string();
            let i = call_for(&mut calls, &m);
            calls[i].timeout = calls[i].timeout.max(s.timeout(&m));
            calls[i].questions.extend(s.questions());
            calls[i].signals.push(s.clone());
        }
        let extra_at = extra.map(|(m, qs, t)| {
            let i = call_for(&mut calls, &m);
            calls[i].timeout = calls[i].timeout.max(t);
            calls[i].questions.extend(qs);
            i
        });
        // Output guardrail questions on the same model and answer ride along.
        let texts = answer.texts();
        let planned: Vec<PlannedCall> = match self.planner.get() {
            Some(p) if !calls.is_empty() => p.plan_output(ctx, req, answer),
            _ => Vec::new(),
        };
        let known = ctx
            .values
            .get(ogr_core::system_one::ANSWERS_KEY)
            .and_then(Value::as_object)
            .cloned();
        for p in planned.iter().filter(|p| p.texts == texts) {
            let Some(i) = calls.iter().position(|c| c.model == p.model) else {
                continue;
            };
            for q in &p.questions {
                let Some(name) = q.name.clone() else { continue };
                // Already answered about this answer (an earlier call on it).
                if ogr_core::system_one::take_answer(known.as_ref(), &p.model, &texts, q).is_some()
                {
                    continue;
                }
                let fp = fingerprint(&p.model, &texts, q);
                let c = &mut calls[i];
                let same = c.signals.iter().find(|s| {
                    s.kind == DecisionType::Predicate
                        && q.kind == DecisionType::Predicate
                        && s.question.instructions == q.instructions
                        && s.question.criteria == q.criteria
                });
                match same {
                    Some(s) => {
                        c.merged
                            .push((name, fp, s.question.name.clone().unwrap_or_default()))
                    }
                    None if !c.shared.iter().any(|(n, _)| *n == name) => {
                        c.shared.push((name, fp));
                        c.questions.push(q.clone());
                    }
                    None => {}
                }
            }
        }
        let Some(engine) = self.engine_arc() else {
            return Asked {
                extra: extra_at.map(|_| Err("gateway engine unavailable".to_string())),
            };
        };
        let state = answer.state();
        let futs = calls.iter().map(|c| {
            ask_one(
                engine.clone(),
                c.model.clone(),
                state.clone(),
                c.questions.clone(),
                c.timeout,
            )
        });
        let results = futures::future::join_all(futs).await;
        let mut map = ctx
            .values
            .get(signals::CTX_KEY)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut records = Map::new();
        let mut spend_all = Vec::new();
        let mut extra_out = None;
        for (i, (c, (out, spend, latency))) in calls.iter().zip(results).enumerate() {
            spend_all.extend(spend);
            for s in &c.signals {
                let (a, err) = match &out {
                    Ok(r) => (signals::read(s, r), None),
                    Err(e) => (signals::Answer::unknown(e.clone()), Some(e.as_str())),
                };
                signals::publish(&mut map, s, &a);
                let mut rec = signals::record(&a, &c.model, latency, err);
                rec["stage"] = json!("response");
                records.insert(s.name.clone(), rec);
            }
            if let Ok(r) = &out {
                for (name, fp) in &c.shared {
                    if let Some(a) = r.answer(name) {
                        ogr_core::system_one::put_answer(&mut ctx.values, name, &c.model, fp, a);
                    }
                }
                for (name, fp, from) in &c.merged {
                    if let Some(mut a) = r.answer(from).cloned() {
                        a.name = Some(name.clone());
                        ogr_core::system_one::put_answer(&mut ctx.values, name, &c.model, fp, &a);
                    }
                }
            }
            if extra_at == Some(i) {
                extra_out = Some(out);
            }
        }
        if !records.is_empty() {
            ctx.values
                .insert(signals::CTX_KEY.into(), Value::Object(map));
            let slot = meta(ctx)
                .entry(signals::LOG_KEY)
                .or_insert_with(|| json!({}));
            if let Some(o) = slot.as_object_mut() {
                o.extend(records);
            }
            affinity::push_engine_used(ctx, signals::ENGINE);
        }
        self.charge_classifier(ctx, ENGINE, &spend_all);
        Asked { extra: extra_out }
    }

    /// Ask a response-stage signal about a sample answer (`POST
    /// /api/routing/signals/…/test` with `answer`): nothing is published or
    /// charged.
    pub async fn test_answer_signal(
        &self,
        sig: &signals::Signal,
        req: &ChatRequest,
        answer: &str,
    ) -> Value {
        let mut parts = ogr_core::system_one::request_parts(req);
        parts.push(("assistant".into(), answer.to_string()));
        let ctx = AnswerContext {
            parts,
            signals: Map::new(),
        };
        let default = self.system_one_model();
        let model = sig.model_or(&default).to_string();
        let (out, _, latency) = match self.engine_arc() {
            Some(e) => {
                ask_one(
                    e,
                    model.clone(),
                    ctx.state(),
                    sig.questions(),
                    sig.timeout(&model),
                )
                .await
            }
            None => (Err("gateway engine unavailable".into()), vec![], 0),
        };
        let (a, err) = match &out {
            Ok(r) => (signals::read(sig, r), None),
            Err(e) => (signals::Answer::default(), Some(e.clone())),
        };
        let mut v = signals::record(&a, &model, latency, err.as_deref());
        v["name"] = json!(sig.name);
        v["known"] = json!(a.value.is_some());
        v["stage"] = json!("response");
        v
    }
}

/// Publish candidates' scores (higher is better) by the route a request is
/// sent to (`provider/model`), for the session switch margin
/// (`signals_session::ROUTE_SCORES_KEY`). Every candidate scored, not only
/// the chosen one.
fn publish_route_scores(
    ctx: &mut Context,
    router: &Router,
    provider: &str,
    scores: impl Iterator<Item = (usize, f64)>,
) {
    let mut out = Map::new();
    for (i, s) in scores {
        let Some(c) = router.candidates.get(i) else {
            continue;
        };
        let (p, m) = Governance::candidate_route(c, provider);
        let route = if p.is_empty() { m } else { format!("{p}/{m}") };
        out.insert(route, json!(s));
    }
    if !out.is_empty() {
        ctx.values.insert(
            crate::signals_session::ROUTE_SCORES_KEY.into(),
            Value::Object(out),
        );
    }
}

/// One decision call about an answer state, bypassing the plugin chain
/// (emulated on a chat model). Never fails: errors are in the result.
async fn ask_one(
    engine: Arc<ogr_core::Engine>,
    model: String,
    state: Value,
    questions: Vec<DecisionQuestion>,
    timeout: Duration,
) -> (Result<DecisionResponse, String>, Vec<Spend>, u64) {
    let timeout = if timeout.is_zero() {
        crate::complexity::decision_timeout(model.split('/').next().unwrap_or(""))
    } else {
        timeout
    };
    let started = Instant::now();
    let mut dctx = Context::new(RequestType::Decision);
    dctx.values
        .insert(ogr_core::EMULATE_DECISION_KEY.into(), json!(true));
    dctx.values.insert("ogr_internal".into(), json!("answers"));
    let (p, m) = match split_model(&model) {
        (Some(p), m) => (p.to_string(), m.to_string()),
        (None, m) => (String::new(), m.to_string()),
    };
    let req = DecisionRequest {
        model: model.clone(),
        input: DecisionInput::Structured(state),
        questions,
        ..Default::default()
    };
    let out = match tokio::time::timeout(timeout, engine.decision_unhooked(&mut dctx, req)).await {
        Err(_) => Err(format!("timed out after {timeout:?}")),
        Ok(Err(e)) => Err(e.error.message.clone()),
        Ok(Ok(r)) => Ok(r),
    };
    let spend = match &out {
        Ok(r) => Spend::of(&dctx, (&p, &m), "decisions", r.usage.clone()),
        Err(_) => Vec::new(),
    };
    (out, spend, started.elapsed().as_millis() as u64)
}
