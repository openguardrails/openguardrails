use std::collections::HashMap;
use std::time::Instant;

use ogr_schemas::RequestType;
use serde_json::Value;

/// A subscription token the caller presented (Claude OAuth), which is itself
/// the upstream credential (Bifrost `SkipKeySelection`). It reaches only its own
/// provider; an attempt on any other provider uses that provider's stored keys.
pub struct CallerCredential {
    /// The only provider that may receive it.
    pub provider: &'static str,
    /// Headers for the upstream, `authorization` included.
    pub headers: Vec<(String, String)>,
    /// `?beta=true`, which Claude Code adds.
    pub beta_query: bool,
    /// Full URL when it is not the provider's own (the ChatGPT backend).
    pub upstream_url: Option<String>,
    /// The body as received, sent unchanged unless a plugin edited `request`.
    pub raw_body: Value,
    /// What `raw_body` was parsed into.
    pub request: ogr_schemas::ChatRequest,
}

impl std::fmt::Debug for CallerCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CallerCredential({}, <redacted>)", self.provider)
    }
}

/// Per-request context shared by the transport, plugins and providers
/// (Bifrost's `BifrostContext`).
#[derive(Debug, Clone)]
pub struct Context {
    pub request_id: String,
    pub request_type: RequestType,
    pub started_at: Instant,
    /// Lower-cased request headers forwarded by the transport.
    pub headers: HashMap<String, String>,
    /// Virtual key value presented by the caller (`x-ogr-vk`, `Authorization: Bearer sk-ogr-…`).
    pub virtual_key: Option<String>,
    /// Identity resolved by governance.
    pub virtual_key_id: Option<String>,
    pub team: Option<String>,
    pub customer: Option<String>,
    pub user: Option<String>,
    /// The caller's own upstream credential, if it brought one.
    pub caller_credential: Option<std::sync::Arc<CallerCredential>>,
    /// Which drop-in integration received the request (`openai`, `anthropic`, `genai`, …).
    pub integration: Option<String>,
    /// Provider and model actually used (set by the engine after routing).
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Index of the fallback that served the request (0 = primary).
    pub fallback_index: usize,
    /// Restrict which providers/models/keys may serve this request (set by governance).
    pub allowed_providers: Option<Vec<String>>,
    pub allowed_models: Option<Vec<String>>,
    pub allowed_key_ids: Option<Vec<String>>,
    /// Free-form values plugins attach for each other (guardrail results, cache hits, …).
    pub values: HashMap<String, Value>,
    /// When the first upstream chunk of a streamed response arrived (set by the
    /// engine; read at stream end, e.g. for time-to-first-token metrics).
    pub first_chunk_at: Option<Instant>,
    /// Set by a transport that sends OpenAI chat chunks to its client as the
    /// upstream's own bytes (`ChatChunk::raw`), so chunks it receives need not
    /// be parsed for the client's sake.
    pub raw_stream_client: bool,
    /// When the attempt that served the request was sent upstream.
    pub upstream_started_at: Option<Instant>,
    /// How long that attempt took (not set for streams, which end later).
    pub upstream_latency: Option<std::time::Duration>,
    /// How much of a streamed response the provider must parse (set by the
    /// engine from the plugins' [`crate::plugin::StreamUse`] and
    /// `raw_stream_client`). `Full` unless the engine lowers it.
    pub stream_use: crate::plugin::StreamUse,
    /// Held until the request ends, however it ends: a plugin's cleanup runs on
    /// drop, also when the caller leaves before any post-hook.
    pub guards: Vec<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

impl Context {
    pub fn new(request_type: RequestType) -> Self {
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            ..Self::placeholder_of(request_type)
        }
    }

    /// Stands in while a request owns the real context. Allocates nothing.
    pub(crate) fn placeholder() -> Self {
        Self::placeholder_of(RequestType::ChatCompletion)
    }

    fn placeholder_of(request_type: RequestType) -> Self {
        Self {
            request_id: String::new(),
            request_type,
            started_at: Instant::now(),
            headers: HashMap::new(),
            virtual_key: None,
            virtual_key_id: None,
            team: None,
            customer: None,
            user: None,
            caller_credential: None,
            integration: None,
            provider: None,
            model: None,
            fallback_index: 0,
            allowed_providers: None,
            allowed_models: None,
            allowed_key_ids: None,
            values: HashMap::new(),
            first_chunk_at: None,
            raw_stream_client: false,
            upstream_started_at: None,
            upstream_latency: None,
            stream_use: crate::plugin::StreamUse::Full,
            guards: Vec::new(),
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }
}
