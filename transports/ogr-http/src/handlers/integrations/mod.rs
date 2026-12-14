//! Drop-in integrations (Bifrost `transports/bifrost-http/integrations`): each
//! accepts a provider-native request, converts it to the canonical chat
//! format, runs it through the engine (so plugins and guardrails apply) and
//! converts the result back to the native format, including errors.
//!
//! Model routing: `provider/model` routes explicitly; a bare model goes to the
//! integration's default provider (`openai`, `anthropic`, `gemini`) unless a
//! configured key lists it; `x-model-provider` overrides both.

use axum::Router;

use crate::state::SharedState;

pub mod anthropic;
pub mod chatgpt;
pub mod genai;
pub mod openai;
pub mod typesafe;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .merge(openai::routes())
        .merge(anthropic::routes())
        .merge(chatgpt::routes())
        .merge(genai::routes())
        .merge(typesafe::routes())
}
