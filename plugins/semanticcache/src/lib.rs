//! Semantic cache plugin (Bifrost `plugins/semanticcache`).
//!
//! Two lookup paths, both scoped to a cache key (`x-ogr-cache-key` header or
//! `default_cache_key`):
//!
//! - **direct**: a deterministic id hashed from the normalized request
//!   (messages, parameters, stream flag, request family, identity), read with
//!   one point lookup.
//! - **semantic**: on a direct miss, the request text is embedded through the
//!   engine (`provider/embedding_model`) and the nearest entry with the same
//!   params hash and cosine similarity >= threshold is served.
//!
//! Misses are written asynchronously after the response (streams: once the
//! stream completes). Hits short-circuit the pipeline; streaming requests are
//! replayed as a stream. Every looked-up request gets `cache_debug` (in
//! `Context::values`, the request log and `extra_fields.cache_debug` on
//! non-streaming chat bodies) and the `x-ogr-cache-*` response headers.
//!
//! Semantic hits pass two optional guards (vLLM Semantic Router's response
//! cache): the **polarity guard** ([`polarity`], on by default) refuses a
//! cached request that negates or inverts the new one, and the
//! **`same_request` judge** (off by default) asks the System-1 model whether
//! the cached request asks for the same thing before serving it. With either
//! on, the nearest candidates are read best first and the first one that
//! passes is served.
//!
//! Per-request headers: `x-ogr-cache-key`, `x-ogr-cache-ttl`,
//! `x-ogr-cache-threshold`, `x-ogr-cache-type` (`direct`|`semantic`),
//! `x-ogr-cache-no-store`.

pub mod config;
pub mod polarity;

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use ogr_core::{Context, Engine, Plugin, PreHookOutcome, StreamDecision};
use ogr_framework::vectorstore::{
    Property, PropertyType, Query, SearchResult, VectorStore, VectorStoreError,
};
use ogr_schemas::decision::{
    DecisionInput, DecisionQuestion, DecisionRequest, DecisionText, DecisionType,
};
use ogr_schemas::{
    ChatRequest, ChatResponse, EmbeddingRequest, MessageContent, OgrError, RequestType, Role,
    split_model,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

pub use config::Config;

pub const PLUGIN_NAME: &str = "semantic_cache";

pub const HEADER_CACHE_KEY: &str = "x-ogr-cache-key";
pub const HEADER_CACHE_TTL: &str = "x-ogr-cache-ttl";
pub const HEADER_CACHE_THRESHOLD: &str = "x-ogr-cache-threshold";
pub const HEADER_CACHE_TYPE: &str = "x-ogr-cache-type";
pub const HEADER_CACHE_NO_STORE: &str = "x-ogr-cache-no-store";

/// `Context::values` key holding the cache metadata (read by the logging plugin).
pub const CACHE_DEBUG_KEY: &str = "cache_debug";
/// Internal per-request lookup state (pre-hook → post-hook).
const STATE_KEY: &str = "semantic_cache_state";
const FROM_PLUGIN: &str = "from_ogr_semantic_cache_plugin";

/// Properties every namespace stores (Bifrost `VectorStoreProperties`).
pub fn properties() -> Vec<Property> {
    let p = |name, kind, filterable| Property {
        name,
        kind,
        filterable,
    };
    vec![
        p("response", PropertyType::String, false),
        p("stream_chunks", PropertyType::StringArray, false),
        p("expires_at", PropertyType::Integer, false),
        p("cache_key", PropertyType::String, true),
        p("provider", PropertyType::String, true),
        p("model", PropertyType::String, true),
        p("params_hash", PropertyType::String, true),
        // The text the semantic lookup embedded (polarity guard, judge).
        p("query", PropertyType::String, false),
        p(FROM_PLUGIN, PropertyType::Boolean, true),
    ]
}

// ------------------------------------------------------------- embedder

/// Computes request embeddings for semantic lookups.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// Embed `text` with `provider/model`; returns the vector and input tokens.
    async fn embed(&self, model: &str, text: &str) -> Result<(Vec<f32>, u64), String>;
}

/// Embeds through the engine's embedding call (keys inherited from the provider config).
pub struct EngineEmbedder(pub Weak<Engine>);

#[async_trait]
impl Embedder for EngineEmbedder {
    async fn embed(&self, model: &str, text: &str) -> Result<(Vec<f32>, u64), String> {
        let engine = self.0.upgrade().ok_or("engine is gone")?;
        let mut ctx = Context::new(RequestType::Embedding);
        let resp = engine
            .embedding(
                &mut ctx,
                EmbeddingRequest {
                    model: model.into(),
                    input: json!(text),
                    fallbacks: None,
                    extra: Map::new(),
                },
            )
            .await
            .map_err(|e| e.error.message)?;
        let first = resp.data.first().ok_or("embedding response has no data")?;
        let vector = parse_embedding(&first["embedding"])?;
        let usage = resp.usage.unwrap_or(Value::Null);
        let tokens = usage["prompt_tokens"]
            .as_u64()
            .or_else(|| usage["total_tokens"].as_u64())
            .unwrap_or(0);
        Ok((vector, tokens))
    }
}

/// An embedding as a float array or base64 little-endian f32 bytes.
pub fn parse_embedding(v: &Value) -> Result<Vec<f32>, String> {
    match v {
        Value::Array(a) => a
            .iter()
            .map(|x| x.as_f64().map(|f| f as f32).ok_or("non-numeric embedding"))
            .collect::<Result<_, _>>()
            .map_err(String::from),
        Value::String(s) => {
            use base64::Engine as _;
            let b = base64::engine::general_purpose::STANDARD
                .decode(s)
                .map_err(|e| format!("bad base64 embedding: {e}"))?;
            let (chunks, _) = b.as_chunks::<4>();
            Ok(chunks.iter().map(|c| f32::from_le_bytes(*c)).collect())
        }
        _ => Err("embedding missing from response".into()),
    }
}

// ------------------------------------------------------------- judge

/// vLLM Semantic Router's `same_request` preset question (`pkg/presets`).
pub const SAME_REQUEST_QUESTION: &str = "Does the candidate request ask for the same thing as the request, so that one answer serves both?";

/// Asks a System-1 model whether a cached request asks the same thing.
#[async_trait]
pub trait Judge: Send + Sync {
    /// P(the candidate request asks for the same thing as the request).
    async fn same_request(
        &self,
        model: &str,
        request: &str,
        candidate: &str,
        timeout: Duration,
    ) -> Result<f64, String>;
}

/// Judges through the engine's decision call (fails closed on errors).
pub struct EngineJudge(pub Weak<Engine>);

#[async_trait]
impl Judge for EngineJudge {
    async fn same_request(
        &self,
        model: &str,
        request: &str,
        candidate: &str,
        timeout: Duration,
    ) -> Result<f64, String> {
        let engine = self.0.upgrade().ok_or("engine is gone")?;
        let req = DecisionRequest {
            model: model.into(),
            input: DecisionInput::Structured(json!({"request": request, "candidate": candidate})),
            questions: vec![DecisionQuestion {
                kind: DecisionType::Predicate,
                name: Some("same_request".into()),
                instructions: Some(DecisionText::Text(SAME_REQUEST_QUESTION.into())),
                criteria: None,
                choices: None,
                levels: None,
            }],
            ..Default::default()
        };
        let mut ctx = Context::new(RequestType::Decision);
        ctx.values
            .insert(ogr_core::EMULATE_DECISION_KEY.into(), json!(true));
        ctx.values
            .insert("ogr_internal".into(), json!("semantic_cache"));
        let resp = tokio::time::timeout(timeout, engine.decision_unhooked(&mut ctx, req))
            .await
            .map_err(|_| format!("timed out after {timeout:?}"))?
            .map_err(|e| e.error.message)?;
        let a = resp.answers.first().ok_or("no answer")?;
        a.probability
            .ok_or_else(|| "the answer has no probability".into())
    }
}

/// The gateway's System-1 model, read when a judge names none.
pub type DefaultModel = Arc<dyn Fn() -> String + Send + Sync>;

// ------------------------------------------------------------- state

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct LookupState {
    cache_key: String,
    params_hash: String,
    #[serde(default)]
    direct_id: Option<String>,
    #[serde(default)]
    embedding: Option<Vec<f32>>,
    #[serde(default)]
    embedding_tokens: u64,
    #[serde(default)]
    hit: bool,
    /// The embedded text, stored with the entry for the guards.
    #[serde(default)]
    query: Option<String>,
    /// What the polarity guard and the judge did on a miss.
    #[serde(default)]
    guard: Option<Map<String, Value>>,
}

/// The text a cache entry's lookup embedded (empty for legacy entries).
fn query_of(r: &SearchResult) -> &str {
    r.properties
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Canonical JSON (keys sorted at every level) for stable hashing.
fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&m[k])))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

fn hash_hex(v: &Value) -> String {
    let d = Sha256::digest(canonical(v).as_bytes());
    d.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn uuid_from(v: &Value) -> String {
    let d = Sha256::digest(canonical(v).as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(b).to_string()
}

fn normalize_text(s: &str) -> String {
    s.trim().to_lowercase()
}

fn role_str(r: Role) -> &'static str {
    match r {
        Role::System => "system",
        Role::Developer => "developer",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::Function => "function",
    }
}

fn request_family(rt: RequestType) -> &'static str {
    match rt {
        RequestType::Responses | RequestType::ResponsesStream => "responses",
        RequestType::TextCompletion => "text_completion",
        _ => "chat_completion",
    }
}

fn response_has_tool_calls(r: &ChatResponse) -> bool {
    r.choices
        .iter()
        .any(|c| c.message.tool_calls.as_ref().is_some_and(|t| !t.is_empty()))
}

fn header_true(ctx: &Context, h: &str) -> bool {
    ctx.header(h)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

// ------------------------------------------------------------- plugin

pub struct SemanticCache {
    cfg: Config,
    store: Arc<dyn VectorStore>,
    embedder: Option<Arc<dyn Embedder>>,
    judge: Option<(Arc<dyn Judge>, DefaultModel)>,
    writers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl SemanticCache {
    /// Validate the config and create the namespace. Fails with a dimension
    /// mismatch when the namespace exists with another vector size.
    pub async fn new(
        cfg: Config,
        store: Arc<dyn VectorStore>,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Result<Self, VectorStoreError> {
        tokio::time::timeout(
            Duration::from_secs(30),
            store.create_namespace(&cfg.vector_store_namespace, cfg.dimension, &properties()),
        )
        .await
        .map_err(|_| VectorStoreError::Backend("timed out creating cache namespace".into()))??;
        if cfg.provider.is_empty() {
            tracing::info!("semantic cache in direct-only mode");
        }
        Ok(Self {
            cfg,
            store,
            embedder,
            judge: None,
            writers: Mutex::new(Vec::new()),
        })
    }

    /// Install the `same_request` judge (used only when the config enables
    /// it) and the gateway's System-1 model it asks when it names none.
    pub fn with_judge(mut self, judge: Arc<dyn Judge>, default_model: DefaultModel) -> Self {
        self.judge = Some((judge, default_model));
        self
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn store(&self) -> &Arc<dyn VectorStore> {
        &self.store
    }

    /// Wait for in-flight cache writes (tests, shutdown).
    pub async fn flush(&self) {
        let handles: Vec<_> = std::mem::take(&mut *self.writers.lock().unwrap());
        for h in handles {
            let _ = h.await;
        }
    }

    /// Delete every entry written under `cache_key` (all identities).
    pub async fn clear_for_key(&self, cache_key: &str) -> Result<usize, VectorStoreError> {
        self.store
            .delete_all(
                &self.cfg.vector_store_namespace,
                &[
                    Query::eq("cache_key", cache_key),
                    Query::eq(FROM_PLUGIN, true),
                ],
            )
            .await
    }

    /// Delete one entry by its `cache_id`. Missing ids succeed.
    pub async fn clear_for_id(&self, cache_id: &str) -> Result<(), VectorStoreError> {
        self.store
            .delete(&self.cfg.vector_store_namespace, cache_id)
            .await
    }

    fn resolve_cache_key(&self, ctx: &Context) -> Option<String> {
        ctx.header(HEADER_CACHE_KEY)
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(String::from)
            .or_else(|| {
                (!self.cfg.default_cache_key.is_empty()).then(|| self.cfg.default_cache_key.clone())
            })
    }

    /// Per-request threshold: may only be raised (stricter), capped at 1.
    fn resolve_threshold(&self, ctx: &Context) -> f64 {
        let t = ctx
            .header(HEADER_CACHE_THRESHOLD)
            .and_then(|h| h.trim().parse::<f64>().ok())
            .map(|t| t.min(1.0))
            .unwrap_or(self.cfg.threshold);
        t.max(self.cfg.threshold)
    }

    fn resolve_ttl(&self, ctx: &Context) -> Duration {
        ctx.header(HEADER_CACHE_TTL)
            .and_then(|h| config::parse_duration_str(h).ok())
            .filter(|d| !d.is_zero())
            .unwrap_or(self.cfg.ttl)
    }

    /// `(direct, semantic)` from `x-ogr-cache-type`; unknown values disable both.
    fn resolve_types(&self, ctx: &Context) -> (bool, bool) {
        match ctx
            .header(HEADER_CACHE_TYPE)
            .map(|h| h.trim().to_ascii_lowercase())
        {
            None => (true, true),
            Some(t) if t.is_empty() => (true, true),
            Some(t) => (t == "direct", t == "semantic"),
        }
    }

    fn filtered_messages<'a>(&self, req: &'a ChatRequest) -> Vec<&'a ogr_schemas::ChatMessage> {
        req.messages
            .iter()
            .filter(|m| {
                !(self.cfg.exclude_system_prompt
                    && matches!(m.role, Role::System | Role::Developer))
            })
            .collect()
    }

    fn normalized_input(&self, req: &ChatRequest) -> Value {
        Value::Array(
            self.filtered_messages(req)
                .into_iter()
                .map(|m| {
                    let content = match &m.content {
                        Some(MessageContent::Text(s)) => json!(normalize_text(s)),
                        Some(MessageContent::Parts(parts)) => Value::Array(
                            parts
                                .iter()
                                .map(|p| {
                                    let mut v = serde_json::to_value(p).unwrap_or(Value::Null);
                                    if let Some(t) = &p.text {
                                        v["text"] = json!(normalize_text(t));
                                    }
                                    // Cache markers don't change the answer.
                                    if let Some(o) = v.as_object_mut() {
                                        o.remove("cache_control");
                                        o.remove("prompt_cache_breakpoint");
                                    }
                                    v
                                })
                                .collect(),
                        ),
                        None => Value::Null,
                    };
                    json!({
                        "role": role_str(m.role),
                        "content": content,
                        "name": m.name,
                        "tool_calls": m.tool_calls,
                        "tool_call_id": m.tool_call_id,
                    })
                })
                .collect(),
        )
    }

    fn embedding_text(&self, req: &ChatRequest) -> String {
        self.filtered_messages(req)
            .into_iter()
            .filter_map(|m| {
                let t = normalize_text(&m.text_content());
                (!t.is_empty()).then(|| format!("{}: {t}", role_str(m.role)))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Parameters + stream flag + request family + identity: what must match exactly.
    fn metadata(&self, ctx: &Context, req: &ChatRequest) -> Value {
        let mut m = Map::new();
        for (k, v) in &req.extra {
            if matches!(k.as_str(), "stream_options" | "metadata" | "user" | "store") {
                continue;
            }
            m.insert(k.clone(), v.clone());
        }
        if let Some(t) = &req.tools {
            m.insert("tools".into(), json!(t));
        }
        m.insert("stream".into(), json!(req.is_stream()));
        m.insert(
            "request_family".into(),
            json!(request_family(ctx.request_type)),
        );
        if self.cfg.disable_identity_scoping {
            m.remove("identity_scope");
        } else {
            let mut scope = Map::new();
            if let Some(vk) = &ctx.virtual_key_id {
                scope.insert("vk".into(), json!(vk));
            }
            if let Some(u) = &ctx.user {
                scope.insert("user".into(), json!(u));
            }
            m.insert("identity_scope".into(), Value::Object(scope));
        }
        Value::Object(m)
    }

    fn miss_debug(&self, state: &LookupState, storage_id: &str) -> Value {
        let mut d = json!({"cache_hit": false, "cache_id": storage_id});
        if state.embedding_tokens > 0 {
            d["provider_used"] = json!(self.cfg.provider);
            d["model_used"] = json!(self.cfg.embedding_model);
            d["input_tokens"] = json!(state.embedding_tokens);
        }
        if let (Some(g), Some(o)) = (&state.guard, d.as_object_mut()) {
            o.extend(g.clone());
        }
        d
    }

    /// Whether the `same_request` judge runs.
    fn judging(&self) -> bool {
        self.cfg.same_request.enabled && self.judge.is_some()
    }

    /// Candidates read per semantic lookup: the best only, or the judge's
    /// `top_k` (3 for the guard alone) when a guard may refuse some.
    fn candidates_wanted(&self) -> usize {
        if self.judging() {
            self.cfg.same_request.top_k.max(1)
        } else if self.cfg.polarity_guard {
            config::DEFAULT_JUDGE_TOP_K
        } else {
            1
        }
    }

    /// The semantic candidates that may be served, best first, and what the
    /// guards did (merged into `cache_debug`).
    async fn guard(
        &self,
        text: &str,
        mut kept: Vec<SearchResult>,
    ) -> (Vec<SearchResult>, Map<String, Value>) {
        let mut debug = Map::new();
        let tokens = self.cfg.polarity_guard.then(|| polarity::tokenize(text));
        if let Some(tokens) = &tokens {
            let before = kept.len();
            kept.retain(|r| polarity::candidate_matches(tokens, query_of(r)));
            debug.insert("polarity_rejected".into(), json!(before - kept.len()));
        }
        if let Some((judge, default_model)) = self.judge.as_ref().filter(|_| self.judging()) {
            let sr = &self.cfg.same_request;
            let model = match sr.model.as_str() {
                "" => default_model(),
                m => m.to_string(),
            };
            // A candidate without its request has nothing to judge: a miss.
            kept.retain(|r| !query_of(r).trim().is_empty());
            let asked = kept.len();
            let started = std::time::Instant::now();
            let scores = futures::future::join_all(
                kept.iter()
                    .map(|r| judge.same_request(&model, text, query_of(r), sr.timeout)),
            )
            .await;
            let mut best: Option<f64> = None;
            let mut error = None;
            let mut passed: Vec<(f64, SearchResult)> = Vec::new();
            for (r, s) in kept.into_iter().zip(scores) {
                match s {
                    Ok(p) => {
                        best = Some(best.map_or(p, |b: f64| b.max(p)));
                        if p >= sr.min_score {
                            passed.push((p, r));
                        }
                    }
                    Err(e) => {
                        tracing::warn!(model = %model, error = %e, "same_request judge failed; the candidate is not served");
                        error = Some(e);
                    }
                }
            }
            passed.sort_by(|a, b| b.0.total_cmp(&a.0));
            let mut j = json!({
                "model": model,
                "judged": asked,
                "latency_ms": started.elapsed().as_millis() as u64,
                "min_score": sr.min_score,
            });
            j["score"] = json!(passed.first().map(|p| p.0).or(best));
            debug.insert("judge".into(), j);
            if let Some(e) = error {
                debug.insert("judge_error".into(), json!(e));
            }
            kept = passed.into_iter().map(|(_, r)| r).collect();
        }
        if let (Some(tokens), Some(first)) = (&tokens, kept.first()) {
            let outcome = polarity::outcome(tokens, &polarity::tokenize(query_of(first)));
            debug.insert("negation_guard".into(), json!(outcome.as_str()));
        }
        (kept, debug)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_hit(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        r: SearchResult,
        hit_type: &str,
        threshold: Option<f64>,
        state: &LookupState,
    ) -> Option<ChatResponse> {
        let props = &r.properties;
        let expires = props.get("expires_at").and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        });
        if expires.is_some_and(|e| e <= now_unix()) {
            let store = self.store.clone();
            let ns = self.cfg.vector_store_namespace.clone();
            let id = r.id.clone();
            tokio::spawn(async move {
                let _ = store.delete(&ns, &id).await;
            });
            return None;
        }
        let raw = props.get("response").and_then(Value::as_str)?;
        let mut resp: ChatResponse = match serde_json::from_str(raw) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(id = %r.id, error = %e, "cache entry is not a chat response, treating as miss");
                return None;
            }
        };
        let (rp, rm) = split_model(&req.model);
        let mut debug = json!({
            "cache_hit": true,
            "hit_type": hit_type,
            "cache_id": r.id,
            "requested_provider": rp.unwrap_or_default(),
            "requested_model": rm,
            "cache_hit_latency": ctx.elapsed_ms(),
        });
        if hit_type == "semantic" {
            debug["threshold"] = json!(threshold);
            debug["similarity"] = json!(r.score);
        }
        if state.embedding_tokens > 0 {
            debug["provider_used"] = json!(self.cfg.provider);
            debug["model_used"] = json!(self.cfg.embedding_model);
            debug["input_tokens"] = json!(state.embedding_tokens);
        }
        ctx.values.insert(CACHE_DEBUG_KEY.into(), debug.clone());
        let mut st = state.clone();
        st.hit = true;
        ctx.values.insert(STATE_KEY.into(), json!(st));
        // Attribute the log row to the cached provider/model.
        if let Some(p) = props
            .get("provider")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            ctx.provider = Some(p.into());
        } else if let Some(p) = rp {
            ctx.provider = Some(p.into());
        }
        if let Some(m) = props
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        {
            ctx.model = Some(m.into());
        } else {
            ctx.model = Some(rm.into());
        }
        if !req.is_stream() {
            resp.extra
                .insert("extra_fields".into(), json!({ "cache_debug": debug }));
        }
        Some(resp)
    }

    /// Add what the guards did to a served hit's `cache_debug`.
    fn annotate_hit(
        &self,
        ctx: &mut Context,
        resp: &mut ChatResponse,
        stream: bool,
        guard: &Map<String, Value>,
    ) {
        if guard.is_empty() {
            return;
        }
        let Some(Value::Object(d)) = ctx.values.get_mut(CACHE_DEBUG_KEY) else {
            return;
        };
        d.extend(guard.clone());
        if let Some(score) = guard.get("judge").and_then(|j| j.get("score")) {
            d.insert("judge_score".into(), score.clone());
        }
        let debug = Value::Object(d.clone());
        if !stream {
            resp.extra
                .insert("extra_fields".into(), json!({ "cache_debug": debug }));
        }
    }

    /// Persist a response for a looked-up request (both non-stream and stream ends).
    fn store_response(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        resp: &mut ChatResponse,
        is_stream: bool,
    ) {
        let Some(state) = ctx
            .values
            .get(STATE_KEY)
            .and_then(|v| serde_json::from_value::<LookupState>(v.clone()).ok())
        else {
            return;
        };
        if state.hit {
            return;
        }
        let storage_id = state
            .direct_id
            .clone()
            .unwrap_or_else(|| ctx.request_id.clone());
        let debug = self.miss_debug(&state, &storage_id);
        ctx.values.insert(CACHE_DEBUG_KEY.into(), debug.clone());
        if !is_stream {
            resp.extra
                .insert("extra_fields".into(), json!({ "cache_debug": debug }));
        }
        if header_true(ctx, HEADER_CACHE_NO_STORE) {
            return;
        }
        if !self.cfg.cache_tool_call_responses && response_has_tool_calls(resp) {
            tracing::debug!(id = %storage_id, "skipping cache write: response carries tool calls");
            return;
        }
        let mut embedding = state.embedding.clone();
        let mut params_hash = Some(state.params_hash.clone());
        if state.direct_id.is_none() && embedding.is_none() {
            return; // no lookup could ever find it
        }
        if self.store.requires_vectors() && embedding.is_none() {
            let mut v = vec![0f32; self.cfg.dimension.max(1)];
            v[0] = 1.0;
            embedding = Some(v);
            params_hash = None; // keep placeholder entries out of semantic searches
        }
        let mut stored = resp.clone();
        stored.extra.remove("extra_fields");
        let Ok(response) = serde_json::to_string(&stored) else {
            return;
        };
        let (rp, rm) = split_model(&req.model);
        let ttl = self.resolve_ttl(ctx);
        let mut props = Map::new();
        props.insert("response".into(), json!(response));
        props.insert("stream_chunks".into(), json!(Vec::<String>::new()));
        props.insert(
            "expires_at".into(),
            json!(now_unix() + ttl.as_secs().max(1) as i64),
        );
        props.insert("cache_key".into(), json!(state.cache_key));
        props.insert(
            "provider".into(),
            json!(
                rp.map(String::from)
                    .or(ctx.provider.clone())
                    .unwrap_or_default()
            ),
        );
        props.insert("model".into(), json!(rm));
        if let Some(ph) = params_hash {
            props.insert("params_hash".into(), json!(ph));
        }
        if let Some(q) = &state.query {
            props.insert("query".into(), json!(q));
        }
        props.insert(FROM_PLUGIN.into(), json!(true));
        let store = self.store.clone();
        let ns = self.cfg.vector_store_namespace.clone();
        let h = tokio::spawn(async move {
            let r = tokio::time::timeout(
                Duration::from_secs(30),
                store.add(&ns, &storage_id, embedding.as_deref(), props),
            )
            .await;
            match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(namespace = %ns, id = %storage_id, error = %e, "semantic cache write failed")
                }
                Err(_) => {
                    tracing::warn!(namespace = %ns, id = %storage_id, "semantic cache write timed out")
                }
            }
        });
        let mut w = self.writers.lock().unwrap();
        w.retain(|h| !h.is_finished());
        w.push(h);
    }
}

#[async_trait]
impl Plugin for SemanticCache {
    fn name(&self) -> &str {
        PLUGIN_NAME
    }

    fn stream_use(&self, ctx: &Context, _req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        // The response is stored only when this request was looked up.
        if ctx.values.contains_key(STATE_KEY) {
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
        ctx.values.remove(STATE_KEY);
        let Some(cache_key) = self.resolve_cache_key(ctx) else {
            return Ok(PreHookOutcome::Continue);
        };
        if self.filtered_messages(req).len() > self.cfg.conversation_history_threshold {
            return Ok(PreHookOutcome::Continue);
        }
        let (direct, semantic) = self.resolve_types(ctx);
        let can_semantic = self.embedder.is_some() && self.cfg.semantic_enabled();
        if !direct && !(semantic && can_semantic) {
            tracing::warn!(
                "skipping cache: no search path available for this request (cache_type narrowed to a path that the current plugin configuration cannot serve)"
            );
            return Ok(PreHookOutcome::Continue);
        }
        let ns = &self.cfg.vector_store_namespace;
        let metadata = self.metadata(ctx, req);
        let params_hash = hash_hex(&metadata);
        let mut state = LookupState {
            cache_key: cache_key.clone(),
            params_hash: params_hash.clone(),
            ..Default::default()
        };

        if direct {
            let request_hash = hash_hex(&json!({
                "input": self.normalized_input(req),
                "params": metadata,
            }));
            let (rp, rm) = split_model(&req.model);
            let mut id_input = json!({
                "cache_key": cache_key,
                "request_hash": request_hash,
                "params_hash": params_hash,
            });
            if self.cfg.cache_by_provider {
                id_input["provider"] = json!(rp.unwrap_or_default());
            }
            if self.cfg.cache_by_model {
                id_input["model"] = json!(rm);
            }
            let id = uuid_from(&id_input);
            state.direct_id = Some(id.clone());
            match self.store.get(ns, &id).await {
                Ok(Some(r)) => {
                    if let Some(resp) = self.try_hit(ctx, req, r, "direct", None, &state) {
                        return Ok(PreHookOutcome::ShortCircuit(resp));
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "direct cache search failed (vector store unreachable?)")
                }
            }
        }

        if semantic && can_semantic {
            let text = self.embedding_text(req);
            let model = format!("{}/{}", self.cfg.provider, self.cfg.embedding_model);
            let embedded = match &self.embedder {
                Some(e) if !text.is_empty() => e.embed(&model, &text).await,
                _ => Err("no text content to embed".into()),
            };
            match embedded {
                Ok((vector, tokens)) if vector.len() == self.cfg.dimension => {
                    state.embedding_tokens = tokens;
                    let threshold = self.resolve_threshold(ctx);
                    let mut filters = vec![
                        Query::eq("cache_key", cache_key.as_str()),
                        Query::eq("params_hash", params_hash.as_str()),
                        Query::eq(FROM_PLUGIN, true),
                    ];
                    let (rp, rm) = split_model(&req.model);
                    if self.cfg.cache_by_model {
                        filters.push(Query::eq("model", rm));
                    }
                    if self.cfg.cache_by_provider
                        && let Some(p) = rp
                    {
                        filters.push(Query::eq("provider", p));
                    }
                    let found = self
                        .store
                        .get_nearest(ns, &vector, &filters, threshold, self.candidates_wanted())
                        .await;
                    state.embedding = Some(vector);
                    state.query = Some(text.clone());
                    match found {
                        Ok(results) => {
                            let (kept, guard) = if self.cfg.polarity_guard || self.judging() {
                                self.guard(&text, results).await
                            } else {
                                (results, Map::new())
                            };
                            for r in kept {
                                if let Some(mut resp) =
                                    self.try_hit(ctx, req, r, "semantic", Some(threshold), &state)
                                {
                                    self.annotate_hit(ctx, &mut resp, req.is_stream(), &guard);
                                    return Ok(PreHookOutcome::ShortCircuit(resp));
                                }
                            }
                            if !guard.is_empty() {
                                state.guard = Some(guard);
                            }
                        }
                        Err(e) => tracing::warn!(error = %e, "semantic cache search failed"),
                    }
                }
                Ok((vector, _)) => tracing::warn!(
                    got = vector.len(),
                    expected = self.cfg.dimension,
                    "semantic search skipped: embedding dimension does not match config"
                ),
                Err(e) => tracing::warn!(error = %e, "semantic search skipped"),
            }
        }

        let storage_id = state
            .direct_id
            .clone()
            .unwrap_or_else(|| ctx.request_id.clone());
        ctx.values
            .insert(CACHE_DEBUG_KEY.into(), self.miss_debug(&state, &storage_id));
        ctx.values.insert(STATE_KEY.into(), json!(state));
        Ok(PreHookOutcome::Continue)
    }

    async fn post_hook(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        if let Ok(resp) = result {
            // A streaming short-circuit replays through here too; nothing to write.
            self.store_response(ctx, req, resp, req.is_stream());
        }
        Ok(())
    }

    async fn on_stream_end(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<StreamDecision> {
        if let Ok(resp) = result {
            let mut resp = resp.clone();
            self.store_response(ctx, req, &mut resp, true);
        }
        Ok(StreamDecision::Pass)
    }
}

/// `x-ogr-cache-*` response headers for a request the cache looked up
/// (Bifrost `x-bifrost-cache-*`). Empty when the cache did not run.
pub fn response_headers(ctx: &Context) -> Vec<(&'static str, String)> {
    let Some(d) = ctx.values.get(CACHE_DEBUG_KEY) else {
        return vec![];
    };
    let s = |k: &str| -> Option<String> {
        match d.get(k)? {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        }
    };
    let mut out = Vec::new();
    for (h, k) in [
        ("x-ogr-cache-hit", "cache_hit"),
        ("x-ogr-cache-id", "cache_id"),
        ("x-ogr-cache-hit-type", "hit_type"),
        ("x-ogr-cache-hit-latency-ms", "cache_hit_latency"),
        ("x-ogr-cache-requested-provider", "requested_provider"),
        ("x-ogr-cache-requested-model", "requested_model"),
        ("x-ogr-cache-similarity", "similarity"),
        ("x-ogr-cache-threshold", "threshold"),
        ("x-ogr-cache-provider-used", "provider_used"),
        ("x-ogr-cache-model-used", "model_used"),
        ("x-ogr-cache-input-tokens", "input_tokens"),
        ("x-ogr-cache-judge-score", "judge_score"),
    ] {
        if let Some(v) = s(k) {
            out.push((h, v));
        }
    }
    out
}

#[cfg(test)]
mod tests;
