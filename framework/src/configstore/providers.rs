//! Providers and provider keys.
//!
//! A provider row holds the Bifrost provider config *without* keys
//! (`network_config`, `concurrency_and_buffer_size`, `custom_provider_config`,
//! `proxy_config`, …). Keys live in their own rows, each the Bifrost key object
//! with secrets in raw form (`env.VAR` or a literal).

use serde_json::{Map, Value, json};

use super::{ConfigStore, Result, StoreError, now_rfc3339, secret};

#[derive(Debug, Clone)]
pub struct StoredProvider {
    pub name: String,
    pub config: Map<String, Value>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct StoredKey {
    pub id: String,
    pub provider: String,
    pub name: String,
    /// Full key object (raw secrets), including `id` and `name`.
    pub data: Map<String, Value>,
    pub created_at: String,
    pub updated_at: String,
}

impl StoredKey {
    pub fn enabled(&self) -> bool {
        self.data
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    pub fn models(&self) -> Vec<String> {
        str_list(self.data.get("models"))
    }
}

pub(crate) fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Default network config (Bifrost `schemas.DefaultNetworkConfig`, durations in ms).
pub fn default_network_config() -> Value {
    json!({
        "default_request_timeout_in_seconds": 300,
        "max_retries": 0,
        "retry_backoff_initial": 500,
        "retry_backoff_max": 5000,
        "stream_idle_timeout_in_seconds": 120,
        "keep_alive_timeout_in_seconds": 30,
        "max_conns_per_host": 5000
    })
}

pub fn default_concurrency() -> Value {
    json!({ "concurrency": 1000, "buffer_size": 5000 })
}

/// Replace redaction placeholders in `new` with the stored raw value from `old`.
pub fn restore_redacted(new: &Value, old: Option<&Value>) -> Value {
    let Some(old) = old else { return new.clone() };
    if (new.is_string() || secret::looks_like_secret_object(new))
        && secret::incoming_is_redacted(new)
    {
        return match old {
            Value::String(_) => old.clone(),
            o if secret::looks_like_secret_object(o) => Value::String(secret::to_raw(o)),
            _ => new.clone(),
        };
    }
    match (new, old) {
        (Value::Object(n), Value::Object(o)) if !secret::looks_like_secret_object(new) => {
            Value::Object(
                n.iter()
                    .map(|(k, v)| (k.clone(), restore_redacted(v, o.get(k))))
                    .collect(),
            )
        }
        _ => new.clone(),
    }
}

/// Normalize a provider config for storage: drop `keys`/`provider`/`name`,
/// convert SecretVar objects to raw strings.
pub fn normalize_provider_config(input: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in input {
        if matches!(k.as_str(), "keys" | "provider" | "name" | "provider_status") {
            continue;
        }
        out.insert(k.clone(), secret::raw_tree(v));
    }
    out
}

fn is_secretish(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "secret",
        "password",
        "token",
        "access_key",
        "api_key",
        "private_key",
        "credentials",
        "session",
    ]
    .iter()
    .any(|s| n.contains(s))
}

/// Redact secret-looking string leaves (and any `env.` reference) in a nested config object.
fn redact_nested(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| {
                    let nv = match v {
                        Value::String(s) if is_secretish(k) => secret::redacted_json(s),
                        Value::String(s) if secret::is_ref(s) => secret::redacted_json(s),
                        other => redact_nested(other),
                    };
                    (k.clone(), nv)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(redact_nested).collect()),
        other => other.clone(),
    }
}

/// API representation of a key: `value` as a redacted SecretVar, nested key
/// configs with secrets redacted.
pub fn redact_key(k: &StoredKey) -> Value {
    let mut out = Map::new();
    for (name, v) in &k.data {
        let nv = match name.as_str() {
            "value" => secret::redacted_json(v.as_str().unwrap_or("")),
            n if n.ends_with("_key_config") => redact_nested(v),
            _ => v.clone(),
        };
        out.insert(name.clone(), nv);
    }
    out.insert("id".into(), json!(k.id));
    out.insert("name".into(), json!(k.name));
    out.entry("value")
        .or_insert_with(|| json!({"value": "", "type": "plain_text"}));
    out.entry("models").or_insert_with(|| json!([]));
    out.entry("blacklisted_models").or_insert_with(|| json!([]));
    out.entry("weight").or_insert_with(|| json!(1.0));
    out.entry("enabled").or_insert_with(|| json!(true));
    Value::Object(out)
}

/// API representation of a provider config (no keys), with defaults filled
/// and secrets redacted (Bifrost `ProviderResponse`).
pub fn provider_response(p: &StoredProvider, provider_status: &str) -> Value {
    let mut nc = default_network_config();
    if let Some(stored) = p.config.get("network_config") {
        super::client::merge(&mut nc, stored);
    }
    if let Some(headers) = nc.get("extra_headers").and_then(Value::as_object).cloned() {
        let plain: Map<String, Value> = headers
            .iter()
            .map(|(k, v)| {
                let raw = secret::to_raw(v);
                let shown = if secret::is_ref(&raw) {
                    raw.clone()
                } else {
                    secret::redact_value(&raw)
                };
                (k.clone(), json!(shown))
            })
            .collect();
        let vars: Map<String, Value> = headers
            .iter()
            .map(|(k, v)| (k.clone(), secret::redacted_json(&secret::to_raw(v))))
            .collect();
        nc["extra_headers"] = Value::Object(plain);
        nc["extra_headers_secret_vars"] = Value::Object(vars);
    }
    if let Some(ca) = nc.get("ca_cert_pem").and_then(Value::as_str) {
        nc["ca_cert_pem"] = json!(secret::redact_value(ca));
    }
    let mut out = Map::new();
    out.insert("name".into(), json!(p.name));
    out.insert("network_config".into(), nc);
    out.insert(
        "concurrency_and_buffer_size".into(),
        p.config
            .get("concurrency_and_buffer_size")
            .cloned()
            .unwrap_or_else(default_concurrency),
    );
    let proxy = p.config.get("proxy_config").map(|pc| {
        let mut pc = pc.clone();
        if let Some(o) = pc.as_object_mut() {
            for f in ["url", "username"] {
                if let Some(s) = o.get(f).and_then(Value::as_str).map(String::from) {
                    o.insert(f.into(), secret::redacted_if_secret_json(&s));
                }
            }
            for f in ["password", "ca_cert_pem"] {
                if let Some(s) = o.get(f).and_then(Value::as_str).map(String::from) {
                    o.insert(f.into(), secret::redacted_json(&s));
                }
            }
        }
        pc
    });
    out.insert("proxy_config".into(), proxy.unwrap_or(Value::Null));
    for f in [
        "send_back_raw_request",
        "send_back_raw_response",
        "store_raw_request_response",
        "ignore_provider_cost",
    ] {
        out.insert(
            f.into(),
            json!(p.config.get(f).and_then(Value::as_bool).unwrap_or(false)),
        );
    }
    for (k, v) in &p.config {
        if !out.contains_key(k) && !v.is_null() {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("provider_status".into(), json!(provider_status));
    Value::Object(out)
}

/// Resolved config for the engine: secrets resolved, keys attached, Bifrost
/// shapes mapped onto `ogr_core::ProviderConfig` (deserializable from this value).
pub fn engine_config(p: &StoredProvider, keys: &[StoredKey]) -> Value {
    let mut cfg = secret::resolve_tree(&Value::Object(p.config.clone()));
    let obj = cfg.as_object_mut().expect("object");
    if let Some(Value::Object(nc)) = obj.get_mut("network_config") {
        if let Some(Value::Object(h)) = nc.get_mut("extra_headers") {
            for v in h.values_mut() {
                if !v.is_string() {
                    *v = json!(v.to_string());
                }
            }
        }
        // Bifrost stores durations as ms or "500ms"; the engine only needs base_url/timeouts.
        for f in ["default_request_timeout_in_seconds", "max_retries"] {
            if nc.get(f).is_some_and(|v| !v.is_u64()) {
                nc.remove(f);
            }
        }
    }
    let keys: Vec<Value> = keys
        .iter()
        .map(|k| {
            let mut kv = secret::resolve_tree(&Value::Object(k.data.clone()));
            let o = kv.as_object_mut().expect("object");
            o.insert("id".into(), json!(k.id));
            o.insert("name".into(), json!(k.name));
            if !o.get("value").is_some_and(Value::is_string) {
                o.insert("value".into(), json!(""));
            }
            if !o.get("weight").is_some_and(Value::is_number) {
                o.insert("weight".into(), json!(1.0));
            }
            if !o.get("enabled").is_some_and(Value::is_boolean) {
                o.insert("enabled".into(), json!(true));
            }
            if !o.get("models").is_some_and(Value::is_array) {
                o.insert("models".into(), json!([]));
            }
            kv
        })
        .collect();
    obj.insert("keys".into(), Value::Array(keys));
    cfg
}

/// Normalize an incoming key object for storage (raw secrets; placeholders
/// replaced from `existing`).
pub fn normalize_key(input: &Value, existing: Option<&StoredKey>) -> Map<String, Value> {
    let old = existing.map(|e| Value::Object(e.data.clone()));
    let restored = restore_redacted(input, old.as_ref());
    let mut out = match secret::raw_tree(&restored) {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    for f in [
        "status",
        "description",
        "config_hash",
        "provider",
        "provider_id",
        "key_id",
    ] {
        out.remove(f);
    }
    if let Some(v) = restored.get("value") {
        out.insert("value".into(), json!(secret::to_raw(v)));
    }
    out
}

fn row_to_provider(r: (String, String, String, String)) -> Result<StoredProvider> {
    let config = match serde_json::from_str(&r.1)? {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    Ok(StoredProvider {
        name: r.0,
        config,
        created_at: r.2,
        updated_at: r.3,
    })
}

type KeyRow = (String, String, String, String, String, String);

fn row_to_key(r: KeyRow) -> Result<StoredKey> {
    let data = match serde_json::from_str(&r.3)? {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    Ok(StoredKey {
        id: r.0,
        provider: r.1,
        name: r.2,
        data,
        created_at: r.4,
        updated_at: r.5,
    })
}

impl ConfigStore {
    pub async fn list_providers(&self) -> Result<Vec<StoredProvider>> {
        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT name, config, created_at, updated_at FROM config_providers ORDER BY name",
        )
        .fetch_all(self.pool())
        .await?;
        rows.into_iter().map(row_to_provider).collect()
    }

    pub async fn get_provider(&self, name: &str) -> Result<Option<StoredProvider>> {
        let row: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT name, config, created_at, updated_at FROM config_providers WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(self.pool())
        .await?;
        row.map(row_to_provider).transpose()
    }

    /// Create a provider. Fails with `Conflict` when it already exists.
    pub async fn insert_provider(&self, name: &str, config: &Map<String, Value>) -> Result<()> {
        if self.get_provider(name).await?.is_some() {
            return Err(StoreError::Conflict(format!(
                "Provider {name} already exists"
            )));
        }
        self.upsert_provider(name, config).await
    }

    pub async fn upsert_provider(&self, name: &str, config: &Map<String, Value>) -> Result<()> {
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO config_providers (name, config, created_at, updated_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET config = excluded.config, updated_at = excluded.updated_at",
        )
        .bind(name)
        .bind(serde_json::to_string(config)?)
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Delete a provider and its keys. Returns false when it did not exist.
    pub async fn delete_provider(&self, name: &str) -> Result<bool> {
        sqlx::query("DELETE FROM config_keys WHERE provider = ?")
            .bind(name)
            .execute(self.pool())
            .await?;
        let r = sqlx::query("DELETE FROM config_providers WHERE name = ?")
            .bind(name)
            .execute(self.pool())
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Keys of one provider (or all), in insertion order.
    pub async fn list_keys(&self, provider: Option<&str>) -> Result<Vec<StoredKey>> {
        let rows: Vec<KeyRow> =
            match provider {
                Some(p) => sqlx::query_as(
                    "SELECT key_id, provider, name, data, created_at, updated_at FROM config_keys
                     WHERE provider = ? ORDER BY position, created_at",
                )
                .bind(p)
                .fetch_all(self.pool())
                .await?,
                None => sqlx::query_as(
                    "SELECT key_id, provider, name, data, created_at, updated_at FROM config_keys
                     ORDER BY provider, position, created_at",
                )
                .fetch_all(self.pool())
                .await?,
            };
        rows.into_iter().map(row_to_key).collect()
    }

    pub async fn get_key(&self, provider: &str, key_id: &str) -> Result<Option<StoredKey>> {
        let row: Option<KeyRow> = sqlx::query_as(
            "SELECT key_id, provider, name, data, created_at, updated_at FROM config_keys
             WHERE provider = ? AND key_id = ?",
        )
        .bind(provider)
        .bind(key_id)
        .fetch_optional(self.pool())
        .await?;
        row.map(row_to_key).transpose()
    }

    async fn key_name_taken(&self, name: &str, except_id: Option<&str>) -> Result<bool> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT key_id FROM config_keys WHERE name = ?")
                .bind(name)
                .fetch_optional(self.pool())
                .await?;
        Ok(row.is_some_and(|(id,)| Some(id.as_str()) != except_id))
    }

    /// Insert a key (`data` must carry `id` and `name`). Names are unique across providers.
    pub async fn insert_key(&self, provider: &str, data: &Map<String, Value>) -> Result<StoredKey> {
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let name = data
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            return Err(StoreError::Invalid("key name is required".into()));
        }
        if self.get_provider(provider).await?.is_none() {
            return Err(StoreError::NotFound(format!("provider {provider}")));
        }
        if self.key_name_taken(&name, None).await? {
            return Err(StoreError::Conflict(
                "API key names must be unique across providers. Choose a different name".into(),
            ));
        }
        let (pos,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM config_keys WHERE provider = ?",
        )
        .bind(provider)
        .fetch_one(self.pool())
        .await?;
        let mut data = data.clone();
        data.insert("id".into(), json!(id));
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO config_keys (key_id, provider, name, position, data, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(provider)
        .bind(&name)
        .bind(pos)
        .bind(serde_json::to_string(&data)?)
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(d) if d.is_unique_violation() => {
                StoreError::Conflict(format!("key {id} already exists"))
            }
            _ => StoreError::Db(e),
        })?;
        Ok(StoredKey {
            id,
            provider: provider.into(),
            name,
            data,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub async fn update_key(
        &self,
        provider: &str,
        key_id: &str,
        data: &Map<String, Value>,
    ) -> Result<StoredKey> {
        let existing = self
            .get_key(provider, key_id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("key {key_id}")))?;
        let mut data = data.clone();
        data.insert("id".into(), json!(key_id));
        let name = data
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or(existing.name.clone());
        data.insert("name".into(), json!(name));
        if self.key_name_taken(&name, Some(key_id)).await? {
            return Err(StoreError::Conflict(
                "API key names must be unique across providers. Choose a different name".into(),
            ));
        }
        let now = now_rfc3339();
        sqlx::query("UPDATE config_keys SET name = ?, data = ?, updated_at = ? WHERE key_id = ?")
            .bind(&name)
            .bind(serde_json::to_string(&data)?)
            .bind(&now)
            .bind(key_id)
            .execute(self.pool())
            .await?;
        Ok(StoredKey {
            id: key_id.into(),
            provider: provider.into(),
            name,
            data,
            created_at: existing.created_at,
            updated_at: now,
        })
    }

    pub async fn delete_key(&self, provider: &str, key_id: &str) -> Result<bool> {
        let r = sqlx::query("DELETE FROM config_keys WHERE provider = ? AND key_id = ?")
            .bind(provider)
            .bind(key_id)
            .execute(self.pool())
            .await?;
        Ok(r.rows_affected() > 0)
    }
}

/// The built-in Ngila provider: routing and guardrails ask its Ngila-Judge
/// model by default (`ngila/ngila-judge`), so it is always configured and
/// cannot be deleted.
pub const NGILA_PROVIDER: &str = "ngila";
/// Its key: reads `env.NGILA_API_KEY` until a key is pasted in.
pub const NGILA_KEY_ID: &str = "ngila-api-key";
pub const NGILA_KEY_ENV: &str = "env.NGILA_API_KEY";

impl ConfigStore {
    /// Add the Ngila provider, with a key reading `env.NGILA_API_KEY`, when
    /// it is missing. Returns whether it was added.
    pub async fn ensure_ngila_provider(&self) -> Result<bool> {
        let _w = self.write_lock.lock().await;
        if self.get_provider(NGILA_PROVIDER).await?.is_some() {
            return Ok(false);
        }
        let mut cfg = Map::new();
        cfg.insert("network_config".into(), default_network_config());
        cfg.insert("concurrency_and_buffer_size".into(), default_concurrency());
        self.upsert_provider(NGILA_PROVIDER, &cfg).await?;
        let mut key = Map::new();
        key.insert("id".into(), json!(NGILA_KEY_ID));
        key.insert("name".into(), json!("Ngila API key"));
        key.insert("value".into(), json!(NGILA_KEY_ENV));
        key.insert("models".into(), json!([]));
        key.insert("weight".into(), json!(1.0));
        key.insert("enabled".into(), json!(true));
        if self.key_name_taken("Ngila API key", None).await? {
            key.insert(
                "name".into(),
                json!(format!(
                    "Ngila API key {}",
                    &uuid::Uuid::new_v4().simple().to_string()[..6]
                )),
            );
        }
        self.insert_key(NGILA_PROVIDER, &key).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn provider_and_key_crud() {
        let s = super::super::test_store().await;
        let cfg = json!({"network_config": {"base_url": "http://x/v1", "extra_headers": {"X-A": {"value": "", "ref": "env.HOME", "type": "env"}}}});
        let cfg = normalize_provider_config(cfg.as_object().unwrap());
        assert_eq!(cfg["network_config"]["extra_headers"]["X-A"], "env.HOME");
        s.insert_provider("openai", &cfg).await.unwrap();
        assert!(matches!(
            s.insert_provider("openai", &cfg).await,
            Err(StoreError::Conflict(_))
        ));
        let k = normalize_key(
            &json!({"name": "k1", "value": "sk-abcdefghijklmnop", "models": ["gpt-4o"], "weight": 1}),
            None,
        );
        let k = s.insert_key("openai", &k).await.unwrap();
        let red = redact_key(&k);
        assert_eq!(red["value"]["value"], format!("sk-a{}mnop", "*".repeat(24)));
        // Update with the redacted value keeps the stored secret.
        let upd = normalize_key(&red, Some(&k));
        assert_eq!(upd["value"], "sk-abcdefghijklmnop");
        let k2 = s.update_key("openai", &k.id, &upd).await.unwrap();
        assert_eq!(k2.data["value"], "sk-abcdefghijklmnop");
        // Names are unique across providers.
        s.insert_provider("anthropic", &Map::new()).await.unwrap();
        assert!(matches!(
            s.insert_key(
                "anthropic",
                &normalize_key(&json!({"name": "k1", "value": "x"}), None)
            )
            .await,
            Err(StoreError::Conflict(_))
        ));
        let p = s.get_provider("openai").await.unwrap().unwrap();
        let eng = engine_config(&p, &s.list_keys(Some("openai")).await.unwrap());
        assert_eq!(eng["keys"][0]["value"], "sk-abcdefghijklmnop");
        assert_eq!(eng["network_config"]["base_url"], "http://x/v1");
        assert!(eng["network_config"]["extra_headers"]["X-A"].is_string());
        let resp = provider_response(&p, "active");
        assert_eq!(
            resp["network_config"]["default_request_timeout_in_seconds"],
            300
        );
        assert_eq!(resp["concurrency_and_buffer_size"]["concurrency"], 1000);
        assert_eq!(resp["network_config"]["extra_headers"]["X-A"], "env.HOME");
        assert!(s.delete_provider("openai").await.unwrap());
        assert!(s.list_keys(Some("openai")).await.unwrap().is_empty());
    }
}
