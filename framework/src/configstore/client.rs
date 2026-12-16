//! Client config (the `client` section of config.json, `client_config` in the
//! API) and framework config, with Bifrost's defaults.

use serde_json::{Map, Value, json};

use super::{ConfigStore, Result};

/// Bifrost's default client config (`DefaultClientConfig` / UI `DefaultCoreConfig`).
pub fn defaults() -> Value {
    let mut v = json!({
        "drop_excess_requests": false,
        "initial_pool_size": 1000,
        "prometheus_labels": [],
        "enable_logging": true,
        "disable_content_logging": false,
        "retain_content_in_object_storage": false,
        "allow_per_request_content_storage_override": false,
        "allow_per_request_raw_override": false,
        "allow_direct_keys": false,
        "vk_rotation_cooldown": 0,
        "disable_db_pings_in_health": false,
        "dump_errors_in_console_logs": false,
        "log_retention_days": 365,
        "enforce_governance_header": false,
        "enforce_auth_on_inference": false,
        "dual_credential_conflict_behavior": "prefer_idp",
        "extra_fields_placement": "body",
        "allowed_origins": [],
        "allowed_headers": [],
        "max_request_body_size_mb": 100,
        "compat": {
            "convert_text_to_chat": false,
            "convert_chat_to_responses": false,
            "should_drop_params": false,
            "should_convert_params": false,
            "azure_deepseek": false,
            "force_reasoning_only_models_to_responses": true,
            "convert_decision_to_responses": false
        },
        "mcp_agent_depth": 10,
        "mcp_tool_execution_timeout": 30,
        "mcp_code_mode_binding_level": "server",
        "mcp_tool_sync_interval": 10,
        "mcp_disable_auto_tool_inject": false,
        "mcp_max_instructions_per_client": 0,
        "mcp_max_instructions_total": 0,
        "mcp_enable_temp_token_auth": false,
        "async_job_result_ttl": 3600,
        "required_headers": [],
        "logging_headers": [],
        "whitelisted_routes": [],
        "hide_deleted_virtual_keys_in_filters": false,
        "delete_expired_virtual_keys": false,
        "enforce_vk_object_ownership": true,
        "hidden_request_types": [],
        "routing_chain_max_depth": 10,
        "header_filter_config": { "allowlist": [], "denylist": [] }
    });
    // The gateway's System-1 model: signals, new system-one guardrails and
    // new decision routers use it.
    v["system_one"] = json!({ "default_model": "ngila/ngila-judge" });
    // Routing state and admission (vLLM Semantic Router port, P3b): all off.
    v["responses_store"] = json!({ "enabled": false, "ttl_seconds": 2_592_000 });
    v["session_routing"] = json!({
        "enabled": false,
        "switch_margin": 0.05,
        "stay_bias": 0.1,
        "idle_timeout_seconds": 300
    });
    v["context_admission"] = json!({ "enabled": false, "margin": 0.3 });
    v
}

/// Default framework config (pricing catalog settings).
pub fn framework_defaults() -> Value {
    json!({
        "id": 1,
        "pricing_url": "",
        "pricing_sync_interval": 86400,
        "model_parameters_url": "",
        "live_models_sync_interval": 3600
    })
}

/// Deep-merge `patch` onto `base` (objects merge, everything else replaces).
pub fn merge(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                match b.get_mut(k) {
                    Some(existing) if existing.is_object() && v.is_object() => merge(existing, v),
                    _ => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (b, p) => *b = p.clone(),
    }
}

pub fn merge_defaults(stored: Option<&Value>) -> Value {
    let mut out = defaults();
    if let Some(s) = stored {
        merge(&mut out, s);
    }
    out
}

/// Strip keys whose value is null (so a partial update cannot null out defaults).
fn without_nulls(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), without_nulls(v)))
                .collect::<Map<_, _>>(),
        ),
        other => other.clone(),
    }
}

impl ConfigStore {
    /// Stored client-config overrides merged on defaults (from the DB, not the cache).
    pub async fn get_client_config(&self) -> Result<Value> {
        Ok(merge_defaults(self.kv_get("client_config").await?.as_ref()))
    }

    /// Merge `patch` into the stored client config and refresh the cache.
    pub async fn update_client_config(&self, patch: &Value) -> Result<Value> {
        let mut stored = self
            .kv_get("client_config")
            .await?
            .unwrap_or_else(|| json!({}));
        merge(&mut stored, &without_nulls(patch));
        self.kv_set("client_config", &stored).await?;
        self.refresh_caches().await?;
        Ok(self.client_config().as_ref().clone())
    }

    pub async fn get_framework_config(&self) -> Result<Value> {
        let mut out = framework_defaults();
        if let Some(s) = self.kv_get("framework_config").await? {
            merge(&mut out, &s);
        }
        Ok(out)
    }

    pub async fn update_framework_config(&self, patch: &Value) -> Result<()> {
        let mut stored = self
            .kv_get("framework_config")
            .await?
            .unwrap_or_else(|| json!({}));
        merge(&mut stored, &without_nulls(patch));
        self.kv_set("framework_config", &stored).await
    }

    /// Free-form UI metadata blob (`POST /api/config/metadata`); null values delete keys.
    pub async fn get_client_metadata(&self) -> Result<Map<String, Value>> {
        Ok(match self.kv_get("client_metadata").await? {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        })
    }

    pub async fn patch_client_metadata(&self, patch: &Map<String, Value>) -> Result<()> {
        let mut cur = Value::Object(self.get_client_metadata().await?);
        apply_metadata_patch(&mut cur, patch);
        self.kv_set("client_metadata", &cur).await
    }
}

fn apply_metadata_patch(target: &mut Value, patch: &Map<String, Value>) {
    let Value::Object(t) = target else { return };
    for (k, v) in patch {
        match v {
            Value::Null => {
                t.remove(k);
            }
            Value::Object(p) if t.get(k).is_some_and(Value::is_object) => {
                apply_metadata_patch(t.get_mut(k).unwrap(), p);
            }
            other => {
                t.insert(k.clone(), other.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn client_config_merge_and_cache() {
        let s = super::super::test_store().await;
        assert_eq!(s.client_config()["initial_pool_size"], 1000);
        s.update_client_config(
            &json!({"initial_pool_size": 50, "compat": {"should_drop_params": true}}),
        )
        .await
        .unwrap();
        // Bifrost #11103: an unrelated patch must preserve required headers.
        s.update_client_config(&json!({"required_headers":["x-tenant"]}))
            .await
            .unwrap();
        s.update_client_config(&json!({"initial_pool_size":50}))
            .await
            .unwrap();
        let c = s.client_config();
        assert_eq!(c["required_headers"], json!(["x-tenant"]));
        assert_eq!(c["initial_pool_size"], 50);
        assert_eq!(c["compat"]["should_drop_params"], true);
        assert_eq!(
            c["compat"]["force_reasoning_only_models_to_responses"],
            true
        );
        assert_eq!(c["max_request_body_size_mb"], 100);
    }

    #[tokio::test]
    async fn metadata_patch() {
        let s = super::super::test_store().await;
        let p = json!({"a": 1, "b": {"c": 2}});
        s.patch_client_metadata(p.as_object().unwrap())
            .await
            .unwrap();
        let p = json!({"a": null, "b": {"d": 3}});
        s.patch_client_metadata(p.as_object().unwrap())
            .await
            .unwrap();
        assert_eq!(
            Value::Object(s.get_client_metadata().await.unwrap()),
            json!({"b": {"c": 2, "d": 3}})
        );
    }
}
