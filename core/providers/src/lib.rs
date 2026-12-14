//! Provider implementations, one module per provider (mirrors Bifrost `core/providers`).
//!
//! - [`openai`]: OpenAI and the OpenAI-compatible family (Azure, Groq, DeepSeek,
//!   Mistral, xAI, Cerebras, Fireworks, Together, Perplexity, OpenRouter, Nebius,
//!   Parasail, Ollama, vLLM, SGLang, LM Studio) sharing one implementation.
//! - [`anthropic`]: Messages API.
//! - [`gemini`]: Generative Language API (generateContent / streamGenerateContent).
//! - [`bedrock`]: AWS Bedrock Converse API (SigV4).
//! - [`typesafe`]: TypeSafe System One (`typesafe`) — decisions only.
//! - [`ngila`]: Ngila-Judge over the Ngila API, its own System One contract;
//!   Xiangxin (`xiangxin`) speaks the same contract
//!   (spans; image, audio and video assets) — decisions only.
//! - [`decision_hosts`]: native decisions on the OpenAI-compatible family.
//! - [`responses`]: OpenAI Responses API ⇄ chat conversion (used by `/v1/responses`).
//!
//! The format converters are public so drop-in integrations (`/anthropic`,
//! `/genai`, `/openai/v1/responses`) can reuse them in the reverse direction.

use std::sync::Arc;

use ogr_core::{Provider, ProviderConfig};

pub mod anthropic;
pub mod bedrock;
pub mod chatgpt;
pub mod common;
pub mod decision_hosts;
pub mod gemini;
pub mod gemini_decision;
pub mod ngila;
pub mod openai;
pub mod responses;
pub mod typesafe;

/// Built-in provider names (Bifrost `schemas.ModelProvider` subset implemented here).
pub const BUILTIN_PROVIDERS: &[&str] = &[
    "openai",
    "azure",
    "anthropic",
    "gemini",
    "bedrock",
    "groq",
    "deepseek",
    "mistral",
    "xai",
    "cerebras",
    "fireworks",
    "together",
    "perplexity",
    "openrouter",
    "nebius",
    "parasail",
    "ollama",
    "vllm",
    "sgl",
    "lmstudio",
    "baseten",
    "typesafe",
    "ngila",
    "xiangxin",
];

/// Whether `name` is a built-in provider.
pub fn is_builtin(name: &str) -> bool {
    BUILTIN_PROVIDERS.contains(&name)
}

/// Create a provider instance for `name` with `config`.
///
/// Built-in names map to their implementation; any other name is a custom
/// provider and must set `custom_provider_config.base_provider_type`.
pub fn create(name: &str, config: &ProviderConfig) -> Result<Arc<dyn Provider>, String> {
    let custom = config.custom_provider_config.as_ref();
    if custom.is_none() && !is_builtin(name) {
        return Err(format!(
            "unknown provider '{name}': custom providers must set custom_provider_config.base_provider_type"
        ));
    }
    let base = custom
        .map(|c| c.base_provider_type.as_str())
        .filter(|b| !b.is_empty())
        .unwrap_or(name);
    let p: Arc<dyn Provider> = match base {
        "anthropic" => Arc::new(anthropic::AnthropicProvider::new(name, config)?),
        "gemini" => Arc::new(gemini::GeminiProvider::new(name, config)?),
        "typesafe" => Arc::new(typesafe::TypesafeProvider::new(
            name,
            typesafe::SystemOneService::Typesafe,
            config,
        )?),
        "ngila" => Arc::new(ngila::NgilaProvider::new(name, config)?),
        "xiangxin" => Arc::new(ngila::NgilaProvider::for_service(
            name,
            &ngila::XIANGXIN,
            config,
        )?),
        "bedrock" => {
            if custom.is_some_and(|c| c.is_key_less) {
                return Err("bedrock providers cannot be key-less".into());
            }
            Arc::new(bedrock::BedrockProvider::new(name, config)?)
        }
        "openai" if custom.is_some() => Arc::new(openai::OpenAiCompatProvider::new(
            name,
            openai::custom_spec(),
            config,
        )?),
        other => match openai::spec_for(other) {
            Some(spec) => Arc::new(openai::OpenAiCompatProvider::new(name, spec, config)?),
            None => {
                return Err(format!(
                    "unsupported provider type '{base}' for provider '{name}'"
                ));
            }
        },
    };
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_core::provider::CustomProviderConfig;

    #[test]
    fn creates_builtins_and_customs() {
        let cfg = ProviderConfig::default();
        for name in [
            "openai",
            "anthropic",
            "gemini",
            "groq",
            "deepseek",
            "azure",
            "bedrock",
        ] {
            let p = create(name, &cfg).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(p.name(), name);
        }
        assert!(!create("vllm", &cfg).unwrap().requires_key());
        assert!(create("nope", &cfg).is_err());

        let mut custom = ProviderConfig::default();
        custom.network_config.base_url = Some("http://localhost:9999/v1".into());
        custom.custom_provider_config = Some(CustomProviderConfig {
            base_provider_type: "openai".into(),
            is_key_less: true,
            extra: Default::default(),
        });
        let p = create("my-llm", &custom).unwrap();
        assert_eq!(p.name(), "my-llm");
        assert!(!p.requires_key());
        custom
            .custom_provider_config
            .as_mut()
            .unwrap()
            .base_provider_type = "anthropic".into();
        assert!(create("my-claude", &custom).is_ok());
        custom
            .custom_provider_config
            .as_mut()
            .unwrap()
            .base_provider_type = "cohere-x".into();
        assert!(create("x", &custom).is_err());
    }
}
