use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use async_trait::async_trait;
use futures::stream::BoxStream;
use ogr_schemas::{
    ChatChunk, ChatRequest, ChatResponse, DecisionRequest, DecisionResponse, EmbeddingRequest,
    EmbeddingResponse, ModelList, OgrError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Context;

/// One API key for a provider (Bifrost `schemas.Key`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Key {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Secret value; `env.VAR` references are resolved at load time.
    #[serde(default)]
    pub value: String,
    /// Models this key may serve; empty = all.
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default = "default_weight")]
    pub weight: f64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Provider-specific key config (azure_key_config, vertex_key_config, …).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

fn default_weight() -> f64 {
    1.0
}
fn default_true() -> bool {
    true
}

impl Key {
    pub fn serves(&self, model: &str) -> bool {
        self.enabled
            && (self.models.is_empty()
                || lists_model(&self.models, model)
                || self.has_exact_alias(model))
    }

    /// Static model alias (Bifrost key `aliases`): the alias name matches
    /// case-insensitively and maps to a wire id, either as a plain string or
    /// `{"model_id": …, "model_name": …}`. Returns `(model_id, model_name)`,
    /// where `model_name` is the canonical name for pricing and logs.
    pub fn alias(&self, model: &str) -> Option<(String, Option<String>)> {
        let a = resolve_alias(self.extra.get("aliases")?.as_object()?, model)?;
        Some((a.model_id, a.model_name))
    }

    /// A named alias admits its name; a pattern alias does not, `models` must.
    fn has_exact_alias(&self, model: &str) -> bool {
        self.extra
            .get("aliases")
            .and_then(Value::as_object)
            .is_some_and(|a| a.keys().any(|n| n.eq_ignore_ascii_case(model)))
    }

    /// The service tier enforced on requests for `model` through this key: the
    /// alias's, else the key's.
    pub fn service_tier(&self, model: &str) -> Option<String> {
        self.extra
            .get("aliases")
            .and_then(Value::as_object)
            .and_then(|a| resolve_alias(a, model)?.service_tier)
            .or_else(|| {
                let t = self.extra.get("service_tier")?.as_str()?;
                (!t.is_empty()).then(|| t.to_string())
            })
    }
}

/// Prefix of a list entry or alias name that is a pattern over the model name.
pub const REGEX_PREFIX: &str = "regex:";

/// The compiled pattern of a `regex:` entry: case-insensitive, whole name.
/// Compiled once; a pattern that does not compile matches nothing.
fn pattern(entry: &str) -> Option<Arc<regex::Regex>> {
    static CACHE: LazyLock<RwLock<HashMap<String, Option<Arc<regex::Regex>>>>> =
        LazyLock::new(Default::default);
    let p = entry.strip_prefix(REGEX_PREFIX)?;
    if let Some(re) = CACHE.read().unwrap().get(p) {
        return re.clone();
    }
    let re = compile_pattern(p).ok().map(Arc::new);
    CACHE.write().unwrap().insert(p.to_string(), re.clone());
    re
}

fn compile_pattern(p: &str) -> Result<regex::Regex, String> {
    if p.is_empty() || p == "*" {
        return Err("the pattern is empty or a bare *".into());
    }
    regex::RegexBuilder::new(&format!("^(?:{p})$"))
        .case_insensitive(true)
        .build()
        .map_err(|e| e.to_string())
}

/// Whether a key's model list admits `model`: by name, `*`, or a `regex:` entry.
pub fn lists_model(list: &[String], model: &str) -> bool {
    list.iter()
        .any(|m| m == model || m == "*" || pattern(m).is_some_and(|re| re.is_match(model)))
}

/// Check the `regex:` entries of a key's `models` and `aliases`.
pub fn validate_patterns(
    models: &[String],
    aliases: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    for p in models.iter().filter_map(|m| m.strip_prefix(REGEX_PREFIX)) {
        compile_pattern(p).map_err(|e| format!("models: regex:{p}: {e}"))?;
    }
    for (name, target) in aliases {
        let Some(p) = name.strip_prefix(REGEX_PREFIX) else {
            continue;
        };
        let re = compile_pattern(p).map_err(|e| format!("alias {name:?}: {e}"))?;
        let templates = match target {
            Value::String(s) => vec![s.as_str()],
            o => ["model_id", "model_name"]
                .iter()
                .filter_map(|f| o.get(f)?.as_str())
                .collect(),
        };
        for t in templates {
            for group in template_groups(t) {
                let known = match group.parse::<usize>() {
                    Ok(n) => n < re.captures_len(),
                    Err(_) => re.capture_names().flatten().any(|n| n == group),
                };
                if !known {
                    return Err(format!(
                        "alias {name:?}: {t:?} names a capture group {group:?} the pattern does not have"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The capture groups a template names (`$1`, `${name}`; `$$` is a dollar).
fn template_groups(t: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = t;
    while let Some(i) = rest.find('$') {
        rest = &rest[i + 1..];
        if let Some(r) = rest.strip_prefix('$') {
            rest = r;
        } else if let Some(r) = rest.strip_prefix('{') {
            let end = r.find('}').unwrap_or(r.len());
            out.push(&r[..end]);
            rest = &r[end..];
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            if end > 0 {
                out.push(&rest[..end]);
            }
            rest = &rest[end..];
        }
    }
    out
}

/// What a key alias resolves to.
#[derive(Debug, Clone, PartialEq)]
pub struct Alias {
    /// Model id sent upstream.
    pub model_id: String,
    /// Canonical name for pricing and logs.
    pub model_name: Option<String>,
    pub service_tier: Option<String>,
}

fn alias_target(target: &Value) -> Option<Alias> {
    let field = |o: &serde_json::Map<String, Value>, f: &str| {
        o.get(f)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    match target {
        Value::String(id) if !id.is_empty() => Some(Alias {
            model_id: id.clone(),
            model_name: None,
            service_tier: None,
        }),
        Value::Object(o) => Some(Alias {
            model_id: field(o, "model_id")?,
            model_name: field(o, "model_name"),
            service_tier: field(o, "service_tier"),
        }),
        _ => None,
    }
}

/// Look `model` up in a key's `aliases` (see [`Key::alias`]): a name, then
/// `regex:` patterns, longest first, whose templates expand from its groups.
pub fn resolve_alias(aliases: &serde_json::Map<String, Value>, model: &str) -> Option<Alias> {
    if model.starts_with(REGEX_PREFIX) {
        return None;
    }
    if let Some((_, target)) = aliases
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(model))
    {
        return alias_target(target);
    }
    let mut patterns: Vec<(&String, &Value)> = aliases
        .iter()
        .filter(|(name, _)| name.starts_with(REGEX_PREFIX))
        .collect();
    patterns.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then(a.cmp(b)));
    patterns.into_iter().find_map(|(name, target)| {
        let re = pattern(name)?;
        let caps = re.captures(model)?;
        let expand = |t: &str| {
            let mut out = String::new();
            caps.expand(t, &mut out);
            out
        };
        let a = alias_target(target)?;
        let model_id = expand(&a.model_id);
        (!model_id.is_empty()).then(|| Alias {
            model_id,
            model_name: a
                .model_name
                .as_deref()
                .map(expand)
                .filter(|n| !n.is_empty()),
            service_tier: a.service_tier,
        })
    })
}

/// Provider configuration (Bifrost `ProviderConfig`, simplified; unknown fields kept in `extra`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProviderConfig {
    #[serde(default)]
    pub keys: Vec<Key>,
    #[serde(default)]
    pub network_config: NetworkConfig,
    /// Set for custom providers: which built-in implementation they speak
    /// (`openai`, `anthropic`, `gemini`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_provider_config: Option<CustomProviderConfig>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NetworkConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_request_timeout_in_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CustomProviderConfig {
    pub base_provider_type: String,
    #[serde(default)]
    pub is_key_less: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

pub type ChunkStream = BoxStream<'static, Result<ChatChunk, OgrError>>;

/// A model provider. Implementations translate the canonical (OpenAI-shaped)
/// request into their native API and back.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Provider name as used in `provider/model` (e.g. `openai`, or a custom name).
    fn name(&self) -> &str;

    /// Whether requests need a key (false for keyless local servers).
    fn requires_key(&self) -> bool {
        true
    }

    async fn chat(
        &self,
        ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChatResponse, OgrError>;

    async fn chat_stream(
        &self,
        ctx: &Context,
        key: Option<&Key>,
        req: &ChatRequest,
    ) -> Result<ChunkStream, OgrError>;

    async fn embedding(
        &self,
        _ctx: &Context,
        _key: Option<&Key>,
        _req: &EmbeddingRequest,
    ) -> Result<EmbeddingResponse, OgrError> {
        Err(OgrError::bad_request(format!(
            "provider {} does not support embeddings",
            self.name()
        ))
        .with_code("unsupported_operation"))
    }

    async fn list_models(&self, _ctx: &Context, _key: Option<&Key>) -> Result<ModelList, OgrError> {
        Ok(ModelList::default())
    }

    /// Whether `model` answers decision requests natively on this provider
    /// (Bifrost: datasheet `supports_decisions`, else the provider's name
    /// rules). A non-native model is answered through decision emulation when
    /// the request asks for it (compat `convert_decision_to_responses`).
    fn decision_native(&self, _model: &str) -> bool {
        false
    }

    /// Answer a decision (System-1) request natively.
    async fn decision(
        &self,
        _ctx: &Context,
        _key: Option<&Key>,
        _req: &DecisionRequest,
    ) -> Result<DecisionResponse, OgrError> {
        Err(unsupported_decision(self.name()))
    }
}

/// The error a provider without native decisions returns (Bifrost
/// `NewUnsupportedOperationError`).
pub fn unsupported_decision(provider: &str) -> OgrError {
    OgrError::bad_request(format!(
        "decisions is not supported by {provider} provider (enable compat convert_decision_to_responses, or the x-ogr-compat header, to emulate it through the model's tool calling)"
    ))
    .with_code("unsupported_operation")
}

/// A configured provider instance: implementation + its config.
#[derive(Clone)]
pub struct ProviderEntry {
    pub provider: Arc<dyn Provider>,
    pub config: ProviderConfig,
}

/// Live registry of configured providers. Swapped atomically on config change.
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    entries: HashMap<String, ProviderEntry>,
}

impl ProviderRegistry {
    pub fn insert(
        &mut self,
        name: impl Into<String>,
        provider: Arc<dyn Provider>,
        config: ProviderConfig,
    ) {
        self.entries
            .insert(name.into(), ProviderEntry { provider, config });
    }

    pub fn remove(&mut self, name: &str) {
        self.entries.remove(name);
    }

    pub fn get(&self, name: &str) -> Option<&ProviderEntry> {
        self.entries.get(name)
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<_> = self.entries.keys().cloned().collect();
        v.sort();
        v
    }

    /// Find a provider for a bare model name: the first provider (sorted) with a key that
    /// explicitly lists the model.
    pub fn provider_for_bare_model(&self, model: &str) -> Option<String> {
        self.names()
            .into_iter()
            .find(|n| self.lists_bare_model(n, model))
    }

    /// Every provider (sorted) with a key that explicitly lists a bare model.
    pub fn providers_for_bare_model(&self, model: &str) -> Vec<String> {
        self.names()
            .into_iter()
            .filter(|n| self.lists_bare_model(n, model))
            .collect()
    }

    fn lists_bare_model(&self, name: &str, model: &str) -> bool {
        self.entries[name]
            .config
            .keys
            .iter()
            .any(|k| k.enabled && (k.models.iter().any(|m| m == model) || k.has_exact_alias(model)))
    }
}

/// `Context::values` key a plugin sets to add headers to the upstream
/// provider call of a request: `{"set": {name: value}, "append": [[name,
/// value]], "remove": [name]}` (routing rule `header_mutation` actions).
pub const OUTBOUND_HEADERS_KEY: &str = "outbound_headers";

/// Headers the upstream provider call of the current request carries, set
/// by the engine around the call from [`OUTBOUND_HEADERS_KEY`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutboundHeaders {
    pub set: Vec<(String, String)>,
    pub append: Vec<(String, String)>,
    pub remove: Vec<String>,
}

tokio::task_local! {
    /// The current request's [`OutboundHeaders`] while its provider call runs.
    pub static OUTBOUND_HEADERS: OutboundHeaders;
}

impl OutboundHeaders {
    /// From a request's context; `None` when no plugin set any.
    pub fn from_ctx(ctx: &Context) -> Option<Self> {
        let v = ctx.values.get(OUTBOUND_HEADERS_KEY)?;
        let s = |x: &Value| x.as_str().map(String::from);
        let h = Self {
            set: v["set"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, x)| Some((k.clone(), s(x)?)))
                .collect(),
            append: v["append"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| Some((s(&p[0])?, s(&p[1])?)))
                .collect(),
            remove: v["remove"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(s)
                .collect(),
        };
        (!(h.set.is_empty() && h.append.is_empty() && h.remove.is_empty())).then_some(h)
    }

    /// The headers of the provider call running now, if any.
    pub fn current() -> Option<Self> {
        OUTBOUND_HEADERS.try_with(Clone::clone).ok()
    }

    /// Run `fut` with the context's outbound headers in scope.
    pub async fn scope<F: std::future::Future>(ctx: &Context, fut: F) -> F::Output {
        match Self::from_ctx(ctx) {
            Some(h) => OUTBOUND_HEADERS.scope(h, fut).await,
            None => fut.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn outbound_headers_are_scoped_to_the_call() {
        let mut ctx = Context::new(ogr_schemas::RequestType::ChatCompletion);
        assert!(OutboundHeaders::from_ctx(&ctx).is_none());
        ctx.values.insert(
            OUTBOUND_HEADERS_KEY.into(),
            serde_json::json!({"set": {"x-a": "1"}, "append": [["x-b", "2"]], "remove": ["x-c"]}),
        );
        let seen = OutboundHeaders::scope(&ctx, async { OutboundHeaders::current() }).await;
        let h = seen.unwrap();
        assert_eq!(h.set, vec![("x-a".to_string(), "1".to_string())]);
        assert_eq!(h.append, vec![("x-b".to_string(), "2".to_string())]);
        assert_eq!(h.remove, vec!["x-c".to_string()]);
        assert!(OutboundHeaders::current().is_none());
    }
    use serde_json::json;

    fn key(v: Value) -> Key {
        serde_json::from_value(v).unwrap()
    }

    // Bifrost #9862: a key alias may be a pattern over the model name.
    #[test]
    fn pattern_aliases() {
        let k = key(json!({"models": ["regex:claude-.*", "gpt"], "aliases": {
            "regex:(claude-.*)": {"model_id": "global.anthropic.$1"},
            "regex:claude-(opus)-.*": {"model_id": "us.$1", "model_name": "${1}-x"},
            "regex:claude-(zzz)?none": "$1",
            "claude-exact": "dep"}}));
        assert_eq!(
            k.alias("Claude-Haiku-5").unwrap().0,
            "global.anthropic.Claude-Haiku-5"
        );
        assert_eq!(k.alias("claude-exact").unwrap().0, "dep");
        // Longest pattern first; model_name is a template too.
        assert_eq!(
            k.alias("claude-opus-5"),
            Some(("us.opus".into(), Some("opus-x".into())))
        );
        // A template that expands to nothing is no match: the next one is tried.
        assert_eq!(
            k.alias("claude-none").unwrap().0,
            "global.anthropic.claude-none"
        );
        // Whole name only.
        assert!(k.alias("my-claude-haiku").is_none());
        assert!(k.alias("regex:(claude-.*)").is_none());
        assert!(k.serves("claude-haiku-5") && k.serves("gpt") && !k.serves("other"));
        // A pattern does not admit a model by itself; a name does.
        let k = key(json!({"models": ["gpt"], "aliases": {"regex:.*": "x", "named": "y"}}));
        assert!(!k.serves("other") && k.serves("named"));
    }

    #[test]
    fn patterns_are_validated() {
        let check = |models: Value, aliases: Value| {
            validate_patterns(
                &serde_json::from_value::<Vec<String>>(models).unwrap(),
                aliases.as_object().unwrap(),
            )
        };
        assert!(
            check(
                json!(["regex:a.*", "*"]),
                json!({"regex:(a)(?P<n>b)": "$1-${n}-$$5"})
            )
            .is_ok()
        );
        for (m, a) in [
            (json!(["regex:("]), json!({})),
            (json!(["regex:"]), json!({})),
            (json!(["regex:*"]), json!({})),
            (json!([]), json!({"regex:(a)": "$2"})),
            (json!([]), json!({"regex:(a)": "$1x"})),
            (
                json!([]),
                json!({"regex:(a)": {"model_id": "b", "model_name": "${n}"}}),
            ),
        ] {
            assert!(check(m.clone(), a.clone()).is_err(), "{m} {a}");
        }
    }

    // Bifrost #10227
    #[test]
    fn service_tier_of_alias_wins() {
        let k = key(json!({"service_tier": "priority", "aliases": {
            "a": {"model_id": "x", "service_tier": "flex"}, "b": "y"}}));
        assert_eq!(k.service_tier("a").as_deref(), Some("flex"));
        assert_eq!(k.service_tier("b").as_deref(), Some("priority"));
        assert_eq!(k.service_tier("c").as_deref(), Some("priority"));
        assert_eq!(key(json!({"service_tier": null})).service_tier("a"), None);
    }
}
