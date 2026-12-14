//! Judge backed by the gateway's own [`ogr_core::Engine`]: the
//! `prompt-guardrail` judge request is an ordinary chat completion to
//! `judge_provider/judge_model`, marked so the guardrail plugin skips it.

use std::sync::Weak;

use async_trait::async_trait;
use ogr_core::{Context, Engine};
use ogr_schemas::{ChatMessage, ChatRequest, DecisionRequest, DecisionResponse, RequestType, Role};
use serde_json::{Map, Value, json};

use crate::plugin::SKIP_GUARDRAILS_KEY;
use crate::providers::{Decider, Judge, JudgeReply};

/// Decision runner backed by the gateway's own [`Engine`]: the `system-one`
/// guardrail's request is an ordinary decision request (logged and governed
/// like any other), marked so the guardrail plugin skips it, and allowed to
/// run on an ordinary LLM through decision emulation.
pub struct EngineDecider {
    engine: Weak<Engine>,
}

impl EngineDecider {
    pub fn new(engine: Weak<Engine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl Decider for EngineDecider {
    async fn decide(&self, req: DecisionRequest) -> Result<DecisionResponse, String> {
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| "gateway engine is shutting down".to_string())?;
        let mut ctx = Context::new(RequestType::Decision);
        ctx.values
            .insert(SKIP_GUARDRAILS_KEY.into(), Value::Bool(true));
        ctx.values
            .insert("ogr_internal".into(), json!("guardrail_system_one"));
        ctx.values
            .insert(ogr_core::EMULATE_DECISION_KEY.into(), Value::Bool(true));
        engine.decision(&mut ctx, req).await.map_err(|e| {
            // No key for the model, or no provider for it: nobody can judge.
            let m = &e.error.message;
            if m.starts_with("no key configured")
                || m.starts_with("no configured provider serves model")
                || m == "no provider available"
            {
                format!("{} {m}", crate::providers::system_one::NOT_CONFIGURED)
            } else {
                format!("decision request failed: {m}")
            }
        })
    }
}

pub struct EngineJudge {
    engine: Weak<Engine>,
}

impl EngineJudge {
    /// Holds a weak reference: the engine owns the guardrail plugin.
    pub fn new(engine: Weak<Engine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl Judge for EngineJudge {
    async fn complete(
        &self,
        provider: &str,
        model: &str,
        system: &str,
        user: &str,
        max_tokens: u32,
    ) -> Result<JudgeReply, String> {
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| "gateway engine is shutting down".to_string())?;
        let mut ctx = Context::new(RequestType::ChatCompletion);
        ctx.values
            .insert(SKIP_GUARDRAILS_KEY.into(), Value::Bool(true));
        ctx.values
            .insert("ogr_internal".into(), json!("guardrail_judge"));
        let mut extra = Map::new();
        extra.insert("max_tokens".into(), json!(max_tokens));
        let req = ChatRequest {
            model: format!("{provider}/{model}"),
            messages: vec![
                ChatMessage::text(Role::System, system),
                ChatMessage::text(Role::User, user),
            ],
            extra,
            ..Default::default()
        };
        let resp = engine
            .chat(&mut ctx, req)
            .await
            .map_err(|e| format!("judge request failed: {}", e.error.message))?;
        let text = resp
            .choices
            .first()
            .map(|c| c.message.text_content())
            .unwrap_or_default();
        let usage = resp.usage.unwrap_or_default();
        Ok(JudgeReply {
            text,
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
        })
    }
}
