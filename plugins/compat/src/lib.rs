//! Compatibility plugin (Bifrost `plugins/compat`), driven by
//! `client_config.compat` (Settings → Compatibility) and the per-request
//! `x-ogr-compat` header.
//!
//! What it does in OpenGuardrails (no model catalog, so built-in rules):
//!
//! - `should_drop_params`: drop parameters the target model family rejects
//!   (OpenAI reasoning models: sampling/penalty/logprob params; Anthropic:
//!   penalties, logit bias, logprobs, seed, `n`; Claude: `top_p` when
//!   `temperature` is also set). Dropped keys are reported in
//!   `extra_fields.dropped_compat_plugin_params` and the request log metadata.
//! - `should_convert_params`: rewrite values the model does not accept
//!   (`reasoning_effort: "minimal"` → `"low"` on o-series models).
//! - `convert_text_to_chat`, `convert_chat_to_responses`, `azure_deepseek`,
//!   `force_reasoning_only_models_to_responses`: accepted and stored. The gateway
//!   always serves `/v1/completions` and the Responses API through chat
//!   completions, so these need no per-request conversion.
//! - `convert_decision_to_responses` (opt-in, default off as in Bifrost): a
//!   decision request on a model without native decisions is answered through
//!   decision emulation (a forced `emit_decision` function call on the model's
//!   chat completion). The engine checks nativeness per attempt, so a native
//!   primary with an LLM fallback emulates only the fallback.
//!
//! `x-ogr-compat` turns features on for one request: a JSON array
//! (`["should_drop_params"]`) or a comma-separated list.

use std::sync::Arc;

use async_trait::async_trait;
use ogr_core::{Context, DecisionPreOutcome, EMULATE_DECISION_KEY, Plugin, PreHookOutcome};
use ogr_schemas::{ChatRequest, ChatResponse, DecisionRequest, OgrError, split_model};
use serde_json::{Value, json};

pub const PLUGIN_NAME: &str = "compat";
pub const HEADER_COMPAT: &str = "x-ogr-compat";
pub const DROPPED_KEY: &str = "dropped_compat_plugin_params";

pub const FEATURES: &[&str] = &[
    "convert_text_to_chat",
    "convert_chat_to_responses",
    "should_drop_params",
    "should_convert_params",
    "azure_deepseek",
    "force_reasoning_only_models_to_responses",
    "convert_decision_to_responses",
];

/// Returns the live `client_config.compat` object.
pub type ConfigSource = Arc<dyn Fn() -> Value + Send + Sync>;

pub struct Compat {
    source: ConfigSource,
}

impl Compat {
    pub fn new(source: ConfigSource) -> Self {
        Self { source }
    }

    fn enabled(&self, ctx: &Context, feature: &str) -> bool {
        if header_features(ctx).iter().any(|f| f == feature) {
            return true;
        }
        (self.source)()
            .get(feature)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

fn header_features(ctx: &Context) -> Vec<String> {
    let Some(h) = ctx.header(HEADER_COMPAT) else {
        return vec![];
    };
    if let Ok(Value::Array(a)) = serde_json::from_str::<Value>(h) {
        return a
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .collect();
    }
    h.split(',').map(|s| s.trim().to_string()).collect()
}

fn base_model(model: &str) -> String {
    let (_, m) = split_model(model);
    m.rsplit('/').next().unwrap_or(m).to_ascii_lowercase()
}

fn provider_of(ctx: &Context, req: &ChatRequest) -> String {
    let (p, _) = split_model(&req.model);
    p.map(String::from)
        .or_else(|| ctx.provider.clone())
        .unwrap_or_default()
}

/// OpenAI reasoning models (o1/o3/o4 families, gpt-5 except the chat variants).
fn openai_reasoning(model: &str) -> bool {
    let m = base_model(model);
    let o_series = m.len() >= 2 && m.starts_with('o') && m.as_bytes()[1].is_ascii_digit();
    o_series || (m.starts_with("gpt-5") && !m.contains("chat"))
}

fn o_series(model: &str) -> bool {
    let m = base_model(model);
    m.len() >= 2 && m.starts_with('o') && m.as_bytes()[1].is_ascii_digit()
}

/// Parameters the target rejects, by provider family.
fn unsupported(provider: &str, model: &str) -> &'static [&'static str] {
    match provider {
        "openai" | "azure" if openai_reasoning(model) => &[
            "temperature",
            "top_p",
            "presence_penalty",
            "frequency_penalty",
            "logprobs",
            "top_logprobs",
            "logit_bias",
        ],
        "anthropic" | "bedrock"
            if provider == "anthropic" || base_model(model).contains("claude") =>
        {
            &[
                "frequency_penalty",
                "presence_penalty",
                "logit_bias",
                "logprobs",
                "top_logprobs",
                "seed",
                "n",
            ]
        }
        _ => &[],
    }
}

/// Drop unsupported params; returns the dropped keys (sorted).
pub fn drop_params(provider: &str, req: &mut ChatRequest) -> Vec<String> {
    let mut dropped: Vec<String> = unsupported(provider, &req.model)
        .iter()
        .filter(|k| req.extra.remove(**k).is_some())
        .map(|k| k.to_string())
        .collect();
    let claude = provider == "anthropic" || base_model(&req.model).contains("claude");
    if claude && req.extra.contains_key("temperature") && req.extra.remove("top_p").is_some() {
        dropped.push("top_p".into());
    }
    dropped.sort();
    dropped
}

/// Convert unsupported values; returns human-readable changes.
pub fn convert_params(provider: &str, req: &mut ChatRequest) -> Vec<String> {
    let mut changes = Vec::new();
    if matches!(provider, "openai" | "azure")
        && o_series(&req.model)
        && req.extra.get("reasoning_effort").and_then(Value::as_str) == Some("minimal")
    {
        req.extra.insert("reasoning_effort".into(), json!("low"));
        changes.push("reasoning_effort: minimal -> low".into());
    }
    changes
}

#[async_trait]
impl Plugin for Compat {
    fn name(&self) -> &str {
        PLUGIN_NAME
    }

    fn stream_use(&self, _ctx: &Context, _req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        ogr_core::StreamUse::None
    }

    async fn pre_hook(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
    ) -> anyhow::Result<PreHookOutcome> {
        ctx.values.remove(DROPPED_KEY);
        let provider = provider_of(ctx, req);
        if self.enabled(ctx, "should_drop_params") {
            let dropped = drop_params(&provider, req);
            if !dropped.is_empty() {
                tracing::debug!(model = %req.model, ?dropped, "compat: dropped unsupported params");
                ctx.values.insert(DROPPED_KEY.into(), json!(dropped));
            }
        }
        if self.enabled(ctx, "should_convert_params") {
            let changes = convert_params(&provider, req);
            if !changes.is_empty() {
                tracing::debug!(model = %req.model, ?changes, "compat: converted param values");
                ctx.values
                    .insert("compat_converted_params".into(), json!(changes));
            }
        }
        Ok(PreHookOutcome::Continue)
    }

    async fn pre_decision_hook(
        &self,
        ctx: &mut Context,
        _req: &mut DecisionRequest,
    ) -> anyhow::Result<DecisionPreOutcome> {
        if self.enabled(ctx, "convert_decision_to_responses") {
            ctx.values
                .insert(EMULATE_DECISION_KEY.into(), Value::Bool(true));
        }
        Ok(DecisionPreOutcome::Continue)
    }

    async fn post_hook(
        &self,
        ctx: &mut Context,
        _req: &ChatRequest,
        result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        if let (Ok(resp), Some(d)) = (result, ctx.values.get(DROPPED_KEY).cloned()) {
            let ef = resp
                .extra
                .entry("extra_fields")
                .or_insert_with(|| json!({}));
            if let Some(o) = ef.as_object_mut() {
                o.insert(DROPPED_KEY.into(), d.clone());
            }
            let meta = ctx
                .values
                .entry("log_metadata".into())
                .or_insert_with(|| json!({}));
            if let Some(o) = meta.as_object_mut() {
                o.insert(DROPPED_KEY.into(), d.clone());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::{ChatMessage, RequestType, Role};

    fn req(model: &str, extra: Value) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            messages: vec![ChatMessage::text(Role::User, "hi")],
            extra: extra.as_object().unwrap().clone(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn decision_emulation_flag() {
        let off = Compat::new(Arc::new(|| json!({})));
        let mut ctx = Context::new(RequestType::Decision);
        let mut r = DecisionRequest::default();
        off.pre_decision_hook(&mut ctx, &mut r).await.unwrap();
        assert!(!ctx.values.contains_key(EMULATE_DECISION_KEY));
        ctx.headers
            .insert(HEADER_COMPAT.into(), "convert_decision_to_responses".into());
        off.pre_decision_hook(&mut ctx, &mut r).await.unwrap();
        assert_eq!(ctx.values[EMULATE_DECISION_KEY], json!(true));
        let on = Compat::new(Arc::new(|| json!({"convert_decision_to_responses": true})));
        let mut ctx = Context::new(RequestType::Decision);
        on.pre_decision_hook(&mut ctx, &mut r).await.unwrap();
        assert_eq!(ctx.values[EMULATE_DECISION_KEY], json!(true));
    }

    #[test]
    fn drops_by_family() {
        let mut r = req(
            "openai/o3-mini",
            json!({"temperature": 0.2, "top_p": 1, "max_tokens": 5}),
        );
        assert_eq!(drop_params("openai", &mut r), vec!["temperature", "top_p"]);
        assert!(r.extra.contains_key("max_tokens"));
        let mut r = req("openai/gpt-4o", json!({"temperature": 0.2}));
        assert!(drop_params("openai", &mut r).is_empty());
        let mut r = req(
            "anthropic/claude-sonnet-4-5",
            json!({"temperature": 0.2, "top_p": 0.9, "seed": 1, "presence_penalty": 0.1}),
        );
        assert_eq!(
            drop_params("anthropic", &mut r),
            vec!["presence_penalty", "seed", "top_p"]
        );
        assert!(r.extra.contains_key("temperature"));
    }

    #[tokio::test]
    async fn toggles_and_header() {
        let cfg = Arc::new(std::sync::Mutex::new(json!({"should_drop_params": false})));
        let c2 = cfg.clone();
        let p = Compat::new(Arc::new(move || c2.lock().unwrap().clone()));
        let mut ctx = Context::new(RequestType::ChatCompletion);
        let mut r = req(
            "openai/o1",
            json!({"temperature": 0.5, "reasoning_effort": "minimal"}),
        );
        p.pre_hook(&mut ctx, &mut r).await.unwrap();
        assert!(r.extra.contains_key("temperature"), "off by default");
        ctx.headers.insert(
            HEADER_COMPAT.into(),
            r#"["should_drop_params","should_convert_params"]"#.into(),
        );
        p.pre_hook(&mut ctx, &mut r).await.unwrap();
        assert!(!r.extra.contains_key("temperature"));
        assert_eq!(r.extra["reasoning_effort"], json!("low"));
        let mut result = Ok(ChatResponse::default());
        p.post_hook(&mut ctx, &r, &mut result).await.unwrap();
        assert_eq!(
            result.unwrap().extra["extra_fields"][DROPPED_KEY],
            json!(["temperature"])
        );

        *cfg.lock().unwrap() = json!({"should_drop_params": true});
        let mut ctx = Context::new(RequestType::ChatCompletion);
        let mut r = req("openai/gpt-5", json!({"logit_bias": {}}));
        p.pre_hook(&mut ctx, &mut r).await.unwrap();
        assert!(r.extra.is_empty());
        ctx.headers
            .insert(HEADER_COMPAT.into(), "should_convert_params, x".into());
        assert_eq!(header_features(&ctx), vec!["should_convert_params", "x"]);
    }
}
