//! Governance for relay calls (Bifrost `plugins/governance/relays.go`).
//!
//! Pre-hook: resolve the virtual key like an LLM request (unknown → 401,
//! inactive/expired → 403, missing while `enforce_governance_header` → 401),
//! refuse a relay the key holds no `relay_grants` entry for (403
//! `relay_blocked`), then check the key's, team's and customer's budgets and
//! rate limits and count one request. Provider configs, model configs and
//! routing rules never apply: a relay has no provider or model.
//! A call without a virtual key is unrestricted. A call that names a project
//! (`x-ogr-project-id` / `-name`, Enterprise) is scoped to it: its relay
//! grants compose with the key's per the project's access rule, and its
//! accounting mode picks the budgets charged.
//!
//! Post-hook: charge a counted call's cost to the same budgets.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use ogr_framework::configstore::ConfigStore;
use ogr_governance::{Chain, Governance, decision};
use ogr_schemas::OgrError;
use serde_json::Value;

use crate::plugin::{RelayContext, RelayPlugin, RelayPreOutcome, RelayRequest, RelayResponse};

pub const RELAY_BLOCKED: &str = "relay_blocked";
const CHAIN_KEY: &str = "governance_relay_chain";

pub struct GovernanceRelayHook {
    governance: Arc<Governance>,
    store: Arc<ConfigStore>,
}

impl GovernanceRelayHook {
    pub fn new(governance: Arc<Governance>, store: Arc<ConfigStore>) -> Arc<Self> {
        Arc::new(Self { governance, store })
    }
}

fn refuse(status: u16, kind: &str, message: impl Into<String>) -> OgrError {
    OgrError::gateway(status, kind, message).with_code(kind)
}

/// Relay-scoped chain: holder budgets and rate limits only.
fn relay_chain(mut c: Chain) -> Chain {
    c.budgets
        .retain(|(level, _)| level != "model_config" && level != "provider_config");
    c.rate_limits
        .retain(|(level, _)| level != "model_config" && level != "provider_config");
    c
}

#[async_trait]
impl RelayPlugin for GovernanceRelayHook {
    fn name(&self) -> &str {
        ogr_governance::PLUGIN_NAME
    }

    async fn pre_relay_hook(
        &self,
        ctx: &mut RelayContext,
        req: &mut RelayRequest,
    ) -> anyhow::Result<RelayPreOutcome> {
        let vk = match ctx.virtual_key.clone() {
            Some(v) => match self.governance.find_virtual_key(&v) {
                Some(vk) => Some(vk),
                None => {
                    return Ok(RelayPreOutcome::Deny(refuse(
                        401,
                        decision::ACCESS_NOT_FOUND,
                        "virtual key not found",
                    )));
                }
            },
            None => {
                let enforce = self
                    .store
                    .client_config()
                    .get("enforce_governance_header")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if enforce {
                    return Ok(RelayPreOutcome::Deny(refuse(
                        401,
                        decision::ACCESS_NOT_FOUND,
                        "virtual key is required: set the x-ogr-vk header or Authorization: Bearer sk-ogr-…",
                    )));
                }
                None
            }
        };
        if let Some(vk) = &vk {
            if !vk.is_active {
                return Ok(RelayPreOutcome::Deny(refuse(
                    403,
                    decision::ACCESS_BLOCKED,
                    "virtual key is inactive",
                )));
            }
            if vk.is_expired(Utc::now()) {
                return Ok(RelayPreOutcome::Deny(refuse(
                    403,
                    decision::ACCESS_BLOCKED,
                    "virtual key has expired",
                )));
            }
            ctx.virtual_key_id = Some(vk.id.clone());
            ctx.virtual_key_name = Some(vk.name.clone());
            ctx.team_id = vk.team_id.clone();
            ctx.customer_id = vk.customer_id.clone();
        }
        // Without a key the caller is unrestricted.
        let granted = vk.as_ref().is_none_or(|vk| {
            vk.relay_grants.iter().any(|g| {
                g.get("relay_name").and_then(Value::as_str) == Some(req.relay_name.as_str())
            })
        });
        let own = vk
            .as_ref()
            .map(|vk| relay_chain(self.governance.chain(Some(&vk.id), None, "")))
            .unwrap_or_default();
        // A project the call names (Enterprise) composes its relay grants and
        // decides whose budgets are charged.
        let scoped = match self.governance.relay_project(
            &ctx.gateway_headers,
            vk.as_ref(),
            &req.relay_name,
            granted,
            own.clone(),
        ) {
            Ok(s) => s,
            Err(e) => return Ok(RelayPreOutcome::Deny(e)),
        };
        let chain = match scoped {
            Some(scope) => {
                ctx.values
                    .insert("project_id".into(), Value::from(scope.project_id));
                ctx.values
                    .insert("project_name".into(), Value::from(scope.project_name));
                scope.chain
            }
            None if vk.is_none() => return Ok(RelayPreOutcome::Continue),
            None if !granted => {
                return Ok(RelayPreOutcome::Deny(refuse(
                    403,
                    RELAY_BLOCKED,
                    format!("Relay '{}' is not allowed", req.relay_name),
                )));
            }
            None => own,
        };
        ctx.budget_ids = chain.budgets.iter().map(|(_, id)| id.clone()).collect();
        ctx.rate_limit_ids = chain.rate_limits.iter().map(|(_, id)| id.clone()).collect();
        if let Err(e) = self.governance.admit(&chain) {
            return Ok(RelayPreOutcome::Deny(e));
        }
        ctx.values.insert(
            CHAIN_KEY.into(),
            serde_json::json!({ "budgets": chain.budgets, "rate_limits": chain.rate_limits }),
        );
        Ok(RelayPreOutcome::Continue)
    }

    async fn post_relay_hook(
        &self,
        ctx: &mut RelayContext,
        _req: &RelayRequest,
        resp: Option<&RelayResponse>,
        _err: Option<&OgrError>,
    ) -> anyhow::Result<()> {
        let Some(cost) = resp.and_then(|r| r.usage.as_ref()).map(|u| u.cost) else {
            return Ok(());
        };
        let Some(saved) = ctx.values.get(CHAIN_KEY) else {
            return Ok(());
        };
        let pairs = |k: &str| -> Vec<(String, String)> {
            serde_json::from_value(saved.get(k).cloned().unwrap_or_default()).unwrap_or_default()
        };
        let chain = Chain {
            budgets: pairs("budgets"),
            rate_limits: pairs("rate_limits"),
        };
        if cost > 0.0 {
            self.governance.charge(&chain, 0, cost);
        }
        Ok(())
    }
}
