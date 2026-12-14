//! Unified request/response types shared across OpenGuardrails (mirrors Bifrost `core/schemas`).
//!
//! The canonical wire shape is OpenAI Chat Completions. Every typed struct keeps
//! unknown fields in a flattened `extra` map so provider-specific parameters
//! round-trip losslessly. Provider adapters convert their native formats
//! (Anthropic Messages, Gemini generateContent, OpenAI Responses) to and from
//! these types.

pub mod a2a;
pub mod chat;
pub mod decision;
pub mod embedding;
pub mod error;
pub mod mcp;
pub mod models;
pub mod system_one;
pub mod toolschema;

pub use a2a::*;
pub use chat::*;
pub use decision::{
    DecisionAnswer, DecisionBox, DecisionChoice, DecisionCriteria, DecisionData, DecisionInput,
    DecisionInputContent, DecisionInputMessage, DecisionInputPart, DecisionLevel,
    DecisionProbability, DecisionQuestion, DecisionRequest, DecisionResponse, DecisionScalar,
    DecisionSpan, DecisionText, DecisionType,
};
pub use embedding::*;
pub use error::*;
pub use mcp::*;
pub use models::*;

/// Kind of inference request, used by routing, plugins, logging and guardrails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestType {
    ChatCompletion,
    ChatCompletionStream,
    Responses,
    ResponsesStream,
    Embedding,
    ListModels,
    TextCompletion,
    /// Decision (System-1) request (Bifrost `decisions`).
    #[serde(rename = "decisions")]
    Decision,
}

impl RequestType {
    pub fn is_stream(self) -> bool {
        matches!(self, Self::ChatCompletionStream | Self::ResponsesStream)
    }
}

/// Split `"provider/model"` into its parts. A bare model returns `(None, model)`.
pub fn split_model(model: &str) -> (Option<&str>, &str) {
    match model.split_once('/') {
        Some((p, m)) if !p.is_empty() && !m.is_empty() => (Some(p), m),
        _ => (None, model),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_model_parts() {
        assert_eq!(split_model("openai/gpt-4o"), (Some("openai"), "gpt-4o"));
        assert_eq!(split_model("gpt-4o"), (None, "gpt-4o"));
        assert_eq!(
            split_model("openrouter/meta/llama"),
            (Some("openrouter"), "meta/llama")
        );
    }
}
