//! HTTP API shapes (camelCase, as the Bifrost docs show) and conversions to
//! the config model.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{ApplyTo, EvaluationMode, OutputMode, ProfileConfig, RuleConfig, Target};

/// Rule as exchanged on `/api/guardrails/rules`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RuleDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    #[serde(
        default,
        alias = "cel_expression",
        skip_serializing_if = "Option::is_none"
    )]
    pub cel_expression: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<Value>,
    #[serde(default, alias = "apply_to", skip_serializing_if = "Option::is_none")]
    pub apply_to: Option<ApplyTo>,
    #[serde(
        default,
        alias = "sampling_rate",
        skip_serializing_if = "Option::is_none"
    )]
    pub sampling_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(
        default,
        alias = "send_all_conversation_turns",
        skip_serializing_if = "Option::is_none"
    )]
    pub send_all_conversation_turns: Option<bool>,
    #[serde(
        default,
        alias = "max_turns_to_send",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_turns_to_send: Option<u32>,
    #[serde(
        default,
        alias = "evaluation_mode",
        skip_serializing_if = "Option::is_none"
    )]
    pub evaluation_mode: Option<EvaluationMode>,
    #[serde(
        default,
        alias = "output_mode",
        skip_serializing_if = "Option::is_none"
    )]
    pub output_mode: Option<OutputMode>,
    #[serde(
        default,
        alias = "stream_replay_event_interval_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub stream_replay_event_interval_ms: Option<u32>,
    /// `"<provider>:<id>"` references in execution order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_guardrail_profiles: Option<Vec<String>>,
    /// Alternative to `selectedGuardrailProfiles`: bare ids.
    #[serde(
        default,
        alias = "provider_config_ids",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_config_ids: Option<Vec<i64>>,
}

/// Parse `"regex:1"` / `"1"` references to profile ids.
pub fn parse_profile_refs(refs: &[String], profiles: &[ProfileConfig]) -> Result<Vec<i64>, String> {
    refs.iter()
        .map(|r| {
            let (kind, id) = match r.rsplit_once(':') {
                Some((k, i)) => (Some(k), i),
                None => (None, r.as_str()),
            };
            let id: i64 = id
                .trim()
                .parse()
                .map_err(|_| format!("invalid profile reference '{r}'"))?;
            if let Some(k) = kind {
                match profiles.iter().find(|p| p.id == id) {
                    Some(p) if p.provider_name != k => {
                        return Err(format!(
                            "profile {id} is a '{}' profile, not '{k}'",
                            p.provider_name
                        ));
                    }
                    _ => {}
                }
            }
            Ok(id)
        })
        .collect()
}

impl RuleDto {
    pub fn into_config(self, profiles: &[ProfileConfig]) -> Result<RuleConfig, String> {
        let ids = match (&self.selected_guardrail_profiles, &self.provider_config_ids) {
            (Some(refs), _) => parse_profile_refs(refs, profiles)?,
            (None, Some(ids)) => ids.clone(),
            (None, None) => vec![],
        };
        Ok(RuleConfig {
            id: self.id.unwrap_or(0),
            name: self.name,
            description: self.description,
            enabled: self.enabled.unwrap_or(true),
            target: self.target.unwrap_or_default(),
            cel_expression: self.cel_expression.unwrap_or_else(|| "true".into()),
            query: self.query,
            apply_to: self.apply_to.unwrap_or_default(),
            sampling_rate: self.sampling_rate,
            timeout: self.timeout,
            send_all_conversation_turns: self.send_all_conversation_turns,
            max_turns_to_send: self.max_turns_to_send,
            evaluation_mode: self.evaluation_mode.unwrap_or_default(),
            output_mode: self.output_mode.unwrap_or_default(),
            stream_replay_event_interval_ms: self.stream_replay_event_interval_ms,
            provider_config_ids: ids,
            // Policy settings: the management API's rules do not carry them.
            timeout_ms: None,
            soft_block_llm: false,
        })
    }

    pub fn from_config(r: &RuleConfig, profiles: &[ProfileConfig]) -> Self {
        let refs = r
            .provider_config_ids
            .iter()
            .map(|id| match profiles.iter().find(|p| p.id == *id) {
                Some(p) => p.reference(),
                None => id.to_string(),
            })
            .collect();
        Self {
            id: Some(r.id),
            name: r.name.clone(),
            description: r.description.clone(),
            enabled: Some(r.enabled),
            target: Some(r.target),
            cel_expression: Some(r.cel_expression.clone()),
            query: r.query.clone(),
            apply_to: Some(r.apply_to),
            sampling_rate: Some(r.sampling_rate.unwrap_or(100)),
            timeout: Some(r.timeout.unwrap_or(60)),
            send_all_conversation_turns: r.send_all_conversation_turns,
            max_turns_to_send: r.max_turns_to_send,
            evaluation_mode: Some(r.evaluation_mode),
            output_mode: Some(r.output_mode),
            stream_replay_event_interval_ms: r.stream_replay_event_interval_ms,
            selected_guardrail_profiles: Some(refs),
            provider_config_ids: Some(r.provider_config_ids.clone()),
        }
    }
}

/// Profile body on `/api/guardrails/{provider}` (Bifrost) and
/// `/api/guardrails/providers` (flat, with `providerName`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(
        default,
        alias = "provider_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_name: Option<String>,
    #[serde(
        default,
        alias = "policyName",
        alias = "policy_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Map<String, Value>>,
}

impl ProfileDto {
    pub fn into_config(self, provider: &str) -> ProfileConfig {
        ProfileConfig {
            id: self.id.unwrap_or(0),
            provider_name: provider.to_string(),
            policy_name: self.name.unwrap_or_default(),
            enabled: self.enabled.unwrap_or(true),
            timeout: self.timeout,
            config: self.config.unwrap_or_default(),
        }
    }

    pub fn from_config(p: &ProfileConfig) -> Self {
        Self {
            id: Some(p.id),
            provider_name: Some(p.provider_name.clone()),
            name: Some(p.policy_name.clone()),
            enabled: Some(p.enabled),
            timeout: p.timeout,
            config: Some(redact_secrets(&p.config)),
        }
    }
}

/// Hide literal API keys in responses (env references are shown as-is).
fn redact_secrets(cfg: &Map<String, Value>) -> Map<String, Value> {
    cfg.iter()
        .map(|(k, v)| {
            let secret = k.contains("api_key") || k.contains("secret") || k == "token";
            match v {
                Value::String(s) if secret && !s.starts_with("env.") && !s.is_empty() => {
                    (k.clone(), json!("********"))
                }
                _ => (k.clone(), v.clone()),
            }
        })
        .collect()
}

/// Profile in the `config.json` (snake_case) shape, secrets masked. Used by
/// `/api/guardrails/providers` (what the Console reads).
pub fn profile_json(p: &ProfileConfig) -> Value {
    let mut p = p.clone();
    p.config = redact_secrets(&p.config);
    serde_json::to_value(p).unwrap_or_default()
}

/// Bifrost list item: `{id, name, enabled, timeout?, config, ...config}`.
pub fn bifrost_profile_item(p: &ProfileConfig) -> Value {
    let cfg = redact_secrets(&p.config);
    let mut m = Map::new();
    for (k, v) in &cfg {
        m.insert(k.clone(), v.clone());
    }
    m.insert("id".into(), json!(p.id));
    m.insert("name".into(), json!(p.policy_name));
    m.insert("enabled".into(), json!(p.enabled));
    if let Some(t) = p.timeout {
        m.insert("timeout".into(), json!(t));
    }
    m.insert("provider_name".into(), json!(p.provider_name));
    m.insert("config".into(), Value::Object(cfg));
    Value::Object(m)
}

/// `GET /api/guardrails`: profiles grouped by provider.
pub fn grouped_profiles(profiles: &[ProfileConfig]) -> Value {
    let groups: Vec<Value> = crate::config::PROVIDER_NAMES
        .iter()
        .map(|name| {
            json!({
                "name": name,
                "configs": profiles
                    .iter()
                    .filter(|p| p.provider_name == *name)
                    .map(bifrost_profile_item)
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    Value::Array(groups)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profiles() -> Vec<ProfileConfig> {
        vec![
            ProfileConfig {
                id: 1,
                provider_name: "regex".into(),
                policy_name: "pii".into(),
                enabled: true,
                timeout: None,
                config: Map::new(),
            },
            ProfileConfig {
                id: 2,
                provider_name: "openguardrails".into(),
                policy_name: "s1-flash".into(),
                enabled: true,
                timeout: None,
                config: json!({"api_key": "sk-literal", "guardrails": []})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        ]
    }

    #[test]
    fn bifrost_rule_body_roundtrip() {
        let body = json!({
            "name": "Protect GitHub issue creation",
            "enabled": true,
            "target": "mcp",
            "celExpression": "mcp_client == \"github\"",
            "applyTo": "input",
            "samplingRate": 100,
            "timeout": 5000,
            "selectedGuardrailProfiles": ["regex:1", "openguardrails:2"]
        });
        let dto: RuleDto = serde_json::from_value(body).unwrap();
        let cfg = dto.into_config(&profiles()).unwrap();
        assert_eq!(cfg.provider_config_ids, vec![1, 2]);
        assert_eq!(cfg.target, Target::Mcp);
        let back = serde_json::to_value(RuleDto::from_config(&cfg, &profiles())).unwrap();
        assert_eq!(
            back["selectedGuardrailProfiles"],
            json!(["regex:1", "openguardrails:2"])
        );
        assert_eq!(back["celExpression"], json!("mcp_client == \"github\""));

        let bad: RuleDto = serde_json::from_value(
            json!({"name": "x", "selectedGuardrailProfiles": ["secrets:1"]}),
        )
        .unwrap();
        assert!(bad.into_config(&profiles()).is_err());
    }

    #[test]
    fn profile_shapes_hide_literal_keys() {
        let item = bifrost_profile_item(&profiles()[1]);
        assert_eq!(item["api_key"], json!("********"));
        assert_eq!(item["name"], json!("s1-flash"));
        let groups = grouped_profiles(&profiles());
        assert_eq!(groups[0]["name"], json!("regex"));
        assert_eq!(groups[0]["configs"][0]["id"], json!(1));
    }
}
