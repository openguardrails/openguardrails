//! OpenAI and the OpenAI-compatible family (Azure, Groq, DeepSeek, Mistral, xAI,
//! Cerebras, Fireworks, Together, Perplexity, OpenRouter, Nebius, Ollama, vLLM,
//! SGLang, LM Studio, custom). One implementation, parameterized by [`CompatSpec`].

use std::collections::HashMap;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};

use async_trait::async_trait;
use futures::stream::{BoxStream, Stream, StreamExt};
use ogr_core::provider::ChunkStream;
use ogr_core::{Context, Key, Provider, ProviderConfig, StreamUse};
use ogr_schemas::{
    ChatChunk, ChatRequest, ChatResponse, EmbeddingRequest, EmbeddingResponse, ModelList, OgrError,
};
use serde_json::{Value, json};

use crate::chatgpt;
use crate::common::{HttpClient, SseEvent, join_url, key_config_str, parse_error};
use crate::decision_hosts::{self, DecisionHost};
use ogr_schemas::{DecisionRequest, DecisionResponse};

/// Static description of an OpenAI-compatible upstream.
#[derive(Debug, Clone, Copy)]
pub struct CompatSpec {
    pub name: &'static str,
    /// Default base URL (`None` = must be configured: local servers).
    pub default_base_url: Option<&'static str>,
    pub chat_path: &'static str,
    pub models_path: &'static str,
    /// `None` = embeddings unsupported.
    pub embeddings_path: Option<&'static str>,
    /// Works without an API key (local inference servers).
    pub keyless: bool,
    /// Section in `Key` holding a per-key base URL (`vllm_key_config.url`, …).
    pub key_url_section: Option<&'static str>,
    pub azure: bool,
    /// Native decision endpoint, if any.
    pub decision: DecisionHost,
}

const fn spec(name: &'static str, base: &'static str) -> CompatSpec {
    CompatSpec {
        name,
        default_base_url: Some(base),
        chat_path: "/v1/chat/completions",
        models_path: "/v1/models",
        embeddings_path: None,
        keyless: false,
        key_url_section: None,
        azure: false,
        decision: DecisionHost::None,
    }
}

const fn local(name: &'static str, section: Option<&'static str>) -> CompatSpec {
    CompatSpec {
        name,
        default_base_url: None,
        chat_path: "/v1/chat/completions",
        models_path: "/v1/models",
        embeddings_path: Some("/v1/embeddings"),
        keyless: true,
        key_url_section: section,
        azure: false,
        decision: DecisionHost::None,
    }
}

/// All OpenAI-compatible built-ins (Bifrost default base URLs and paths).
pub const SPECS: &[CompatSpec] = &[
    CompatSpec {
        embeddings_path: Some("/v1/embeddings"),
        decision: DecisionHost::OpenAi,
        ..spec("openai", "https://api.openai.com")
    },
    CompatSpec {
        default_base_url: None,
        embeddings_path: Some("/v1/embeddings"),
        azure: true,
        ..spec("azure", "")
    },
    spec("groq", "https://api.groq.com/openai"),
    CompatSpec {
        chat_path: "/chat/completions",
        models_path: "/models",
        ..spec("deepseek", "https://api.deepseek.com")
    },
    CompatSpec {
        embeddings_path: Some("/v1/embeddings"),
        ..spec("mistral", "https://api.mistral.ai")
    },
    spec("xai", "https://api.x.ai"),
    spec("cerebras", "https://api.cerebras.ai"),
    CompatSpec {
        embeddings_path: Some("/v1/embeddings"),
        ..spec("fireworks", "https://api.fireworks.ai/inference")
    },
    CompatSpec {
        embeddings_path: Some("/v1/embeddings"),
        ..spec("together", "https://api.together.xyz")
    },
    CompatSpec {
        chat_path: "/chat/completions",
        decision: DecisionHost::Perplexity,
        ..spec("perplexity", "https://api.perplexity.ai")
    },
    CompatSpec {
        embeddings_path: Some("/v1/embeddings"),
        decision: DecisionHost::OpenRouter,
        ..spec("openrouter", "https://openrouter.ai/api")
    },
    CompatSpec {
        decision: DecisionHost::Baseten,
        ..spec("baseten", "https://inference.baseten.co")
    },
    CompatSpec {
        embeddings_path: Some("/v1/embeddings"),
        ..spec("nebius", "https://api.tokenfactory.nebius.com")
    },
    CompatSpec {
        embeddings_path: Some("/v1/embeddings"),
        ..spec("parasail", "https://api.parasail.io")
    },
    CompatSpec {
        default_base_url: Some("http://localhost:11434"),
        decision: DecisionHost::Ollama,
        ..local("ollama", Some("ollama_key_config"))
    },
    CompatSpec {
        decision: DecisionHost::Vllm,
        ..local("vllm", Some("vllm_key_config"))
    },
    CompatSpec {
        decision: DecisionHost::Sgl,
        ..local("sgl", Some("sgl_key_config"))
    },
    CompatSpec {
        default_base_url: Some("http://localhost:1234"),
        ..local("lmstudio", None)
    },
];

pub fn spec_for(name: &str) -> Option<CompatSpec> {
    SPECS.iter().find(|s| s.name == name).copied()
}

/// Generic spec for a custom provider speaking the OpenAI API.
pub fn custom_spec() -> CompatSpec {
    CompatSpec {
        embeddings_path: Some("/v1/embeddings"),
        ..spec("custom", "https://api.openai.com")
    }
}

pub struct OpenAiCompatProvider {
    name: String,
    spec: CompatSpec,
    base_url: Option<String>,
    keyless: bool,
    http: HttpClient,
    /// Custom provider `request_path_overrides` (request type → path).
    path_overrides: HashMap<String, String>,
    /// Custom provider `allowed_requests`.
    allowed: Option<serde_json::Map<String, Value>>,
}

impl OpenAiCompatProvider {
    pub fn new(name: &str, spec: CompatSpec, config: &ProviderConfig) -> Result<Self, String> {
        let custom = config.custom_provider_config.as_ref();
        let path_overrides = custom
            .and_then(|c| c.extra.get("request_path_overrides"))
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let allowed = custom
            .and_then(|c| c.extra.get("allowed_requests"))
            .and_then(Value::as_object)
            .cloned();
        let base_url = config
            .network_config
            .base_url
            .clone()
            .filter(|b| !b.trim().is_empty())
            .or_else(|| spec.default_base_url.map(String::from))
            .map(|b| b.trim().trim_end_matches('/').to_string());
        if base_url.is_none() && spec.key_url_section.is_none() && !spec.azure {
            return Err(format!(
                "provider '{name}' requires network_config.base_url"
            ));
        }
        Ok(Self {
            name: name.to_string(),
            spec,
            base_url,
            keyless: spec.keyless || custom.is_some_and(|c| c.is_key_less),
            http: HttpClient::new(config)?,
            path_overrides,
            allowed,
        })
    }

    fn check_allowed(&self, op: &str) -> Result<(), OgrError> {
        if let Some(a) = &self.allowed
            && a.get(op).and_then(Value::as_bool) == Some(false)
        {
            return Err(OgrError::bad_request(format!(
                "{op} is not allowed for provider {}",
                self.name
            ))
            .with_code("unsupported_operation"));
        }
        Ok(())
    }

    fn base(&self, key: Option<&Key>) -> Result<String, OgrError> {
        if self.spec.azure {
            let ep = key_config_str(key, "azure_key_config", "endpoint")
                .map(String::from)
                .or_else(|| self.base_url.clone());
            return ep
                .map(|e| e.trim_end_matches('/').to_string())
                .ok_or_else(|| {
                    OgrError::bad_request(
                        "azure endpoint not configured (azure_key_config.endpoint)",
                    )
                });
        }
        if let Some(section) = self.spec.key_url_section
            && let Some(url) = key_config_str(key, section, "url")
        {
            return Ok(url.trim_end_matches('/').to_string());
        }
        self.base_url.clone().ok_or_else(|| {
            OgrError::bad_request(format!(
                "no base URL configured for provider {} (network_config.base_url)",
                self.name
            ))
        })
    }

    fn path(&self, op: &str, default: &str) -> String {
        self.path_overrides
            .get(op)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    /// Azure: deployment for a model (`azure_key_config.deployments`), defaulting to the model.
    fn azure_chat_url(&self, base: &str, key: Option<&Key>, model: &str) -> (String, String) {
        let cfg = key.and_then(|k| k.extra.get("azure_key_config"));
        let deployment = cfg
            .and_then(|c| c.get("deployments"))
            .and_then(|d| d.get(model))
            .and_then(Value::as_str);
        let api_version = cfg
            .and_then(|c| c.get("api_version"))
            .and_then(Value::as_str);
        match (deployment, api_version) {
            (None, None) => (format!("{base}/openai/v1/chat/completions"), model.into()),
            (d, v) => {
                let d = d.unwrap_or(model);
                (
                    format!(
                        "{base}/openai/deployments/{d}/chat/completions?api-version={}",
                        v.unwrap_or(AZURE_DEFAULT_API_VERSION)
                    ),
                    d.to_string(),
                )
            }
        }
    }

    fn chat_url(
        &self,
        key: Option<&Key>,
        model: &str,
        stream: bool,
    ) -> Result<(String, String), OgrError> {
        let base = self.base(key)?;
        if self.spec.azure {
            return Ok(self.azure_chat_url(&base, key, model));
        }
        let op = if stream {
            "chat_completion_stream"
        } else {
            "chat_completion"
        };
        let path = self
            .path_overrides
            .get(op)
            .or_else(|| self.path_overrides.get("chat_completion"))
            .cloned()
            .unwrap_or_else(|| self.spec.chat_path.to_string());
        Ok((join_url(&base, &path), model.to_string()))
    }

    fn body(&self, req: &ChatRequest, model: &str, stream: bool) -> Value {
        let mut body = chat_body(req, model, stream);
        // OpenAI and Azure refuse a root-level union as a function's parameters.
        if (self.spec.name == "openai" || self.spec.azure)
            && let Some(Value::Array(tools)) = body.get_mut("tools")
        {
            for p in tools
                .iter_mut()
                .filter_map(|t| t.pointer_mut("/function/parameters"))
            {
                ogr_schemas::toolschema::flatten_root_composition(p);
            }
        }
        // OpenAI/Azure deprecated max_tokens in favour of max_completion_tokens
        // (reasoning models reject the former).
        if (self.spec.name == "openai" || self.spec.azure)
            && let Some(o) = body.as_object_mut()
            && !o.contains_key("max_completion_tokens")
            && let Some(mt) = o.remove("max_tokens")
        {
            o.insert("max_completion_tokens".into(), mt);
        }
        body
    }

    fn is_perplexity_base(&self, key: Option<&Key>) -> bool {
        self.base(key)
            .ok()
            .and_then(|b| reqwest::Url::parse(&b).ok())
            .and_then(|u| {
                u.host_str()
                    .map(|h| h.eq_ignore_ascii_case("api.perplexity.ai"))
            })
            .unwrap_or(false)
    }

    fn auth(&self, rb: reqwest::RequestBuilder, key: Option<&Key>) -> reqwest::RequestBuilder {
        let rb = if self.is_perplexity_base(key) {
            rb.header("X-Pplx-Integration", "openguardrails")
        } else {
            rb
        };
        match key.map(|k| k.value.as_str()).filter(|v| !v.is_empty()) {
            Some(v) if self.spec.azure => rb.header("api-key", v),
            Some(v) => rb.bearer_auth(v),
            None => rb,
        }
    }

    fn require_key(&self, key: Option<&Key>) -> Result<(), OgrError> {
        if self.keyless || key.is_some_and(|k| !k.value.is_empty()) {
            return Ok(());
        }
        if self.spec.azure && key.is_some() {
            return Ok(());
        }
        Err(OgrError::unauthorized(format!(
            "no API key configured for provider {}",
            self.name
        )))
    }
}

/// Canonical-request keys that are never forwarded to OpenAI-compatible upstreams.
pub const NON_OPENAI_PARAMS: &[&str] = &[
    "thinking",
    "reasoning_max_tokens",
    "reasoning_block_binding",
    "context_management",
    "container",
    "mcp_servers",
    "output_format",
    "inference_geo",
];

pub const AZURE_DEFAULT_API_VERSION: &str = "2025-04-01-preview";

/// Build the upstream chat body from the canonical request.
pub fn chat_body(req: &ChatRequest, model: &str, stream: bool) -> Value {
    let mut body = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
    let obj = body.as_object_mut().expect("chat request is an object");
    obj.remove("fallbacks");
    // Gateway-internal / Anthropic-native parameters that OpenAI-style APIs reject.
    for k in NON_OPENAI_PARAMS {
        obj.remove(*k);
    }
    // Only function/custom tools exist in Chat Completions.
    if let Some(Value::Array(tools)) = obj.get_mut("tools") {
        tools.retain(|t| {
            matches!(
                t.get("type").and_then(Value::as_str),
                Some("function" | "custom") | None
            )
        });
        if tools.is_empty() {
            obj.remove("tools");
            obj.remove("tool_choice");
            obj.remove("parallel_tool_calls");
        }
    }
    // A model field: valid on any host serving gpt-5.6 or later, refused elsewhere.
    if obj.contains_key("prompt_cache_options") && !ogr_core::promptcache::gpt_56_or_later(model) {
        obj.remove("prompt_cache_options");
    }
    obj.insert("model".into(), Value::String(model.to_string()));
    if stream {
        obj.insert("stream".into(), Value::Bool(true));
        let so = obj.entry("stream_options").or_insert_with(|| json!({}));
        if let Some(so) = so.as_object_mut() {
            so.entry("include_usage").or_insert(Value::Bool(true));
        }
    } else {
        obj.remove("stream");
        obj.remove("stream_options");
    }
    body
}

/// OpenAI SSE events → chat chunks, each carrying its raw `data:` payload.
/// Parses only as much as `parse` asks for (see [`StreamUse`]).
struct ChatChunks {
    events: BoxStream<'static, Result<SseEvent, OgrError>>,
    parse: StreamUse,
    /// A chunk with the response metadata (id, model) has been parsed.
    meta_seen: bool,
    done: bool,
}

impl Stream for ChatChunks {
    type Item = Result<ChatChunk, OgrError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if this.done {
            return Poll::Ready(None);
        }
        let ev = match futures::ready!(this.events.poll_next_unpin(cx)) {
            Some(Ok(ev)) => ev,
            Some(Err(e)) => {
                this.done = true;
                return Poll::Ready(Some(Err(e)));
            }
            None => {
                this.done = true;
                return Poll::Ready(None);
            }
        };
        if ev.data.trim() == "[DONE]" {
            this.done = true;
            return Poll::Ready(None);
        }
        let needed = match this.parse {
            StreamUse::Full => true,
            StreamUse::Summary => !this.meta_seen || summary_relevant(&ev.data),
            StreamUse::None => has_value(&ev.data, "\"error\""),
        };
        if !needed {
            return Poll::Ready(Some(Ok(ChatChunk {
                raw: Some(ev.data),
                ..Default::default()
            })));
        }
        match parse_chat_sse(&ev.data) {
            Ok(Some(mut chunk)) => {
                if this.parse < StreamUse::Full {
                    this.meta_seen |= !chunk.id.is_empty() || !chunk.model.is_empty();
                    strip_text(&mut chunk);
                }
                chunk.raw = Some(ev.data);
                Poll::Ready(Some(Ok(chunk)))
            }
            Ok(None) => {
                this.done = true;
                Poll::Ready(None)
            }
            Err(e) => {
                this.done = true;
                Poll::Ready(Some(Err(e)))
            }
        }
    }
}

/// Whether a chunk carries anything [`StreamUse::Summary`] keeps: usage, a
/// finish reason, tool calls (ids/names) or an error.
fn summary_relevant(data: &str) -> bool {
    [
        "\"usage\"",
        "\"finish_reason\"",
        "\"tool_calls\"",
        "\"error\"",
    ]
    .iter()
    .any(|k| has_value(data, k))
}

/// Whether `data` has the quoted JSON key `key` with a non-`null` value. A
/// byte scan, not a parse: a false positive only costs a parse. (Inside a JSON
/// string the quotes would be escaped, so text content cannot match.)
fn has_value(data: &str, key: &str) -> bool {
    let b = data.as_bytes();
    let mut from = 0;
    while let Some(i) = data[from..].find(key) {
        let mut j = from + i + key.len();
        from = j;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if b.get(j) != Some(&b':') {
            continue;
        }
        j += 1;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if !data[j..].starts_with("null") {
            return true;
        }
    }
    false
}

/// Drop what [`StreamUse::Summary`] leaves out: text, reasoning and other
/// delta extras, tool-call arguments.
fn strip_text(chunk: &mut ChatChunk) {
    for c in &mut chunk.choices {
        c.delta.content = None;
        c.delta.extra.clear();
        for tc in c.delta.tool_calls.iter_mut().flatten() {
            tc.function.arguments = None;
        }
    }
}

/// Parse one OpenAI-style SSE `data:` payload. `Ok(None)` = `[DONE]`.
pub fn parse_chat_sse(data: &str) -> Result<Option<ChatChunk>, OgrError> {
    let data = data.trim();
    if data == "[DONE]" {
        return Ok(None);
    }
    // Fast path: an ordinary chunk decodes straight into `ChatChunk`. Only a
    // payload that may be an error object takes the two-step `Value` route.
    if !data.contains("\"error\"") {
        return serde_json::from_str(data).map(Some).map_err(|e| {
            OgrError::upstream(
                502,
                format!("invalid stream chunk from provider: {e}"),
                None,
            )
        });
    }
    let v: Value = serde_json::from_str(data).map_err(|e| {
        OgrError::upstream(
            502,
            format!("invalid stream chunk from provider: {e}"),
            None,
        )
    })?;
    if v.get("error").is_some_and(|e| !e.is_null()) && v.get("choices").is_none() {
        let status = v
            .pointer("/error/code")
            .and_then(Value::as_u64)
            .filter(|c| (400..600).contains(c))
            .unwrap_or(500) as u16;
        return Err(parse_error(status, data.as_bytes()));
    }
    serde_json::from_value(v).map(Some).map_err(|e| {
        OgrError::upstream(
            502,
            format!("invalid stream chunk from provider: {e}"),
            None,
        )
    })
}

#[async_trait]
impl Provider for OpenAiCompatProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn requires_key(&self) -> bool {
        !self.keyless
    }

    async fn chat(
        &self,
        ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError> {
        if chatgpt::caller(ctx, &self.name).is_some() {
            return Err(OgrError::bad_request(
                "a ChatGPT subscription request must be streamed",
            ));
        }
        self.check_allowed("chat_completion")?;
        self.require_key(key)?;
        let (url, model) = self.chat_url(key, &req.model, false)?;
        let body = self.body(req, &model, false);
        let v = self
            .http
            .send_json(|c| self.auth(c.post(&url), key).json(&body))
            .await?;
        serde_json::from_value(v.clone()).map_err(|e| {
            OgrError::upstream(502, format!("failed to decode chat response: {e}"), Some(v))
        })
    }

    async fn chat_stream(
        &self,
        ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChunkStream, OgrError> {
        if let Some(cred) = chatgpt::caller(ctx, &self.name) {
            return chatgpt::stream(&self.http, cred, req).await;
        }
        self.check_allowed("chat_completion_stream")?;
        self.require_key(key)?;
        let (url, model) = self.chat_url(key, &req.model, true)?;
        let body = self.body(req, &model, true);
        let events = self
            .http
            .send_sse(|c| {
                self.auth(c.post(&url), key)
                    .header("accept", "text/event-stream")
                    .json(&body)
            })
            .await?;
        Ok(ChatChunks {
            events,
            parse: ctx.stream_use,
            meta_seen: false,
            done: false,
        }
        .boxed())
    }

    async fn embedding(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &EmbeddingRequest,
    ) -> Result<EmbeddingResponse, OgrError> {
        self.check_allowed("embedding")?;
        let Some(path) = self.spec.embeddings_path else {
            return Err(OgrError::bad_request(format!(
                "provider {} does not support embeddings",
                self.name
            ))
            .with_code("unsupported_operation"));
        };
        self.require_key(key)?;
        let base = self.base(key)?;
        let url = if self.spec.azure {
            format!("{base}/openai/v1/embeddings")
        } else {
            join_url(&base, &self.path("embedding", path))
        };
        let mut body = serde_json::to_value(req).unwrap_or_default();
        if let Some(o) = body.as_object_mut() {
            o.remove("fallbacks");
        }
        let v = self
            .http
            .send_json(|c| self.auth(c.post(&url), key).json(&body))
            .await?;
        serde_json::from_value(v.clone()).map_err(|e| {
            OgrError::upstream(
                502,
                format!("failed to decode embedding response: {e}"),
                Some(v),
            )
        })
    }

    fn decision_native(&self, model: &str) -> bool {
        self.spec.decision.native(model)
    }

    async fn decision(
        &self,
        _ctx: &Context,
        key: Option<&Key>,
        req: &DecisionRequest,
    ) -> Result<DecisionResponse, OgrError> {
        self.check_allowed("decisions")?;
        let host = self.spec.decision;
        // OpenAI serves decisions only on its decision models (Bifrost gates
        // the built-in provider on supports_decisions); hosts that decide what
        // they serve get every model and answer with their own error.
        if host == DecisionHost::None || (host == DecisionHost::OpenAi && !host.native(&req.model))
        {
            return Err(ogr_core::provider::unsupported_decision(&self.name));
        }
        self.require_key(key)?;
        let base = self.base(key)?;
        let url = join_url(&base, &self.path("decisions", host.path()));
        if host == DecisionHost::OpenAi {
            return decision_hosts::openai_decision(&self.http, &url, |rb| self.auth(rb, key), req)
                .await;
        }
        decision_hosts::systemone_decision(host, &self.http, &url, key, req, &self.name).await
    }

    async fn list_models(&self, _ctx: &Context, key: Option<&Key>) -> Result<ModelList, OgrError> {
        self.check_allowed("list_models")?;
        if !self.keyless && key.is_none_or(|k| k.value.is_empty()) && !self.spec.azure {
            return Ok(ModelList::default());
        }
        let base = self.base(key)?;
        let url = if self.spec.azure {
            format!("{base}/openai/v1/models")
        } else {
            join_url(&base, &self.path("list_models", self.spec.models_path))
        };
        let v = self.http.send_json(|c| self.auth(c.get(&url), key)).await?;
        let mut list = ModelList {
            object: "list".into(),
            data: vec![],
        };
        // Ollama's native /api/tags shape (`models`) is accepted as well.
        let items = v
            .get("data")
            .or_else(|| v.get("models"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in items {
            let id = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if id.is_empty() {
                continue;
            }
            let mut m: ogr_schemas::Model =
                serde_json::from_value(item.clone()).unwrap_or_default();
            m.id = id;
            if m.owned_by.is_empty() {
                m.owned_by = self.name.clone();
            }
            m.object = "model".into();
            list.data.push(m);
        }
        Ok(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::ChatMessage;

    #[test]
    fn stream_body_requests_usage() {
        let req = ChatRequest {
            model: "x".into(),
            messages: vec![ChatMessage::text(ogr_schemas::Role::User, "hi")],
            fallbacks: Some(vec!["a/b".into()]),
            ..Default::default()
        };
        let b = chat_body(&req, "m", true);
        assert_eq!(b["model"], "m");
        assert_eq!(b["stream"], true);
        assert_eq!(b["stream_options"]["include_usage"], true);
        assert!(b.get("fallbacks").is_none());
        let b = chat_body(&req, "m", false);
        assert!(b.get("stream").is_none());
    }

    #[test]
    fn parses_sse_chunks_with_reasoning_and_tool_deltas() {
        let c = parse_chat_sse(r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning":"think","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"f","arguments":"{\"a\""}}]}}]}"#)
            .unwrap()
            .unwrap();
        assert_eq!(c.choices[0].delta.extra["reasoning"], "think");
        let tc = &c.choices[0].delta.tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.function.name.as_deref(), Some("f"));
        assert!(parse_chat_sse("[DONE]").unwrap().is_none());
        let e = parse_chat_sse(r#"{"error":{"message":"boom","code":429}}"#).unwrap_err();
        assert_eq!(e.status(), 429);
        assert_eq!(e.error.message, "boom");
    }

    #[test]
    fn azure_urls() {
        let cfg = ProviderConfig::default();
        let p = OpenAiCompatProvider::new("azure", spec_for("azure").unwrap(), &cfg).unwrap();
        let mut key = Key {
            value: "k".into(),
            ..Default::default()
        };
        key.extra.insert(
            "azure_key_config".into(),
            json!({"endpoint":"https://r.openai.azure.com/","deployments":{"gpt-4o":"dep1"}}),
        );
        let (url, model) = p.chat_url(Some(&key), "gpt-4o", false).unwrap();
        assert_eq!(
            url,
            format!(
                "https://r.openai.azure.com/openai/deployments/dep1/chat/completions?api-version={AZURE_DEFAULT_API_VERSION}"
            )
        );
        assert_eq!(model, "dep1");
        // Unmapped model, no api_version: the v1 surface with the model as deployment.
        let (url, model) = p.chat_url(Some(&key), "o3", false).unwrap();
        assert!(url.ends_with("/openai/v1/chat/completions"));
        assert_eq!(model, "o3");
        key.extra.insert(
            "azure_key_config".into(),
            json!({"endpoint":"https://r.openai.azure.com"}),
        );
        let (url, _) = p.chat_url(Some(&key), "o3", false).unwrap();
        assert_eq!(url, "https://r.openai.azure.com/openai/v1/chat/completions");
    }

    #[test]
    fn vllm_uses_key_url_and_requires_base() {
        let p = OpenAiCompatProvider::new(
            "vllm",
            spec_for("vllm").unwrap(),
            &ProviderConfig::default(),
        )
        .unwrap();
        assert!(p.base(None).is_err());
        let mut key = Key::default();
        key.extra
            .insert("vllm_key_config".into(), json!({"url":"http://h:8000/v1"}));
        let (url, _) = p.chat_url(Some(&key), "m", false).unwrap();
        assert_eq!(url, "http://h:8000/v1/chat/completions");
        assert!(!p.requires_key());
    }

    #[test]
    fn has_value_scans_keys_with_non_null_values() {
        assert!(has_value(r#"{"usage":{"total_tokens":3}}"#, "\"usage\""));
        assert!(has_value(
            r#"{"finish_reason" : "stop"}"#,
            "\"finish_reason\""
        ));
        assert!(!has_value(r#"{"usage":null}"#, "\"usage\""));
        assert!(!has_value(r#"{"usage" :  null,"x":1}"#, "\"usage\""));
        // A later occurrence still counts after a null one.
        assert!(has_value(r#"{"a":{"usage":null},"usage":{}}"#, "\"usage\""));
        // The word inside text content is escaped, never a key.
        assert!(!has_value(r#"{"content":"say \"usage\": 1"}"#, "\"usage\""));
        // Key at the very end / no colon.
        assert!(!has_value(r#"["usage"]"#, "\"usage\""));
        assert!(!has_value(r#"{"usage""#, "\"usage\""));
    }

    fn chunks(parse: StreamUse, data: &[&str]) -> Vec<ChatChunk> {
        let events: Vec<Result<SseEvent, OgrError>> = data
            .iter()
            .map(|d| {
                Ok(SseEvent {
                    event: None,
                    data: d.to_string(),
                })
            })
            .collect();
        let s = ChatChunks {
            events: futures::stream::iter(events).boxed(),
            parse,
            meta_seen: false,
            done: false,
        };
        futures::executor::block_on(s.map(Result::unwrap).collect())
    }

    const TEXT1: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"},"finish_reason":null}]}"#;
    const TEXT2: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}"#;
    const TOOL: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"f","arguments":"{\"a\""}}]},"finish_reason":null}]}"#;
    const STOP: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
    const USAGE: &str = r#"{"id":"c1","object":"chat.completion.chunk","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

    #[test]
    fn chat_chunks_parse_only_what_the_plugins_use() {
        let all = [TEXT1, TEXT2, TOOL, STOP, USAGE, "[DONE]"];
        let raws = |cs: &[ChatChunk]| {
            cs.iter()
                .map(|c| c.raw.clone().unwrap())
                .collect::<Vec<_>>()
        };
        let want: Vec<String> = all[..5].iter().map(|s| s.to_string()).collect();

        // Full: everything parsed, text kept.
        let full = chunks(StreamUse::Full, &all);
        assert_eq!(raws(&full), want);
        assert_eq!(full[1].choices[0].delta.content.as_deref(), Some("lo"));
        assert_eq!(
            full[2].choices[0].delta.tool_calls.as_ref().unwrap()[0]
                .function
                .arguments
                .as_deref(),
            Some(r#"{"a""#)
        );

        // Summary: the first chunk (metadata), tool calls, finish and usage
        // are parsed with text stripped; a plain text chunk is raw only.
        let sum = chunks(StreamUse::Summary, &all);
        assert_eq!(raws(&sum), want);
        assert_eq!(sum[0].id, "c1");
        assert_eq!(sum[0].model, "m");
        assert_eq!(sum[0].choices[0].delta.content, None);
        assert!(sum[1].choices.is_empty() && sum[1].id.is_empty());
        let tc = &sum[2].choices[0].delta.tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.id.as_deref(), Some("call_1"));
        assert_eq!(tc.function.name.as_deref(), Some("f"));
        assert_eq!(tc.function.arguments, None);
        assert_eq!(sum[3].choices[0].finish_reason.as_deref(), Some("stop"));
        assert_eq!(sum[4].usage.as_ref().unwrap().total_tokens, 5);

        // None: nothing parsed, bytes still forwarded.
        let none = chunks(StreamUse::None, &all);
        assert_eq!(raws(&none), want);
        assert!(
            none.iter()
                .all(|c| c.choices.is_empty() && c.usage.is_none())
        );
    }

    #[test]
    fn chat_chunks_still_surface_upstream_errors_when_not_parsing() {
        let err = r#"{"error":{"message":"overloaded","type":"server_error"}}"#;
        let events = vec![
            Ok(SseEvent {
                event: None,
                data: TEXT1.into(),
            }),
            Ok(SseEvent {
                event: None,
                data: err.into(),
            }),
        ];
        let s = ChatChunks {
            events: futures::stream::iter(events).boxed(),
            parse: StreamUse::None,
            meta_seen: false,
            done: false,
        };
        let out: Vec<_> = futures::executor::block_on(s.collect());
        assert_eq!(out.len(), 2);
        assert!(out[0].is_ok());
        let e = out[1].as_ref().unwrap_err();
        assert!(e.error.message.contains("overloaded"), "{e:?}");
    }

    // Bifrost #10013: prompt_cache_options is a gpt-5.6+ model field.
    #[test]
    fn prompt_cache_options_only_reach_models_that_take_it() {
        let req: ChatRequest = serde_json::from_value(json!({"model":"m","messages":[],
            "prompt_cache_options":{"mode":"explicit"}}))
        .unwrap();
        assert!(
            chat_body(&req, "gpt-5.6-mini", false)
                .get("prompt_cache_options")
                .is_some()
        );
        assert!(
            chat_body(&req, "openai/gpt-6", false)
                .get("prompt_cache_options")
                .is_some()
        );
        for m in ["gpt-4o", "llama-3.3-70b", "deepseek-chat"] {
            assert!(
                chat_body(&req, m, false)
                    .get("prompt_cache_options")
                    .is_none(),
                "{m}"
            );
        }
    }
}
