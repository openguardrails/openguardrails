//! Redis Stack / Valkey vector store (needs the RediSearch module).
//!
//! Each entry is a HASH at `<namespace>:<id>`; the namespace is a RediSearch
//! index over that prefix with every filterable property as a TAG field and
//! `embedding` as a FLOAT32 COSINE vector. Entries written without a vector
//! (direct-only cache) are plain hashes the index still filters.

use std::collections::HashMap;
use std::sync::RwLock;

use ::redis::{AsyncCommands, Value as RV, aio::ConnectionManager};
use async_trait::async_trait;
use serde_json::{Map, Value};

use super::*;

pub struct RedisStore {
    conn: ConnectionManager,
    schemas: RwLock<HashMap<String, Vec<(String, PropertyType)>>>,
}

const VECTOR_FIELD: &str = "embedding";
const SCORE_FIELD: &str = "__score";

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Escape a TAG value for a RediSearch query.
fn tag_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if !(c.is_ascii_alphanumeric() || c == '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn filter_expr(queries: &[Query]) -> String {
    if queries.is_empty() {
        return "*".into();
    }
    let parts: Vec<String> = queries
        .iter()
        .map(|q| format!("@{}:{{{}}}", q.field, tag_escape(&value_str(&q.value))))
        .collect();
    format!("({})", parts.join(" "))
}

fn rv_string(v: &RV) -> Option<String> {
    match v {
        RV::BulkString(b) => Some(String::from_utf8_lossy(b).into_owned()),
        RV::SimpleString(s) => Some(s.clone()),
        RV::Int(i) => Some(i.to_string()),
        RV::Double(d) => Some(d.to_string()),
        RV::VerbatimString { text, .. } => Some(text.clone()),
        _ => None,
    }
}

fn be(e: ::redis::RedisError) -> VectorStoreError {
    VectorStoreError::backend(e)
}

impl RedisStore {
    /// Connect from Bifrost's `RedisConfig` (`addr`, `username`, `password`, `db`, `use_tls`).
    pub async fn connect(c: &Value) -> Result<Self> {
        let addr = cfg_str(c, "addr")
            .ok_or_else(|| VectorStoreError::Config("redis config requires addr".into()))?;
        let scheme = if cfg_bool(c, "use_tls") {
            "rediss"
        } else {
            "redis"
        };
        let auth = match (cfg_str(c, "username"), cfg_str(c, "password")) {
            (Some(u), Some(p)) => format!("{}:{}@", enc(&u), enc(&p)),
            (None, Some(p)) => format!(":{}@", enc(&p)),
            (Some(u), None) => format!("{}@", enc(&u)),
            (None, None) => String::new(),
        };
        let db = cfg_str(c, "db").unwrap_or_else(|| "0".into());
        let url = format!("{scheme}://{auth}{addr}/{db}");
        let client = ::redis::Client::open(url).map_err(be)?;
        let conn = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            ConnectionManager::new(client),
        )
        .await
        .map_err(|_| VectorStoreError::Backend(format!("timed out connecting to redis at {addr}")))?
        .map_err(be)?;
        Ok(Self {
            conn,
            schemas: RwLock::new(HashMap::new()),
        })
    }

    fn key(ns: &str, id: &str) -> String {
        format!("{ns}:{id}")
    }

    fn meta_key(ns: &str) -> String {
        format!("__ogr_vectorstore:{ns}")
    }

    fn decode(&self, ns: &str, fields: &[RV]) -> (Map<String, Value>, Option<f64>) {
        let schema = self.schemas.read().unwrap().get(ns).cloned();
        let kind_of = |name: &str| {
            schema
                .as_ref()
                .and_then(|s| s.iter().find(|(n, _)| n == name).map(|(_, k)| *k))
        };
        let mut props = Map::new();
        let mut score = None;
        for pair in fields.chunks(2) {
            let [k, v] = pair else { continue };
            let (Some(k), Some(v)) = (rv_string(k), rv_string(v)) else {
                continue;
            };
            if k == VECTOR_FIELD {
                continue;
            }
            if k == SCORE_FIELD {
                // COSINE distance = 1 - similarity.
                score = v.parse::<f64>().ok().map(|d| 1.0 - d);
                continue;
            }
            let val = match kind_of(&k) {
                Some(PropertyType::Integer) => v
                    .parse::<i64>()
                    .map(Value::from)
                    .unwrap_or(Value::String(v)),
                Some(PropertyType::Boolean) => Value::Bool(v == "true" || v == "1"),
                Some(PropertyType::StringArray) => {
                    serde_json::from_str(&v).unwrap_or(Value::String(v))
                }
                _ => Value::String(v),
            };
            props.insert(k, val);
        }
        (props, score)
    }

    /// Run FT.SEARCH and return `(id, fields)` rows.
    async fn search(&self, ns: &str, args: Vec<Vec<u8>>) -> Result<Vec<(String, Vec<RV>)>> {
        let mut cmd = ::redis::cmd("FT.SEARCH");
        cmd.arg(ns);
        for a in args {
            cmd.arg(a);
        }
        let mut conn = self.conn.clone();
        let res: RV = match cmd.query_async(&mut conn).await {
            Ok(v) => v,
            Err(e) if e.to_string().to_lowercase().contains("no such index") => {
                return Ok(vec![]);
            }
            Err(e) => return Err(be(e)),
        };
        let prefix = format!("{ns}:");
        let mut out = Vec::new();
        if let RV::Array(items) = res {
            let mut it = items.into_iter().skip(1).peekable();
            while let Some(k) = it.next() {
                let Some(key) = rv_string(&k) else { continue };
                let fields = match it.peek() {
                    Some(RV::Array(_)) => match it.next() {
                        Some(RV::Array(f)) => f,
                        _ => vec![],
                    },
                    _ => vec![],
                };
                let id = key.strip_prefix(&prefix).unwrap_or(&key).to_string();
                out.push((id, fields));
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl VectorStore for RedisStore {
    fn kind(&self) -> &'static str {
        "redis"
    }

    async fn ping(&self) -> Result<()> {
        let mut conn = self.conn.clone();
        let _: String = ::redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .map_err(be)?;
        Ok(())
    }

    async fn create_namespace(
        &self,
        namespace: &str,
        dimension: usize,
        properties: &[Property],
    ) -> Result<()> {
        let mut conn = self.conn.clone();
        let existing: Option<String> = conn
            .hget(Self::meta_key(namespace), "dimension")
            .await
            .map_err(be)?;
        if let Some(d) = existing.and_then(|d| d.parse::<usize>().ok())
            && d != dimension
        {
            return Err(VectorStoreError::DimensionMismatch {
                namespace: namespace.into(),
                existing: d,
                requested: dimension,
            });
        }
        let mut cmd = ::redis::cmd("FT.CREATE");
        cmd.arg(namespace)
            .arg("ON")
            .arg("HASH")
            .arg("PREFIX")
            .arg(1)
            .arg(format!("{namespace}:"))
            .arg("SCHEMA");
        for p in properties.iter().filter(|p| p.filterable) {
            cmd.arg(p.name).arg("TAG");
        }
        cmd.arg(VECTOR_FIELD)
            .arg("VECTOR")
            .arg("HNSW")
            .arg(6)
            .arg("TYPE")
            .arg("FLOAT32")
            .arg("DIM")
            .arg(dimension.max(1))
            .arg("DISTANCE_METRIC")
            .arg("COSINE");
        match cmd.query_async::<RV>(&mut conn).await {
            Ok(_) => {}
            Err(e) if e.to_string().to_lowercase().contains("already exists") => {}
            Err(e) => return Err(be(e)),
        }
        let _: () = conn
            .hset(Self::meta_key(namespace), "dimension", dimension)
            .await
            .map_err(be)?;
        self.schemas.write().unwrap().insert(
            namespace.into(),
            properties
                .iter()
                .map(|p| (p.name.to_string(), p.kind))
                .collect(),
        );
        Ok(())
    }

    async fn delete_namespace(&self, namespace: &str) -> Result<()> {
        let mut conn = self.conn.clone();
        let r: std::result::Result<RV, _> = ::redis::cmd("FT.DROPINDEX")
            .arg(namespace)
            .arg("DD")
            .query_async(&mut conn)
            .await;
        if let Err(e) = r {
            let m = e.to_string().to_lowercase();
            if !m.contains("unknown index") && !m.contains("no such index") {
                return Err(be(e));
            }
        }
        let _: () = conn.del(Self::meta_key(namespace)).await.map_err(be)?;
        self.schemas.write().unwrap().remove(namespace);
        Ok(())
    }

    async fn get(&self, namespace: &str, id: &str) -> Result<Option<SearchResult>> {
        let mut conn = self.conn.clone();
        let raw: RV = ::redis::cmd("HGETALL")
            .arg(Self::key(namespace, id))
            .query_async(&mut conn)
            .await
            .map_err(be)?;
        let fields = match raw {
            RV::Array(f) => f,
            RV::Map(m) => m.into_iter().flat_map(|(k, v)| [k, v]).collect(),
            _ => vec![],
        };
        if fields.is_empty() {
            return Ok(None);
        }
        let (properties, _) = self.decode(namespace, &fields);
        Ok(Some(SearchResult {
            id: id.into(),
            score: None,
            properties,
        }))
    }

    async fn get_all(
        &self,
        namespace: &str,
        queries: &[Query],
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let args = vec![
            filter_expr(queries).into_bytes(),
            b"LIMIT".to_vec(),
            b"0".to_vec(),
            limit.to_string().into_bytes(),
            b"DIALECT".to_vec(),
            b"2".to_vec(),
        ];
        Ok(self
            .search(namespace, args)
            .await?
            .into_iter()
            .map(|(id, f)| SearchResult {
                id,
                score: None,
                properties: self.decode(namespace, &f).0,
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
        let blob: Vec<u8> = vector.iter().flat_map(|f| f.to_le_bytes()).collect();
        let q = format!(
            "{}=>[KNN {limit} @{VECTOR_FIELD} $vec AS {SCORE_FIELD}]",
            filter_expr(queries)
        );
        let args = vec![
            q.into_bytes(),
            b"PARAMS".to_vec(),
            b"2".to_vec(),
            b"vec".to_vec(),
            blob,
            b"SORTBY".to_vec(),
            SCORE_FIELD.as_bytes().to_vec(),
            b"LIMIT".to_vec(),
            b"0".to_vec(),
            limit.to_string().into_bytes(),
            b"DIALECT".to_vec(),
            b"2".to_vec(),
        ];
        let mut out: Vec<SearchResult> = self
            .search(namespace, args)
            .await?
            .into_iter()
            .filter_map(|(id, f)| {
                let (properties, score) = self.decode(namespace, &f);
                let score = score?;
                (score >= threshold).then_some(SearchResult {
                    id,
                    score: Some(score),
                    properties,
                })
            })
            .collect();
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());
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
        let key = Self::key(namespace, id);
        let mut cmd = ::redis::cmd("HSET");
        cmd.arg(&key);
        let mut expires_at = None;
        for (k, v) in &properties {
            if k == "expires_at" {
                expires_at = v.as_i64();
            }
            let s = match v {
                Value::Array(_) | Value::Object(_) => v.to_string(),
                other => value_str(other),
            };
            cmd.arg(k).arg(s);
        }
        if let Some(e) = embedding {
            let blob: Vec<u8> = e.iter().flat_map(|f| f.to_le_bytes()).collect();
            cmd.arg(VECTOR_FIELD).arg(blob);
        }
        let mut conn = self.conn.clone();
        let _: RV = cmd.query_async(&mut conn).await.map_err(be)?;
        // Let Redis evict the entry itself once it expires.
        if let Some(at) = expires_at {
            let _: RV = ::redis::cmd("EXPIREAT")
                .arg(&key)
                .arg(at)
                .query_async(&mut conn)
                .await
                .map_err(be)?;
        }
        Ok(())
    }

    async fn delete(&self, namespace: &str, id: &str) -> Result<()> {
        let mut conn = self.conn.clone();
        let _: i64 = conn.del(Self::key(namespace, id)).await.map_err(be)?;
        Ok(())
    }

    async fn delete_all(&self, namespace: &str, queries: &[Query]) -> Result<usize> {
        let mut total = 0;
        loop {
            let args = vec![
                filter_expr(queries).into_bytes(),
                b"NOCONTENT".to_vec(),
                b"LIMIT".to_vec(),
                b"0".to_vec(),
                b"1000".to_vec(),
                b"DIALECT".to_vec(),
                b"2".to_vec(),
            ];
            let rows = self.search(namespace, args).await?;
            if rows.is_empty() {
                break;
            }
            let keys: Vec<String> = rows
                .iter()
                .map(|(id, _)| Self::key(namespace, id))
                .collect();
            let mut conn = self.conn.clone();
            let n: usize = conn.del(&keys).await.map_err(be)?;
            total += n;
            if n == 0 {
                break;
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_tags() {
        assert_eq!(tag_escape("a-b:c d"), "a\\-b\\:c\\ d");
        assert_eq!(
            filter_expr(&[Query::eq("k", "x.y"), Query::eq("b", true)]),
            "(@k:{x\\.y} @b:{true})"
        );
        assert_eq!(filter_expr(&[]), "*");
    }

    /// `OGR_TEST_REDIS_ADDR=127.0.0.1:6379` (Redis Stack) runs the shared conformance suite.
    #[tokio::test]
    async fn redis_conformance() {
        let Ok(addr) = std::env::var("OGR_TEST_REDIS_ADDR") else {
            return;
        };
        let s = RedisStore::connect(&serde_json::json!({ "addr": addr }))
            .await
            .unwrap();
        s.ping().await.unwrap();
        super::super::conformance::run(&s, "ogr_test_redis").await;
    }
}
