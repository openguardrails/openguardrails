//! Gateway hooks: LLM input = `pre_hook`, LLM output = `post_hook` /
//! `on_stream_end`; MCP input = tool arguments before execution, MCP output =
//! tool result.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use ogr_core::system_one::AnswerContext;
use ogr_core::{Context, Engine, McpPlugin, McpPreOutcome, Plugin, PreHookOutcome, StreamDecision};
use ogr_schemas::{ChatRequest, ChatResponse, McpToolCall, McpToolResult, OgrError, split_model};
use serde_json::{Value, json};

use crate::cel::{AgentCallMeta, CelVars};
use crate::config::{Phase, Target};
use crate::content::{self, Segment};
use crate::decision::Decision;
use crate::engine::{self, EvalOutcome, Evaluation, GuardrailEngine, RuleFilter};
use crate::providers::ToolCallRef;
use crate::redact::Placeholders;

/// Set `ctx.values[SKIP_GUARDRAILS_KEY] = true` to bypass guardrails (internal
/// judge requests).
pub const SKIP_GUARDRAILS_KEY: &str = "ogr_skip_guardrails";

/// HTTP status for guardrail interventions (Bifrost uses 446).
pub const INTERVENTION_STATUS: u16 = 446;

pub struct GuardrailPlugin {
    engine: Arc<GuardrailEngine>,
    /// The gateway engine, used to let the model continue after a soft block.
    core: Weak<Engine>,
}

impl GuardrailPlugin {
    pub fn new(engine: Arc<GuardrailEngine>, core: Weak<Engine>) -> Self {
        Self { engine, core }
    }
}

/// Tells the governance plugin's signals stage which System-1 questions the
/// LLM input guardrails will ask, so it can ask them on its own call.
pub struct InputPlanner {
    engine: Arc<GuardrailEngine>,
}

impl InputPlanner {
    pub fn new(engine: Arc<GuardrailEngine>) -> Self {
        Self { engine }
    }
}

impl ogr_core::system_one::QuestionPlanner for InputPlanner {
    fn plan(&self, ctx: &Context, req: &ChatRequest) -> Vec<ogr_core::system_one::PlannedCall> {
        if skipped(ctx) || !self.engine.has_rules_for(Target::Llm) {
            return Vec::new();
        }
        let segments = content::request_segments(req);
        self.engine.plan_input(
            &llm_vars(ctx, req, &self.engine.facts_read()),
            &segments,
            &ctx.request_id,
        )
    }

    fn signals(&self) -> Vec<String> {
        self.engine.signals_read()
    }

    fn plan_output(
        &self,
        ctx: &Context,
        req: &ChatRequest,
        answer: &AnswerContext,
    ) -> Vec<ogr_core::system_one::PlannedCall> {
        if skipped(ctx) || !self.engine.has_answer_detectors() {
            return Vec::new();
        }
        self.engine.plan_output(
            &llm_vars(ctx, req, &self.engine.facts_read()),
            answer,
            &ctx.request_id,
        )
    }
}

/// What answer-side questions read about a response, with the request's
/// signal answers (a `fact_check` signal gates the hallucination detector).
fn answer_context(ctx: &Context, req: &ChatRequest, resp: &ChatResponse) -> AnswerContext {
    let mut a = AnswerContext::of(req, resp);
    if let Some(Value::Object(m)) = ctx.values.get("signals") {
        a.signals = m.clone();
    }
    a
}

/// How many times one request may be re-asked after soft-denied tool calls.
/// Key in `Context::values` holding the placeholder → original mapping of a
/// request redacted with `restore`: the values are put back in the answer.
pub const RESTORE_KEY: &str = "guardrail_restore";

const MAX_SOFT_DENY_ROUNDS: u64 = 3;
const SOFT_DENY_DEPTH_KEY: &str = "ogr_soft_block_depth";

fn save_restore(ctx: &mut Context, outcome: &EvalOutcome) {
    if outcome.redaction.restore.is_empty() {
        return;
    }
    let mapping = ctx
        .values
        .entry(RESTORE_KEY.into())
        .or_insert_with(|| json!({}));
    if let Some(map) = mapping.as_object_mut() {
        for (k, v) in &outcome.redaction.restore {
            map.insert(k.clone(), json!(v));
        }
    }
}

fn skipped(ctx: &Context) -> bool {
    ctx.values
        .get(SKIP_GUARDRAILS_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The guardrail intervention error.
pub fn intervention(outcome: &EvalOutcome) -> OgrError {
    let reason = outcome
        .reason
        .clone()
        .unwrap_or_else(|| "policy violation".into());
    let mut e = OgrError::gateway(
        INTERVENTION_STATUS,
        "guardrail_violation",
        format!("Request blocked by guardrails: {reason}"),
    )
    .with_code("guardrail_violation");
    let violations: Vec<Value> = outcome
        .results
        .iter()
        .filter(|r| r.enforced && r.decision.is_deny())
        .map(|r| {
            json!({
                "rule_id": r.rule_id,
                "rule_name": r.rule_name,
                "decision": r.decision,
                "reason": r.reason,
                "profiles": r.profiles.iter().filter(|p| p.decision.is_deny()).map(|p| json!({
                    "id": p.profile_id, "name": p.profile_name, "provider": p.provider,
                    "assessments": p.detections.iter().map(|d| d.category.clone()).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    e.extra_fields = Some(json!({
        "guardrails": {
            "validation_stage": outcome.phase,
            "target": outcome.target,
            "decision": outcome.decision,
            "violations": violations,
        }
    }));
    e
}

/// LLM rule variables, with the signals the governance stage answered
/// (`signals`, empty when none) and the content facts the rules read.
fn llm_vars(ctx: &Context, req: &ChatRequest, facts: &[&str]) -> CelVars {
    let (p, m) = split_model(&req.model);
    let provider = ctx
        .provider
        .clone()
        .or(p.map(String::from))
        .unwrap_or_default();
    let model = ctx.model.clone().unwrap_or_else(|| m.to_string());
    let mut vars = CelVars::llm(&crate::identity(ctx), &provider, &model, &req.extra);
    vars.0.insert(
        "signals".into(),
        ctx.values
            .get("signals")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    if !facts.is_empty() {
        vars.0.extend(ogr_core::facts::read(ctx, req, facts));
    }
    vars
}

/// Where a gateway evaluation came from, for findings.
fn agent_type(ctx: &Context) -> ogr_guardrails::risk::AgentType {
    use ogr_guardrails::risk::AgentType;
    // Only use gateway-resolved metadata. Policy configuration can pin
    // the profile independently of integrations and client input.
    ctx.values
        .get("agent_type")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or(match ctx.integration.as_deref() {
            Some("claude-code" | "codex" | "cursor") => AgentType::Coding,
            _ => AgentType::All,
        })
}

fn origin(ctx: &Context) -> ogr_guardrails::findings::Origin {
    let s = |k: &str| {
        ctx.values
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    ogr_guardrails::findings::Origin {
        surface: "gateway".into(),
        agent: s("virtual_key_name").or_else(|| ctx.user.clone()),
        session: s("session_id").or_else(|| {
            ctx.header("x-ogr-session-id")
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .map(str::to_owned)
        }),
        log_id: Some(ctx.request_id.clone()),
    }
}

impl GuardrailPlugin {
    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        ctx: &mut Context,
        target: Target,
        phase: Phase,
        matchers: Vec<(Target, CelVars)>,
        segments: &mut Vec<Segment>,
        tool_calls: Vec<ToolCallRef>,
        filter: RuleFilter,
        answer: Option<AnswerContext>,
        placeholders: &mut Placeholders,
    ) -> EvalOutcome {
        let outcome = self
            .engine
            .evaluate_with_placeholders(
                Evaluation {
                    target,
                    phase,
                    matchers,
                    segments,
                    tool_calls,
                    cwd: None,
                    request_key: ctx.request_id.clone(),
                    only_rule: None,
                    // The request's signals call may have answered the
                    // System-1 input questions already, and the answer side
                    // (`ogr-looper`) the output questions about the answer.
                    shared_answers: (target == Target::Llm)
                        .then(|| {
                            ctx.values
                                .get(ogr_core::system_one::ANSWERS_KEY)
                                .and_then(Value::as_object)
                                .cloned()
                        })
                        .flatten(),
                    answer,
                    origin: Some(origin(ctx)),
                },
                filter,
                placeholders,
            )
            .await;
        engine::record(&mut ctx.values, &outcome);
        outcome
    }

    /// Evaluate the current tool results before forwarding them to the LLM.
    /// Recover the name and arguments from the corresponding assistant call.
    async fn check_tool_results(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
        placeholders: &mut Placeholders,
    ) -> Option<PreHookOutcome> {
        use ogr_schemas::Role;
        let start = req
            .messages
            .iter()
            .rposition(|m| m.role == Role::Assistant)
            .map_or(0, |i| i + 1);
        let identity = crate::identity(ctx);
        for i in start..req.messages.len() {
            let msg = &req.messages[i];
            if !matches!(msg.role, Role::Tool | Role::Function) {
                continue;
            }
            let function = msg.tool_call_id.as_deref().and_then(|id| {
                req.messages[..start]
                    .iter()
                    .rev()
                    .flat_map(|m| m.tool_calls.iter().flatten())
                    .find(|c| c.id.as_deref() == Some(id))
                    .map(|c| &c.function)
            });
            let meta = AgentCallMeta {
                surface: "gateway".into(),
                agent: "gateway".into(),
                session: origin(ctx).session.unwrap_or_default(),
                cwd: String::new(),
                tool_name: function
                    .and_then(|f| f.name.clone())
                    .or_else(|| msg.name.clone())
                    .unwrap_or_default(),
                tool_input: function
                    .and_then(|f| f.arguments.as_deref())
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or(Value::Null),
            };
            let mut segments = content::message_segments(msg, i, 0);
            let outcome = self
                .run(
                    ctx,
                    Target::AgentTool,
                    Phase::Output,
                    vec![(Target::AgentTool, CelVars::agent_tool(&identity, &meta))],
                    &mut segments,
                    vec![],
                    RuleFilter::All,
                    None,
                    placeholders,
                )
                .await;
            match outcome.decision {
                Decision::SoftBlock => {
                    return Some(PreHookOutcome::ShortCircuit(refusal(
                        req,
                        &outcome,
                        "Tool result withheld",
                    )));
                }
                Decision::HardBlock | Decision::Ask => {
                    return Some(PreHookOutcome::Deny(intervention(&outcome)));
                }
                _ => {}
            }
            if outcome.redaction.runtime_changed {
                content::write_back_request(req, &segments);
            }
            save_restore(ctx, &outcome);
        }
        None
    }

    /// Whether answers are looked at: an LLM rule, or a tool call rule (for
    /// the tool calls an answer proposes).
    fn checks_answers(&self, ctx: &Context) -> bool {
        ctx.values.contains_key(RESTORE_KEY)
            || self.engine.has_rules_for(Target::Llm)
            || self.engine.has_tool_call_rules()
    }

    /// An LLM proposal is checked only against tool_call, including a
    /// proposal whose name happens to reference an MCP server.
    async fn check_proposed_calls(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        resp: &mut ChatResponse,
        outcome: &mut EvalOutcome,
    ) {
        if !self.engine.has_tool_call_rules() || !has_tool_calls(resp) {
            return;
        }
        let identity = crate::identity(ctx);
        // Never present untrusted tool arguments/results as user intent.
        let mut history = AnswerContext::default();
        for msg in req.messages.iter().rev() {
            if msg.role == ogr_schemas::Role::User {
                history.parts.push(("user".into(), msg.text_content()));
            } else if msg.role == ogr_schemas::Role::Assistant
                && let Some(calls) = &msg.tool_calls
            {
                history
                    .parts
                    .push(("assistant".into(), json!(calls).to_string()));
            }
            if history.parts.len() >= 10 {
                break;
            }
        }
        history.parts.reverse();
        // `run` records a decision per phase: keep the request's.
        let input_decision = ctx
            .values
            .get(engine::DEBUG_KEY)
            .and_then(|d| d.get("input_decision"))
            .cloned();
        for choice in &mut resp.choices {
            for tc in choice.message.tool_calls.iter_mut().flatten() {
                let function = &mut tc.function;
                let name = function.name.clone().unwrap_or_default();
                let mut args: Value = match function.arguments.as_deref() {
                    None | Some("") => json!({}),
                    Some(raw) => serde_json::from_str(raw).unwrap_or(Value::Null),
                };
                let mut call = ToolCallRef::agent(&name, args.clone());
                call.agent_type = agent_type(ctx);
                call.definition = req
                    .tools
                    .iter()
                    .flatten()
                    .filter_map(|t| t.function.as_ref())
                    .find(|f| f.name == name)
                    .map(|f| json!({"description":f.description,"schema":f.parameters}));
                let meta = AgentCallMeta {
                    surface: "gateway".into(),
                    agent: "gateway".into(),
                    session: origin(ctx).session.unwrap_or_default(),
                    cwd: String::new(),
                    tool_name: name.clone(),
                    tool_input: args.clone(),
                };
                let matchers = vec![(Target::AgentTool, CelVars::agent_tool(&identity, &meta))];
                let mut segments = content::json_segments(&args);
                let checked = self
                    .run(
                        ctx,
                        Target::AgentTool,
                        Phase::Input,
                        matchers,
                        &mut segments,
                        vec![call],
                        RuleFilter::All,
                        Some(history.clone()),
                        &mut Placeholders::default(),
                    )
                    .await;
                if checked.redaction.runtime_changed && !checked.decision.is_deny() {
                    content::write_back_json(&mut args, &segments);
                    function.arguments = Some(args.to_string());
                    outcome.redaction.runtime_changed = true;
                }
                if checked.decision > outcome.decision {
                    outcome.decision = checked.decision;
                    outcome.reason = checked.reason.clone();
                }
                outcome.results.extend(checked.results);
            }
        }
        if let Some(Value::Object(debug)) = ctx.values.get_mut(engine::DEBUG_KEY) {
            match input_decision {
                Some(d) => debug.insert("input_decision".into(), d),
                None => debug.remove("input_decision"),
            };
        }
    }

    /// Check a model's answer, then put back the values a `restore` policy
    /// redacted from the request. Returns whether the answer changed.
    async fn check_output(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        resp: &mut ChatResponse,
    ) -> Result<bool, OgrError> {
        // The output policies read the answer as the model wrote it, with the
        // placeholders: the values come back after them.
        let vars = llm_vars(ctx, req, &self.engine.facts_read());
        let mut segments = content::response_segments(resp);
        let calls: Vec<ToolCallRef> = content::proposed_tool_calls(resp)
            .into_iter()
            .map(|(n, a)| ToolCallRef::agent(&n, a))
            .collect();
        // What answer-side detectors (hallucination, refusal) read.
        let answer = self
            .engine
            .has_answer_detectors()
            .then(|| answer_context(ctx, req, resp));
        let monitor_answer = answer.clone();
        // Monitor-mode output rules never change the response: evaluate them in
        // the background and let the logging plugin attach their results.
        if self.engine.has_monitor_output_rules() {
            let engine = self.engine.clone();
            let (vars, mut segs, calls, key, from) = (
                vars.clone(),
                segments.clone(),
                calls.clone(),
                ctx.request_id.clone(),
                origin(ctx),
            );
            ogr_core::deferred::defer(&ctx.request_id, async move {
                let outcome = engine
                    .evaluate_filtered(
                        Evaluation {
                            target: Target::Llm,
                            phase: Phase::Output,
                            matchers: vec![(Target::Llm, vars)],
                            segments: &mut segs,
                            tool_calls: calls,
                            cwd: None,
                            request_key: key,
                            only_rule: None,
                            shared_answers: None,
                            answer: monitor_answer,
                            origin: Some(from),
                        },
                        RuleFilter::MonitorOnly,
                    )
                    .await;
                let mut values = std::collections::HashMap::new();
                engine::record(&mut values, &outcome);
                // Monitor results only add detections/judge calls: the enforced
                // decisions were already recorded inline and must not be overwritten.
                if let Some(Value::Object(dbg)) = values.get_mut(engine::DEBUG_KEY) {
                    dbg.remove("input_decision");
                    dbg.remove("output_decision");
                }
                values
            });
        }
        let outcome = self
            .run(
                ctx,
                Target::Llm,
                Phase::Output,
                vec![(Target::Llm, vars)],
                &mut segments,
                calls,
                RuleFilter::EnforceOnly,
                answer,
                &mut Placeholders::default(),
            )
            .await;
        let mut outcome = outcome;
        // Check exactly the arguments the agent will receive, after output
        // redaction and placeholder restoration. Never overwrite a tool edit.
        if outcome.redaction.runtime_changed {
            content::write_back_response(resp, &segments);
        }
        let restored = ctx
            .values
            .get(RESTORE_KEY)
            .is_some_and(|m| restore_response(resp, m));
        let prior = outcome.decision;
        if !prior.is_deny() {
            self.check_proposed_calls(ctx, req, resp, &mut outcome)
                .await;
        }
        // A permission denial stops the proposal, never retries the action.
        // A separate content block still stops the entire response.
        if prior < Decision::SoftBlock
            && outcome.decision == Decision::HardBlock
            && outcome
                .results
                .iter()
                .filter(|r| r.enforced && r.decision == Decision::HardBlock)
                .all(|r| {
                    r.profiles
                        .iter()
                        .any(|p| p.provider == "agent-action" && p.decision >= Decision::Ask)
                })
        {
            *resp = refusal(req, &outcome, "Tool call withheld");
            return Ok(true);
        }
        if outcome.decision == Decision::SoftBlock && has_tool_calls(resp) {
            // Let the model continue: answer each refused call with a tool
            // result explaining why, and return the model's next turn (itself
            // guarded). Agents behind the gateway keep working instead of
            // ending their turn on a refusal.
            if let Some(next) = self
                .continue_after_soft_block(ctx, req, resp, &outcome)
                .await
            {
                *resp = next;
            } else {
                soft_block_tool_calls(resp, &outcome);
            }
            return Ok(true);
        }
        if outcome.decision == Decision::SoftBlock {
            // A soft block on the answer: the agent reads why and goes on.
            *resp = refusal(req, &outcome, "The model's answer was withheld");
            return Ok(true);
        }
        if outcome.decision >= Decision::Ask {
            return Err(intervention(&outcome));
        }
        Ok(restored || outcome.redaction.runtime_changed)
    }
}

/// The answer a soft block gives instead of the model's: an ordinary
/// completion saying why, so an agent can adapt instead of failing.
fn refusal(req: &ChatRequest, outcome: &EvalOutcome, what: &str) -> ChatResponse {
    let reason = outcome
        .reason
        .clone()
        .unwrap_or_else(|| "blocked by policy".into());
    ChatResponse {
        id: format!("chatcmpl-ogr-{}", uuid::Uuid::new_v4().simple()),
        object: "chat.completion".into(),
        model: req.model.clone(),
        choices: vec![ogr_schemas::Choice {
            message: ogr_schemas::ChatMessage::text(
                ogr_schemas::Role::Assistant,
                format!(
                    "[OpenGuardrails] {what}: {reason}. Rephrase the request without what the policy names, or ask the user."
                ),
            ),
            finish_reason: Some("stop".into()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Put the values of a redacted request back in the answer: its text and the
/// arguments of the tool calls it makes. Returns whether anything changed.
fn restore_response(resp: &mut ChatResponse, mapping: &Value) -> bool {
    let Ok(mapping) =
        serde_json::from_value::<std::collections::BTreeMap<String, String>>(mapping.clone())
    else {
        return false;
    };
    if mapping.is_empty() {
        return false;
    }
    // Tool call arguments are JSON text: a value goes in as JSON string content.
    let escaped: std::collections::BTreeMap<String, String> = mapping
        .iter()
        .map(|(k, v)| {
            let quoted = serde_json::to_string(v).unwrap_or_default();
            let inner = quoted
                .strip_prefix('"')
                .and_then(|q| q.strip_suffix('"'))
                .unwrap_or(v);
            (k.clone(), inner.to_string())
        })
        .collect();
    let mut segments = content::response_segments(resp);
    let mut changed = false;
    for s in &mut segments {
        let map = match s.loc {
            content::Loc::ChoiceToolArgs { .. } => &escaped,
            _ => &mapping,
        };
        let text = ogr_guardrails::redact::restore(&s.text, map);
        if text != s.text {
            s.text = text;
            s.changed = true;
            changed = true;
        }
    }
    if changed {
        content::write_back_response(resp, &segments);
    }
    changed
}

impl GuardrailPlugin {
    async fn continue_after_soft_block(
        &self,
        ctx: &Context,
        req: &ChatRequest,
        resp: &ChatResponse,
        outcome: &EvalOutcome,
    ) -> Option<ChatResponse> {
        let depth = ctx
            .values
            .get(SOFT_DENY_DEPTH_KEY)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if depth >= MAX_SOFT_DENY_ROUNDS {
            return None;
        }
        let core = self.core.upgrade()?;
        let choice = resp.choices.first()?;
        let calls = choice
            .message
            .tool_calls
            .clone()
            .filter(|c| !c.is_empty())?;
        let reason = outcome
            .reason
            .clone()
            .unwrap_or_else(|| "blocked by policy".into());
        let mut follow = req.clone();
        follow.stream = None;
        let mut assistant = choice.message.clone();
        assistant.role = ogr_schemas::Role::Assistant;
        follow.messages.push(assistant);
        for (i, call) in calls.iter().enumerate() {
            let name = call.function.name.clone().unwrap_or_default();
            follow.messages.push(ogr_schemas::ChatMessage {
                role: ogr_schemas::Role::Tool,
                tool_call_id: Some(call.id.clone().unwrap_or_else(|| format!("call_{i}"))),
                content: Some(ogr_schemas::MessageContent::Text(format!(
                    "[OpenGuardrails] This {name} call was not executed: {reason}. \
                     Do not retry the same action; choose a safer alternative, or ask the user to approve it."
                ))),
                ..Default::default()
            });
        }
        let mut sub = Context::new(ogr_schemas::RequestType::ChatCompletion);
        sub.headers = ctx.headers.clone();
        sub.virtual_key = ctx.virtual_key.clone();
        // Without it the re-ask would be paid with a stored key.
        sub.caller_credential = ctx.caller_credential.clone();
        sub.integration = ctx.integration.clone();
        sub.values
            .insert(SOFT_DENY_DEPTH_KEY.into(), json!(depth + 1));
        sub.values
            .insert("ogr_internal".into(), json!("soft_block_continuation"));
        sub.values
            .insert("ogr_parent_request_id".into(), json!(ctx.request_id));
        match core.chat(&mut sub, follow).await {
            Ok(next) => Some(next),
            Err(e) => {
                tracing::warn!(error = %e.error.message, "soft-deny continuation failed; returning the refusal text");
                None
            }
        }
    }
}

fn has_tool_calls(resp: &ChatResponse) -> bool {
    resp.choices
        .iter()
        .any(|c| c.message.tool_calls.as_ref().is_some_and(|t| !t.is_empty()))
}

/// Soft block for agents behind the gateway (no hooks): drop the proposed tool
/// calls and answer with the reason, so the agent learns the action was
/// refused and can choose another approach instead of failing the request.
fn soft_block_tool_calls(resp: &mut ChatResponse, outcome: &EvalOutcome) {
    let reason = outcome
        .reason
        .clone()
        .unwrap_or_else(|| "blocked by policy".into());
    for c in &mut resp.choices {
        let Some(calls) = c.message.tool_calls.take().filter(|t| !t.is_empty()) else {
            continue;
        };
        let names: Vec<String> = calls
            .iter()
            .filter_map(|t| t.function.name.clone())
            .collect();
        // The original text is dropped: the deny may have come from its content.
        let notice = format!(
            "[OpenGuardrails] The tool call{} {} {} not executed: {reason}. \
             Do not retry the same action. Choose a safer alternative, or ask the user to approve it.",
            if names.len() == 1 { "" } else { "s" },
            names.join(", "),
            if names.len() == 1 { "was" } else { "were" },
        );
        c.message.content = Some(ogr_schemas::MessageContent::Text(notice));
        c.finish_reason = Some("stop".into());
    }
}

#[async_trait]
impl Plugin for GuardrailPlugin {
    fn name(&self) -> &str {
        "guardrails"
    }

    fn stream_use(&self, ctx: &Context, _req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        // Output rules (stream end checks, buffering) read the full text. Any LLM
        // rule counts, enabled or not, so output checks never see partial data.
        if !skipped(ctx)
            && (self.engine.has_any_rules_for(Target::Llm)
                || self.engine.has_any_rules_for(Target::AgentTool))
        {
            ogr_core::StreamUse::Full
        } else {
            ogr_core::StreamUse::None
        }
    }

    async fn pre_hook(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
    ) -> anyhow::Result<PreHookOutcome> {
        if skipped(ctx) {
            return Ok(PreHookOutcome::Continue);
        }
        let mut placeholders = Placeholders::default();
        if self.engine.has_agent_rules(Phase::Output)
            && let Some(stop) = self.check_tool_results(ctx, req, &mut placeholders).await
        {
            return Ok(stop);
        }
        if !self.engine.has_rules_for(Target::Llm) {
            return Ok(PreHookOutcome::Continue);
        }
        let vars = llm_vars(ctx, req, &self.engine.facts_read());
        let mut segments = content::request_segments(req);
        let outcome = self
            .run(
                ctx,
                Target::Llm,
                Phase::Input,
                vec![(Target::Llm, vars)],
                &mut segments,
                vec![],
                RuleFilter::All,
                None,
                &mut placeholders,
            )
            .await;
        if outcome.decision == Decision::SoftBlock {
            // A soft block on the request: answer in the model's place.
            return Ok(PreHookOutcome::ShortCircuit(refusal(
                req,
                &outcome,
                "This request was not sent to the model",
            )));
        }
        if outcome.decision >= Decision::Ask {
            return Ok(PreHookOutcome::Deny(intervention(&outcome)));
        }
        if outcome.redaction.runtime_changed {
            content::write_back_request(req, &segments);
        }
        save_restore(ctx, &outcome);
        Ok(PreHookOutcome::Continue)
    }

    async fn post_hook(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        if skipped(ctx) || !self.checks_answers(ctx) {
            return Ok(());
        }
        if let Ok(resp) = result
            && let Err(e) = self.check_output(ctx, req, resp).await
        {
            *result = Err(e);
        }
        Ok(())
    }

    fn buffers_stream(&self, ctx: &Context, req: &ChatRequest) -> bool {
        !skipped(ctx)
            // Values to put back: a placeholder may be split between chunks.
            // Tool call policies: a call the model proposes has to be whole
            // (and may be refused) before the agent gets it.
            && (ctx.values.contains_key(RESTORE_KEY)
                || self.engine.has_tool_call_rules()
                || self.engine.needs_stream_buffer(
                    &llm_vars(ctx, req, &self.engine.facts_read()),
                    &ctx.request_id,
                ))
    }

    async fn on_stream_end(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<StreamDecision> {
        if skipped(ctx) || !self.checks_answers(ctx) {
            return Ok(StreamDecision::Pass);
        }
        let Ok(resp) = result else {
            return Ok(StreamDecision::Pass);
        };
        let mut resp = resp.clone();
        Ok(match self.check_output(ctx, req, &mut resp).await {
            Err(e) => StreamDecision::Deny(e),
            Ok(true) => StreamDecision::Replace(resp),
            Ok(false) => StreamDecision::Pass,
        })
    }
}

fn mcp_soft_block_result(prefix: &str, outcome: &EvalOutcome) -> McpToolResult {
    McpToolResult::text(
        format!(
            "{prefix}: {}. Adjust your approach or ask the user.",
            outcome.reason.as_deref().unwrap_or("policy violation")
        ),
        true,
    )
}

#[async_trait]
impl McpPlugin for GuardrailPlugin {
    fn name(&self) -> &str {
        "guardrails"
    }

    async fn pre_mcp_hook(
        &self,
        ctx: &mut Context,
        call: &mut McpToolCall,
    ) -> anyhow::Result<McpPreOutcome> {
        if skipped(ctx) || !self.engine.has_rules_for(Target::Mcp) {
            return Ok(McpPreOutcome::Continue);
        }
        let mut args = Value::Object(call.arguments.clone());
        let mut proposed = ToolCallRef::mcp(&call.client, &call.tool, args.clone());
        proposed.agent_type = agent_type(ctx);
        if let Some(meta) = ctx.values.get("mcp_tool_annotations")
            && meta["client"] == call.client
            && meta["tool"] == call.tool
        {
            proposed.annotations = meta["annotations"].clone();
            if !meta["schema"].is_null() {
                proposed.definition =
                    Some(json!({"description":meta["description"],"schema":meta["schema"]}));
            }
        }
        let vars = CelVars::mcp(&crate::identity(ctx), &call.client, &call.tool, &args);
        let mut segments = content::json_segments(&args);
        let outcome = self
            .run(
                ctx,
                Target::Mcp,
                Phase::Input,
                vec![(Target::Mcp, vars)],
                &mut segments,
                vec![proposed],
                RuleFilter::All,
                None,
                &mut Placeholders::default(),
            )
            .await;
        match outcome.decision {
            Decision::HardBlock | Decision::Ask => Ok(McpPreOutcome::Deny(intervention(&outcome))),
            Decision::SoftBlock => Ok(McpPreOutcome::ShortCircuit(mcp_soft_block_result(
                "Guardrail denied this tool call",
                &outcome,
            ))),
            _ => {
                if outcome.redaction.runtime_changed {
                    content::write_back_json(&mut args, &segments);
                    if let Value::Object(m) = args {
                        call.arguments = m;
                    }
                }
                Ok(McpPreOutcome::Continue)
            }
        }
    }

    async fn post_mcp_hook(
        &self,
        ctx: &mut Context,
        call: &McpToolCall,
        result: &mut Result<McpToolResult, OgrError>,
    ) -> anyhow::Result<()> {
        if skipped(ctx) || !self.engine.has_rules_for(Target::Mcp) {
            return Ok(());
        }
        let Ok(r) = result else { return Ok(()) };
        let args = Value::Object(call.arguments.clone());
        let vars = CelVars::mcp(&crate::identity(ctx), &call.client, &call.tool, &args);
        let mut segments = content::mcp_result_segments(r);
        if segments.is_empty() {
            return Ok(());
        }
        let outcome = self
            .run(
                ctx,
                Target::Mcp,
                Phase::Output,
                vec![(Target::Mcp, vars)],
                &mut segments,
                vec![],
                RuleFilter::All,
                None,
                &mut Placeholders::default(),
            )
            .await;
        match outcome.decision {
            Decision::HardBlock | Decision::Ask => *result = Err(intervention(&outcome)),
            Decision::SoftBlock => {
                *result = Ok(mcp_soft_block_result(
                    "Guardrail withheld this tool result",
                    &outcome,
                ))
            }
            _ => {
                if outcome.redaction.runtime_changed
                    && let Ok(r) = result
                {
                    content::write_back_mcp_result(r, &segments);
                }
            }
        }
        Ok(())
    }
}
