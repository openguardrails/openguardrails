//! Weaviate vector store over REST + GraphQL. A namespace is a class (first
//! letter upper-cased); object ids must be UUIDs (mapped with [`uuid_for`]).

use std::collections::HashMap;
use std::sync::RwLock;

use async_trait::async_trait;
use reqwest::{Method, StatusCode};
use serde_json::{Map, Value, json};

use super::*;

pub struct WeaviateStore {
    http: reqwest::Client,
    base: String,
    api_key: Option<String>,
    headers: Vec<(String, String)>,
    schemas: RwLock<HashMap<String, Vec<(String, PropertyType)>>>,
}

fn class_name(ns: &str) -> String {
    let mut c = ns.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

fn gql_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn where_clause(queries: &[Query]) -> Option<String> {
    let ops: Vec<String> = queries
        .iter()
        .map(|q| {
            let val = match &q.value {
                Value::Bool(b) => format!("valueBoolean: {b}"),
                Value::Number(n) if n.is_i64() => format!("valueInt: {n}"),
                Value::Number(n) => format!("valueNumber: {n}"),
                other => format!("valueText: {}", gql_str(&value_str(other))),
            };
            format!("{{path: [{}], operator: Equal, {val}}}", gql_str(&q.field))
        })
        .collect();
    match ops.len() {
        0 => None,
        1 => Some(ops[0].clone()),
        _ => Some(format!("{{operator: And, operands: [{}]}}", ops.join(", "))),
    }
}

fn where_json(queries: &[Query]) -> Value {
    let ops: Vec<Value> = queries
        .iter()
        .map(|q| {
            let mut o = json!({"path": [q.field], "operator": "Equal"});
            match &q.value {
                Value::Bool(b) => o["valueBoolean"] = json!(b),
                Value::Number(n) if n.is_i64() => o["valueInt"] = json!(n),
                Value::Number(n) => o["valueNumber"] = json!(n),
                other => o["valueText"] = json!(value_str(other)),
            }
            o
        })
        .collect();
    if ops.len() == 1 {
        ops.into_iter().next().unwrap()
    } else {
        json!({"operator": "And", "operands": ops})
    }
}

impl WeaviateStore {
    /// Config: `scheme` (http/https), `host` (`host:port`), `api_key`, `headers`.
    pub fn new(c: &Value) -> Result<Self> {
        let host = cfg_str(c, "host")
            .ok_or_else(|| VectorStoreError::Config("weaviate config requires host".into()))?;
        let scheme = cfg_str(c, "scheme").unwrap_or_else(|| "http".into());
        let base = if host.contains("://") {
            host.trim_end_matches('/').to_string()
        } else {
            format!("{scheme}://{host}")
        };
        let headers = c
            .get("headers")
            .and_then(Value::as_object)
            .map(|h| {
                h.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(VectorStoreError::backend)?,
            base,
            api_key: cfg_str(c, "api_key"),
            headers,
            schemas: RwLock::new(HashMap::new()),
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
            rb = rb.bearer_auth(k);
        }
        for (k, v) in &self.headers {
            rb = rb.header(k, v);
        }
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        let resp = rb.send().await.map_err(VectorStoreError::backend)?;
        let status = resp.status();
        let v = resp.json::<Value>().await.unwrap_or(Value::Null);
        Ok((status, v))
    }

    async fn props_of(&self, ns: &str) -> Result<Vec<(String, PropertyType)>> {
        if let Some(p) = self.schemas.read().unwrap().get(ns) {
            return Ok(p.clone());
        }
        let (s, v) = self
            .call(Method::GET, &format!("/v1/schema/{}", class_name(ns)), None)
            .await?;
        if !s.is_success() {
            return Ok(vec![]);
        }
        let props: Vec<(String, PropertyType)> = v["properties"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        let name = p["name"].as_str()?.to_string();
                        let kind = match p["dataType"][0].as_str().unwrap_or("text") {
                            "int" => PropertyType::Integer,
                            "boolean" => PropertyType::Boolean,
                            "text[]" | "string[]" => PropertyType::StringArray,
                            _ => PropertyType::String,
                        };
                        Some((name, kind))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.schemas
            .write()
            .unwrap()
            .insert(ns.into(), props.clone());
        Ok(props)
    }

    async fn graphql_get(&self, ns: &str, args: String) -> Result<Vec<SearchResult>> {
        let class = class_name(ns);
        let fields: Vec<String> = self
            .props_of(ns)
            .await?
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        let q = format!(
            "{{ Get {{ {class}({args}) {{ {} _additional {{ id distance }} }} }} }}",
            fields.join(" ")
        );
        let (s, v) = self
            .call(Method::POST, "/v1/graphql", Some(json!({"query": q})))
            .await?;
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!(
                "weaviate graphql: {s} {v}"
            )));
        }
        if let Some(errs) = v["errors"].as_array().filter(|e| !e.is_empty()) {
            let msg = errs[0]["message"].as_str().unwrap_or_default();
            if msg.contains("Cannot query field") || msg.contains("class") && msg.contains("not") {
                return Ok(vec![]);
            }
            return Err(VectorStoreError::Backend(format!(
                "weaviate graphql: {msg}"
            )));
        }
        Ok(v["data"]["Get"][&class]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|o| {
                        let mut props = o.as_object().cloned().unwrap_or_default();
                        let add = props.remove("_additional").unwrap_or(Value::Null);
                        props.retain(|_, v| !v.is_null());
                        SearchResult {
                            id: add["id"].as_str().unwrap_or_default().to_string(),
                            score: add["distance"].as_f64().map(|d| 1.0 - d),
                            properties: props,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

#[async_trait]
impl VectorStore for WeaviateStore {
    fn kind(&self) -> &'static str {
        "weaviate"
    }

    async fn ping(&self) -> Result<()> {
        let (s, _) = self
            .call(Method::GET, "/v1/.well-known/ready", None)
            .await?;
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!(
                "weaviate not ready: {s}"
            )));
        }
        Ok(())
    }

    async fn create_namespace(
        &self,
        namespace: &str,
        dimension: usize,
        properties: &[Property],
    ) -> Result<()> {
        let class = class_name(namespace);
        let (s, schema) = self
            .call(Method::GET, &format!("/v1/schema/{class}"), None)
            .await?;
        let prop_def = |p: &Property| {
            let dt = match p.kind {
                PropertyType::String => "text",
                PropertyType::Integer => "int",
                PropertyType::Boolean => "boolean",
                PropertyType::StringArray => "text[]",
            };
            let mut o = json!({"name": p.name, "dataType": [dt], "indexFilterable": p.filterable, "indexSearchable": false});
            if matches!(p.kind, PropertyType::String | PropertyType::StringArray) {
                o["tokenization"] = json!("field");
            }
            o
        };
        if s.is_success() {
            // Properties added since the class was created (a search that
            // names an unknown property fails).
            let have: Vec<&str> = schema["properties"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["name"].as_str())
                .collect();
            for p in properties.iter().filter(|p| !have.contains(&p.name)) {
                let (s, v) = self
                    .call(
                        Method::POST,
                        &format!("/v1/schema/{class}/properties"),
                        Some(prop_def(p)),
                    )
                    .await?;
                if !s.is_success() && !v.to_string().contains("already exists") {
                    return Err(VectorStoreError::Backend(format!(
                        "weaviate add property {}: {s} {v}",
                        p.name
                    )));
                }
            }
            // Weaviate records no dimension: compare against a stored vector.
            let (s2, v) = self
                .call(
                    Method::GET,
                    &format!("/v1/objects?class={class}&limit=1&include=vector"),
                    None,
                )
                .await?;
            if s2.is_success()
                && let Some(existing) = v["objects"][0]["vector"].as_array().map(Vec::len)
                && existing != dimension
            {
                return Err(VectorStoreError::DimensionMismatch {
                    namespace: namespace.into(),
                    existing,
                    requested: dimension,
                });
            }
        } else {
            let props: Vec<Value> = properties.iter().map(prop_def).collect();
            let (s, v) = self
                .call(
                    Method::POST,
                    "/v1/schema",
                    Some(json!({
                        "class": class,
                        "vectorizer": "none",
                        "vectorIndexConfig": {"distance": "cosine"},
                        "properties": props,
                    })),
                )
                .await?;
            if !s.is_success() && !v.to_string().contains("already exists") {
                return Err(VectorStoreError::Backend(format!(
                    "weaviate create class: {s} {v}"
                )));
            }
        }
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
        let (s, v) = self
            .call(
                Method::DELETE,
                &format!("/v1/schema/{}", class_name(namespace)),
                None,
            )
            .await?;
        if !s.is_success() && s != StatusCode::NOT_FOUND && s != StatusCode::BAD_REQUEST {
            return Err(VectorStoreError::Backend(format!(
                "weaviate delete class: {s} {v}"
            )));
        }
        self.schemas.write().unwrap().remove(namespace);
        Ok(())
    }

    async fn get(&self, namespace: &str, id: &str) -> Result<Option<SearchResult>> {
        let (s, v) = self
            .call(
                Method::GET,
                &format!("/v1/objects/{}/{}", class_name(namespace), uuid_for(id)),
                None,
            )
            .await?;
        if s == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!("weaviate get: {s} {v}")));
        }
        Ok(Some(SearchResult {
            id: id.into(),
            score: None,
            properties: v["properties"].as_object().cloned().unwrap_or_default(),
        }))
    }

    async fn get_all(
        &self,
        namespace: &str,
        queries: &[Query],
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let mut args = vec![format!("limit: {limit}")];
        if let Some(w) = where_clause(queries) {
            args.push(format!("where: {w}"));
        }
        self.graphql_get(namespace, args.join(", ")).await
    }

    async fn get_nearest(
        &self,
        namespace: &str,
        vector: &[f32],
        queries: &[Query],
        threshold: f64,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let vec_str = serde_json::to_string(vector).unwrap_or_else(|_| "[]".into());
        let mut args = vec![
            format!(
                "nearVector: {{vector: {vec_str}, distance: {}}}",
                (1.0 - threshold).max(0.0)
            ),
            format!("limit: {limit}"),
        ];
        if let Some(w) = where_clause(queries) {
            args.push(format!("where: {w}"));
        }
        let mut out: Vec<SearchResult> = self
            .graphql_get(namespace, args.join(", "))
            .await?
            .into_iter()
            .filter(|r| r.score.is_some_and(|s| s >= threshold - 1e-9))
            .collect();
        out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());
        Ok(out)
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
        let class = class_name(namespace);
        let uid = uuid_for(id);
        let mut body = json!({"class": class, "id": uid, "properties": properties});
        if let Some(v) = embedding {
            body["vector"] = json!(v);
        }
        let (s, v) = self
            .call(Method::POST, "/v1/objects", Some(body.clone()))
            .await?;
        if s.is_success() {
            return Ok(());
        }
        if v.to_string().contains("already exists") {
            let (s2, v2) = self
                .call(
                    Method::PUT,
                    &format!("/v1/objects/{class}/{uid}"),
                    Some(body),
                )
                .await?;
            if s2.is_success() {
                return Ok(());
            }
            return Err(VectorStoreError::Backend(format!(
                "weaviate replace: {s2} {v2}"
            )));
        }
        Err(VectorStoreError::Backend(format!("weaviate add: {s} {v}")))
    }

    async fn delete(&self, namespace: &str, id: &str) -> Result<()> {
        let (s, v) = self
            .call(
                Method::DELETE,
                &format!("/v1/objects/{}/{}", class_name(namespace), uuid_for(id)),
                None,
            )
            .await?;
        if !s.is_success() && s != StatusCode::NOT_FOUND {
            return Err(VectorStoreError::Backend(format!(
                "weaviate delete: {s} {v}"
            )));
        }
        Ok(())
    }

    async fn delete_all(&self, namespace: &str, queries: &[Query]) -> Result<usize> {
        if queries.is_empty() {
            return Err(VectorStoreError::Backend(
                "weaviate delete_all needs at least one filter".into(),
            ));
        }
        let (s, v) = self
            .call(
                Method::DELETE,
                "/v1/batch/objects",
                Some(json!({
                    "match": {"class": class_name(namespace), "where": where_json(queries)},
                    "output": "minimal",
                })),
            )
            .await?;
        if s == StatusCode::NOT_FOUND
            || (s == StatusCode::UNPROCESSABLE_ENTITY
                && v.to_string().contains("could not find class"))
        {
            return Ok(0);
        }
        if !s.is_success() {
            return Err(VectorStoreError::Backend(format!(
                "weaviate batch delete: {s} {v}"
            )));
        }
        Ok(v["results"]["successful"].as_u64().unwrap_or(0) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_where() {
        assert_eq!(class_name("ogr_cache"), "Ogr_cache");
        let w = where_clause(&[Query::eq("a", "x\"y"), Query::eq("b", true)]).unwrap();
        assert_eq!(
            w,
            "{operator: And, operands: [{path: [\"a\"], operator: Equal, valueText: \"x\\\"y\"}, {path: [\"b\"], operator: Equal, valueBoolean: true}]}"
        );
    }

    /// `OGR_TEST_WEAVIATE_URL=http://127.0.0.1:8080` runs the shared conformance suite.
    #[tokio::test]
    async fn weaviate_conformance() {
        let Ok(url) = std::env::var("OGR_TEST_WEAVIATE_URL") else {
            return;
        };
        let s = WeaviateStore::new(&json!({ "host": url })).unwrap();
        s.ping().await.unwrap();
        super::super::conformance::run(&s, "OgrTestWeaviate").await;
    }
}
