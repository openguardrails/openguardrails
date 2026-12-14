//! Core engine: request lifecycle, provider dispatch, fallbacks, key selection
//! and the plugin pipeline (mirrors Bifrost `core/`).
//!
//! Flow for one request (same as Bifrost):
//! 1. `Plugin::pre_hook` runs in registration order; any plugin may mutate the
//!    request or short-circuit with a response or an error (guardrails, governance).
//! 2. The engine resolves `provider/model`, selects a key, and calls the provider.
//!    On retryable errors it tries the next key, then each fallback model.
//! 3. `Plugin::post_hook` runs in reverse order on the result (logging, guardrails).
//!    Streams are wrapped so plugins observe chunks and the final accumulated response.

pub mod context;
pub mod decision_emulation;
pub mod deferred;
pub mod engine;
pub mod extract;
pub mod facts;
pub mod plugin;
pub mod promptcache;
pub mod provider;
pub mod routing;
pub mod system_one;

pub use context::{CallerCredential, Context};
pub use engine::{ChatStream, Engine};
pub use engine::{EMULATE_DECISION_KEY, PASSTHROUGH_EXTRA_PARAMS_KEY};
pub use plugin::{
    A2aPlugin, A2aPreOutcome, DecisionPreOutcome, McpPlugin, McpPreOutcome, Plugin, PreHookOutcome,
    StreamDecision, StreamUse,
};
pub use provider::{
    Key, OUTBOUND_HEADERS_KEY, OutboundHeaders, Provider, ProviderConfig, ProviderRegistry,
};
pub use routing::{AdaptiveRouter, FailureClass, KeyPick, Outcome, RouteTarget};
