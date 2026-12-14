//! Model catalog: the pricing/capability datasheet, user edits to it
//! (datasheet overrides), scoped pricing overrides and cost calculation
//! (Bifrost `framework/modelcatalog`).
//!
//! The datasheet uses Bifrost's format: a JSON object keyed by model (or
//! `<prefix>/<model>`), each row carrying `provider`, `mode` and the cost and
//! capability fields (`input_cost_per_token`, `max_input_tokens`, …). An
//! embedded snapshot ships in the binary (`data/datasheet.json`); when
//! `framework_config.pricing_url` is set the gateway syncs that URL instead
//! (cached under the app dir so a restart works offline).
//!
//! Datasheet overrides (the Console's datasheet editor) are RFC 7386 merge
//! patches stored in the config store and re-applied over every sync, so an
//! upstream refresh never undoes an edit. Pricing overrides (custom pricing,
//! owned by governance) are applied per request on top, by scope.

pub mod cost;
pub mod params;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use ogr_framework::configstore::ConfigStore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use cost::{CostQuery, PricingOverride, Scopes};

/// Embedded datasheet snapshot (Bifrost datasheet format).
pub const EMBEDDED_DATASHEET: &str = include_str!("../data/datasheet.json");

/// Config-store document kinds.
pub const KIND_DATASHEET_OVERRIDE: &str = "datasheet_override";
pub const KIND_MODEL_ATTRIBUTES: &str = "model_attributes";

/// Modes a pricing row (and a custom datasheet entry) may have.
pub const PRICING_MODES: &[&str] = &[
    "chat",
    "responses",
    "completion",
    "embedding",
    "rerank",
    "audio_speech",
    "audio_transcription",
    "image_generation",
];

/// Smallest allowed background sync interval (seconds), like Bifrost.
pub const MIN_SYNC_INTERVAL_SECS: u64 = 3600;
const SYNC_TICK: Duration = Duration::from_secs(300);
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const CACHE_FILE: &str = "datasheet.json";
const PARAMS_CACHE_FILE: &str = "model-parameters.json";

/// Keys a pricing patch may not set (row identity and editorial columns).
const PATCH_EXCLUDED: &[&str] = &["id", "model", "provider", "mode", "additional_attributes"];

#[derive(Debug)]
pub enum CatalogError {
    Invalid(String),
    NotFound(String),
    Conflict(String),
    Store(String),
}

impl std::error::Error for CatalogError {}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::NotFound(m) | Self::Conflict(m) | Self::Store(m) => {
                f.write_str(m)
            }
        }
    }
}

impl From<ogr_framework::configstore::StoreError> for CatalogError {
    fn from(e: ogr_framework::configstore::StoreError) -> Self {
        Self::Store(e.to_string())
    }
}

/// One datasheet pricing row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub provider: String,
    pub model: String,
    pub mode: String,
    /// Every field of the row except the identity triple.
    pub data: Map<String, Value>,
}

impl Row {
    pub fn f(&self, k: &str) -> Option<f64> {
        self.data.get(k).and_then(Value::as_f64)
    }

    pub fn u(&self, k: &str) -> Option<u64> {
        self.data.get(k).and_then(Value::as_f64).map(|v| v as u64)
    }

    pub fn base_model(&self) -> &str {
        self.data
            .get("base_model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.model)
    }

    pub fn is_deprecated(&self) -> bool {
        self.data
            .get("is_deprecated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// The row as the datasheet editor shows it (`DatasheetPricingRow`).
    pub fn to_json(&self) -> Value {
        let mut m = self.data.clone();
        m.insert("model".into(), json!(self.model));
        m.insert("provider".into(), json!(self.provider));
        m.insert("mode".into(), json!(self.mode));
        Value::Object(m)
    }

    fn key(&self) -> (String, String, String) {
        key3(&self.provider, &self.model, &self.mode)
    }
}

fn key3(p: &str, m: &str, mode: &str) -> (String, String, String) {
    (p.to_lowercase(), m.to_lowercase(), mode.to_lowercase())
}

/// Saved datasheet edit (Bifrost `TableDatasheetOverride`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DatasheetOverride {
    pub id: String,
    pub provider: String,
    pub model: String,
    /// Empty applies the pricing patch to every mode of the model.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub is_custom: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_patch: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_patch: Option<Map<String, Value>>,
    /// Upstream value of each patched key when the override was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Baseline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Baseline {
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub pricing: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
}

impl DatasheetOverride {
    fn targets(&self, row: &Row) -> bool {
        self.provider.eq_ignore_ascii_case(&row.provider)
            && self.model.eq_ignore_ascii_case(&row.model)
            && (self.mode.is_empty() || self.mode.eq_ignore_ascii_case(&row.mode))
    }

    fn targets_model(&self, provider: &str, model: &str) -> bool {
        self.provider.eq_ignore_ascii_case(provider) && self.model.eq_ignore_ascii_case(model)
    }
}

/// Body of `PUT /api/models/datasheet/overrides`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveOverrideRequest {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub is_custom: bool,
    #[serde(default)]
    pub pricing_patch: Option<Value>,
    #[serde(default)]
    pub params_patch: Option<Value>,
}

/// Filter for [`ModelCatalog::list_entries`].
#[derive(Debug, Clone, Default)]
pub struct EntryQuery {
    pub search: String,
    pub provider: String,
    pub overridden_only: bool,
    pub limit: usize,
    pub offset: usize,
}

/// Sync status reported by the management API.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncStatus {
    pub source: String,
    pub rows: usize,
    pub last_sync: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Default)]
struct State {
    upstream: Vec<Row>,
    /// Model-parameter blobs keyed by lower-cased `provider/model` and `model`.
    upstream_params: HashMap<String, Map<String, Value>>,
    overrides: Vec<DatasheetOverride>,
    /// `(provider, model)` lower-cased → editorial attributes.
    attributes: HashMap<(String, String), Map<String, Value>>,
    effective: Vec<Row>,
    index: HashMap<(String, String, String), usize>,
    by_model: HashMap<String, Vec<usize>>,
    by_base: HashMap<(String, String), Vec<usize>>,
    providers: Vec<String>,
}

impl State {
    fn rebuild(&mut self) {
        let mut rows: BTreeMap<(String, String, String), Row> = BTreeMap::new();
        for r in &self.upstream {
            rows.insert(r.key(), r.clone());
        }
        for o in &self.overrides {
            let Some(patch) = o.pricing_patch.as_ref() else {
                if o.is_custom {
                    let row = Row {
                        provider: o.provider.clone(),
                        model: o.model.clone(),
                        mode: o.mode.clone(),
                        data: Map::new(),
                    };
                    rows.entry(row.key()).or_insert(row);
                }
                continue;
            };
            if o.is_custom {
                let k = key3(&o.provider, &o.model, &o.mode);
                let row = rows.entry(k).or_insert_with(|| Row {
                    provider: o.provider.clone(),
                    model: o.model.clone(),
                    mode: o.mode.clone(),
                    data: Map::new(),
                });
                merge_patch(&mut row.data, patch);
            } else {
                for row in rows.values_mut().filter(|r| o.targets(r)) {
                    merge_patch(&mut row.data, patch);
                }
            }
        }
        self.effective = rows.into_values().collect();
        self.index.clear();
        self.by_model.clear();
        self.by_base.clear();
        let mut providers = std::collections::BTreeSet::new();
        for (i, r) in self.effective.iter().enumerate() {
            self.index.insert(r.key(), i);
            self.by_model
                .entry(r.model.to_lowercase())
                .or_default()
                .push(i);
            self.by_base
                .entry((r.provider.to_lowercase(), r.base_model().to_lowercase()))
                .or_default()
                .push(i);
            providers.insert(r.provider.to_lowercase());
        }
        self.providers = providers.into_iter().collect();
    }

    fn upstream_row(&self, provider: &str, model: &str, mode: &str) -> Option<&Row> {
        let k = key3(provider, model, mode);
        self.upstream.iter().find(|r| r.key() == k)
    }

    fn upstream_params(&self, provider: &str, model: &str) -> Option<&Map<String, Value>> {
        self.upstream_params
            .get(&format!(
                "{}/{}",
                provider.to_lowercase(),
                model.to_lowercase()
            ))
            .or_else(|| self.upstream_params.get(&model.to_lowercase()))
            .filter(|b| {
                b.get("provider")
                    .and_then(Value::as_str)
                    .is_none_or(|p| normalize_provider(p).eq_ignore_ascii_case(provider))
            })
    }
}

/// The model catalog. Cheap to read from the request path (lock-free snapshot).
pub struct ModelCatalog {
    store: Option<Arc<ConfigStore>>,
    cache_dir: Option<PathBuf>,
    state: ArcSwap<State>,
    pricing_overrides: ArcSwap<Vec<PricingOverride>>,
    status: Mutex<SyncStatus>,
    /// Serializes writers (sync, override edits) so a rebuild never loses one.
    write: tokio::sync::Mutex<()>,
    /// Whether this node runs the background sync (clustering: the leader only).
    sync_gate: std::sync::OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl ModelCatalog {
    /// A catalog serving the embedded datasheet, with optional persistence.
    pub fn new(store: Option<Arc<ConfigStore>>, cache_dir: Option<PathBuf>) -> Arc<Self> {
        let (upstream, params) = parse_datasheet(EMBEDDED_DATASHEET).unwrap_or_default();
        let mut st = State {
            upstream,
            upstream_params: params,
            ..Default::default()
        };
        st.rebuild();
        let rows = st.effective.len();
        Arc::new(Self {
            store,
            cache_dir,
            state: ArcSwap::from_pointee(st),
            pricing_overrides: ArcSwap::from_pointee(Vec::new()),
            status: Mutex::new(SyncStatus {
                source: "embedded".into(),
                rows,
                ..Default::default()
            }),
            write: tokio::sync::Mutex::new(()),
            sync_gate: std::sync::OnceLock::new(),
        })
    }

    /// Embedded datasheet only, no persistence (tests, governance default).
    pub fn embedded() -> Arc<Self> {
        Self::new(None, None)
    }

    /// Load the cached synced datasheet (if any), datasheet overrides and
    /// catalog attributes from the store.
    pub async fn load(&self) -> anyhow::Result<()> {
        let _w = self.write.lock().await;
        let mut upstream = None;
        if let Some(dir) = &self.cache_dir
            && let Ok(text) = tokio::fs::read_to_string(dir.join(CACHE_FILE)).await
        {
            match parse_datasheet(&text) {
                Ok((rows, mut params)) if !builtins_only(&rows) => {
                    if let Ok(ptext) = tokio::fs::read_to_string(dir.join(PARAMS_CACHE_FILE)).await
                        && let Ok((_, p)) = parse_datasheet(&ptext)
                    {
                        params.extend(p);
                    }
                    let mut s = self.status.lock().unwrap();
                    s.source = "cache".into();
                    upstream = Some((rows, params));
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "ignoring unreadable cached datasheet"),
            }
        }
        let (overrides, attributes) = self.load_store_docs().await?;
        let cur = self.state.load();
        let (up, params) =
            upstream.unwrap_or_else(|| (cur.upstream.clone(), cur.upstream_params.clone()));
        let mut st = State {
            upstream: up,
            upstream_params: params,
            overrides,
            attributes,
            ..Default::default()
        };
        st.rebuild();
        self.status.lock().unwrap().rows = st.effective.len();
        self.state.store(Arc::new(st));
        Ok(())
    }

    async fn load_store_docs(
        &self,
    ) -> anyhow::Result<(
        Vec<DatasheetOverride>,
        HashMap<(String, String), Map<String, Value>>,
    )> {
        let Some(store) = &self.store else {
            let cur = self.state.load();
            return Ok((cur.overrides.clone(), cur.attributes.clone()));
        };
        let mut overrides: Vec<DatasheetOverride> = store.doc_list(KIND_DATASHEET_OVERRIDE).await?;
        overrides.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        let docs: Vec<Value> = store.doc_list(KIND_MODEL_ATTRIBUTES).await?;
        let mut attributes = HashMap::new();
        for d in docs {
            let s = |k: &str| {
                d.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase()
            };
            if let Some(Value::Object(a)) = d.get("additional_attributes") {
                attributes.insert((s("provider"), s("model")), a.clone());
            }
        }
        Ok((overrides, attributes))
    }

    /// Replace the scoped pricing overrides (governance owns them; called on
    /// every governance reload). Accepts the stored documents as-is.
    pub fn set_pricing_overrides(&self, docs: &[Value]) {
        let parsed = docs.iter().filter_map(PricingOverride::from_doc).collect();
        self.pricing_overrides.store(Arc::new(parsed));
    }

    pub fn pricing_overrides(&self) -> Arc<Vec<PricingOverride>> {
        self.pricing_overrides.load_full()
    }

    pub fn status(&self) -> SyncStatus {
        self.status.lock().unwrap().clone()
    }

    // ------------------------------------------------------------ lookups

    /// Effective row for `provider/model` in one of `modes` (first mode wins).
    /// Tolerates dated snapshots (`gpt-4o-2024-08-06` → `gpt-4o`), base-model
    /// names, `models/` prefixes and aggregator ids (`openai/gpt-4o` on
    /// OpenRouter falls back to the `openai` row). A provider the catalog does
    /// not know at all (custom providers, `base_provider`) borrows the row of
    /// any provider listing the model.
    pub fn lookup(
        &self,
        provider: &str,
        model: &str,
        modes: &[&str],
        base_provider: Option<&str>,
    ) -> Option<Row> {
        let st = self.state.load();
        lookup_in(&st, provider, model, modes, base_provider, 0)
    }

    /// The row capability metadata is read from: chat, then responses, then
    /// completion, then any mode.
    pub fn capability_row(&self, provider: &str, model: &str) -> Option<Row> {
        self.lookup(provider, model, &["chat", "responses", "completion"], None)
            .or_else(|| {
                let st = self.state.load();
                let p = provider.to_lowercase();
                st.by_model
                    .get(&model.to_lowercase())?
                    .iter()
                    .map(|&i| &st.effective[i])
                    .find(|r| r.provider.to_lowercase() == p)
                    .cloned()
            })
    }

    /// Providers whose datasheet rows list `model` (lower-cased, sorted).
    pub fn providers_for_model(&self, model: &str) -> Vec<String> {
        let st = self.state.load();
        let mut out: Vec<String> = st
            .by_model
            .get(&model.to_lowercase())
            .into_iter()
            .flatten()
            .map(|&i| st.effective[i].provider.to_lowercase())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Distinct model names the datasheet lists for `provider`.
    pub fn models_for_provider(&self, provider: &str, include_deprecated: bool) -> Vec<String> {
        let st = self.state.load();
        let p = provider.to_lowercase();
        let mut out: Vec<String> = st
            .effective
            .iter()
            .filter(|r| {
                r.provider.to_lowercase() == p && (include_deprecated || !r.is_deprecated())
            })
            .map(|r| r.model.clone())
            .collect();
        out.dedup();
        out
    }

    /// Whether the datasheet marks `provider/model` deprecated.
    pub fn is_deprecated(&self, provider: &str, model: &str) -> bool {
        self.capability_row(provider, model)
            .is_some_and(|r| r.is_deprecated())
    }

    /// Distinct base model names (`/api/models/base`).
    pub fn base_models(&self) -> Vec<String> {
        let st = self.state.load();
        let mut out: Vec<String> = st
            .effective
            .iter()
            .map(|r| r.base_model().to_string())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Editorial attributes saved through `PUT /api/models/catalog`.
    pub fn attributes(&self, provider: &str, model: &str) -> Option<Map<String, Value>> {
        let st = self.state.load();
        st.attributes
            .get(&(provider.to_lowercase(), model.to_lowercase()))
            .cloned()
    }

    /// Model-parameters blob for `/api/models/parameters?model=` (`provider/model`
    /// or a bare model). `None` when the catalog knows nothing about it.
    pub fn model_parameters(&self, model: &str) -> Option<Value> {
        let st = self.state.load();
        let (provider, bare) = match model.split_once('/') {
            Some((p, m)) if st.providers.contains(&p.to_lowercase()) => (Some(p), m),
            _ => (None, model),
        };
        let row = match provider {
            Some(p) => lookup_in(
                &st,
                p,
                bare,
                &["chat", "responses", "completion", "embedding"],
                None,
                0,
            ),
            None => {
                let idx = st.by_model.get(&bare.to_lowercase()).and_then(|v| {
                    v.iter()
                        .copied()
                        .min_by_key(|&i| mode_rank(&st.effective[i].mode))
                });
                idx.map(|i| st.effective[i].clone()).or_else(|| {
                    // base model / dated id across all providers
                    st.providers.iter().find_map(|p| {
                        lookup_in(&st, p, bare, &["chat", "responses", "completion"], None, 1)
                    })
                })
            }
        };
        let provider_name = provider
            .map(str::to_string)
            .or_else(|| row.as_ref().map(|r| r.provider.clone()))?;
        let model_name = row.as_ref().map(|r| r.model.clone()).unwrap_or(bare.into());
        let blob = params_blob(&st, &provider_name, &model_name, row.as_ref(), true)?;
        Some(Value::Object(blob))
    }

    // --------------------------------------------------- datasheet editor

    pub fn list_entries(&self, q: &EntryQuery) -> (Vec<Value>, usize) {
        let st = self.state.load();
        let search = q.search.to_lowercase();
        let entries: Vec<&Row> = st
            .effective
            .iter()
            .filter(|r| search.is_empty() || r.model.to_lowercase().contains(&search))
            .filter(|r| q.provider.is_empty() || r.provider.eq_ignore_ascii_case(&q.provider))
            .filter(|r| !q.overridden_only || st.overrides.iter().any(|o| o.targets(r)))
            .collect();
        let total = entries.len();
        let limit = if q.limit == 0 { 50 } else { q.limit };
        let out = entries
            .into_iter()
            .skip(q.offset)
            .take(limit)
            .map(|r| entry_json(&st, r))
            .collect();
        (out, total)
    }

    pub fn entry_detail(&self, provider: &str, model: &str, mode: &str) -> Option<Value> {
        let st = self.state.load();
        let row = if mode.is_empty() {
            st.effective
                .iter()
                .filter(|r| {
                    r.provider.eq_ignore_ascii_case(provider) && r.model.eq_ignore_ascii_case(model)
                })
                .min_by_key(|r| mode_rank(&r.mode))
        } else {
            st.index
                .get(&key3(provider, model, mode))
                .map(|&i| &st.effective[i])
        }?;
        let mut v = entry_json(&st, row);
        let up_params = st
            .upstream_params(&row.provider, &row.model)
            .cloned()
            .map(Value::Object)
            .unwrap_or(Value::Null);
        let eff_params = params_blob(&st, &row.provider, &row.model, Some(row), false)
            .map(Value::Object)
            .unwrap_or(Value::Null);
        v["upstream_params"] = up_params;
        v["effective_params"] = eff_params;
        Some(v)
    }

    pub fn find_override(
        &self,
        provider: &str,
        model: &str,
        mode: &str,
    ) -> Option<DatasheetOverride> {
        let st = self.state.load();
        st.overrides
            .iter()
            .find(|o| o.targets_model(provider, model) && o.mode.eq_ignore_ascii_case(mode))
            .cloned()
    }

    /// Save (or, with both patches empty on a non-custom target, remove) the
    /// datasheet override for `(provider, model, mode)`. Returns the saved
    /// override, or `None` when it was removed.
    pub async fn save_override(
        &self,
        req: SaveOverrideRequest,
    ) -> Result<Option<DatasheetOverride>, CatalogError> {
        let provider = req.provider.trim().to_lowercase();
        let model = req.model.trim().to_string();
        let mode = req.mode.trim().to_string();
        let pricing = decode_patch(req.pricing_patch, "pricing_patch")?;
        let params = decode_patch(req.params_patch, "params_patch")?;
        let existing = self.find_override(&provider, &model, &mode);
        if !req.is_custom && pricing.is_none() && params.is_none() {
            if let Some(e) = existing {
                self.delete_override(&e.id).await?;
            }
            return Ok(None);
        }
        validate_override(
            &provider,
            &model,
            &mode,
            req.is_custom,
            pricing.as_ref(),
            params.as_ref(),
        )?;
        let _w = self.write.lock().await;
        let st = self.state.load_full();
        // Baseline: the upstream value of every patched key at save time.
        let mut baseline = Baseline::default();
        let up_row = if mode.is_empty() {
            st.upstream
                .iter()
                .filter(|r| {
                    r.provider.eq_ignore_ascii_case(&provider)
                        && r.model.eq_ignore_ascii_case(&model)
                })
                .min_by_key(|r| mode_rank(&r.mode))
        } else {
            st.upstream_row(&provider, &model, &mode)
        };
        if !req.is_custom && up_row.is_none() && pricing.is_some() {
            return Err(CatalogError::NotFound(format!(
                "no datasheet entry for {provider}/{model}{}; set is_custom to add one",
                if mode.is_empty() {
                    String::new()
                } else {
                    format!(" ({mode})")
                }
            )));
        }
        if let (Some(p), Some(row)) = (&pricing, up_row) {
            for k in p.keys() {
                baseline
                    .pricing
                    .insert(k.clone(), row.data.get(k).cloned().unwrap_or(Value::Null));
            }
        }
        if let Some(p) = &params {
            let up = st.upstream_params(&provider, &model);
            for k in p.keys() {
                baseline.params.insert(
                    k.clone(),
                    up.and_then(|b| b.get(k)).cloned().unwrap_or(Value::Null),
                );
            }
        }
        let now = now();
        let o = DatasheetOverride {
            id: existing
                .as_ref()
                .map(|e| e.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            provider,
            model,
            mode,
            is_custom: req.is_custom,
            pricing_patch: pricing,
            params_patch: params,
            baseline: (!baseline.pricing.is_empty() || !baseline.params.is_empty())
                .then_some(baseline),
            config_hash: existing.as_ref().and_then(|e| e.config_hash.clone()),
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        if let Some(store) = &self.store {
            store
                .doc_put(
                    KIND_DATASHEET_OVERRIDE,
                    &o.id,
                    &format!("{}/{}", o.provider, o.model),
                    &o,
                )
                .await?;
        }
        let mut next = State {
            upstream: st.upstream.clone(),
            upstream_params: st.upstream_params.clone(),
            overrides: st
                .overrides
                .iter()
                .filter(|x| x.id != o.id)
                .cloned()
                .collect(),
            attributes: st.attributes.clone(),
            ..Default::default()
        };
        next.overrides.push(o.clone());
        next.rebuild();
        self.state.store(Arc::new(next));
        Ok(Some(o))
    }

    pub async fn delete_override(&self, id: &str) -> Result<(), CatalogError> {
        let _w = self.write.lock().await;
        let st = self.state.load_full();
        if !st.overrides.iter().any(|o| o.id == id) {
            return Err(CatalogError::NotFound(
                "Datasheet override not found".into(),
            ));
        }
        if let Some(store) = &self.store {
            store.doc_delete(KIND_DATASHEET_OVERRIDE, id).await?;
        }
        let mut next = State {
            upstream: st.upstream.clone(),
            upstream_params: st.upstream_params.clone(),
            overrides: st
                .overrides
                .iter()
                .filter(|o| o.id != id)
                .cloned()
                .collect(),
            attributes: st.attributes.clone(),
            ..Default::default()
        };
        next.rebuild();
        self.state.store(Arc::new(next));
        Ok(())
    }

    /// `PUT /api/models/catalog`: set (or clear, with an empty map) the
    /// editorial attributes of existing `(model, provider)` rows. The whole
    /// batch is rejected when any row is missing.
    pub async fn upsert_attributes(
        &self,
        entries: &[(String, String, Map<String, Value>)],
    ) -> Result<(), CatalogError> {
        let _w = self.write.lock().await;
        let st = self.state.load_full();
        for (model, provider, _) in entries {
            let known = st.by_model.get(&model.to_lowercase()).is_some_and(|v| {
                v.iter()
                    .any(|&i| st.effective[i].provider.eq_ignore_ascii_case(provider))
            });
            if !known {
                return Err(CatalogError::Invalid(format!(
                    "no pricing row for model {model} on provider {provider}"
                )));
            }
        }
        let mut attributes = st.attributes.clone();
        for (model, provider, attrs) in entries {
            let id = format!("{}|{}", provider.to_lowercase(), model.to_lowercase());
            let k = (provider.to_lowercase(), model.to_lowercase());
            if attrs.is_empty() {
                attributes.remove(&k);
                if let Some(store) = &self.store {
                    store.doc_delete(KIND_MODEL_ATTRIBUTES, &id).await?;
                }
            } else {
                attributes.insert(k, attrs.clone());
                if let Some(store) = &self.store {
                    let doc = json!({"model": model, "provider": provider, "additional_attributes": attrs});
                    store
                        .doc_put(KIND_MODEL_ATTRIBUTES, &id, model, &doc)
                        .await?;
                }
            }
        }
        let mut next = State {
            upstream: st.upstream.clone(),
            upstream_params: st.upstream_params.clone(),
            overrides: st.overrides.clone(),
            attributes,
            ..Default::default()
        };
        next.rebuild();
        self.state.store(Arc::new(next));
        Ok(())
    }

    // ---------------------------------------------------------------- sync

    /// Replace the upstream datasheet with `text` (Bifrost datasheet JSON).
    pub fn replace_upstream(&self, text: &str, params_text: Option<&str>) -> anyhow::Result<usize> {
        let (rows, mut params) = parse_datasheet(text)?;
        if builtins_only(&rows) {
            anyhow::bail!("datasheet has no rows");
        }
        if let Some(p) = params_text {
            params.extend(parse_datasheet(p)?.1);
        }
        let st = self.state.load_full();
        let mut next = State {
            upstream: rows,
            upstream_params: params,
            overrides: st.overrides.clone(),
            attributes: st.attributes.clone(),
            ..Default::default()
        };
        next.rebuild();
        let n = next.effective.len();
        self.state.store(Arc::new(next));
        Ok(n)
    }

    /// Fetch `pricing_url` (and `model_parameters_url`) and install them.
    /// With no URL configured, re-installs the embedded snapshot.
    pub async fn sync(&self) -> anyhow::Result<String> {
        let cfg = match &self.store {
            Some(s) => s.get_framework_config().await.unwrap_or(Value::Null),
            None => Value::Null,
        };
        let (url, params_url, _) = sync_settings(&cfg);
        let _w = self.write.lock().await;
        let result = match &url {
            None => {
                let n = self.replace_upstream(EMBEDDED_DATASHEET, None)?;
                if let Some(dir) = &self.cache_dir {
                    let _ = tokio::fs::remove_file(dir.join(CACHE_FILE)).await;
                    let _ = tokio::fs::remove_file(dir.join(PARAMS_CACHE_FILE)).await;
                }
                Ok(("embedded".to_string(), n))
            }
            Some(u) => async {
                let text = fetch(u).await?;
                let ptext = match &params_url {
                    Some(pu) => match fetch(pu).await {
                        Ok(t) => Some(t),
                        Err(e) => {
                            tracing::warn!(error = %e, url = %pu, "model parameters sync failed");
                            None
                        }
                    },
                    None => None,
                };
                let n = self.replace_upstream(&text, ptext.as_deref())?;
                if let Some(dir) = &self.cache_dir {
                    tokio::fs::write(dir.join(CACHE_FILE), &text).await?;
                    if let Some(p) = &ptext {
                        tokio::fs::write(dir.join(PARAMS_CACHE_FILE), p).await?;
                    }
                }
                anyhow::Ok((u.clone(), n))
            }
            .await,
        };
        let mut s = self.status.lock().unwrap();
        match result {
            Ok((source, n)) => {
                s.source = source.clone();
                s.rows = n;
                s.last_sync = Some(now());
                s.last_error = None;
                Ok(format!("synced {n} datasheet rows from {source}"))
            }
            Err(e) => {
                s.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    /// Run the background sync only while `run` says so (a cluster runs it
    /// on its leader and hands the result to the other nodes).
    pub fn gate_sync(&self, run: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.sync_gate.set(Box::new(run));
    }

    /// The synced datasheet and model parameters as last fetched (`None`:
    /// serving the embedded datasheet).
    pub async fn synced_datasheet(&self) -> Option<(String, Option<String>)> {
        let dir = self.cache_dir.as_ref()?;
        let text = tokio::fs::read_to_string(dir.join(CACHE_FILE)).await.ok()?;
        let params = tokio::fs::read_to_string(dir.join(PARAMS_CACHE_FILE))
            .await
            .ok();
        Some((text, params))
    }

    /// Install a datasheet another node fetched, as if this node had synced it.
    pub async fn install_synced(
        &self,
        text: &str,
        params: Option<&str>,
        source: &str,
    ) -> anyhow::Result<usize> {
        let _w = self.write.lock().await;
        let n = self.replace_upstream(text, params)?;
        if let Some(dir) = &self.cache_dir {
            tokio::fs::write(dir.join(CACHE_FILE), text).await?;
            match params {
                Some(p) => tokio::fs::write(dir.join(PARAMS_CACHE_FILE), p).await?,
                None => {
                    let _ = tokio::fs::remove_file(dir.join(PARAMS_CACHE_FILE)).await;
                }
            }
        }
        let mut s = self.status.lock().unwrap();
        s.source = source.to_string();
        s.rows = n;
        s.last_sync = Some(now());
        s.last_error = None;
        Ok(n)
    }

    /// Background sync: every few minutes check whether `pricing_url` is set
    /// and the sync interval (min one hour) has elapsed.
    pub fn spawn_sync_loop(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut last: Option<std::time::Instant> = None;
            let mut last_url: Option<String> = None;
            let mut tick = tokio::time::interval(SYNC_TICK);
            loop {
                tick.tick().await;
                let Some(c) = weak.upgrade() else { break };
                if c.sync_gate.get().is_some_and(|run| !run()) {
                    // Another node syncs; forget our schedule so we sync
                    // promptly if this node takes over.
                    last = None;
                    continue;
                }
                let cfg = match &c.store {
                    Some(s) => s.get_framework_config().await.unwrap_or(Value::Null),
                    None => break,
                };
                let (url, _, interval) = sync_settings(&cfg);
                let Some(url) = url else {
                    last_url = None;
                    continue;
                };
                let due = last_url.as_deref() != Some(url.as_str())
                    || last.is_none_or(|t| t.elapsed() >= Duration::from_secs(interval));
                if !due {
                    continue;
                }
                match c.sync().await {
                    Ok(msg) => tracing::info!("{msg}"),
                    Err(e) => tracing::warn!(error = %e, url = %url, "datasheet sync failed"),
                }
                last = Some(std::time::Instant::now());
                last_url = Some(url);
            }
        });
    }
}

/// `(pricing_url, model_parameters_url, interval_secs)` from the framework
/// config (flat API shape, or config.json's `framework.pricing` block).
fn sync_settings(cfg: &Value) -> (Option<String>, Option<String>, u64) {
    let get = |k: &str| {
        cfg.get(k)
            .or_else(|| cfg.get("pricing").and_then(|p| p.get(k)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let s = |v: Value| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let interval = get("pricing_sync_interval")
        .as_u64()
        .unwrap_or(86400)
        .max(MIN_SYNC_INTERVAL_SECS);
    (
        s(get("pricing_url")),
        s(get("model_parameters_url")),
        interval,
    )
}

async fn fetch(url: &str) -> anyhow::Result<String> {
    let client = reqwest::Client::builder().timeout(FETCH_TIMEOUT).build()?;
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("GET {url}: HTTP {}", resp.status());
    }
    Ok(resp.text().await?)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn mode_rank(mode: &str) -> usize {
    match mode {
        "chat" => 0,
        "responses" => 1,
        "completion" => 2,
        "embedding" => 3,
        _ => 4,
    }
}

/// Bifrost's datasheet provider names → gateway provider names.
pub fn normalize_provider(p: &str) -> String {
    let p = p.trim().to_lowercase();
    if p.contains("together") {
        "together".into()
    } else if p.contains("vertex_ai") || p == "google-vertex" {
        "vertex".into()
    } else if p.contains("bedrock") {
        "bedrock".into()
    } else if p.contains("fireworks") {
        "fireworks".into()
    } else if p.contains("cohere") {
        "cohere".into()
    } else if p == "google" || p == "gemini" {
        "gemini".into()
    } else {
        p
    }
}

type Parsed = (Vec<Row>, HashMap<String, Map<String, Value>>);

/// Parse a Bifrost-format datasheet. Rows carrying `model_parameters` also
/// populate the parameter index.
pub fn parse_datasheet(text: &str) -> anyhow::Result<Parsed> {
    let v: Value = serde_json::from_str(text)?;
    let Value::Object(map) = v else {
        anyhow::bail!("datasheet must be a JSON object keyed by model");
    };
    let mut rows: BTreeMap<(String, String, String), Row> = BTreeMap::new();
    let mut params = HashMap::new();
    for (key, row) in map {
        let Value::Object(mut data) = row else {
            continue;
        };
        let provider = data
            .remove("provider")
            .and_then(|v| v.as_str().map(normalize_provider))
            .unwrap_or_default();
        if provider.is_empty() {
            continue;
        }
        let mode = data
            .remove("mode")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_else(|| "chat".into());
        let model = match key.split_once('/') {
            Some((_, m)) if !m.is_empty() => m.to_string(),
            _ => key.clone(),
        };
        data.remove("model");
        if data.contains_key("model_parameters") {
            let mut blob = data.clone();
            blob.insert("provider".into(), json!(provider));
            blob.insert("mode".into(), json!(mode));
            params.insert(
                format!("{}/{}", provider, model.to_lowercase()),
                blob.clone(),
            );
            params.entry(model.to_lowercase()).or_insert(blob);
            data.remove("model_parameters");
        }
        let has_pricing = data.keys().any(|k| k.contains("cost"));
        if !has_pricing && data.is_empty() {
            continue;
        }
        let r = Row {
            provider,
            model,
            mode,
            data,
        };
        // The first spelling of a (provider, model, mode) wins deterministically.
        rows.entry(r.key()).or_insert(r);
    }
    for r in builtin_rows() {
        rows.insert(r.key(), r);
    }
    Ok((rows.into_values().collect(), params))
}

/// Ngila-Judge's list price: $0.042 per million input tokens, output free.
pub const NGILA_JUDGE_INPUT_COST_PER_TOKEN: f64 = 0.042 / 1_000_000.0;

/// Whether a parsed datasheet holds nothing but the built-in rows.
fn builtins_only(rows: &[Row]) -> bool {
    let builtin: Vec<_> = builtin_rows().iter().map(Row::key).collect();
    rows.iter().all(|r| builtin.contains(&r.key()))
}

/// xiangxin's list price: $0.006 per million input tokens, output free.
pub const XIANGXIN_INPUT_COST_PER_TOKEN: f64 = 0.006 / 1_000_000.0;

/// Rows every datasheet carries, whatever was synced: the System One models
/// on the Ngila contract (Ngila-Judge, xiangxin) are not in upstream
/// datasheets, so their prices are fixed here. Decisions are priced on the
/// chat row. A datasheet override can still edit them.
fn builtin_rows() -> Vec<Row> {
    let row = |provider: &str, model: &str, input: f64| {
        let Value::Object(data) = json!({
            "input_cost_per_token": input,
            "output_cost_per_token": 0.0,
            "input_cost_per_token_decisions": input,
            "output_cost_per_token_decisions": 0.0,
            "supports_vision": true,
            "supports_audio_input": true,
            "supports_video_input": true,
        }) else {
            unreachable!()
        };
        Row {
            provider: provider.into(),
            model: model.into(),
            mode: "chat".into(),
            data,
        }
    };
    vec![
        row("ngila", "ngila-judge", NGILA_JUDGE_INPUT_COST_PER_TOKEN),
        row("xiangxin", "xiangxin", XIANGXIN_INPUT_COST_PER_TOKEN),
    ]
}

fn strip_date_suffix(model: &str) -> Option<&str> {
    // -YYYY-MM-DD
    if model.len() > 11 {
        let (head, tail) = model.split_at(model.len() - 11);
        let b = tail.as_bytes();
        if b[0] == b'-'
            && b[5] == b'-'
            && b[8] == b'-'
            && tail[1..5].bytes().all(|c| c.is_ascii_digit())
            && tail[6..8].bytes().all(|c| c.is_ascii_digit())
            && tail[9..].bytes().all(|c| c.is_ascii_digit())
        {
            return Some(head);
        }
    }
    // -YYYYMMDD
    if model.len() > 9 {
        let (head, tail) = model.split_at(model.len() - 9);
        if tail.starts_with('-') && tail[1..].bytes().all(|c| c.is_ascii_digit()) {
            return Some(head);
        }
    }
    None
}

fn lookup_in(
    st: &State,
    provider: &str,
    model: &str,
    modes: &[&str],
    base_provider: Option<&str>,
    depth: u8,
) -> Option<Row> {
    let model = model.trim();
    let model = model.strip_prefix("models/").unwrap_or(model);
    let mut providers = vec![provider.to_lowercase()];
    if let Some(b) = base_provider.filter(|b| !b.is_empty() && !b.eq_ignore_ascii_case(provider)) {
        providers.push(b.to_lowercase());
    }
    let mut variants = vec![model.to_string()];
    if let Some(s) = strip_date_suffix(model) {
        variants.push(s.to_string());
    }
    let hit = |p: &str, m: &str| -> Option<Row> {
        for mode in modes {
            if let Some(&i) = st.index.get(&key3(p, m, mode)) {
                return Some(st.effective[i].clone());
            }
        }
        // base-model family (e.g. `claude-sonnet-4-5` → the dated row)
        st.by_base
            .get(&(p.to_string(), m.to_lowercase()))
            .into_iter()
            .flatten()
            .map(|&i| &st.effective[i])
            .filter(|r| modes.iter().any(|md| r.mode.eq_ignore_ascii_case(md)))
            .min_by_key(|r| (mode_rank(&r.mode), r.model.clone()))
            .cloned()
    };
    for p in &providers {
        for m in &variants {
            if let Some(r) = hit(p, m) {
                return Some(r);
            }
        }
    }
    if depth == 0
        && let Some((pfx, rest)) = model.split_once('/')
        && let Some(r) = lookup_in(st, &normalize_provider(pfx), rest, modes, None, 1)
    {
        return Some(r);
    }
    // A provider the catalog has no rows for borrows any provider's row.
    let known = providers
        .iter()
        .any(|p| st.providers.binary_search(p).is_ok());
    if !known && depth == 0 {
        for m in &variants {
            let found = st
                .by_model
                .get(&m.to_lowercase())
                .into_iter()
                .flatten()
                .map(|&i| &st.effective[i])
                .filter(|r| modes.iter().any(|md| r.mode.eq_ignore_ascii_case(md)))
                .min_by_key(|r| (mode_rank(&r.mode), r.provider.clone()))
                .cloned();
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

fn entry_json(st: &State, row: &Row) -> Value {
    let overrides: Vec<&DatasheetOverride> =
        st.overrides.iter().filter(|o| o.targets(row)).collect();
    let upstream = st.upstream_row(&row.provider, &row.model, &row.mode);
    let is_custom = upstream.is_none();
    let mut drifted = Vec::new();
    for o in &overrides {
        if let Some(b) = &o.baseline {
            if let Some(up) = upstream {
                for (k, v) in &b.pricing {
                    if up.data.get(k).unwrap_or(&Value::Null) != v {
                        drifted.push(format!("pricing.{k}"));
                    }
                }
            }
            if let Some(up) = st.upstream_params(&row.provider, &row.model) {
                for (k, v) in &b.params {
                    if up.get(k).unwrap_or(&Value::Null) != v {
                        drifted.push(format!("params.{k}"));
                    }
                }
            }
        }
    }
    drifted.sort();
    drifted.dedup();
    let mut v = json!({
        "provider": row.provider,
        "model": row.model,
        "mode": row.mode,
        "is_custom": is_custom,
        "upstream": upstream.map(Row::to_json).unwrap_or(Value::Null),
        "effective": row.to_json(),
    });
    if !overrides.is_empty() {
        v["overrides"] = json!(overrides);
    }
    if !drifted.is_empty() {
        v["drifted_fields"] = json!(drifted);
    }
    v
}

/// The model-parameters blob for a model: the synced parameters row (or one
/// generated from the pricing row), with params patches applied when `patched`.
fn params_blob(
    st: &State,
    provider: &str,
    model: &str,
    row: Option<&Row>,
    with_row_fields: bool,
) -> Option<Map<String, Value>> {
    let mut blob = match st.upstream_params(provider, model) {
        Some(b) => b.clone(),
        None => {
            let row = row?;
            params::generated_blob(row)
        }
    };
    if with_row_fields && let Some(r) = row {
        for (k, v) in &r.data {
            blob.entry(k.clone()).or_insert(v.clone());
        }
        blob.insert("mode".into(), json!(r.mode));
    }
    blob.insert("provider".into(), json!(provider));
    for o in st
        .overrides
        .iter()
        .filter(|o| o.targets_model(provider, model))
    {
        if let Some(p) = &o.params_patch {
            merge_patch(&mut blob, p);
        }
    }
    Some(blob)
}

/// RFC 7386 merge patch: `null` deletes, objects merge recursively.
pub fn merge_patch(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (k, v) in patch {
        match v {
            Value::Null => {
                target.remove(k);
            }
            Value::Object(p) => {
                let entry = target.entry(k.clone()).or_insert_with(|| json!({}));
                if !entry.is_object() {
                    *entry = json!({});
                }
                if let Value::Object(t) = entry {
                    merge_patch(t, p);
                }
            }
            other => {
                target.insert(k.clone(), other.clone());
            }
        }
    }
}

fn decode_patch(v: Option<Value>, field: &str) -> Result<Option<Map<String, Value>>, CatalogError> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) if m.is_empty() => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m)),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(&s) {
            Ok(v) => decode_patch(Some(v), field),
            Err(_) => Err(CatalogError::Invalid(format!(
                "{field} must be a JSON object"
            ))),
        },
        Some(_) => Err(CatalogError::Invalid(format!(
            "{field} must be a JSON object"
        ))),
    }
}

fn validate_override(
    provider: &str,
    model: &str,
    mode: &str,
    is_custom: bool,
    pricing: Option<&Map<String, Value>>,
    params: Option<&Map<String, Value>>,
) -> Result<(), CatalogError> {
    let bad = |m: String| Err(CatalogError::Invalid(m));
    if provider.is_empty() {
        return bad("provider is required".into());
    }
    if model.is_empty() {
        return bad("model is required".into());
    }
    if [provider, model, mode].iter().any(|s| s.contains('|')) {
        return bad("provider, model and mode must not contain '|'".into());
    }
    if is_custom && mode.is_empty() {
        return bad("mode is required for a custom entry".into());
    }
    if !mode.is_empty() && !PRICING_MODES.contains(&mode) {
        return bad(format!(
            "mode {mode:?} is not a pricing mode; use one of {}",
            PRICING_MODES.join(", ")
        ));
    }
    for (k, v) in pricing.into_iter().flatten() {
        if PATCH_EXCLUDED.contains(&k.as_str()) {
            return bad(format!("pricing_patch: unknown field {k:?}"));
        }
        if k.contains("cost") && !(v.is_number() || v.is_null()) {
            return bad(format!("pricing_patch: {k} must be a number"));
        }
        if v.as_f64().is_some_and(|f| f < 0.0) {
            return bad(format!("pricing_patch: {k} must not be negative"));
        }
    }
    for (k, v) in params.into_iter().flatten() {
        if k == "provider" {
            return bad(
                "params_patch: provider is the override target and cannot be patched".into(),
            );
        }
        if v.as_f64().is_some_and(|f| f < 0.0) {
            return bad(format!("params_patch: {k} must not be negative"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
