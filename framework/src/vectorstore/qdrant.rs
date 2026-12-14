//! Qdrant vector store over the REST API. Point ids must be UUIDs (non-UUID
//! ids are mapped with [`uuid_for`]). Every point needs a vector.

use async_trait::async_trait;
use reqwest::{Method, StatusCode};
use serde_json::{Map, Value, json};

use super::*;

pub struct QdrantStore {
    http: reqwest::Client,
    base: String,
    api_key: Option<String>,
}

impl QdrantStore {
    /// Config: `host` (or `url`), `port` (REST, default 6333), `api_key`, `use_tls`.
    pub fn new(c: &Value) -> Result<Self> {
        let base = match cfg_str(c, "url") {
            Some(u) => u.trim_end_matches('/').to_string(),
            None => {
                let host = cfg_str(c, "host").ok_or_else(|| {
                    VectorStoreError::Config("qdrant config requires host".into())
                })?;
                let scheme = if cfg_bool(c, "use_tls") {
                    "https"
                } else {
                    "http"
                };
                let port = cfg_str(c, "port").unwrap_or_else(|| "6333".into());
                format!("{scheme}://{host}:{port}")
            }
        };
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(VectorStoreError::backend)?,
            base,
            api_key: cfg_str(c, "api_key"),
        })
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let mut rb = self.http.request(method, format!("{}{path}", self.base));
        if let Some(k) = &self.api_key {
            rb = rb.header("api-key", k);
        }
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        let resp = rb.send().await.map_err(VectorStoreError::backend)?;
        let status = resp.status();
        let v = resp.json::<Value>().await.unwrap_or(Value::Null);
        Ok((status, v))
    }

    async fn ok(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let (s, v) = self.call(method, path, body).await?;
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!("qdrant {path}: {s} {v}")));
        }
        Ok(v)
    }

    fn filter(queries: &[Query]) -> Value {
        json!({
            "must": queries.iter().map(|q| json!({"key": q.field, "match": {"value": q.value}})).collect::<Vec<_>>()
        })
    }

    fn point(p: &Value) -> SearchResult {
        let id = match &p["id"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        SearchResult {
            id,
            score: p["score"].as_f64(),
            properties: p["payload"].as_object().cloned().unwrap_or_default(),
        }
    }
}

#[async_trait]
impl VectorStore for QdrantStore {
    fn kind(&self) -> &'static str {
        "qdrant"
    }

    async fn ping(&self) -> Result<()> {
        self.ok(Method::GET, "/collections", None).await.map(|_| ())
    }

    async fn create_namespace(
        &self,
        namespace: &str,
        dimension: usize,
        properties: &[Property],
    ) -> Result<()> {
        let path = format!("/collections/{namespace}");
        let (s, v) = self.call(Method::GET, &path, None).await?;
        if s.is_success() {
            let size = v["result"]["config"]["params"]["vectors"]["size"].as_u64();
            if let Some(existing) = size
                && existing as usize != dimension
            {
                return Err(VectorStoreError::DimensionMismatch {
                    namespace: namespace.into(),
                    existing: existing as usize,
                    requested: dimension,
                });
            }
        } else {
            self.ok(
                Method::PUT,
                &path,
                Some(json!({"vectors": {"size": dimension.max(1), "distance": "Cosine"}})),
            )
            .await?;
        }
        for p in properties.iter().filter(|p| p.filterable) {
            let schema = match p.kind {
                PropertyType::Boolean => "bool",
                PropertyType::Integer => "integer",
                _ => "keyword",
            };
            self.ok(
                Method::PUT,
                &format!("{path}/index?wait=true"),
                Some(json!({"field_name": p.name, "field_schema": schema})),
            )
            .await?;
        }
        Ok(())
    }

    async fn delete_namespace(&self, namespace: &str) -> Result<()> {
        let (s, v) = self
            .call(Method::DELETE, &format!("/collections/{namespace}"), None)
            .await?;
        if !s.is_success() && s != StatusCode::NOT_FOUND {
            return Err(VectorStoreError::Backend(format!(
                "qdrant delete collection: {s} {v}"
            )));
        }
        Ok(())
    }

    async fn get(&self, namespace: &str, id: &str) -> Result<Option<SearchResult>> {
        let (s, v) = self
            .call(
                Method::GET,
                &format!("/collections/{namespace}/points/{}", uuid_for(id)),
                None,
            )
            .await?;
        if s == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!(
                "qdrant get point: {s} {v}"
            )));
        }
        if v["result"].is_null() {
            return Ok(None);
        }
        let mut r = Self::point(&v["result"]);
        r.id = id.into();
        Ok(Some(r))
    }

    async fn get_all(
        &self,
        namespace: &str,
        queries: &[Query],
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let (s, v) = self
            .call(
                Method::POST,
                &format!("/collections/{namespace}/points/scroll"),
                Some(
                    json!({"filter": Self::filter(queries), "limit": limit, "with_payload": true}),
                ),
            )
            .await?;
        if s == StatusCode::NOT_FOUND {
            return Ok(vec![]);
        }
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!("qdrant scroll: {s} {v}")));
        }
        Ok(v["result"]["points"]
            .as_array()
            .map(|a| a.iter().map(Self::point).collect())
            .unwrap_or_default())
    }

    async fn get_nearest(
        &self,
        namespace: &str,
        vector: &[f32],
        queries: &[Query],
        threshold: f64,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let (s, v) = self
            .call(
                Method::POST,
                &format!("/collections/{namespace}/points/search"),
                Some(json!({
                    "vector": vector,
                    "filter": Self::filter(queries),
                    "limit": limit,
                    "with_payload": true,
                    "score_threshold": threshold,
                })),
            )
            .await?;
        if s == StatusCode::NOT_FOUND {
            return Ok(vec![]);
        }
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!("qdrant search: {s} {v}")));
        }
        Ok(v["result"]
            .as_array()
            .map(|a| a.iter().map(Self::point).collect())
            .unwrap_or_default())
    }

    fn requires_vectors(&self) -> bool {
        true
    }

    async fn add(
        &self,
        namespace: &str,
        id: &str,
        embedding: Option<&[f32]>,
        properties: Map<String, Value>,
    ) -> Result<()> {
        let Some(vector) = embedding else {
            return Err(VectorStoreError::Backend(
                "qdrant requires a vector for every point".into(),
            ));
        };
        self.ok(
            Method::PUT,
            &format!("/collections/{namespace}/points?wait=true"),
            Some(
                json!({"points": [{"id": uuid_for(id), "vector": vector, "payload": properties}]}),
            ),
        )
        .await
        .map(|_| ())
    }

    async fn delete(&self, namespace: &str, id: &str) -> Result<()> {
        let (s, v) = self
            .call(
                Method::POST,
                &format!("/collections/{namespace}/points/delete?wait=true"),
                Some(json!({"points": [uuid_for(id)]})),
            )
            .await?;
        if !s.is_success() && s != StatusCode::NOT_FOUND {
            return Err(VectorStoreError::Backend(format!("qdrant delete: {s} {v}")));
        }
        Ok(())
    }

    async fn delete_all(&self, namespace: &str, queries: &[Query]) -> Result<usize> {
        let (s, v) = self
            .call(
                Method::POST,
                &format!("/collections/{namespace}/points/count"),
                Some(json!({"filter": Self::filter(queries), "exact": true})),
            )
            .await?;
        if s == StatusCode::NOT_FOUND {
            return Ok(0);
        }
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!("qdrant count: {s} {v}")));
        }
        let n = v["result"]["count"].as_u64().unwrap_or(0) as usize;
        if n > 0 {
            self.ok(
                Method::POST,
                &format!("/collections/{namespace}/points/delete?wait=true"),
                Some(json!({"filter": Self::filter(queries)})),
            )
            .await?;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `OGR_TEST_QDRANT_URL=http://127.0.0.1:6333` runs the shared conformance suite.
    #[tokio::test]
    async fn qdrant_conformance() {
        let Ok(url) = std::env::var("OGR_TEST_QDRANT_URL") else {
            return;
        };
        let s = QdrantStore::new(&json!({ "url": url })).unwrap();
        s.ping().await.unwrap();
        super::super::conformance::run(&s, "ogr_test_qdrant").await;
    }
}
