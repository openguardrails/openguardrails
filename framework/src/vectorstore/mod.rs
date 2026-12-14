//! Vector stores (Bifrost `framework/vectorstore`): the storage backend of the
//! semantic cache. One trait, four backends:
//!
//! - `memory` (alias `chromem`): in-process, brute-force cosine search. Lost on restart.
//! - `redis`: Redis Stack / Valkey with the RediSearch module (`FT.*`), HASH per entry.
//! - `qdrant`: Qdrant over its REST API (default port 6333).
//! - `weaviate`: Weaviate over its REST + GraphQL API.
//!
//! Configured by the top-level `vector_store` block of `config.json`:
//! `{"enabled": true, "type": "redis", "config": {"addr": "localhost:6379"}}`.
//! Scores and thresholds are cosine similarity on every backend.

mod memory;
mod qdrant;
mod redis;
mod weaviate;

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};

pub use memory::MemoryStore;
pub use qdrant::QdrantStore;
pub use redis::RedisStore;
pub use weaviate::WeaviateStore;

use crate::configstore::secret;

#[derive(Debug, thiserror::Error)]
pub enum VectorStoreError {
    /// The namespace exists with another vector size (Bifrost `ErrDimensionMismatch`).
    #[error(
        "namespace {namespace} already exists with dimension {existing} but config requires {requested}"
    )]
    DimensionMismatch {
        namespace: String,
        existing: usize,
        requested: usize,
    },
    #[error("{0}")]
    Config(String),
    #[error("vector store error: {0}")]
    Backend(String),
}

impl VectorStoreError {
    pub fn backend(e: impl std::fmt::Display) -> Self {
        Self::Backend(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, VectorStoreError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyType {
    String,
    Integer,
    Boolean,
    StringArray,
}

/// A property the namespace stores. Filterable properties are indexed for
/// equality filters (TAG fields on Redis, payload indexes on Qdrant).
#[derive(Debug, Clone)]
pub struct Property {
    pub name: &'static str,
    pub kind: PropertyType,
    pub filterable: bool,
}

/// Equality filter (`field == value`). All filters of a query are ANDed.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub field: String,
    pub value: Value,
}

impl Query {
    pub fn eq(field: &str, value: impl Into<Value>) -> Self {
        Self {
            field: field.into(),
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchResult {
    pub id: String,
    /// Cosine similarity for nearest-neighbour reads.
    pub score: Option<f64>,
    pub properties: Map<String, Value>,
}

#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Backend type name (`memory`, `redis`, `qdrant`, `weaviate`).
    fn kind(&self) -> &'static str;
    async fn ping(&self) -> Result<()>;
    /// Create the namespace if missing. Fails with [`VectorStoreError::DimensionMismatch`]
    /// when it exists with another vector size.
    async fn create_namespace(
        &self,
        namespace: &str,
        dimension: usize,
        properties: &[Property],
    ) -> Result<()>;
    async fn delete_namespace(&self, namespace: &str) -> Result<()>;
    /// Point read by id (`None` when absent).
    async fn get(&self, namespace: &str, id: &str) -> Result<Option<SearchResult>>;
    /// Filtered scan, up to `limit` entries.
    async fn get_all(
        &self,
        namespace: &str,
        queries: &[Query],
        limit: usize,
    ) -> Result<Vec<SearchResult>>;
    /// Nearest neighbours with similarity >= `threshold`, best first.
    async fn get_nearest(
        &self,
        namespace: &str,
        vector: &[f32],
        queries: &[Query],
        threshold: f64,
        limit: usize,
    ) -> Result<Vec<SearchResult>>;
    /// Whether every entry needs a vector (Qdrant, Weaviate).
    fn requires_vectors(&self) -> bool;
    async fn add(
        &self,
        namespace: &str,
        id: &str,
        embedding: Option<&[f32]>,
        properties: Map<String, Value>,
    ) -> Result<()>;
    /// Delete one entry; deleting a missing id succeeds.
    async fn delete(&self, namespace: &str, id: &str) -> Result<()>;
    /// Delete every entry matching the filters; returns how many were deleted.
    async fn delete_all(&self, namespace: &str, queries: &[Query]) -> Result<usize>;
}

/// The `vector_store` config block.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorStoreConfig {
    pub enabled: bool,
    pub kind: String,
    pub config: Value,
}

impl VectorStoreConfig {
    /// Parse the `vector_store` block of config.json (`None` when absent).
    pub fn from_json(v: Option<&Value>) -> Option<Self> {
        let v = v?.as_object()?;
        Some(Self {
            enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            kind: v
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            config: v.get("config").cloned().unwrap_or(Value::Null),
        })
    }
}

/// Build the configured store and check it is reachable.
pub async fn connect(cfg: &VectorStoreConfig) -> Result<Arc<dyn VectorStore>> {
    if !cfg.enabled {
        return Err(VectorStoreError::Config("vector store is disabled".into()));
    }
    let c = secret::resolve_tree(&cfg.config);
    let store: Arc<dyn VectorStore> = match cfg.kind.as_str() {
        "memory" | "chromem" => Arc::new(MemoryStore::default()),
        "redis" | "valkey" => Arc::new(RedisStore::connect(&c).await?),
        "qdrant" => Arc::new(QdrantStore::new(&c)?),
        "weaviate" => Arc::new(WeaviateStore::new(&c)?),
        other => {
            return Err(VectorStoreError::Config(format!(
                "unknown vector store type: {other} (supported: memory, redis, qdrant, weaviate)"
            )));
        }
    };
    store.ping().await?;
    Ok(store)
}

// ------------------------------------------------------------- helpers

pub(crate) fn cfg_str(c: &Value, key: &str) -> Option<String> {
    match c.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub(crate) fn cfg_bool(c: &Value, key: &str) -> bool {
    match c.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// Cosine similarity of two vectors (0 when either is zero or sizes differ).
pub fn cosine(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0f64, 0f64, 0f64);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (*x as f64, *y as f64);
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

pub(crate) fn matches(props: &Map<String, Value>, queries: &[Query]) -> bool {
    queries
        .iter()
        .all(|q| props.get(&q.field).is_some_and(|v| loose_eq(v, &q.value)))
}

/// Equality that treats `"true"`/`true` and `"1"`/`1` alike (stores that keep
/// everything as strings round-trip filters this way).
pub(crate) fn loose_eq(a: &Value, b: &Value) -> bool {
    a == b || value_str(a) == value_str(b)
}

pub(crate) fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Stable UUID for an arbitrary id (Qdrant and Weaviate only accept UUIDs).
pub fn uuid_for(id: &str) -> String {
    if uuid::Uuid::parse_str(id).is_ok() {
        return id.to_string();
    }
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(id.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(b).to_string()
}

#[cfg(test)]
pub(crate) mod conformance;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_basics() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-9);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-9);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0);
    }

    #[test]
    fn uuid_for_is_stable() {
        let a = uuid_for("abc");
        assert_eq!(a, uuid_for("abc"));
        assert_ne!(a, uuid_for("abd"));
        assert!(uuid::Uuid::parse_str(&a).is_ok());
        let u = uuid::Uuid::new_v4().to_string();
        assert_eq!(uuid_for(&u), u);
    }

    #[test]
    fn parses_config_block() {
        let v = serde_json::json!({"enabled": true, "type": "redis", "config": {"addr": "localhost:6379"}});
        let c = VectorStoreConfig::from_json(Some(&v)).unwrap();
        assert!(c.enabled);
        assert_eq!(c.kind, "redis");
        assert_eq!(
            cfg_str(&c.config, "addr").as_deref(),
            Some("localhost:6379")
        );
    }

    #[tokio::test]
    async fn memory_conformance() {
        let s = MemoryStore::default();
        conformance::run(&s, "ogr_test_mem").await;
    }
}
