//! In-process vector store (Bifrost's `chromem` in memory-only mode).

use std::collections::HashMap;
use std::sync::RwLock;

use async_trait::async_trait;
use serde_json::{Map, Value};

use super::*;

type Entry = (Option<Vec<f32>>, Map<String, Value>);

#[derive(Default)]
struct Namespace {
    dimension: usize,
    entries: HashMap<String, Entry>,
}

/// Brute-force cosine search over a `HashMap`. Entries are lost on restart.
#[derive(Default)]
pub struct MemoryStore {
    namespaces: RwLock<HashMap<String, Namespace>>,
}

#[async_trait]
impl VectorStore for MemoryStore {
    fn kind(&self) -> &'static str {
        "memory"
    }

    async fn ping(&self) -> Result<()> {
        Ok(())
    }

    async fn create_namespace(
        &self,
        namespace: &str,
        dimension: usize,
        _properties: &[Property],
    ) -> Result<()> {
        let mut g = self.namespaces.write().unwrap();
        let ns = g.entry(namespace.to_string()).or_default();
        // Like Bifrost's chromem: compare against a vector already stored.
        let stored = ns
            .entries
            .values()
            .find_map(|(v, _)| v.as_ref().map(Vec::len));
        if let Some(existing) = stored
            && existing != dimension
        {
            return Err(VectorStoreError::DimensionMismatch {
                namespace: namespace.into(),
                existing,
                requested: dimension,
            });
        }
        ns.dimension = dimension;
        Ok(())
    }

    async fn delete_namespace(&self, namespace: &str) -> Result<()> {
        self.namespaces.write().unwrap().remove(namespace);
        Ok(())
    }

    async fn get(&self, namespace: &str, id: &str) -> Result<Option<SearchResult>> {
        let g = self.namespaces.read().unwrap();
        Ok(g.get(namespace)
            .and_then(|ns| ns.entries.get(id))
            .map(|(_, p)| SearchResult {
                id: id.into(),
                score: None,
                properties: p.clone(),
            }))
    }

    async fn get_all(
        &self,
        namespace: &str,
        queries: &[Query],
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let g = self.namespaces.read().unwrap();
        let Some(ns) = g.get(namespace) else {
            return Ok(vec![]);
        };
        Ok(ns
            .entries
            .iter()
            .filter(|(_, (_, p))| matches(p, queries))
            .take(limit)
            .map(|(id, (_, p))| SearchResult {
                id: id.clone(),
                score: None,
                properties: p.clone(),
            })
            .collect())
    }

    async fn get_nearest(
        &self,
        namespace: &str,
        vector: &[f32],
        queries: &[Query],
        threshold: f64,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let g = self.namespaces.read().unwrap();
        let Some(ns) = g.get(namespace) else {
            return Ok(vec![]);
        };
        let mut out: Vec<SearchResult> = ns
            .entries
            .iter()
            .filter(|(_, (_, p))| matches(p, queries))
            .filter_map(|(id, (v, p))| {
                let score = cosine(v.as_deref()?, vector);
                (score >= threshold).then(|| SearchResult {
                    id: id.clone(),
                    score: Some(score),
                    properties: p.clone(),
                })
            })
            .collect();
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());
        out.truncate(limit);
        Ok(out)
    }

    fn requires_vectors(&self) -> bool {
        false
    }

    async fn add(
        &self,
        namespace: &str,
        id: &str,
        embedding: Option<&[f32]>,
        properties: Map<String, Value>,
    ) -> Result<()> {
        let mut g = self.namespaces.write().unwrap();
        let ns = g.entry(namespace.to_string()).or_default();
        if let Some(e) = embedding
            && ns.dimension > 0
            && e.len() != ns.dimension
        {
            return Err(VectorStoreError::Backend(format!(
                "vector has dimension {} but namespace {namespace} uses {}",
                e.len(),
                ns.dimension
            )));
        }
        ns.entries
            .insert(id.into(), (embedding.map(<[f32]>::to_vec), properties));
        Ok(())
    }

    async fn delete(&self, namespace: &str, id: &str) -> Result<()> {
        if let Some(ns) = self.namespaces.write().unwrap().get_mut(namespace) {
            ns.entries.remove(id);
        }
        Ok(())
    }

    async fn delete_all(&self, namespace: &str, queries: &[Query]) -> Result<usize> {
        let mut g = self.namespaces.write().unwrap();
        let Some(ns) = g.get_mut(namespace) else {
            return Ok(0);
        };
        let before = ns.entries.len();
        ns.entries.retain(|_, (_, p)| !matches(p, queries));
        Ok(before - ns.entries.len())
    }
}
