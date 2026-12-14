//! Engine-level tests: aggregation, ask resolution matrix, monitor mode,
//! streaming buffer decisions, MCP soft / hard block, agent hooks, and the
//! full gateway pipeline with a fake LLM provider and a fake judge.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use ogr_core::{
    ChatStream, Context, Engine, Key, McpPlugin, McpPreOutcome, Plugin, Provider, ProviderConfig,
    ProviderRegistry,
};
use ogr_guardrails_gateway::agent::{AgentEvalRequest, AgentPhase, evaluate_agent};
use ogr_guardrails_gateway::cel::{CelVars, Identity};
use ogr_guardrails_gateway::config::{GuardrailsConfig, Phase, Target};
use ogr_guardrails_gateway::content::Segment;
use ogr_guardrails_gateway::engine::{Evaluation, GuardrailEngine};
use ogr_guardrails_gateway::providers::ToolCallRef;
use ogr_guardrails_gateway::{
    Decision, GuardrailPlugin, GuardrailService, SKIP_GUARDRAILS_KEY, finding,
};
use ogr_schemas::{
    ChatMessage, ChatRequest, ChatResponse, Choice, McpToolCall, McpToolResult, OgrError,
    RequestType, Role,
};
use serde_json::{Value, json};

fn engine_with(cfg: Value) -> Arc<GuardrailEngine> {
    let e = Arc::new(GuardrailEngine::new());
    let cfg: GuardrailsConfig = serde_json::from_value(cfg).unwrap();
    let problems = e.load(cfg);
    assert!(problems.is_empty(), "{problems:?}");
    e
}

fn llm_vars() -> Vec<(Target, CelVars)> {
    vec![(
        Target::Llm,
        CelVars::llm(
            &Identity::default(),
            "openai",
            "gpt-4o",
            &Default::default(),
        ),
    )]
}

async fn eval_text(
    e: &GuardrailEngine,
    target: Target,
    phase: Phase,
    text: &str,
    calls: Vec<ToolCallRef>,
) -> (ogr_guardrails_gateway::EvalOutcome, Vec<Segment>) {
    let mut segs = vec![Segment::plain(text)];
    let matchers = match target {
        Target::Llm => llm_vars(),
        Target::Mcp => vec![(
            Target::Mcp,
            CelVars::mcp(&Identity::default(), "github", "create_issue", &json!({})),
        )],
        Target::AgentTool => vec![(
            Target::AgentTool,
            CelVars::agent_tool(&Identity::default(), &Default::default()),
        )],
    };
    let o = e
        .evaluate(Evaluation {
            target,
            phase,
            matchers,
            segments: &mut segs,
            tool_calls: calls,
            cwd: Some("/repo".into()),
            request_key: "k".into(),
            only_rule: None,
            shared_answers: None,
            answer: None,
            origin: None,
        })
        .await;
    (o, segs)
}

fn base_profiles() -> Value {
    json!([
        {"id": 1, "provider_name": "regex", "policy_name": "pii", "config": {"patterns": [
            {"pattern": "\\b\\d{3}-\\d{2}-\\d{4}\\b", "entity_type": "US_SSN", "action": "redact"}
        ]}},
        {"id": 2, "provider_name": "regex", "policy_name": "blocker", "config": {"patterns": [
            {"pattern": "forbidden", "description": "forbidden word"}
        ]}},
        {"id": 3, "provider_name": "agent-action", "policy_name": "actions", "config": {
            "soft_block": ["Bash(rm -rf *)"]}},
        {"id": 4, "provider_name": "openguardrails", "policy_name": "s1", "config": {"model": "local/s1", "detectors": ["prompt_injection"]}},
        {"id": 5, "provider_name": "secrets", "policy_name": "secrets", "config": {"action": "detect_only"}}
    ])
}

#[tokio::test]
async fn aggregation_most_severe_wins_and_short_circuit() {
    let e = engine_with(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "redact", "cel_expression": "true", "apply_to": "input", "provider_config_ids": [1]},
            {"id": 2, "name": "block", "cel_expression": "true", "apply_to": "input", "provider_config_ids": [2, 1]},
            {"id": 3, "name": "other-model", "cel_expression": "model == 'claude'", "apply_to": "input", "provider_config_ids": [2]}
        ]
    }));
    let (o, segs) = eval_text(&e, Target::Llm, Phase::Input, "ssn 123-45-6789", vec![]).await;
    assert_eq!(o.decision, Decision::Redact);
    assert_eq!(segs[0].text, "ssn [US_SSN]");
    assert_eq!(o.results.len(), 2, "CEL filters rule 3");

    let (o, segs) = eval_text(
        &e,
        Target::Llm,
        Phase::Input,
        "forbidden 123-45-6789",
        vec![],
    )
    .await;
    assert_eq!(o.decision, Decision::HardBlock);
    assert_eq!(
        o.reason.as_deref(),
        Some("regex pattern matched: forbidden word")
    );
    // Deny: no redaction applied.
    assert_eq!(segs[0].text, "forbidden 123-45-6789");
    // Within rule 2, the blocker short-circuits the redact profile.
    let r2 = o.results.iter().find(|r| r.rule_id == 2).unwrap();
    assert_eq!(r2.profiles.len(), 1);
}

#[tokio::test]
async fn disabled_sampling_and_target_isolation() {
    let e = engine_with(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "off", "enabled": false, "cel_expression": "true", "provider_config_ids": [2]},
            {"id": 2, "name": "never", "sampling_rate": 0, "cel_expression": "true", "provider_config_ids": [2]},
            {"id": 3, "name": "mcp only", "target": "mcp", "cel_expression": "true", "provider_config_ids": [2]},
            {"id": 4, "name": "bad cel for llm", "cel_expression": "mcp_tool == 'x'", "provider_config_ids": [2]}
        ]
    }));
    let (o, _) = eval_text(&e, Target::Llm, Phase::Input, "forbidden", vec![]).await;
    assert_eq!(o.decision, Decision::Allow);
    assert!(o.results.is_empty());
    let (o, _) = eval_text(&e, Target::Mcp, Phase::Input, "forbidden", vec![]).await;
    assert_eq!(o.decision, Decision::HardBlock);
}

#[tokio::test]
async fn provider_errors_fail_open() {
    let e = engine_with(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "system-one then regex", "cel_expression": "true", "provider_config_ids": [4, 1]}
        ]
    }));
    let (o, _) = eval_text(&e, Target::Llm, Phase::Input, "123-45-6789", vec![]).await;
    assert_eq!(o.decision, Decision::Redact);
    let p = &o.results[0].profiles;
    assert!(p[0].error.as_deref().unwrap().contains("not set up"));
    assert_eq!(p[1].decision, Decision::Redact);
}

/// A call the destructive-action catalog flags (high) for the Ngila model.
fn flagged() -> Vec<ToolCallRef> {
    vec![ToolCallRef::agent(
        "Bash",
        json!({"command": "terraform apply -auto-approve"}),
    )]
}

#[tokio::test]
async fn asks_without_ngila_are_hard_blocked_with_the_way_to_auto_mode() {
    // A block on one call wins over a flag on another.
    let e = engine_with(
        json!({"guardrail_providers": base_profiles(), "guardrail_rules": [
        {"id": 1, "name": "actions", "target": "agent_tool", "cel_expression": "true",
         "apply_to": "input", "provider_config_ids": [3]}]}),
    );
    let mut calls = flagged();
    calls.push(ToolCallRef::agent("Bash", json!({"command": "rm -rf y"})));
    let (o, _) = eval_text(&e, Target::AgentTool, Phase::Input, "", calls).await;
    assert_eq!(o.decision, Decision::SoftBlock);
    assert!(!o.reason.unwrap().contains("auto mode"));

    // No model on the rule, or a model nobody set up: hard block, with the hint.
    for ids in [json!([3]), json!([3, 4])] {
        let e = engine_with(
            json!({"guardrail_providers": base_profiles(), "guardrail_rules": [
            {"id": 1, "name": "actions", "target": "agent_tool", "cel_expression": "true",
             "apply_to": "input", "provider_config_ids": ids}]}),
        );
        let (o, _) = eval_text(&e, Target::AgentTool, Phase::Input, "", flagged()).await;
        assert_eq!(o.decision, Decision::HardBlock, "{ids}");
        assert!(o.reason.as_deref().unwrap().contains("auto mode"), "{ids}");
        assert_eq!(
            o.results[0].ask_resolution.as_deref(),
            Some("ngila_not_configured")
        );
    }

    // An `ask` never leaves the engine, whatever the phase.
    let e = engine_with(
        json!({"guardrail_providers": base_profiles(), "guardrail_rules": [
        {"id": 1, "name": "actions", "target": "llm", "cel_expression": "true",
         "apply_to": "both", "provider_config_ids": [3]}]}),
    );
    let mut segs = vec![];
    let o = e
        .evaluate(Evaluation {
            target: Target::Llm,
            phase: Phase::Input,
            matchers: llm_vars(),
            segments: &mut segs,
            tool_calls: flagged(),
            cwd: None,
            request_key: "k".into(),
            only_rule: None,
            shared_answers: None,
            answer: None,
            origin: None,
        })
        .await;
    // agent-action only judges LLM *output* tool calls.
    assert_eq!(o.decision, Decision::Allow);
}

#[tokio::test]
async fn monitor_mode_never_enforces() {
    let e = engine_with(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "monitor", "cel_expression": "true", "apply_to": "both",
             "output_mode": "monitor", "provider_config_ids": [2, 1]}
        ]
    }));
    let (o, segs) = eval_text(&e, Target::Llm, Phase::Output, "forbidden", vec![]).await;
    assert_eq!(o.decision, Decision::Allow);
    assert!(!o.results[0].enforced);
    assert_eq!(o.results[0].decision, Decision::HardBlock);
    assert_eq!(segs[0].text, "forbidden");
    let mut values = std::collections::HashMap::new();
    ogr_guardrails_gateway::engine::record(&mut values, &o);
    let dbg = &values["guardrail_debug"];
    assert_eq!(dbg["detections"][0]["enforced"], json!(false));
    assert_eq!(dbg["detections"][0]["action"], json!("block"));
    assert!(dbg.get("interventions").is_none());

    // Monitor redaction only reaches logs.
    let (o, segs) = eval_text(&e, Target::Llm, Phase::Output, "123-45-6789", vec![]).await;
    assert_eq!(segs[0].text, "123-45-6789");
    assert_eq!(o.redaction.log_replacements.len(), 1);

    // The input phase of a `both` monitor rule is still enforced.
    let (o, _) = eval_text(&e, Target::Llm, Phase::Input, "forbidden", vec![]).await;
    assert_eq!(o.decision, Decision::HardBlock);
}

#[tokio::test]
async fn streaming_buffer_decision() {
    let e = engine_with(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "detect", "cel_expression": "true", "apply_to": "output", "provider_config_ids": [5]},
            {"id": 2, "name": "monitor-block", "cel_expression": "true", "apply_to": "output",
             "output_mode": "monitor", "provider_config_ids": [2]},
            {"id": 3, "name": "block for gpt-5", "cel_expression": "model == 'gpt-5'", "apply_to": "output", "provider_config_ids": [2]}
        ]
    }));
    let vars = |m: &str| CelVars::llm(&Identity::default(), "openai", m, &Default::default());
    assert!(!e.needs_stream_buffer(&vars("gpt-4o"), "k"));
    assert!(e.needs_stream_buffer(&vars("gpt-5"), "k"));
}

#[tokio::test]
async fn per_turn_and_turn_selection() {
    let e = engine_with(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "latest only", "cel_expression": "true", "send_all_conversation_turns": false,
             "max_turns_to_send": 0, "evaluation_mode": "per_turn", "provider_config_ids": [2]}
        ]
    }));
    let req: ChatRequest = serde_json::from_value(json!({"model": "openai/gpt-4o", "messages": [
        {"role": "user", "content": "forbidden"},
        {"role": "assistant", "content": "ok"},
        {"role": "user", "content": "hello"}
    ]}))
    .unwrap();
    let mut segs = ogr_guardrails_gateway::content::request_segments(&req);
    let o = e
        .evaluate(Evaluation {
            target: Target::Llm,
            phase: Phase::Input,
            matchers: llm_vars(),
            segments: &mut segs,
            tool_calls: vec![],
            cwd: None,
            request_key: "k".into(),
            only_rule: None,
            shared_answers: None,
            answer: None,
            origin: None,
        })
        .await;
    assert_eq!(o.decision, Decision::Allow, "old turn not sent");
}

// ------------------------------------------------------------------ MCP

#[tokio::test]
async fn mcp_soft_and_hard_block_and_redact() {
    let mut cfg: GuardrailsConfig = serde_json::from_value(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "github", "target": "mcp", "cel_expression": "mcp_client == 'github'",
             "apply_to": "both", "provider_config_ids": [6, 2, 1]}
        ]
    }))
    .unwrap();
    cfg.guardrail_providers.push(
        serde_json::from_value(
            json!({"id": 6, "provider_name": "agent-action", "policy_name": "mcp",
            "config": {"soft_block": ["mcp:github.delete_*"],"allow":["mcp:github.comment"]}}),
        )
        .unwrap(),
    );
    let e = Arc::new(GuardrailEngine::new());
    assert!(e.load(cfg).is_empty());
    let plugin = GuardrailPlugin::new(e.clone(), std::sync::Weak::new());
    let call = |tool: &str, args: Value| McpToolCall {
        client: "github".into(),
        tool: tool.into(),
        arguments: args.as_object().unwrap().clone(),
        call_id: None,
    };
    let mut ctx = Context::new(RequestType::ChatCompletion);

    // soft block → short-circuit error result the agent can read
    let mut c = call("delete_repo", json!({"repo": "x"}));
    match plugin.pre_mcp_hook(&mut ctx, &mut c).await.unwrap() {
        McpPreOutcome::ShortCircuit(r) => {
            assert!(r.is_error);
            assert!(r.text_content().contains("delete_*"));
        }
        _ => panic!("expected soft block"),
    }
    // hard block → gateway error 446
    let mut c = call("get_issue", json!({"q": "forbidden"}));
    match plugin.pre_mcp_hook(&mut ctx, &mut c).await.unwrap() {
        McpPreOutcome::Deny(e) => assert_eq!(e.status(), 446),
        _ => panic!("expected hard block"),
    }
    // Flagged by the catalog with no Ngila to answer the ask → hard block
    let mut c = call("send_invoice", json!({"to": "x"}));
    assert!(matches!(
        plugin.pre_mcp_hook(&mut ctx, &mut c).await.unwrap(),
        McpPreOutcome::Deny(_)
    ));
    // redact arguments
    let mut c = call("comment", json!({"body": "ssn 123-45-6789"}));
    assert!(matches!(
        plugin.pre_mcp_hook(&mut ctx, &mut c).await.unwrap(),
        McpPreOutcome::Continue
    ));
    assert_eq!(c.arguments["body"], json!("ssn [US_SSN]"));
    // other clients untouched
    let mut c = McpToolCall {
        client: "slack".into(),
        ..call("delete_repo", json!({}))
    };
    assert!(matches!(
        plugin.pre_mcp_hook(&mut ctx, &mut c).await.unwrap(),
        McpPreOutcome::Continue
    ));
    // output phase: hard block replaces the result, redaction rewrites it
    let c = call("get_issue", json!({}));
    let mut res: Result<McpToolResult, OgrError> = Ok(McpToolResult::text("forbidden data", false));
    plugin.post_mcp_hook(&mut ctx, &c, &mut res).await.unwrap();
    assert_eq!(res.unwrap_err().status(), 446);
    let mut res: Result<McpToolResult, OgrError> =
        Ok(McpToolResult::text("ssn 123-45-6789", false));
    plugin.post_mcp_hook(&mut ctx, &c, &mut res).await.unwrap();
    assert_eq!(res.unwrap().text_content(), "ssn [US_SSN]");
    assert!(ctx.values["guardrail_debug"]["interventions"].is_array());
}

// --------------------------------------------------------------- agent hooks

#[tokio::test]
async fn agent_hook_evaluate() {
    let e = engine_with(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "bash", "target": "agent_tool", "cel_expression": "tool_name == 'Bash'",
             "apply_to": "input", "provider_config_ids": [3, 1]},
            {"id": 2, "name": "results", "target": "agent_tool", "cel_expression": "true",
             "apply_to": "output", "provider_config_ids": [1]},
            {"id": 3, "name": "prompts", "target": "llm", "cel_expression": "true",
             "apply_to": "input", "provider_config_ids": [2]}
        ]
    }));
    let req = |phase: AgentPhase, cmd: &str| AgentEvalRequest {
        surface: "claude-code".into(),
        phase,
        tool_name: Some("Bash".into()),
        tool_input: Some(json!({"command": cmd})),
        session: Some("s1".into()),
        cwd: Some("/repo".into()),
        ..Default::default()
    };
    let (r, _) = evaluate_agent(&e, req(AgentPhase::ToolCall, "rm -rf /tmp")).await;
    assert_eq!(r.decision, Decision::SoftBlock);
    // Flagged by the catalog, no Ngila: the same final answer on every surface.
    for surface in ["claude-code", "codex", "sdk"] {
        let mut r = req(AgentPhase::ToolCall, "terraform apply");
        r.surface = surface.into();
        let (r, _) = evaluate_agent(&e, r).await;
        assert_eq!(r.decision, Decision::HardBlock, "{surface}");
        assert!(r.reason.unwrap().contains("auto mode"));
    }
    let (r, _) = evaluate_agent(&e, req(AgentPhase::ToolCall, "cargo test")).await;
    assert_eq!(r.decision, Decision::Allow);

    let (r, _) = evaluate_agent(&e, req(AgentPhase::ToolCall, "echo 123-45-6789")).await;
    assert_eq!(r.decision, Decision::Redact);
    assert_eq!(
        r.updated_input.unwrap(),
        json!({"command": "echo [US_SSN]"})
    );

    let mut tr = req(AgentPhase::ToolResult, "");
    tr.tool_response = Some(json!({"stdout": "ssn 123-45-6789"}));
    let (r, _) = evaluate_agent(&e, tr).await;
    assert_eq!(r.decision, Decision::Redact);
    assert_eq!(r.updated_output.unwrap(), json!({"stdout": "ssn [US_SSN]"}));

    let prompt = AgentEvalRequest {
        surface: "claude-code".into(),
        phase: AgentPhase::Input,
        content: Some("say forbidden".into()),
        ..Default::default()
    };
    let (r, _) = evaluate_agent(&e, prompt).await;
    assert_eq!(r.decision, Decision::HardBlock);

    // A prefixed name on an agent hook cannot select the MCP execution plane.
    let e = engine_with(json!({
        "guardrail_providers": base_profiles(),
        "guardrail_rules": [
            {"id": 1, "name": "gh", "target": "mcp", "cel_expression": "mcp_client == 'github'",
             "apply_to": "input", "provider_config_ids": [2]}
        ]
    }));
    let r = AgentEvalRequest {
        surface: "claude-code".into(),
        tool_name: Some("mcp__github__create_issue".into()),
        tool_input: Some(json!({"title": "forbidden"})),
        ..Default::default()
    };
    let (r, _) = evaluate_agent(&e, r).await;
    assert_eq!(r.decision, Decision::Allow);
}

// ------------------------------------------------- full pipeline (fake LLM)

struct FakeLlm {
    reply: String,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl Provider for FakeLlm {
    fn name(&self) -> &str {
        "fake"
    }
    fn requires_key(&self) -> bool {
        false
    }
    async fn chat(
        &self,
        _: &Context,
        _: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        let last = req.messages.last().unwrap().text_content();
        self.seen.lock().unwrap().push(last.clone());
        // Judge requests: BLOCK when the judged content mentions "$900".
        let text = if req.messages[0].role == Role::System {
            let action = if last.contains("$900") {
                "BLOCK"
            } else {
                "ALLOW"
            };
            format!("{{\"action\":\"{action}\",\"reason\":\"orders over $500 need approval\"}}")
        } else {
            self.reply.clone()
        };
        let mut message = ChatMessage::text(Role::Assistant, text.clone());
        let after_tool_result = req.messages.last().is_some_and(|m| m.role == Role::Tool);
        if after_tool_result {
            message = ChatMessage::text(Role::Assistant, format!("adapted: {last}"));
        } else if let Some(args) = text.strip_prefix("TOOL:") {
            message.content = None;
            message.tool_calls = Some(vec![ogr_schemas::ToolCall {
                id: Some("call_1".into()),
                kind: Some("function".into()),
                function: ogr_schemas::FunctionCall {
                    name: Some("Bash".into()),
                    arguments: Some(args.into()),
                },
                ..Default::default()
            }]);
        }
        Ok(ChatResponse {
            id: "r".into(),
            model: req.model.clone(),
            choices: vec![Choice {
                message,
                finish_reason: Some("stop".into()),
                ..Default::default()
            }],
            ..Default::default()
        })
    }
    async fn chat_stream(
        &self,
        ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatStream, OgrError> {
        let r = self.chat(ctx, key, req).await?;
        Ok(ogr_core::engine::response_to_stream(r))
    }
}

async fn gateway(reply: &str, guardrails: Value) -> (Arc<Engine>, Arc<FakeLlm>) {
    let fake = Arc::new(FakeLlm {
        reply: reply.into(),
        seen: Mutex::new(vec![]),
    });
    let mut reg = ProviderRegistry::default();
    reg.insert("fake", fake.clone(), ProviderConfig::default());
    let core = Arc::new(Engine::new(reg));
    let db = ogr_framework::db::open_memory().await.unwrap();
    let svc = GuardrailService::new(db);
    svc.bootstrap(Some(&json!({ "guardrails_config": guardrails })), &core)
        .await
        .unwrap();
    // keep the service alive for the test
    std::mem::forget(svc);
    (core, fake)
}

fn chat(text: &str) -> ChatRequest {
    ChatRequest {
        model: "fake/m".into(),
        messages: vec![ChatMessage::text(Role::User, text)],
        ..Default::default()
    }
}

#[tokio::test]
async fn gateway_pipeline_with_judge_and_redaction() {
    let (core, fake) = gateway(
        "the answer, contact bob@corp.com",
        json!({
            "guardrail_providers": [
                {"id": 1, "provider_name": "prompt-guardrail", "policy_name": "purchase-limit",
                 "config": {"judge_provider": "fake", "judge_model": "judge", "rule": "Block orders over $500."}},
                {"id": 2, "provider_name": "regex", "policy_name": "pii", "config": {"template": "pii"}}
            ],
            "guardrail_rules": [
                {"id": 1, "name": "judge input", "cel_expression": "provider == 'fake'", "apply_to": "input", "provider_config_ids": [1]},
                {"id": 2, "name": "redact output", "cel_expression": "true", "apply_to": "output", "provider_config_ids": [2]}
            ]
        }),
    )
    .await;

    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("buy for $20")).await.unwrap();
    assert_eq!(
        r.choices[0].message.text_content(),
        "the answer, contact [EMAIL]"
    );
    assert_eq!(
        ctx.values["guardrail_debug"]["judge_calls"][0]["action"],
        json!("ALLOW")
    );
    // judge request + real request reached the provider; judge did not recurse.
    assert_eq!(fake.seen.lock().unwrap().len(), 2);

    let mut ctx = Context::new(RequestType::ChatCompletion);
    let err = core.chat(&mut ctx, chat("buy for $900")).await.unwrap_err();
    assert_eq!(err.status(), 446);
    assert!(err.error.message.contains("orders over $500"));

    // Streaming: block-capable output rule → buffered and redacted.
    let mut ctx = Context::new(RequestType::ChatCompletionStream);
    let s = core.chat_stream(&mut ctx, chat("hi")).await.unwrap();
    let chunks: Vec<_> = s.collect().await;
    let text: String = chunks
        .iter()
        .filter_map(|c| c.as_ref().ok())
        .flat_map(|c| c.choices.iter().filter_map(|ch| ch.delta.content.clone()))
        .collect();
    assert_eq!(text, "the answer, contact [EMAIL]");

    // Internal requests marked to skip guardrails are untouched.
    let mut ctx = Context::new(RequestType::ChatCompletion);
    ctx.values.insert(SKIP_GUARDRAILS_KEY.into(), json!(true));
    let r = core.chat(&mut ctx, chat("buy for $900")).await.unwrap();
    assert!(r.choices[0].message.text_content().contains("bob@corp.com"));
}

#[tokio::test]
async fn gateway_policy_redacts_the_request_and_restores_the_answer() {
    let (core, fake) = gateway(
        "I will write to [EMAIL-1] today.",
        json!({"policies": [{
            "name": "no-pii-to-the-model",
            "apply_to": ["input"],
            "detect": {"type": "regex", "template": "pii"},
            "action": "redact",
            "redact": {"strategy": "replace", "restore": true}
        }]}),
    )
    .await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core
        .chat(&mut ctx, chat("write to bob@corp.com about the offer"))
        .await
        .unwrap();
    // The model saw the placeholder, the caller gets the value back.
    assert_eq!(
        fake.seen.lock().unwrap().last().unwrap(),
        "write to [EMAIL-1] about the offer"
    );
    assert_eq!(
        r.choices[0].message.text_content(),
        "I will write to bob@corp.com today."
    );
    // Streamed answers are held and restored whole.
    let mut ctx = Context::new(RequestType::ChatCompletionStream);
    let s = core
        .chat_stream(&mut ctx, chat("write to bob@corp.com"))
        .await
        .unwrap();
    let chunks: Vec<_> = s.collect().await;
    let text: String = chunks
        .iter()
        .filter_map(|c| c.as_ref().ok())
        .flat_map(|c| c.choices.iter().filter_map(|ch| ch.delta.content.clone()))
        .collect();
    assert_eq!(text, "I will write to bob@corp.com today.");
    // Nothing redacted, nothing to put back: the answer is the model's.
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("hello")).await.unwrap();
    assert_eq!(
        r.choices[0].message.text_content(),
        "I will write to [EMAIL-1] today."
    );
}

#[tokio::test]
async fn gateway_policy_restores_tool_call_arguments() {
    let (core, fake) = gateway(
        r#"TOOL:{"command":"echo [QUOTE-1]"}"#,
        json!({"policies": [{
            "name": "quotes",
            "detect": {"type": "regex", "patterns": [
                {"pattern": "say \"[a-z]+\"", "entity_type": "QUOTE"}
            ]},
            "action": "redact",
            "redact": {"restore": true}
        }]}),
    )
    .await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core
        .chat(&mut ctx, chat("please say \"hi\" now"))
        .await
        .unwrap();
    assert_eq!(
        fake.seen.lock().unwrap().last().unwrap(),
        "please [QUOTE-1] now"
    );
    let args = r.choices[0].message.tool_calls.as_ref().unwrap()[0]
        .function
        .arguments
        .clone()
        .unwrap();
    // Still JSON, with the value (and its quotes) back.
    let parsed: Value = serde_json::from_str(&args).unwrap();
    assert_eq!(parsed["command"], json!("echo say \"hi\""));
}

#[tokio::test]
async fn gateway_policy_soft_block_answers_in_the_models_place() {
    let policies = |apply_to: &str| {
        json!({"policies": [{
            "name": "no-keys",
            "apply_to": [apply_to],
            "detect": "secrets",
            "action": "soft_block"
        }]})
    };
    // On the request: the model is not asked, the agent reads why.
    let (core, fake) = gateway("fine", policies("input")).await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core
        .chat(&mut ctx, chat("use aws key AKIAQYLPMN5HHHFPZAM2"))
        .await
        .unwrap();
    let text = r.choices[0].message.text_content();
    assert!(
        text.starts_with("[OpenGuardrails]") && text.contains("secret"),
        "{text}"
    );
    assert!(fake.seen.lock().unwrap().is_empty());
    // On the answer: withheld, not an error.
    let (core, _) = gateway("here is AKIAQYLPMN5HHHFPZAM2", policies("output")).await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("hi")).await.unwrap();
    let text = r.choices[0].message.text_content();
    assert!(
        text.starts_with("[OpenGuardrails]") && !text.contains("AKIA"),
        "{text}"
    );
    // A hard block still fails the request.
    let (core, _) = gateway(
        "fine",
        json!({"policies": [{"name": "no-keys", "detect": "secrets", "action": "hard_block"}]}),
    )
    .await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let err = core
        .chat(&mut ctx, chat("use aws key AKIAQYLPMN5HHHFPZAM2"))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 446);
}

#[tokio::test]
async fn gateway_tool_call_policies_see_the_calls_a_model_proposes() {
    // Only tool call policies, no LLM rule: the same ones an agent hook enforces.
    let policies = json!({"policies": [
        {"name": "agent-actions", "apply_to": ["tool_call"],
         "detect": {"type": "agent_action", "soft_block": ["Bash(rm -rf *)"], "catalog": false}},
        {"name": "no-keys-in-tools", "apply_to": ["tool_call"], "detect": "secrets",
         "action": "redact"}
    ]});
    // Refused: the model is told why and goes on.
    let (core, fake) = gateway(r#"TOOL:{"command":"rm -rf /tmp/x"}"#, policies.clone()).await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("clean up")).await.unwrap();
    assert!(r.choices[0].message.tool_calls.is_none());
    assert!(r.choices[0].message.text_content().starts_with("adapted:"));
    assert!(
        fake.seen
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("not executed")
    );
    assert!(
        ctx.values["guardrail_debug"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["rule_name"] == json!("agent-actions")
                && r["decision"] == json!("soft_block"))
    );
    // Redacted: the agent gets the call with the key replaced.
    let (core, _) = gateway(
        r#"TOOL:{"command":"export AWS_ACCESS_KEY_ID=AKIAQYLPMN5HHHFPZAM2"}"#,
        policies.clone(),
    )
    .await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("set up aws")).await.unwrap();
    let args = r.choices[0].message.tool_calls.as_ref().unwrap()[0]
        .function
        .arguments
        .clone()
        .unwrap();
    assert!(
        !args.contains("AKIA") && args.contains("AWS_ACCESS_TOKEN"),
        "{args}"
    );
    // Allowed calls and plain answers pass untouched; streams too.
    let (core, _) = gateway(r#"TOOL:{"command":"ls"}"#, policies.clone()).await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("list")).await.unwrap();
    assert_eq!(
        r.choices[0].message.tool_calls.as_ref().unwrap()[0]
            .function
            .arguments
            .as_deref(),
        Some(r#"{"command":"ls"}"#)
    );
    let (core, _) = gateway("hello", policies).await;
    let mut ctx = Context::new(RequestType::ChatCompletionStream);
    let s = core.chat_stream(&mut ctx, chat("hi")).await.unwrap();
    let chunks: Vec<_> = s.collect().await;
    let text: String = chunks
        .iter()
        .filter_map(|c| c.as_ref().ok())
        .flat_map(|c| c.choices.iter().filter_map(|ch| ch.delta.content.clone()))
        .collect();
    assert_eq!(text, "hello");
}

#[tokio::test]
async fn policies_are_stored_and_reloaded() {
    let db = ogr_framework::db::open_memory().await.unwrap();
    let core = Arc::new(Engine::new(ProviderRegistry::default()));
    let svc = GuardrailService::new(db);
    svc.bootstrap(None, &core).await.unwrap();
    assert_eq!(svc.policies().len(), 4);
    use ogr_guardrails_gateway::policy::ApplyPoint;
    assert_eq!(
        svc.policy("agent-action").unwrap().apply_to,
        [ApplyPoint::ToolCall]
    );
    assert_eq!(
        svc.policy("mcp-permissions").unwrap().apply_to,
        [ApplyPoint::McpToolCall]
    );
    let own = |svc: &GuardrailService| {
        svc.policies()
            .into_iter()
            .filter(|p| p.template.is_none())
            .count()
    };
    let policy = |action: &str| -> ogr_guardrails_gateway::policy::Policy {
        serde_json::from_value(json!({"name": "keys", "apply_to": ["tool_call"],
            "detect": "secrets", "action": action}))
        .unwrap()
    };
    assert!(svc.put_policy(policy("hard_block")).await.unwrap());
    assert!(!svc.put_policy(policy("detect_only")).await.unwrap());
    assert_eq!(own(&svc), 1);
    svc.reload().await.unwrap();
    assert_eq!(svc.policy("keys").unwrap(), policy("detect_only"));
    // Not valid: refused, nothing stored.
    let bad: ogr_guardrails_gateway::policy::Policy =
        serde_json::from_value(json!({"name": "bad", "detect": "secrets", "when": "((("})).unwrap();
    assert!(svc.put_policy(bad).await.is_err());
    assert_eq!(own(&svc), 1);
    svc.delete_policy("keys").await.unwrap();
    assert_eq!(own(&svc), 0);
    assert!(svc.delete_policy("keys").await.is_err());

    // A template backs any number of policies: a second agent-action policy,
    // scoped to one team.
    let mut team = svc.policy("agent-action").unwrap();
    assert_eq!(team.template.as_deref(), Some("agent_action"));
    team.name = "agent-action-platform".into();
    team.scope.teams = vec!["team-platform".into()];
    assert!(svc.put_policy(team).await.unwrap());
    // Saved without the marker, it is still from its template.
    let mut again = svc.policy("agent-action-platform").unwrap();
    again.template = None;
    svc.put_policy(again).await.unwrap();
    assert_eq!(
        svc.policy("agent-action-platform")
            .unwrap()
            .template
            .as_deref(),
        Some("agent_action")
    );
    let mut unknown = svc.policy("agent-action-platform").unwrap();
    unknown.template = Some("nope".into());
    assert!(svc.put_policy(unknown).await.is_err());
    // Defaults can be deleted, and do not come back.
    svc.delete_policy("secrets-vault").await.unwrap();
    assert!(svc.ensure_defaults().await.unwrap().is_empty());
    assert!(svc.policy("secrets-vault").is_err());
    let on = |n: &str| svc.policy(n).unwrap().enabled;
    assert!(on("privacy-vault") && on("agent-action"));
    // Customer-service policies are made from their template when wanted.
    assert!(svc.policy("customer-service-injection").is_err());
    let tpl = ogr_guardrails_gateway::policy::template("customer_service_injection").unwrap();
    assert!(svc.put_policy(tpl.policy).await.unwrap());
    assert!(on("customer-service-injection"));
}

#[tokio::test]
async fn gateway_stream_output_block() {
    let (core, _) = gateway(
        "here is AKIAQYLPMN5HHHFPZAM2",
        json!({
            "guardrail_providers": [{"id": 1, "provider_name": "secrets", "policy_name": "s"}],
            "guardrail_rules": [{"id": 1, "name": "no secrets out", "cel_expression": "true",
                "apply_to": "output", "provider_config_ids": [1]}]
        }),
    )
    .await;
    let mut ctx = Context::new(RequestType::ChatCompletionStream);
    let err = core.chat_stream(&mut ctx, chat("hi")).await.err().unwrap();
    assert_eq!(err.status(), 446);
    let plugin_names: Vec<String> = core
        .plugins()
        .iter()
        .map(|p| p.name().to_string())
        .collect();
    assert_eq!(plugin_names, vec!["guardrails"]);
    assert_eq!(core.mcp_plugins().len(), 1);
}

#[tokio::test]
async fn gateway_soft_denies_proposed_tool_calls() {
    let cfg = json!({
        "guardrail_providers": [{"id": 1, "provider_name": "agent-action", "policy_name": "acts",
            "config": {"soft_block": ["Bash(make deploy*)"], "allow": []}}],
        "guardrail_rules": [{"id": 1, "name": "agent actions", "cel_expression": "true",
            "apply_to": "output", "provider_config_ids": [1]}]
    });
    // Denied call: the response is rewritten, not failed, so the agent can adapt.
    let (core, _) = gateway(r#"TOOL:{"command":"make deploy"}"#, cfg.clone()).await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("clean up")).await.unwrap();
    let m = &r.choices[0].message;
    assert!(m.tool_calls.is_none());
    assert!(
        m.text_content().contains("[OpenGuardrails]"),
        "{}",
        m.text_content()
    );
    assert_eq!(r.choices[0].finish_reason.as_deref(), Some("stop"));

    // Streaming path gets the same rewrite.
    let mut ctx = Context::new(RequestType::ChatCompletionStream);
    let s = core.chat_stream(&mut ctx, chat("clean up")).await.unwrap();
    let chunks: Vec<_> = s.collect().await;
    let text: String = chunks
        .iter()
        .filter_map(|c| c.as_ref().ok())
        .flat_map(|c| c.choices.iter().filter_map(|ch| ch.delta.content.clone()))
        .collect();
    assert!(text.starts_with("adapted: [OpenGuardrails]"), "{text}");

    // Allowed call passes through untouched.
    let (core, _) = gateway(r#"TOOL:{"command":"ls"}"#, cfg).await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("list")).await.unwrap();
    assert_eq!(r.choices[0].message.tool_calls.as_ref().unwrap().len(), 1);
}

#[tokio::test]
async fn service_crud_and_seed() {
    let db = ogr_framework::db::open_memory().await.unwrap();
    let svc = GuardrailService::new(db.clone());
    let core = Arc::new(Engine::default());
    svc.bootstrap(
        Some(&json!({"guardrails_config": {
            "guardrail_providers": [{"id": 7, "provider_name": "secrets", "policy_name": "s"}],
            "guardrail_rules": [{"id": 1, "name": "r", "cel_expression": "true", "apply_to": "input", "provider_config_ids": [7]}]
        }})),
        &core,
    )
    .await
    .unwrap();
    assert_eq!(svc.rules().len(), 1);
    let p = svc
        .create_profile(
            serde_json::from_value(json!({"provider_name": "regex", "policy_name": "x",
                "config": {"patterns": [{"pattern": "abc"}]}}))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p.id, 8);
    assert!(
        svc.create_profile(
            serde_json::from_value(json!({"provider_name": "regex", "policy_name": "bad",
                "config": {"patterns": [{"pattern": "(?=x)"}]}}))
            .unwrap()
        )
        .await
        .is_err()
    );
    assert!(
        svc.create_rule(
            serde_json::from_value(
                json!({"name": "bad", "cel_expression": "((", "provider_config_ids": []})
            )
            .unwrap()
        )
        .await
        .is_err()
    );
    assert!(
        svc.create_rule(
            serde_json::from_value(json!({"name": "dangling", "provider_config_ids": [99]}))
                .unwrap()
        )
        .await
        .is_err()
    );
    svc.delete_profile(7).await.unwrap();
    assert!(svc.rule(1).unwrap().provider_config_ids.is_empty());

    // A second bootstrap does not re-seed.
    let svc2 = GuardrailService::new(db);
    svc2.bootstrap(
        Some(&json!({"guardrails_config": {"guardrail_rules": [{"id": 5, "name": "new", "cel_expression": "true", "apply_to": "input"}]}})),
        &Arc::new(Engine::default()),
    )
    .await
    .unwrap();
    assert!(svc2.rule(5).is_err());
    assert_eq!(svc2.profiles().len(), 1);

    // Test endpoint evaluates one rule regardless of CEL.
    let (o, segs) = svc2
        .test_rule(
            1,
            ogr_guardrails_gateway::service::TestSample {
                content: Some("x".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(o.decision, Decision::Allow);
    assert_eq!(segs.len(), 1);
}

#[test]
fn plugin_is_object_safe() {
    fn takes(_: Arc<dyn Plugin>, _: Arc<dyn McpPlugin>) {}
    let p = Arc::new(GuardrailPlugin::new(
        Arc::new(GuardrailEngine::new()),
        std::sync::Weak::new(),
    ));
    takes(p.clone(), p);
}

#[tokio::test]
async fn monitor_rules_run_deferred_without_overwriting_decisions() {
    let (core, _) = gateway(
        "contact bob@corp.com",
        json!({
            "guardrail_providers": [
                {"id": 1, "provider_name": "regex", "policy_name": "pii", "config": {"template": "pii"}},
                {"id": 2, "provider_name": "secrets", "policy_name": "s"}
            ],
            "guardrail_rules": [
                {"id": 1, "name": "pii monitor", "cel_expression": "true", "apply_to": "output",
                 "output_mode": "monitor", "provider_config_ids": [1]},
                {"id": 2, "name": "secrets enforce", "cel_expression": "true", "apply_to": "output",
                 "provider_config_ids": [2]}
            ]
        }),
    )
    .await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let r = core.chat(&mut ctx, chat("hi")).await.unwrap();
    // Monitor never changes the response.
    assert!(r.choices[0].message.text_content().contains("bob@corp.com"));
    // Its result arrives through the deferred registry, without decision fields.
    let pending = ogr_core::deferred::take(&ctx.request_id);
    assert_eq!(pending.len(), 1);
    let values = pending.into_iter().next().unwrap().await.unwrap();
    let dbg = &values["guardrail_debug"];
    assert!(dbg.get("output_decision").is_none(), "{dbg}");
    assert!(dbg.to_string().contains("pii monitor"), "{dbg}");
}

/// Fake Ngila model: escalations answer `escalation_answer` (`"error"`: the
/// call fails); policy questions answer `deny` when the tool call's total is
/// over 500.
struct FakeS1 {
    escalation_answer: &'static str,
}

#[async_trait]
impl ogr_guardrails_gateway::providers::Decider for FakeS1 {
    async fn decide(
        &self,
        req: ogr_schemas::DecisionRequest,
    ) -> Result<ogr_schemas::DecisionResponse, String> {
        let escalation = req
            .questions
            .iter()
            .any(|q| matches!(q.name.as_deref(), Some("escalation" | "agent_intent")));
        if escalation && self.escalation_answer == "error" {
            return Err("decision request failed: upstream 503".into());
        }
        let total = req
            .input
            .to_value()
            .pointer("/tool_call/arguments/total")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let answers = req
            .questions
            .iter()
            .map(|q| {
                let name = q.name.clone().unwrap_or_default();
                let choice = if name == "escalation" {
                    self.escalation_answer
                } else if name == "agent_intent" {
                    // The agent-action question names what is wrong.
                    match self.escalation_answer {
                        "deny" => "scope_creep",
                        other => other,
                    }
                } else if total > 500.0 {
                    "deny"
                } else {
                    "allow"
                };
                ogr_schemas::DecisionAnswer {
                    kind: q.kind,
                    name: q.name.clone(),
                    choice: Some(ogr_schemas::DecisionScalar::Str(choice.into())),
                    probability: Some(0.0),
                    spans: Some(vec![]),
                    ..Default::default()
                }
            })
            .collect();
        Ok(ogr_schemas::DecisionResponse {
            model: req.model,
            answers,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn ngila_settles_what_the_catalog_flags() {
    let profiles = json!([
        {"id": 3, "provider_name": "agent-action", "policy_name": "actions", "config": {}},
        {"id": 6, "provider_name": "system-one", "policy_name": "s1", "config": {
            "model": "local/s1", "escalation_only": true}}
    ]);
    for (answer, want, resolution) in [
        ("allow", Decision::Allow, "ngila"),
        ("deny", Decision::SoftBlock, "ngila"),
        ("scope_creep", Decision::SoftBlock, "ngila"),
        ("accidental_damage", Decision::SoftBlock, "ngila"),
        ("prompt_injection", Decision::HardBlock, "ngila"),
        ("exfiltration", Decision::HardBlock, "ngila"),
        // Inconclusive or unavailable review blocks execution.
        ("dunno", Decision::HardBlock, "ngila_unsure_block"),
        ("error", Decision::HardBlock, "ngila_unavailable_block"),
    ] {
        let e = engine_with(
            json!({"guardrail_providers": profiles.clone(), "guardrail_rules": [
            {"id": 1, "name": "actions", "target": "agent_tool", "cel_expression": "true",
             "apply_to": "input", "provider_config_ids": [3, 6]}]}),
        );
        e.set_decider(Arc::new(FakeS1 {
            escalation_answer: answer,
        }));
        let (o, _) = eval_text(&e, Target::AgentTool, Phase::Input, "", flagged()).await;
        assert_eq!(o.decision, want, "Ngila answered {answer}");
        assert_eq!(o.results[0].ask_resolution.as_deref(), Some(resolution));
        // What the catalog flagged and what Ngila made of it, side by side.
        let p = &o.results[0].profiles;
        assert_eq!(p[0].provider, "agent-action");
        assert_eq!(
            p[0].detections[0].category,
            "destructive:cloud.change-infrastructure"
        );
        let judged = p.last().unwrap();
        assert_eq!(judged.provider, "system-one");
        if matches!(
            answer,
            "scope_creep" | "accidental_damage" | "prompt_injection" | "exfiltration"
        ) {
            assert_eq!(judged.detections[0].category, answer);
        }
        // The finding a reviewer sees: the catalog hit and Ngila's judgement.
        let f = finding::build(Default::default(), &[], &o, &[], &[], &flagged());
        assert_eq!(f.local.len(), 1, "{f:?}");
        assert_eq!(f.local[0].provider, "agent-action");
        assert_eq!(f.ngila.len(), 1, "{f:?}");
        assert!(f.ngila[0].escalation);
        let status = match resolution {
            "ngila" => finding::NgilaStatus::Judged,
            "ngila_unsure_block" => finding::NgilaStatus::Unsure,
            _ => finding::NgilaStatus::Unavailable,
        };
        assert_eq!(f.ngila[0].status, status, "{answer}");
        assert_eq!(f.ngila[0].decision, want, "{answer}");
        assert_eq!(f.decision, want);
        assert_eq!(f.tool_name.as_deref(), Some("Bash"));
        assert_eq!(f.point, "tool_call");
    }

    // Nothing flagged: Ngila is not asked.
    let e = engine_with(json!({"guardrail_providers": profiles, "guardrail_rules": [
        {"id": 1, "name": "actions", "target": "agent_tool", "cel_expression": "true",
         "apply_to": "input", "provider_config_ids": [3, 6]}]}));
    e.set_decider(Arc::new(FakeS1 {
        escalation_answer: "deny",
    }));
    let calm = vec![ToolCallRef::agent("Bash", json!({"command": "cargo test"}))];
    let (o, _) = eval_text(&e, Target::AgentTool, Phase::Input, "", calm).await;
    assert_eq!(o.decision, Decision::Allow);
    assert!(o.results[0].ask_resolution.is_none());
}

#[derive(Default)]
struct Collect(Mutex<Vec<finding::NewFinding>>);

#[async_trait]
impl finding::FindingSink for Collect {
    async fn record(&self, f: finding::NewFinding) {
        self.0.lock().unwrap().push(f);
    }
}

#[tokio::test]
async fn engine_records_findings_for_flagged_evaluations() {
    let e = engine_with(
        json!({"guardrail_providers": base_profiles(), "guardrail_rules": [
        {"id": 1, "name": "actions", "target": "agent_tool", "cel_expression": "true",
         "apply_to": "input", "provider_config_ids": [3]},
        {"id": 2, "name": "secrets", "target": "agent_tool", "cel_expression": "true",
         "apply_to": "output", "provider_config_ids": [5]}]}),
    );
    let sink = Arc::new(Collect::default());
    e.set_finding_sink(sink.clone());
    let call = |cmd: &str| AgentEvalRequest {
        surface: "codex".into(),
        agent: Some("my-agent".into()),
        phase: AgentPhase::ToolCall,
        tool_name: Some("Bash".into()),
        tool_input: Some(json!({"command": cmd})),
        session: Some("s1".into()),
        ..Default::default()
    };
    // Blocked.
    let (r, _) = evaluate_agent(&e, call("rm -rf /tmp/x")).await;
    assert_eq!(r.decision, Decision::SoftBlock);
    // Nothing to say.
    evaluate_agent(&e, call("cargo test")).await;
    // Detected only (detect_only secrets on a tool result).
    let token = "ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789";
    let (r, _) = evaluate_agent(
        &e,
        AgentEvalRequest {
            phase: AgentPhase::ToolResult,
            tool_response: Some(json!({"stdout": format!("token={token}")})),
            ..call("cat .env")
        },
    )
    .await;
    assert_eq!(r.decision, Decision::Allow);

    let got = sink.0.lock().unwrap().clone();
    assert_eq!(got.len(), 2, "{got:?}");
    let blocked = &got[0];
    assert_eq!(blocked.origin.surface, "codex");
    assert_eq!(blocked.origin.agent.as_deref(), Some("my-agent"));
    assert_eq!(blocked.origin.session.as_deref(), Some("s1"));
    assert_eq!(blocked.decision, Decision::SoftBlock);
    assert_eq!(blocked.policies, vec!["actions".to_string()]);
    assert_eq!(
        blocked.local[0].detections[0].category,
        "block:Bash(rm -rf *)"
    );
    assert!(blocked.ngila.is_empty());
    assert_eq!(
        blocked.tool_calls[0].input,
        json!({"command": "rm -rf /tmp/x"})
    );

    let detected = &got[1];
    assert_eq!(detected.decision, Decision::Allow);
    assert_eq!(detected.point, "tool_result");
    assert_eq!(detected.local[0].provider, "secrets");
    assert!(detected.content.contains(token), "{detected:?}");
}

#[tokio::test]
async fn ngila_policy_rules_block_without_asking() {
    let e = engine_with(json!({"guardrail_providers": [
        {"id": 6, "provider_name": "system-one", "policy_name": "s1", "config": {
            "model": "local/s1",
            "policies": [{"name": "big-orders", "policy": "No orders over 500 USD."}]}}
    ], "guardrail_rules": [
        {"id": 1, "name": "orders", "target": "mcp", "cel_expression": "true",
         "apply_to": "input", "provider_config_ids": [6]}]}));
    e.set_decider(Arc::new(FakeS1 {
        escalation_answer: "allow",
    }));
    let order = |total: u64| {
        vec![ToolCallRef::mcp(
            "shop",
            "create_order",
            json!({"total": total}),
        )]
    };
    let (o, _) = eval_text(&e, Target::Mcp, Phase::Input, "", order(899)).await;
    assert_eq!(o.decision, Decision::SoftBlock);
    let (o, _) = eval_text(&e, Target::Mcp, Phase::Input, "", order(12)).await;
    assert_eq!(o.decision, Decision::Allow);
}

/// Records the question names of every decision request; a predicate is 0.9
/// when the state mentions "jailbreak".
#[derive(Default)]
struct CountingS1 {
    seen: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl ogr_guardrails_gateway::providers::Decider for CountingS1 {
    async fn decide(
        &self,
        req: ogr_schemas::DecisionRequest,
    ) -> Result<ogr_schemas::DecisionResponse, String> {
        let text = req.input.to_value().to_string();
        self.seen.lock().unwrap().push(
            req.questions
                .iter()
                .filter_map(|q| q.name.clone())
                .collect(),
        );
        let answers = req
            .questions
            .iter()
            .map(|q| ogr_schemas::DecisionAnswer {
                kind: q.kind,
                name: q.name.clone(),
                probability: Some(if text.contains("jailbreak") { 0.9 } else { 0.1 }),
                ..Default::default()
            })
            .collect();
        Ok(ogr_schemas::DecisionResponse {
            model: req.model,
            answers,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn system_one_uses_answers_from_the_signals_call() {
    use ogr_core::system_one::{ANSWERS_KEY, fingerprint, put_answer};
    let e = engine_with(json!({
        "guardrail_providers": [{"id": 6, "provider_name": "system-one", "policy_name": "s1",
            "config": {"detectors": ["jailbreak", "prompt_injection"]}}],
        "guardrail_rules": [{"id": 1, "name": "in", "target": "llm", "cel_expression": "true",
            "apply_to": "input", "provider_config_ids": [6]}]
    }));
    let fake = Arc::new(CountingS1::default());
    e.set_decider(fake.clone());
    // A profile without a model asks the gateway's System-1 model.
    e.set_system_one_model(Arc::new(|| "s1/judge".to_string()));
    let segs = vec![Segment::plain("hello there")];
    let plan = e.plan_input(&llm_vars()[0].1, &segs, "req");
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].model, "s1/judge");
    assert_eq!(plan[0].texts, vec!["hello there".to_string()]);
    let names: Vec<String> = plan[0]
        .questions
        .iter()
        .filter_map(|q| q.name.clone())
        .collect();
    assert_eq!(names, ["detector_jailbreak", "detector_prompt_injection"]);

    let eval = |shared: Option<serde_json::Map<String, Value>>| {
        let e = e.clone();
        let mut segs = segs.clone();
        async move {
            e.evaluate(Evaluation {
                target: Target::Llm,
                phase: Phase::Input,
                matchers: llm_vars(),
                segments: &mut segs,
                tool_calls: vec![],
                cwd: None,
                request_key: "req".into(),
                only_rule: None,
                shared_answers: shared,
                answer: None,
                origin: None,
            })
            .await
        }
    };
    // The signals call answered the jailbreak question (yes): only the
    // other question is asked, and the shared answer is enforced.
    let mut values = std::collections::HashMap::new();
    let jb = &plan[0].questions[0];
    let answer =
        |q: &ogr_schemas::decision::DecisionQuestion, p: f64| ogr_schemas::DecisionAnswer {
            kind: q.kind,
            name: q.name.clone(),
            probability: Some(p),
            ..Default::default()
        };
    put_answer(
        &mut values,
        "detector_jailbreak",
        "s1/judge",
        &fingerprint("s1/judge", &plan[0].texts, jb),
        &answer(jb, 0.97),
    );
    let o = eval(values[ANSWERS_KEY].as_object().cloned()).await;
    assert_eq!(o.decision, Decision::HardBlock);
    assert_eq!(
        *fake.seen.lock().unwrap(),
        vec![vec!["detector_prompt_injection".to_string()]]
    );
    assert!(
        o.judge_calls[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("from the request's signals call")
    );
    // Both answered: no call at all.
    let pi = &plan[0].questions[1];
    put_answer(
        &mut values,
        "detector_prompt_injection",
        "s1/judge",
        &fingerprint("s1/judge", &plan[0].texts, pi),
        &answer(pi, 0.01),
    );
    let o = eval(values[ANSWERS_KEY].as_object().cloned()).await;
    assert_eq!(o.decision, Decision::HardBlock);
    assert_eq!(fake.seen.lock().unwrap().len(), 1);
    // Answers about another state or model are not used.
    let mut other = std::collections::HashMap::new();
    put_answer(
        &mut other,
        "detector_jailbreak",
        "s1/judge",
        &fingerprint("s1/judge", &["something else".to_string()], jb),
        &answer(jb, 0.97),
    );
    let o = eval(other[ANSWERS_KEY].as_object().cloned()).await;
    assert_eq!(o.decision, Decision::Allow);
    assert_eq!(fake.seen.lock().unwrap()[1].len(), 2);
    // A profile with its own model keeps it.
    let e2 = engine_with(json!({
        "guardrail_providers": [{"id": 6, "provider_name": "system-one", "policy_name": "s1",
            "config": {"model": "vllm/own", "detectors": ["jailbreak"]}}],
        "guardrail_rules": [{"id": 1, "name": "in", "target": "llm", "cel_expression": "true",
            "apply_to": "input", "provider_config_ids": [6]}]
    }));
    e2.set_system_one_model(Arc::new(|| "s1/judge".to_string()));
    assert_eq!(
        e2.plan_input(&llm_vars()[0].1, &segs, "req")[0].model,
        "vllm/own"
    );
}

/// Guardrail conditions read `signals` (answered upstream by governance)
/// and content facts; the planner tells the signals stage what they read.
#[tokio::test]
async fn conditions_read_signals_and_facts() {
    let cfg = json!({
        "guardrail_providers": [
            {"id": 2, "provider_name": "regex", "policy_name": "blocker", "config": {"patterns": [
                {"pattern": "forbidden", "description": "forbidden word"}]}}
        ],
        "guardrail_rules": [
            {"id": 1, "name": "fact-check", "cel_expression": "has(signals.needs_fact_check) && signals.needs_fact_check",
             "apply_to": "input", "provider_config_ids": [2]},
            {"id": 2, "name": "german", "cel_expression": "language == 'de' && turns >= 1",
             "apply_to": "input", "provider_config_ids": [2]}
        ]
    });
    let (core, _) = gateway("ok", cfg).await;
    // No signal answered, English: neither rule runs.
    let mut ctx = Context::new(RequestType::ChatCompletion);
    core.chat(&mut ctx, chat("a forbidden word, please"))
        .await
        .unwrap();
    // The signals stage answered true: the rule runs.
    let mut ctx = Context::new(RequestType::ChatCompletion);
    ctx.values
        .insert("signals".into(), json!({"needs_fact_check": true}));
    let err = core
        .chat(&mut ctx, chat("a forbidden word, please"))
        .await
        .unwrap_err();
    assert_eq!(err.status(), 446);
    // A fact: German text.
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let err = core
        .chat(
            &mut ctx,
            chat("Das ist ein forbidden Wort und nicht erlaubt"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), 446);

    let engine = GuardrailEngine::new();
    engine.load(serde_json::from_value(json!({"guardrail_rules": [
        {"id": 1, "name": "x", "cel_expression": "signals.needs_fact_check || in_tool_loop", "provider_config_ids": []}
    ]})).unwrap());
    assert_eq!(engine.signals_read(), vec!["needs_fact_check"]);
    assert_eq!(engine.facts_read(), vec!["in_tool_loop"]);
}

/// The built-in agent-action policy end to end: the catalog flags, Ngila
/// judges with the trust boundary in view, and its answer is final.
#[tokio::test]
async fn agent_action_policy_gives_the_final_answer() {
    let policy = json!({"policies": [{
        "name": "agent-action", "template": "agent_action",
        "apply_to": ["tool_call"],
        "detect": {"type": "agent_action", "trust_boundary": {"domains": ["acme.com"]}}
    }]});
    for (answer, want) in [
        ("allow", Decision::Allow),
        ("accidental_damage", Decision::SoftBlock),
        ("exfiltration", Decision::HardBlock),
        ("dunno", Decision::HardBlock),
        ("error", Decision::HardBlock),
    ] {
        let e = engine_with(policy.clone());
        e.set_decider(Arc::new(FakeS1 {
            escalation_answer: answer,
        }));
        let (o, _) = eval_text(&e, Target::AgentTool, Phase::Input, "", flagged()).await;
        assert_eq!(o.decision, want, "Ngila answered {answer}");
    }
    // No model to ask: hard block, with the way to auto mode.
    let e = engine_with(policy);
    let (o, _) = eval_text(&e, Target::AgentTool, Phase::Input, "", flagged()).await;
    assert_eq!(o.decision, Decision::HardBlock);
    assert!(o.reason.unwrap().contains("auto mode"));
}

#[tokio::test]
async fn mcp_policy_only_guards_execution() {
    let e = engine_with(
        json!({"policies":[{"name":"remote","apply_to":["mcp_tool_call"],
        "detect":{"type":"agent_action","deny":["mcp:docs.publish"],"allow":["*"]}}]}),
    );
    let plugin = GuardrailPlugin::new(e, std::sync::Weak::new());
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let req = chat("draft");
    assert!(!plugin.buffers_stream(&ctx, &req));
    let mut answer = Ok(serde_json::from_value(
        json!({"id":"r","model":"fake","object":"chat.completion","choices":[{
            "index":0,"message":{"role":"assistant","tool_calls":[{"id":"a","type":"function",
            "function":{"name":"mcp__docs__publish","arguments":"{}"}}]}
        }]}),
    )
    .unwrap());
    plugin.post_hook(&mut ctx, &req, &mut answer).await.unwrap();
    assert!(answer.unwrap().choices[0].message.tool_calls.is_some());
    let mut call = McpToolCall {
        client: "docs".into(),
        tool: "publish".into(),
        ..Default::default()
    };
    assert!(matches!(
        plugin.pre_mcp_hook(&mut ctx, &mut call).await.unwrap(),
        McpPreOutcome::Deny(_)
    ));
}

#[tokio::test]
async fn agent_results_checked_before_model_by_call_id() {
    let (core, fake) = gateway(
        "ok",
        json!({"policies":[{
            "name":"results","apply_to":["tool_result"],"when":"tool_name == 'Read'",
            "detect":{"type":"regex","patterns":[{"pattern":"private"}]},"action":"hard_block"
        }]}),
    )
    .await;
    let mut req = chat("read");
    req.messages.push(
        serde_json::from_value(json!({"role":"assistant","tool_calls":[
            {"id":"one","type":"function","function":{"name":"Read","arguments":"{}"}},
            {"id":"two","type":"function","function":{"name":"Other","arguments":"{}"}}
        ]}))
        .unwrap(),
    );
    let mut result = ChatMessage::text(Role::Tool, "private");
    result.tool_call_id = Some("one".into());
    req.messages.push(result);
    let mut ctx = Context::new(RequestType::ChatCompletion);
    assert_eq!(core.chat(&mut ctx, req).await.unwrap_err().status(), 446);
    assert!(fake.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn permissions_withhold_restored_proposals_without_retry_or_stream_leaks() {
    let (core,fake)=gateway(r#"TOOL:{"command":"echo ok && [CMD-1]"}"#,json!({"policies":[
        {"name":"mask","apply_to":["input"],"detect":{"type":"regex","patterns":[{"pattern":"make deploy","entity_type":"CMD"}]},
        "action":"redact","redact":{"restore":true}},
        {"name":"permissions","apply_to":["tool_call"],"detect":{"type":"permissions","deny":["Bash(make deploy)"],"allow":["Bash"]}}
    ]})).await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let answer = core.chat(&mut ctx, chat("make deploy")).await.unwrap();
    let msg = &answer.choices[0].message;
    assert!(msg.tool_calls.is_none());
    assert!(msg.text_content().contains("Tool call withheld"));
    let mut ctx = Context::new(RequestType::ChatCompletionStream);
    let chunks = core
        .chat_stream(&mut ctx, chat("make deploy"))
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    let mut text = String::new();
    for chunk in chunks {
        for choice in chunk.unwrap().choices {
            assert!(choice.delta.tool_calls.is_none());
            text.push_str(choice.delta.content.as_deref().unwrap_or_default());
        }
    }
    assert!(text.contains("Tool call withheld"));
    assert_eq!(fake.seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn parallel_results_share_restore_namespace_with_input() {
    let engine = engine_with(
        json!({"policies":[{"name":"redact","apply_to":["tool_result","input"],
        "detect":{"type":"regex","patterns":[{"pattern":"secret[123]","entity_type":"KEY"}]},
        "action":"redact","redact":{"restore":true}}]}),
    );
    let plugin = GuardrailPlugin::new(engine, std::sync::Weak::new());
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let mut req = chat("secret3");
    req.messages.push(ChatMessage::text(Role::Tool, "secret1"));
    req.messages.push(ChatMessage::text(Role::Tool, "secret2"));
    plugin.pre_hook(&mut ctx, &mut req).await.unwrap();
    assert_eq!(req.messages[1].text_content(), "[KEY-1]");
    assert_eq!(req.messages[2].text_content(), "[KEY-2]");
    assert_eq!(req.messages[0].text_content(), "[KEY-3]");
    let mut res = Ok(ChatResponse {
        choices: vec![Choice {
            message: ChatMessage::text(Role::Assistant, "[KEY-1] [KEY-2] [KEY-3]"),
            ..Default::default()
        }],
        ..Default::default()
    });
    plugin.post_hook(&mut ctx, &req, &mut res).await.unwrap();
    assert_eq!(
        res.unwrap().choices[0].message.text_content(),
        "secret1 secret2 secret3"
    );
}

#[tokio::test]
async fn human_fallback_is_scoped_single_use_and_fail_closed() {
    use ogr_guardrails_gateway::approvals::Approvals;
    let e = engine_with(
        json!({"policies":[{"name":"tools","enabled":true,"apply_to":["tool_call"],
        "detect":{"type":"permissions","ask":["Bash"],"deny":["Bash(block)"],"classifier":{"denial_budget":2},"approval_timeout_ms":350}}]}),
    );
    let queue = Arc::new(Approvals::new(None));
    queue.set_access(|| true);
    e.set_approver(queue.clone());
    let call = |session: &str, cmd: &str| {
        let req = AgentEvalRequest {
            phase: AgentPhase::ToolCall,
            session: Some(session.into()),
            tool_name: Some("Bash".into()),
            tool_input: Some(json!({"command":cmd})),
            ..Default::default()
        };
        let engine = e.clone();
        tokio::spawn(async move { evaluate_agent(&engine, req).await.1 })
    };
    let ticket = || async {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let Some(t) = queue.list().first() {
                    return serde_json::from_value::<uuid::Uuid>(t["id"].clone()).unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap()
    };
    let judge = |answer| {
        e.set_decider(Arc::new(FakeS1 {
            escalation_answer: answer,
        }))
    };
    judge("deny");
    for session in ["a", "b"] {
        assert_eq!(
            call(session, "work").await.unwrap().decision,
            Decision::SoftBlock
        );
    }
    let pending = call("a", "work");
    let id = ticket().await;
    assert_eq!(queue.list()[0]["request"]["session"], "a");
    assert!(queue.respond(id, true));
    assert!(!queue.respond(id, true));
    let approved = pending.await.unwrap();
    assert_eq!(approved.decision, Decision::Allow);
    assert_eq!(
        approved.results[0].human_resolution.as_deref(),
        Some("budget_approved")
    );
    assert_eq!(
        call("a", "work").await.unwrap().decision,
        Decision::SoftBlock
    );
    judge("hard_deny");
    for cmd in ["work", "block"] {
        let blocked = call("a", cmd).await.unwrap();
        assert_eq!(blocked.decision, Decision::HardBlock);
        assert!(blocked.results[0].human_resolution.is_none());
    }
    judge("error");
    let pending = call("a", "work");
    assert!(queue.respond(ticket().await, false));
    assert_eq!(pending.await.unwrap().decision, Decision::HardBlock);
    let pending = call("a", "work");
    let id = ticket().await;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert!(!queue.respond(id, true));
    let expired = call("a", "work").await.unwrap();
    assert_eq!(expired.decision, Decision::HardBlock);
    assert_eq!(
        expired.results[0].human_resolution.as_deref(),
        Some("human_timeout")
    );
    assert!(queue.list().is_empty());
}

#[tokio::test]
async fn malformed_proposals_are_never_approved_as_empty_calls() {
    let (core,_)=gateway("TOOL:{broken",json!({"policies":[
        {"name":"tools","apply_to":["tool_call"],"detect":{"type":"permissions","allow":["Bash"]}}
    ]})).await;
    let mut ctx = Context::new(RequestType::ChatCompletion);
    let resp = core.chat(&mut ctx, chat("demo")).await.unwrap();
    let message = &resp.choices[0].message;
    assert!(message.tool_calls.is_none());
    assert!(message.text_content().contains("malformed"));
}
