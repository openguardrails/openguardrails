//! Ported from vLLM Semantic Router `src/semantic-router/pkg/looper`
//! (escalate.go, escalate_execute.go) (Apache-2.0) at 42578dd5b;
//! re-implemented in Rust, changes: a gateway plugin instead of a loop around
//! the extproc client; the answer is checked in the same System-1 call as the
//! response-stage signals and the `system-one` guardrail's output questions;
//! a check error or a model error follows `on_error`; candidates the virtual
//! key may not use were dropped when the plan was made; a streamed request is
//! held back while an escalation is planned and replaced with the served
//! answer as a simulated stream.
//! Copyright 2025 vLLM Semantic Router.
//!
//! The `ogr-looper` plugin: the answer side of model routing (design note
//! `docs/design/vllm-sr-port.md`, P3a).
//!
//! - **Escalation.** An `escalate` model router routed the request to its
//!   first candidate and left the rest in `ctx.values[ESCALATE_KEY]`. Once
//!   that model answers, the System-1 model checks the answer
//!   (`answer_check` with a threshold, or "did it refuse?"); when the check
//!   fails, the next candidate answers the same request, and so on. The last
//!   candidate's answer is served unchecked. Earlier answers are charged to
//!   the request's budgets; the served one is charged as usual.
//! - **Response-stage signals.** Signals with `stage: response` are asked
//!   about the answer (with the check, in one call per model) and published
//!   in `signals.<name>` for the guardrails' output conditions and the log.
//!
//! The plugin is last in the chain, so its post-hook runs first: the
//! guardrails and the log see the served answer. Without a plan and without
//! response-stage signals it does nothing (one map lookup, one atomic load).

use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ogr_core::plugin::{Plugin, StreamDecision, StreamUse};
use ogr_core::system_one::AnswerContext;
use ogr_core::{Context, Engine};
use ogr_governance::Governance;
use ogr_governance::answers::{CHECK_QUESTION, check_question};
use ogr_governance::complexity::Spend;
use ogr_governance::modelrouter::ESCALATE_KEY;
use ogr_schemas::{ChatRequest, ChatResponse, OgrError};
use ogr_signals::escalate::{Config, OnError, judge};
use serde_json::{Map, Value, json};

/// Plugin name.
pub const NAME: &str = "looper";
/// `log_metadata` key of an escalation's attempts.
pub const LOG_KEY: &str = "ogr_escalate";
/// Routing engine name in `routing_engines_used` and the trail.
pub const ENGINE: &str = "escalate";

pub struct Looper {
    governance: Arc<Governance>,
    engine: OnceLock<Weak<Engine>>,
}

/// What happened to an answer.
enum Outcome {
    /// Serve it as it is.
    Keep,
    /// Serve another model's answer.
    Replace(ChatResponse),
    /// Serve an error (`on_error: fail`).
    Fail(OgrError),
}

/// Who answered, for charging an answer that is not served.
struct Answered {
    provider: String,
    model: String,
    pricing_model: Option<String>,
    key_id: Option<String>,
}

impl Answered {
    fn of(ctx: &Context) -> Self {
        let s = |k: &str| ctx.values.get(k).and_then(Value::as_str).map(String::from);
        Self {
            provider: ctx.provider.clone().unwrap_or_default(),
            model: ctx.model.clone().unwrap_or_default(),
            pricing_model: s("pricing_model"),
            key_id: s("selected_key_id"),
        }
    }

    fn route(&self) -> String {
        if self.provider.is_empty() {
            self.model.clone()
        } else {
            format!("{}/{}", self.provider, self.model)
        }
    }

    fn spend(&self, resp: &ChatResponse) -> Vec<Spend> {
        resp.usage
            .clone()
            .map(|usage| Spend {
                provider: self.provider.clone(),
                model: self.pricing_model.clone().unwrap_or(self.model.clone()),
                mode: "chat",
                key_id: self.key_id.clone(),
                usage,
            })
            .into_iter()
            .collect()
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

fn push_log(ctx: &mut Context, msg: String) {
    ogr_governance::affinity::push_log(ctx, ENGINE, msg);
}

impl Looper {
    pub fn new(governance: Arc<Governance>) -> Arc<Self> {
        Arc::new(Self {
            governance,
            engine: OnceLock::new(),
        })
    }

    pub fn set_engine(&self, engine: Weak<Engine>) {
        let _ = self.engine.set(engine);
    }

    fn active(&self, ctx: &Context) -> bool {
        ctx.values.contains_key(ESCALATE_KEY) || self.governance.answers_live()
    }

    fn answer_of(ctx: &Context, req: &ChatRequest, resp: &ChatResponse) -> AnswerContext {
        let mut a = AnswerContext::of(req, resp);
        if let Some(Value::Object(m)) = ctx.values.get(ogr_governance::signals::CTX_KEY) {
            a.signals = m.clone();
        }
        a
    }

    /// Ask the next candidate. Its context is a copy of the request's,
    /// without the plan, its key pinned.
    async fn call(
        &self,
        ctx: &Context,
        req: &ChatRequest,
        next: &Value,
    ) -> Result<(ChatResponse, Context), OgrError> {
        let Some(engine) = self.engine.get().and_then(Weak::upgrade) else {
            return Err(OgrError::gateway(
                503,
                "service_unavailable",
                "gateway engine unavailable",
            ));
        };
        let mut route = next["route"].as_str().unwrap_or("").to_string();
        // A candidate without a provider stays on the request's.
        if !route.contains('/')
            && let Some(p) = &ctx.provider
        {
            route = format!("{p}/{route}");
        }
        let mut actx = ctx.clone();
        actx.values.remove(ESCALATE_KEY);
        // The candidate's route is a pin, not the catalog's default.
        actx.values
            .remove(ogr_governance::affinity::CATALOG_RESOLVED_KEY);
        actx.guards.clear();
        let mut pins = Map::new();
        if let Some(k) = next["key_id"].as_str() {
            pins.insert(route.clone(), json!(k));
        }
        let mut chain = Vec::new();
        for f in next["fallbacks"].as_array().into_iter().flatten() {
            let r = f["route"].as_str().unwrap_or("").to_string();
            if let Some(k) = f["key_id"].as_str() {
                pins.insert(r.clone(), json!(k));
            }
            chain.push(r);
        }
        if pins.is_empty() {
            actx.values.remove("pinned_keys");
        } else {
            actx.values
                .insert("pinned_keys".into(), Value::Object(pins));
        }
        let mut r = req.clone();
        r.model = route;
        r.fallbacks = (!chain.is_empty()).then_some(chain);
        let resp = engine.chat_unhooked(&mut actx, r).await?;
        Ok((resp, actx))
    }

    /// The answer side of one answer: the check (and escalation) when a plan
    /// exists, the response-stage signals something reads. The signals are
    /// asked about the served answer only: with the check when it is the
    /// last candidate's (served unchecked), else once it is served.
    async fn run(&self, ctx: &mut Context, req: &ChatRequest, first: &ChatResponse) -> Outcome {
        let signals_too = self.governance.answers_live();
        let Some(plan) = ctx.values.get(ESCALATE_KEY).cloned() else {
            if signals_too {
                let a = Self::answer_of(ctx, req, first);
                self.governance.ask_answer(ctx, req, &a, true, None).await;
            }
            return Outcome::Keep;
        };
        let config = Config::of(&plan);
        let model = plan["model"].as_str().unwrap_or_default().to_string();
        let timeout = Duration::from_millis(plan["timeout_ms"].as_u64().unwrap_or(0));
        let next: Vec<Value> = plan["next"].as_array().cloned().unwrap_or_default();
        let question = check_question(config.accept);
        let mut current: Option<ChatResponse> = None;
        let mut who = Answered::of(ctx);
        let mut attempts: Vec<Value> = Vec::new();
        let mut idx = 0;
        let mut failed: Option<OgrError> = None;
        let mut signals_asked = false;
        loop {
            let resp = current.as_ref().unwrap_or(first);
            let has_next = idx < next.len();
            let a = Self::answer_of(ctx, req, resp);
            let extra = has_next.then(|| (model.clone(), vec![question.clone()], timeout));
            let started = Instant::now();
            // Without a next candidate this answer is served as it is.
            let asked = self
                .governance
                .ask_answer(ctx, req, &a, signals_too && !has_next, extra)
                .await;
            if !has_next {
                signals_asked = signals_too;
                attempts.push(json!({"route": who.route(), "served": true}));
                break;
            }
            let p = match &asked.extra {
                Some(Ok(r)) => r
                    .answer(CHECK_QUESTION)
                    .and_then(|a| a.probability)
                    .ok_or_else(|| "the check was not answered".to_string()),
                Some(Err(e)) => Err(e.clone()),
                None => Err("the check was not asked".to_string()),
            };
            let latency = started.elapsed().as_millis() as u64;
            let p = match p {
                Ok(p) => p,
                Err(e) => {
                    attempts.push(json!({"route": who.route(), "error": e, "latency_ms": latency}));
                    push_log(ctx, format!("Escalation check failed: {e}"));
                    if config.on_error == OnError::Fail {
                        failed = Some(OgrError::gateway(
                            502,
                            "escalation_check_failed",
                            format!("the answer check failed: {e}"),
                        ));
                    } else {
                        attempts.last_mut().unwrap()["served"] = json!(true);
                    }
                    break;
                }
            };
            let (score, threshold, accepted) = judge(config.accept, p);
            attempts.push(json!({
                "route": who.route(), "score": score, "threshold": threshold,
                "accepted": accepted, "latency_ms": latency,
            }));
            if accepted {
                attempts.last_mut().unwrap()["served"] = json!(true);
                break;
            }
            // Escalate: the next candidate that answers.
            let mut got = None;
            while idx < next.len() {
                let n = &next[idx];
                idx += 1;
                match self.call(ctx, req, n).await {
                    Ok(x) => {
                        got = Some(x);
                        break;
                    }
                    Err(e) => {
                        let route = n["route"].as_str().unwrap_or("").to_string();
                        push_log(
                            ctx,
                            format!("Escalation to {route} failed: {}", e.error.message),
                        );
                        attempts.push(json!({"route": route, "error": e.error.message}));
                        if config.on_error == OnError::Fail {
                            failed = Some(e);
                            break;
                        }
                    }
                }
            }
            if failed.is_some() {
                break;
            }
            let Some((resp2, actx)) = got else {
                // No candidate answered: the last answer judged is served.
                if let Some(a) = attempts
                    .iter_mut()
                    .rev()
                    .find(|a| a.get("accepted").is_some())
                {
                    a["served"] = json!(true);
                }
                break;
            };
            // The answer that is not served is still paid for.
            let spend = who.spend(current.as_ref().unwrap_or(first));
            self.governance.charge_spend(ctx, ENGINE, &spend);
            push_log(
                ctx,
                format!(
                    "Escalation: {} failed the {} check ({score:.2} < {threshold:.2}); escalating",
                    who.route(),
                    config.accept.kind()
                ),
            );
            who = Answered::of(&actx);
            ctx.provider = actx.provider.clone();
            ctx.model = actx.model.clone();
            ctx.fallback_index = actx.fallback_index;
            for k in ["pricing_model", "selected_key_id", "selected_key_name"] {
                match actx.values.get(k) {
                    Some(v) => ctx.values.insert(k.into(), v.clone()),
                    None => ctx.values.remove(k),
                };
            }
            current = Some(resp2);
        }
        if signals_too && !signals_asked && failed.is_none() {
            let a = Self::answer_of(ctx, req, current.as_ref().unwrap_or(first));
            self.governance.ask_answer(ctx, req, &a, true, None).await;
        }
        let served = who.route();
        let escalated = current.is_some();
        meta(ctx).insert(
            LOG_KEY.into(),
            json!({
                "router": plan["router"],
                "check": config.accept.kind(),
                "attempts": attempts,
                "served": if failed.is_some() { Value::Null } else { json!(served) },
                "escalated": escalated,
            }),
        );
        ogr_governance::affinity::push_engine_used(ctx, ENGINE);
        if let Some(e) = failed {
            return Outcome::Fail(e);
        }
        match current {
            Some(r) => {
                push_log(ctx, format!("Escalation served {served}"));
                Outcome::Replace(r)
            }
            None => Outcome::Keep,
        }
    }
}

#[async_trait]
impl Plugin for Looper {
    fn name(&self) -> &str {
        NAME
    }

    fn stream_use(&self, ctx: &Context, _req: &ChatRequest) -> StreamUse {
        if self.active(ctx) {
            StreamUse::Full
        } else {
            StreamUse::None
        }
    }

    /// An escalation may replace the answer: the stream is held back while
    /// one is planned (upstream answers a streamed escalation the same way:
    /// the served answer is sent as a simulated stream).
    fn buffers_stream(&self, ctx: &Context, _req: &ChatRequest) -> bool {
        ctx.values.contains_key(ESCALATE_KEY)
    }

    async fn post_hook(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        if !self.active(ctx) {
            return Ok(());
        }
        let Ok(resp) = result.as_ref() else {
            return Ok(());
        };
        let resp = resp.clone();
        match self.run(ctx, req, &resp).await {
            Outcome::Keep => {}
            Outcome::Replace(r) => *result = Ok(r),
            Outcome::Fail(e) => *result = Err(e),
        }
        Ok(())
    }

    async fn on_stream_end(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<StreamDecision> {
        if !self.active(ctx) {
            return Ok(StreamDecision::Pass);
        }
        let Ok(resp) = result else {
            return Ok(StreamDecision::Pass);
        };
        Ok(match self.run(ctx, req, resp).await {
            Outcome::Keep => StreamDecision::Pass,
            Outcome::Replace(r) => StreamDecision::Replace(r),
            Outcome::Fail(e) => StreamDecision::Deny(e),
        })
    }
}

#[cfg(test)]
mod tests;
