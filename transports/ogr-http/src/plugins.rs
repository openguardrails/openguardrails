//! Runtime plugin management (Bifrost `PluginsLoader` + `config_plugins`).
//!
//! Plugin rows (`{name, enabled, config, path, isCustom, placement, order}`)
//! are stored in the config store (`config_kv["plugins"]`), seeded once from
//! the `plugins` array of config.json. Enabled rows are built and spliced into
//! the engine's plugin chain at runtime, keeping the core order:
//!
//! `logging → governance → guardrails → semantic_cache → compat → mocker →
//! streaming-json-parser → mcp`
//!
//! Core plugins (logging, governance, guardrails, mcp) are wired by the
//! server bootstrap and configured under their own settings; they are listed
//! read-only. `compat` is always in the chain and reads
//! `client_config.compat` live. The vector store for `semantic_cache` comes
//! from the `vector_store` block of config.json.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use ogr_core::{Engine, Plugin};
use ogr_framework::configstore::ConfigStore;
use ogr_framework::vectorstore::{self, VectorStore, VectorStoreConfig, VectorStoreError};
use ogr_semanticcache::{EngineEmbedder, EngineJudge, SemanticCache};
use serde_json::{Map, Value, json};

/// Plugins wired by the bootstrap (not loadable through the API).
pub const CORE: &[&str] = &["logging", ogr_governance::PLUGIN_NAME, "guardrails", "mcp"];

/// Plugins this manager loads, in chain order (spliced in before `mcp`).
pub const MANAGED_ORDER: &[&str] = &[
    ogr_semanticcache::PLUGIN_NAME,
    ogr_compat::PLUGIN_NAME,
    ogr_mocker::PLUGIN_NAME,
    ogr_jsonparser::PLUGIN_NAME,
];

/// Built-in plugin names (Bifrost `GetBuiltinPluginNames`).
pub const BUILTINS: &[&str] = &[
    "logging",
    ogr_governance::PLUGIN_NAME,
    "guardrails",
    ogr_semanticcache::PLUGIN_NAME,
    ogr_compat::PLUGIN_NAME,
];

/// Compiled-in plugins that Bifrost ships as custom (dynamically loaded)
/// plugins. Listed with `isCustom: true` so the Plugins page shows them;
/// any `path` sent for them is ignored.
pub const COMPILED_CUSTOM: &[&str] = &[ogr_mocker::PLUGIN_NAME, ogr_jsonparser::PLUGIN_NAME];

const KV_KEY: &str = "plugins";

/// Map Bifrost names onto ours (`bifrost-mocker` → `mocker`).
pub fn canonical_name(name: &str) -> &str {
    match name {
        "bifrost-mocker" | "ogr-mocker" => ogr_mocker::PLUGIN_NAME,
        "jsonparser" | "json-parser" => ogr_jsonparser::PLUGIN_NAME,
        n => n,
    }
}

#[derive(Debug)]
pub enum LoadError {
    /// Bad config or missing prerequisite (400).
    Invalid(String),
    /// Backend failure (500).
    Failed(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::Failed(m) => f.write_str(m),
        }
    }
}

impl LoadError {
    pub fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) => 400,
            Self::Failed(_) => 500,
        }
    }
}

struct Loaded {
    plugin: Arc<dyn Plugin>,
    semantic: Option<Arc<SemanticCache>>,
    mocker: Option<Arc<ogr_mocker::Mocker>>,
}

pub struct PluginManager {
    engine: Arc<Engine>,
    store: Arc<ConfigStore>,
    vector_store: RwLock<Option<Arc<dyn VectorStore>>>,
    vector_store_error: RwLock<Option<String>>,
    loaded: RwLock<HashMap<String, Loaded>>,
    errors: RwLock<HashMap<String, String>>,
    /// Serializes create/update/delete.
    pub lock: tokio::sync::Mutex<()>,
}

impl PluginManager {
    pub fn new(engine: Arc<Engine>, store: Arc<ConfigStore>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            store,
            vector_store: RwLock::new(None),
            vector_store_error: RwLock::new(None),
            loaded: RwLock::new(HashMap::new()),
            errors: RwLock::new(HashMap::new()),
            lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Bootstrap slot: connect the vector store, seed rows from config.json,
    /// register compat and load every enabled row.
    pub async fn bootstrap(&self, config: Option<&Value>) -> anyhow::Result<()> {
        if let Some(vs) = VectorStoreConfig::from_json(config.and_then(|c| c.get("vector_store")))
            .filter(|v| v.enabled)
        {
            match vectorstore::connect(&vs).await {
                Ok(s) => {
                    tracing::info!(kind = s.kind(), "vector store connected");
                    self.set_vector_store(Some(s));
                }
                Err(e) => {
                    tracing::error!(error = %e, "vector store unavailable; semantic cache disabled");
                    *self.vector_store_error.write().unwrap() = Some(e.to_string());
                }
            }
        }
        if self.store.kv_get(KV_KEY).await?.is_none()
            && let Some(Value::Array(seed)) = config.and_then(|c| c.get("plugins"))
        {
            let mut rows = Vec::new();
            for p in seed {
                let Some(name) = p.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let name = canonical_name(name);
                // otel is read by the logging bootstrap; core plugins are not rows.
                if !Self::is_managed(name) {
                    continue;
                }
                rows.push(row(
                    name,
                    p.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                    p.get("config").cloned().unwrap_or_else(|| json!({})),
                    None,
                    p.get("placement").cloned(),
                    p.get("order").cloned(),
                ));
            }
            if !rows.is_empty() {
                self.store.kv_set(KV_KEY, &Value::Array(rows)).await?;
            }
        }
        // compat is always in the chain, driven by client_config.compat.
        let store = self.store.clone();
        let compat = ogr_compat::Compat::new(Arc::new(move || {
            store
                .client_config()
                .get("compat")
                .cloned()
                .unwrap_or(Value::Null)
        }));
        self.loaded.write().unwrap().insert(
            ogr_compat::PLUGIN_NAME.into(),
            Loaded {
                plugin: Arc::new(compat),
                semantic: None,
                mocker: None,
            },
        );
        for r in self.rows().await? {
            let name = r["name"].as_str().unwrap_or_default().to_string();
            if r["enabled"].as_bool() != Some(true) {
                continue;
            }
            if let Err(e) = self
                .load(&name, r.get("config").unwrap_or(&Value::Null))
                .await
            {
                tracing::error!(plugin = %name, error = %e, "plugin failed to load");
            }
        }
        self.rebuild_chain();
        Ok(())
    }

    pub fn set_vector_store(&self, s: Option<Arc<dyn VectorStore>>) {
        *self.vector_store.write().unwrap() = s;
    }

    pub fn vector_store(&self) -> Option<Arc<dyn VectorStore>> {
        self.vector_store.read().unwrap().clone()
    }

    /// The loaded semantic cache, for the cache-clear endpoints.
    pub fn semantic_cache(&self) -> Option<Arc<SemanticCache>> {
        self.loaded
            .read()
            .unwrap()
            .get(ogr_semanticcache::PLUGIN_NAME)
            .and_then(|l| l.semantic.clone())
    }

    pub fn mocker(&self) -> Option<Arc<ogr_mocker::Mocker>> {
        self.loaded
            .read()
            .unwrap()
            .get(ogr_mocker::PLUGIN_NAME)
            .and_then(|l| l.mocker.clone())
    }

    pub fn is_managed(name: &str) -> bool {
        MANAGED_ORDER.contains(&name) && name != ogr_compat::PLUGIN_NAME
    }

    // ---------------------------------------------------------- rows

    pub async fn rows(&self) -> anyhow::Result<Vec<Value>> {
        Ok(match self.store.kv_get(KV_KEY).await? {
            Some(Value::Array(a)) => a,
            _ => vec![],
        })
    }

    pub async fn row(&self, name: &str) -> anyhow::Result<Option<Value>> {
        Ok(self
            .rows()
            .await?
            .into_iter()
            .find(|r| r["name"].as_str() == Some(name)))
    }

    pub async fn put_row(&self, r: Value) -> anyhow::Result<()> {
        let name = r["name"].as_str().unwrap_or_default().to_string();
        let mut rows = self.rows().await?;
        match rows.iter_mut().find(|x| x["name"].as_str() == Some(&name)) {
            Some(slot) => *slot = r,
            None => rows.push(r),
        }
        self.store.kv_set(KV_KEY, &Value::Array(rows)).await?;
        Ok(())
    }

    pub async fn delete_row(&self, name: &str) -> anyhow::Result<bool> {
        let mut rows = self.rows().await?;
        let before = rows.len();
        rows.retain(|r| r["name"].as_str() != Some(name));
        if rows.len() == before {
            return Ok(false);
        }
        self.store.kv_set(KV_KEY, &Value::Array(rows)).await?;
        Ok(true)
    }

    // ---------------------------------------------------------- loading

    /// Validate a config without loading it (Bifrost `NormalizePluginConfig`).
    pub fn validate(name: &str, config: &Value) -> Result<(), LoadError> {
        match name {
            ogr_semanticcache::PLUGIN_NAME => ogr_semanticcache::Config::from_json(config)
                .map(|_| ())
                .map_err(LoadError::Invalid),
            ogr_mocker::PLUGIN_NAME => ogr_mocker::Mocker::new(config.clone())
                .map(|_| ())
                .map_err(LoadError::Invalid),
            ogr_jsonparser::PLUGIN_NAME => ogr_jsonparser::JsonParser::new(config)
                .map(|_| ())
                .map_err(LoadError::Invalid),
            other => Err(LoadError::Invalid(format!(
                "unknown plugin '{other}'; loadable plugins: {}, {}, {}",
                ogr_semanticcache::PLUGIN_NAME,
                ogr_mocker::PLUGIN_NAME,
                ogr_jsonparser::PLUGIN_NAME
            ))),
        }
    }

    async fn build(&self, name: &str, config: &Value) -> Result<Loaded, LoadError> {
        Self::validate(name, config)?;
        Ok(match name {
            ogr_semanticcache::PLUGIN_NAME => {
                let cfg =
                    ogr_semanticcache::Config::from_json(config).map_err(LoadError::Invalid)?;
                let Some(store) = self.vector_store() else {
                    let why = self
                        .vector_store_error
                        .read()
                        .unwrap()
                        .clone()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default();
                    return Err(LoadError::Invalid(format!(
                        "semantic_cache needs a vector store: enable the vector_store block in config.json{why}"
                    )));
                };
                let embedder: Arc<dyn ogr_semanticcache::Embedder> =
                    Arc::new(EngineEmbedder(Arc::downgrade(&self.engine)));
                // The `same_request` judge asks the gateway's System-1 model
                // unless the config names one.
                let judge: Arc<dyn ogr_semanticcache::Judge> =
                    Arc::new(EngineJudge(Arc::downgrade(&self.engine)));
                let cfg_store = self.store.clone();
                let system_one: ogr_semanticcache::DefaultModel = Arc::new(move || {
                    ogr_governance::signals::system_one_model(&cfg_store.client_config())
                });
                let p = SemanticCache::new(cfg, store, Some(embedder))
                    .await
                    .map_err(|e| match e {
                        VectorStoreError::DimensionMismatch { .. }
                        | VectorStoreError::Config(_) => LoadError::Invalid(e.to_string()),
                        other => LoadError::Failed(other.to_string()),
                    })?
                    .with_judge(judge, system_one);
                let p = Arc::new(p);
                Loaded {
                    plugin: p.clone(),
                    semantic: Some(p),
                    mocker: None,
                }
            }
            ogr_mocker::PLUGIN_NAME => {
                let m = ogr_mocker::Mocker::new(config.clone()).map_err(LoadError::Invalid)?;
                Loaded {
                    plugin: m.clone(),
                    semantic: None,
                    mocker: Some(m),
                }
            }
            ogr_jsonparser::PLUGIN_NAME => Loaded {
                plugin: Arc::new(
                    ogr_jsonparser::JsonParser::new(config).map_err(LoadError::Invalid)?,
                ),
                semantic: None,
                mocker: None,
            },
            _ => unreachable!("validated above"),
        })
    }

    /// Build (or rebuild) a plugin and splice it into the chain. On failure
    /// the running instance, if any, is kept.
    pub async fn load(&self, name: &str, config: &Value) -> Result<(), LoadError> {
        match self.build(name, config).await {
            Ok(l) => {
                self.loaded.write().unwrap().insert(name.into(), l);
                self.errors.write().unwrap().remove(name);
                self.rebuild_chain();
                Ok(())
            }
            Err(e) => {
                self.errors
                    .write()
                    .unwrap()
                    .insert(name.into(), e.to_string());
                Err(e)
            }
        }
    }

    /// Take a plugin out of the chain. Returns whether it was loaded.
    pub fn remove(&self, name: &str) -> bool {
        let was = self.loaded.write().unwrap().remove(name).is_some();
        self.errors.write().unwrap().remove(name);
        if was {
            self.rebuild_chain();
        }
        was
    }

    /// Re-splice managed plugins into the engine chain, keeping every other
    /// plugin where the bootstrap put it.
    fn rebuild_chain(&self) {
        let current = self.engine.plugins();
        let others: Vec<Arc<dyn Plugin>> = current
            .into_iter()
            .filter(|p| !MANAGED_ORDER.contains(&p.name()))
            .collect();
        let at = others
            .iter()
            .position(|p| p.name() == "mcp")
            .unwrap_or(others.len());
        let loaded = self.loaded.read().unwrap();
        let managed: Vec<Arc<dyn Plugin>> = MANAGED_ORDER
            .iter()
            .filter_map(|n| loaded.get(*n).map(|l| l.plugin.clone()))
            .collect();
        let mut chain = others;
        chain.splice(at..at, managed);
        self.engine.set_plugins(chain);
    }

    // ---------------------------------------------------------- API views

    fn status(&self, name: &str, enabled: bool) -> Value {
        let types = if name == "mcp" {
            json!(["mcp"])
        } else {
            json!(["llm"])
        };
        let loaded = self.engine.plugins().iter().any(|p| p.name() == name);
        let (status, logs) = if let Some(e) = self.errors.read().unwrap().get(name) {
            ("error", vec![e.clone()])
        } else if loaded {
            ("active", vec![])
        } else if !enabled {
            ("disabled", vec![])
        } else {
            ("uninitialized", vec![])
        };
        json!({ "name": name, "status": status, "logs": logs, "types": types })
    }

    /// API shape (Bifrost `PluginResponse`).
    pub fn view(&self, r: &Value) -> Value {
        let name = r["name"].as_str().unwrap_or_default();
        let enabled = r["enabled"].as_bool().unwrap_or(false);
        let mut out = json!({
            "name": name,
            "actualName": name,
            "enabled": enabled,
            "config": r.get("config").cloned().unwrap_or_else(|| json!({})),
            "isCustom": r["isCustom"].as_bool().unwrap_or(false),
            "path": r.get("path").cloned().unwrap_or(Value::Null),
            "status": self.status(name, enabled),
        });
        for k in ["placement", "order"] {
            if let Some(v) = r.get(k).filter(|v| !v.is_null()) {
                out[k] = v.clone();
            }
        }
        out
    }

    /// Core + compat rows, which are not stored.
    pub fn core_views(&self) -> Vec<Value> {
        let mut out: Vec<Value> = CORE
            .iter()
            .filter(|n| self.engine.plugins().iter().any(|p| p.name() == **n))
            .map(|n| self.view(&row(n, true, json!({}), None, None, None)))
            .collect();
        let compat = self
            .store
            .client_config()
            .get("compat")
            .cloned()
            .unwrap_or(json!({}));
        out.push(self.view(&row(
            ogr_compat::PLUGIN_NAME,
            true,
            compat,
            None,
            None,
            None,
        )));
        out
    }

    pub fn loaded_names(&self) -> Vec<String> {
        self.engine
            .plugins()
            .iter()
            .map(|p| p.name().to_string())
            .collect()
    }
}

/// A stored plugin row.
pub fn row(
    name: &str,
    enabled: bool,
    config: Value,
    path: Option<String>,
    placement: Option<Value>,
    order: Option<Value>,
) -> Value {
    let mut r = Map::new();
    r.insert("name".into(), json!(name));
    r.insert("enabled".into(), json!(enabled));
    r.insert("config".into(), config);
    r.insert("path".into(), json!(path));
    r.insert("isCustom".into(), json!(!BUILTINS.contains(&name)));
    if let Some(p) = placement.filter(|p| !p.is_null() && p != "") {
        r.insert("placement".into(), p);
    }
    if let Some(o) = order.filter(|o| !o.is_null()) {
        r.insert("order".into(), o);
    }
    Value::Object(r)
}

/// `x-ogr-cache-*` response headers for a request the semantic cache looked up.
pub fn apply_cache_headers(resp: &mut axum::response::Response, ctx: &ogr_core::Context) {
    for (k, v) in ogr_semanticcache::response_headers(ctx) {
        if let Ok(v) = axum::http::HeaderValue::from_str(&v) {
            resp.headers_mut().insert(k, v);
        }
    }
}
