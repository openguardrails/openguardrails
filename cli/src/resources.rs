//! Resource commands: `ogr <resource> <action>` mapped onto the management API.

use anyhow::{Result, bail};
use reqwest::Method;
use serde_json::Value;

use crate::client::{AuthKind, Client};

pub struct Resource {
    /// CLI name, e.g. `virtual-keys`.
    pub name: &'static str,
    pub about: &'static str,
    /// Collection path for list/create.
    pub collection: &'static str,
    /// Item path prefix for get/update/delete (`{id}` appended).
    pub item: &'static str,
    /// JSON field holding the list in the list response (None = whole body).
    pub list_field: Option<&'static str>,
    /// Extra item actions: (`action`, method, suffix appended to the item path).
    pub actions: &'static [(&'static str, &'static str, &'static str)],
    pub has_get: bool,
}

pub const RESOURCES: &[Resource] = &[
    Resource {
        name: "edge-devices",
        about: "Devices running the Edge agent (delete revokes one)",
        collection: "/api/edge/devices",
        item: "/api/edge/devices/",
        list_field: Some("devices"),
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "edge-tokens",
        about: "Edge enrollment tokens (the token is shown once, on create)",
        collection: "/api/edge/enrollment-tokens",
        item: "/api/edge/enrollment-tokens/",
        list_field: Some("enrollment_tokens"),
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "providers",
        about: "Model providers and their keys",
        collection: "/api/providers",
        item: "/api/providers/",
        list_field: Some("providers"),
        actions: &[("keys", "GET", "/keys")],
        has_get: true,
    },
    Resource {
        name: "virtual-keys",
        about: "Virtual keys (sk-ogr-…): access, budgets, rate limits",
        collection: "/api/governance/virtual-keys",
        item: "/api/governance/virtual-keys/",
        list_field: Some("virtual_keys"),
        actions: &[("rotate", "POST", "/rotate")],
        has_get: true,
    },
    Resource {
        name: "teams",
        about: "Teams (governance)",
        collection: "/api/governance/teams",
        item: "/api/governance/teams/",
        list_field: Some("teams"),
        actions: &[
            ("members", "GET", "/members"),
            ("add-member", "POST", "/members"),
            ("remove-member", "DELETE", "/members/{user}"),
            ("link-customer", "POST", "/customers"),
            ("unlink-customer", "DELETE", "/customers/{customer}"),
            ("access-profile", "GET", "/access-profile"),
            ("attach-profile", "POST", "/access-profile"),
            ("detach-profile", "DELETE", "/access-profile"),
            ("migrate-limits", "POST", "/access-profile/migrate"),
        ],
        has_get: true,
    },
    Resource {
        name: "users",
        about: "Users: role, teams, business units, access profiles (--query search=…)",
        collection: "/api/governance/users",
        item: "/api/governance/users/",
        list_field: Some("users"),
        actions: &[
            ("set-role", "PUT", "/role"),
            ("set-teams", "PUT", "/teams"),
            ("set-business-units", "PUT", "/business-units"),
            ("customers", "GET", "/customers"),
            ("virtual-keys", "GET", "/virtual-keys"),
            ("limits", "GET", "/limits"),
            ("access-profiles", "GET", "/access-profiles"),
            ("assign-profile", "POST", "/access-profiles"),
            ("remove-profile", "DELETE", "/access-profiles/{copy}"),
            ("projects", "GET", "/projects"),
        ],
        has_get: true,
    },
    Resource {
        name: "business-units",
        about: "Business units: members, customers, budgets and rate limit",
        collection: "/api/governance/business-units",
        item: "/api/governance/business-units/",
        list_field: Some("business_units"),
        actions: &[
            ("members", "GET", "/users"),
            ("add-member", "POST", "/users"),
            ("remove-member", "DELETE", "/users/{user}"),
            ("link-customer", "POST", "/customers"),
            ("unlink-customer", "DELETE", "/customers/{customer}"),
            ("access-profile", "GET", "/access-profile"),
            ("attach-profile", "POST", "/access-profile"),
            ("detach-profile", "DELETE", "/access-profile"),
            ("migrate-limits", "POST", "/access-profile/migrate"),
        ],
        has_get: true,
    },
    Resource {
        name: "projects",
        about: "Projects: per-request access and spend scopes; requests opt in with x-ogr-project-name",
        collection: "/api/governance/projects",
        item: "/api/governance/projects/",
        list_field: Some("projects"),
        actions: &[
            ("members", "GET", "/members"),
            ("add-members", "POST", "/members"),
            ("set-member-caps", "PUT", "/members/{member}"),
            ("remove-member", "DELETE", "/members/{member}"),
        ],
        has_get: true,
    },
    Resource {
        name: "access-profiles",
        about: "Access profiles: reusable providers/models, budgets, rate limits, MCP and relay access",
        collection: "/api/governance/access-profiles",
        item: "/api/governance/access-profiles/",
        list_field: Some("access_profiles"),
        actions: &[
            ("activate", "PUT", "/activate"),
            ("deactivate", "PUT", "/deactivate"),
            ("clone", "POST", "/clone"),
            ("propagate", "POST", "/propagate"),
            ("attach-roles", "POST", "/roles"),
            ("detach-role", "DELETE", "/roles/{role}"),
            ("versions", "GET", "/versions"),
        ],
        has_get: true,
    },
    Resource {
        name: "roles",
        about: "RBAC roles: permissions and data access scope",
        collection: "/api/governance/rbac/roles",
        item: "/api/governance/rbac/roles/",
        list_field: Some("roles"),
        actions: &[
            ("permissions", "GET", "/permissions"),
            ("set-permissions", "PUT", "/permissions"),
            ("duplicate", "POST", "/duplicate"),
        ],
        has_get: true,
    },
    Resource {
        name: "api-keys",
        about: "Personal API keys (ogr-ak-…, act as their user; shown once on create)",
        collection: "/api/governance/api-keys",
        item: "/api/governance/api-keys/",
        list_field: Some("api_keys"),
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "audit-logs",
        about: "Audit events (--query action=…)",
        collection: "/api/governance/audit-logs",
        item: "/api/governance/audit-logs/",
        list_field: Some("audit_logs"),
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "identity",
        about: "Identity provider: OIDC sign-in, mapping rules, SCIM token, preview/reconcile",
        collection: "/api/governance/identity",
        item: "/api/governance/identity/",
        list_field: None,
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "adaptive-routing",
        about: "Adaptive routing: `get`/`update` the settings (update sends every field), \
                `state` (providers and keys now), `holds`, `release` (--body '{\"provider\",\"key_id\",\"model\"}', \
                no body releases every hold), `dashboard`",
        collection: "/api/adaptive-routing/config",
        item: "/api/adaptive-routing/config",
        list_field: None,
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "adaptive-incidents",
        about: "Adaptive routing incidents: list (--query status=… provider=… sort=attention|newest|longest from=<ms>), get <id>",
        collection: "/api/adaptive-routing/incidents",
        item: "/api/adaptive-routing/incidents/",
        list_field: Some("incidents"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "cluster",
        about: "Clustering: status, nodes, diagnostics (run probes peers), config",
        collection: "/api/cluster/status",
        item: "/api/cluster/",
        list_field: None,
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "responses-store",
        about: "Responses store (local previous_response_id; settings: client_config.responses_store): \
                `status` (enabled, ttl, stored, expired), `clear --yes` forgets every stored response",
        collection: "/api/responses/store",
        item: "/api/responses/store",
        list_field: None,
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "customers",
        about: "Customers (governance)",
        collection: "/api/governance/customers",
        item: "/api/governance/customers/",
        list_field: Some("customers"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "routing-rules",
        about: "Routing rules: CEL conditions that pick provider/model/fallbacks (variables include signals.<name>, content facts \
                such as last_user_text and failed_tool_results, and text functions bm25/ngram/keyword_count/keyword_density/stems); \
                `test --body '{\"model\": \"gpt-4o\", \"text\": \"…\"}'` shows the route, signals and trace without sending",
        collection: "/api/routing/rules",
        item: "/api/routing/rules/",
        list_field: Some("rules"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "signals",
        about: "Signals: named System-1 questions routing rules read as signals.<name> (signals.<name>_p = probability). \
                question.type predicate|choice|score|set; a set is a list of labels (\"tools\" in signals.needs, signals.needs_p[\"tools\"]), \
                asked as one yes/no question per label (same call): labels whose probability reaches threshold (default 0.5), at most max_selected. \
                `create --preset complexity|domain|needs_reasoning|needs_tools|needs|sensitive_data|language|reask|jailbreak|pii|safety` starts from a preset \
                (from vLLM Semantic Router: subject|fact_check|user_feedback|turn_relation|modality|refusal), \
                `presets` lists them, `test <name> --body '{\"text\": \"…\"}'` asks one about a sample (not charged); \
                stage response asks a signal about the model's answer (refusal is one; test it with {\"text\", \"answer\"}); \
                a signal without model uses the System-1 model (client_config.system_one.default_model)",
        collection: "/api/routing/signals",
        item: "/api/routing/signals/",
        list_field: Some("signals"),
        actions: &[("test", "POST", "/test")],
        has_get: true,
    },
    Resource {
        name: "projections",
        about: "Projections: weighted scores of signals, CEL values and other projections with named bands, or a partition's \
                winner; routing rules read them as projections.<name>, projections.<band> and projections.<band>_p \
                (`ogr import vllm-sr` creates them from a vLLM Semantic Router config)",
        collection: "/api/routing/projections",
        item: "/api/routing/projections/",
        list_field: Some("projections"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "routing-learning",
        about: "Router learning (Thompson sampling over outcomes) per routing rule with two or more targets or targets / \
                multi_factor model router: `list` shows each subject (rule:<id> | router:<id>) with its mode and per-candidate \
                counts, `get <subject>` adds its latest outcomes, `update <subject> --body '{\"mode\": \"observe\"}'` \
                (off | observe: log what it would pick | enforce: pick; also min_samples, prior_weight, half_life_hours, \
                cost_weight, auto_outcomes, ask_feedback), `delete <subject> --yes` forgets its counts",
        collection: "/api/routing/learning",
        item: "/api/routing/learning/",
        list_field: Some("subjects"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "routing-outcomes",
        about: "Outcomes of requests, for router learning: `create --body '{\"log_id\": \"<request log id>\", \
                \"outcome\": \"success\"}'` (or failure, or \"score\": 0..1; optional reason), one per request; \
                `list --query subject=rule:<id>`, `get <log_id>`. Run it on the node that served the request",
        collection: "/api/routing/outcomes",
        item: "/api/routing/outcomes/",
        list_field: Some("outcomes"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "pricing-overrides",
        about: "Custom pricing: scoped per-model price patches",
        collection: "/api/governance/pricing-overrides",
        item: "/api/governance/pricing-overrides/",
        list_field: Some("pricing_overrides"),
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "model-catalog",
        about: "Models of the configured providers with datasheet prices and limits (--query provider=… query=…)",
        collection: "/api/models/details",
        item: "/api/models/details/",
        list_field: Some("models"),
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "datasheet",
        about: "Datasheet editor: list entries (--query provider=… query=… overridden_only=true), \
                `create` saves an override ({provider, model, mode, pricing_patch, params_patch, is_custom}), \
                `delete <override-id>`, `sync` re-fetches the pricing datasheet",
        collection: "/api/models/datasheet",
        item: "/api/models/datasheet/overrides/",
        list_field: Some("entries"),
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "complexity-router",
        about: "Complexity router config: `list` shows it, `update` replaces it (no id), `status`, `reset`",
        collection: "/api/routing/complexity-analyzer-config",
        item: "/api/routing/complexity-analyzer-config",
        list_field: None,
        actions: &[],
        has_get: false,
    },
    Resource {
        name: "model-routers",
        about: "Model routers: classify each request by complexity and send each tier to its own model, or choose among \
                candidates [{provider, model, description, quality}]: classifier targets (the System-1 model picks by description), \
                multi_factor (quality, cost, latency, load) or escalate (cheap model first, the next when the System-1 check of the \
                answer fails). `create --preset escalate|targets|multi_factor` starts from a preset, `presets` lists them; \
                `targets`/`routing` <id> save the tiers' models (or candidates; `targets` takes {targets:[...]} or the bare array) and which requests it takes (a new router is off), \
                `classify` <id> tests it on {inputs:[{text, expected_tier}]}, `status`, `reset`",
        collection: "/api/routing/model-routers",
        item: "/api/routing/model-routers/",
        list_field: Some("routers"),
        actions: &[
            ("targets", "PUT", "/targets"),
            ("routing", "PUT", "/routing"),
            ("classify", "POST", "/classify"),
            ("status", "GET", "/status"),
            ("reset", "POST", "/reset"),
        ],
        has_get: true,
    },
    Resource {
        name: "guardrail-policies",
        about: "Guardrail policies: what to detect, where (apply_to) and what to do (action); \
                `create` saves by name (replaces the policy of that name), ids are names",
        collection: "/api/guardrails/policies",
        item: "/api/guardrails/policies/",
        list_field: Some("policies"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "guardrail-findings",
        about: "What the guardrails blocked, let through by an exception, asked about or had Ngila answer: original text, \
                local and Ngila results, review (list --query reviewed=false handled_by=user_allow decision=soft_block …; get <id>; \
                with `ogr api`: POST /api/guardrails/findings/review (correct | false_positive | false_negative))",
        collection: "/api/guardrails/findings",
        item: "/api/guardrails/findings/",
        list_field: Some("findings"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "guardrail-rules",
        about: "Guardrail rules: when/where to check and which profiles run",
        collection: "/api/guardrails/rules",
        item: "/api/guardrails/rules/",
        list_field: Some("rules"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "guardrail-profiles",
        about: "Guardrail profiles (providers): regex, secrets, prompt-guardrail, agent-action, …",
        collection: "/api/guardrails/providers",
        item: "/api/guardrails/providers/",
        list_field: Some("providers"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "mcp-clients",
        about: "MCP server connections (http, sse, stdio, openapi; oauth and per-user auth)",
        collection: "/api/mcp/clients",
        item: "/api/mcp/client/",
        list_field: None,
        actions: &[
            ("reconnect", "POST", "/reconnect"),
            ("refresh-tools", "POST", "/refresh-tools"),
            // id = oauth_config_id from the pending_oauth create response
            ("complete-oauth", "POST", "/complete-oauth"),
            ("initiate-verification", "POST", "/initiate-verification"),
            ("reauthorize", "POST", "/reauthorize"),
            ("reregister", "POST", "/reregister"),
            // --body '{"user_headers":{"X-API-Key":"..."}}'
            ("verify-headers", "POST", "/verify-headers"),
            ("openapi-spec", "GET", "/openapi-spec"),
        ],
        has_get: true,
    },
    Resource {
        name: "virtual-mcps",
        about: "Virtual MCPs: tool bundles served at /mcp/{slug}, attached to virtual keys",
        collection: "/api/mcp/virtual-mcps",
        item: "/api/mcp/virtual-mcps/",
        list_field: Some("virtual_mcps"),
        actions: &[
            // --query vk=<virtual key id>
            ("attach-key", "POST", "/virtual-keys/{vk}"),
            ("detach-key", "DELETE", "/virtual-keys/{vk}"),
        ],
        has_get: true,
    },
    Resource {
        name: "tool-groups",
        about: "MCP tool groups (deprecated alias of virtual-mcps)",
        collection: "/api/mcp/tool-groups",
        item: "/api/mcp/tool-groups/",
        list_field: Some("mcp_tool_groups"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "mcp-sessions",
        about: "Per-user MCP credentials (per-user OAuth tokens, submitted headers) and pending flows",
        collection: "/api/mcp/sessions",
        item: "/api/mcp/sessions/",
        list_field: Some("sessions"),
        actions: &[("reauth", "POST", "/reauth")],
        has_get: false,
    },
    Resource {
        name: "agents",
        about: "Agent Gateway (A2A) registrations: card URL, auth, virtual-key access",
        collection: "/api/agents",
        item: "/api/agents/",
        list_field: Some("agents"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "agent-logs",
        about: "Agent Gateway operation logs (A2A requests and stream events)",
        collection: "/api/agents/history",
        item: "/api/agents/history/",
        list_field: Some("logs"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "plugins",
        about: "Gateway plugins",
        collection: "/api/plugins",
        item: "/api/plugins/",
        list_field: Some("plugins"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "relays",
        about: "Relays: governed, priced passthrough to non-LLM APIs at /relay/<name>/…",
        collection: "/api/relays",
        item: "/api/relays/",
        list_field: Some("relays"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "relay-logs",
        about: "Relay Logs (one row per relayed call)",
        collection: "/api/relay-logs",
        item: "/api/relay-logs/",
        list_field: Some("logs"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "webhooks",
        about: "Webhook endpoints notified when async jobs finish (signing secret shown once)",
        collection: "/api/webhooks",
        item: "/api/webhooks/",
        list_field: Some("endpoints"),
        actions: &[
            ("rotate-secret", "POST", "/rotate-secret"),
            ("test", "POST", "/test"),
            ("deliveries", "GET", "/deliveries"),
        ],
        has_get: true,
    },
    Resource {
        name: "async-jobs",
        about: "Async inference jobs (/v1/async/*): list, inspect, delete",
        collection: "/api/async-jobs",
        item: "/api/async-jobs/",
        list_field: Some("jobs"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "logs",
        about: "Request logs",
        collection: "/api/logs",
        item: "/api/logs/",
        list_field: Some("logs"),
        actions: &[],
        has_get: true,
    },
    Resource {
        name: "skills",
        about: "Skills repository: Agent Skills with SemVer versions, served to Claude Code / Codex",
        collection: "/api/skills",
        item: "/api/skills/",
        list_field: Some("skills"),
        actions: &[
            ("versions", "GET", "/versions"),
            ("shift-version", "POST", "/shift-version"),
        ],
        has_get: true,
    },
];

pub fn find(name: &str) -> Option<&'static Resource> {
    RESOURCES.iter().find(|r| r.name == name)
}

/// MCP clients are created at `/api/mcp/client` (singular) like Bifrost;
/// datasheet overrides are saved with `PUT /api/models/datasheet/overrides`.
fn create_path(r: &Resource) -> (Method, &'static str) {
    match r.name {
        "mcp-clients" => (Method::POST, "/api/mcp/client"),
        "datasheet" => (Method::PUT, "/api/models/datasheet/overrides"),
        _ => (Method::POST, r.collection),
    }
}

/// Resources that are a single document or have id-less extra actions:
/// `(resource, action) → (method, path, needs body)`.
fn singleton_action(r: &Resource, action: &str) -> Option<(Method, &'static str, bool)> {
    match (r.name, action) {
        ("complexity-router", "get") => Some((Method::GET, r.collection, false)),
        ("complexity-router", "update") => Some((Method::PUT, r.collection, true)),
        ("complexity-router", "reset") => Some((
            Method::POST,
            "/api/routing/complexity-analyzer-config/reset",
            false,
        )),
        ("complexity-router", "status") => Some((
            Method::GET,
            "/api/routing/complexity-analyzer-status",
            false,
        )),
        ("identity", "get") => Some((Method::GET, r.collection, false)),
        ("identity", "update") => Some((Method::PUT, r.collection, true)),
        ("identity", "verify") => Some((Method::POST, "/api/governance/identity/verify", false)),
        ("identity", "scim-token") => {
            Some((Method::POST, "/api/governance/identity/scim-token", false))
        }
        ("identity", "preview") => Some((Method::POST, "/api/governance/identity/preview", false)),
        ("identity", "reconcile") => {
            Some((Method::POST, "/api/governance/identity/reconcile", false))
        }
        ("adaptive-routing", "get") => Some((Method::GET, r.collection, false)),
        ("adaptive-routing", "update") => Some((Method::PUT, r.collection, true)),
        ("adaptive-routing", "state") => Some((Method::GET, "/api/adaptive-routing/state", false)),
        ("adaptive-routing", "holds") => Some((Method::GET, "/api/adaptive-routing/holds", false)),
        ("adaptive-routing", "release") => Some((
            Method::POST,
            "/api/adaptive-routing/conditions/clear",
            false,
        )),
        ("adaptive-routing", "dashboard") => {
            Some((Method::GET, "/api/adaptive-routing/dashboard", false))
        }
        ("responses-store", "status") => Some((Method::GET, r.collection, false)),
        ("responses-store", "clear") => Some((Method::DELETE, r.collection, false)),
        ("cluster", "status") => Some((Method::GET, "/api/cluster/status", false)),
        ("cluster", "nodes") => Some((Method::GET, "/api/cluster/nodes", false)),
        ("cluster", "diagnostics") => Some((Method::GET, "/api/cluster/diagnostics", false)),
        ("cluster", "diagnose") => Some((Method::POST, "/api/cluster/diagnostics", false)),
        ("cluster", "config") => Some((Method::GET, "/api/cluster/config", false)),
        ("users", "me") => Some((Method::GET, "/api/governance/users/me", false)),
        ("users", "permissions") => {
            Some((Method::GET, "/api/governance/users/me/permissions", false))
        }
        ("datasheet", "sync") => Some((Method::POST, "/api/pricing/force-sync", false)),
        ("signals", "presets") => Some((Method::GET, "/api/routing/signals/presets", false)),
        ("model-routers", "presets") => {
            Some((Method::GET, "/api/routing/model-routers/presets", false))
        }
        ("routing-rules", "test") => Some((Method::POST, "/api/routing/rules/test", true)),
        ("datasheet", "status") => Some((Method::GET, "/api/pricing/status", false)),
        _ => None,
    }
}

/// An action's body as the API takes it: `model-routers targets` accepts the
/// bare candidate array and sends it as `{"targets": [...]}`.
fn action_body(r: &Resource, action: &str, body: Option<Value>) -> Option<Value> {
    match (r.name, action, body) {
        ("model-routers", "targets", Some(Value::Array(a))) => {
            Some(serde_json::json!({ "targets": a }))
        }
        (_, _, b) => b,
    }
}

pub struct Invocation<'a> {
    pub action: &'a str,
    pub id: Option<&'a str>,
    pub body: Option<Value>,
    pub query: Vec<(String, String)>,
    pub dry_run: bool,
    pub yes: bool,
}

pub async fn run(client: &Client, r: &Resource, inv: Invocation<'_>) -> Result<Value> {
    let need_id = || -> Result<&str> {
        inv.id
            .ok_or_else(|| anyhow::anyhow!("`ogr {} {}` needs an id", r.name, inv.action))
    };
    let qs = if inv.query.is_empty() {
        String::new()
    } else {
        let pairs: Vec<String> = inv
            .query
            .iter()
            .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
            .collect();
        format!("?{}", pairs.join("&"))
    };
    let singleton = singleton_action(r, inv.action);
    if matches!(&singleton, Some((m, _, _)) if m == Method::DELETE) && !inv.yes && !inv.dry_run {
        bail!("refusing to {} without --yes", inv.action);
    }
    let (method, path, body) = match (inv.action, singleton) {
        (_, Some((m, path, needs_body))) => (
            m,
            path.to_string(),
            if needs_body {
                Some(require_body(&inv)?)
            } else {
                inv.body.clone()
            },
        ),
        (action, None) => match action {
            "list" => (Method::GET, format!("{}{qs}", r.collection), None),
            "get" if r.has_get => (
                Method::GET,
                format!("{}{}", r.item, encode(need_id()?)),
                None,
            ),
            "create" => {
                let (m, p) = create_path(r);
                (m, p.to_string(), Some(require_body(&inv)?))
            }
            "update" => (
                Method::PUT,
                format!("{}{}", r.item, encode(need_id()?)),
                Some(require_body(&inv)?),
            ),
            "delete" => {
                if !inv.yes && !inv.dry_run {
                    bail!("refusing to delete without --yes");
                }
                (
                    Method::DELETE,
                    format!("{}{}", r.item, encode(need_id()?)),
                    None,
                )
            }
            other => match r.actions.iter().find(|(a, _, _)| *a == other) {
                Some((_, m, suffix)) => (
                    Method::from_bytes(m.as_bytes())?,
                    format!(
                        "{}{}{}",
                        r.item,
                        encode(need_id()?),
                        fill_placeholders(suffix, &inv.query)?
                    ),
                    action_body(r, other, inv.body.clone()),
                ),
                None => bail!(
                    "unknown action '{other}' for {} (actions: {})",
                    r.name,
                    actions(r).join(", ")
                ),
            },
        },
    };
    if inv.dry_run && method != Method::GET {
        return Ok(serde_json::json!({
            "dry_run": true, "method": method.as_str(), "path": path, "body": body
        }));
    }
    let v = client
        .call(method, &path, body.as_ref(), AuthKind::Management)
        .await?;
    if inv.action == "list"
        && let Some(f) = r.list_field
        && let Some(inner) = v.get(f)
    {
        return Ok(inner.clone());
    }
    Ok(v)
}

pub fn actions(r: &Resource) -> Vec<&'static str> {
    match r.name {
        "complexity-router" => return vec!["list", "get", "update", "reset", "status"],
        "model-catalog" => return vec!["list"],
        "edge-devices" => return vec!["list", "delete"],
        "edge-tokens" => return vec!["list", "create", "delete"],
        "datasheet" => return vec!["list", "create", "delete", "sync", "status"],
        "identity" => {
            return vec![
                "get",
                "update",
                "verify",
                "scim-token",
                "preview",
                "reconcile",
            ];
        }
        "adaptive-routing" => {
            return vec!["get", "update", "state", "holds", "release", "dashboard"];
        }
        "adaptive-incidents" => return vec!["list", "get"],
        "cluster" => return vec!["status", "nodes", "diagnostics", "diagnose", "config"],
        "responses-store" => return vec!["status", "clear"],
        "api-keys" => return vec!["list", "create", "delete"],
        "audit-logs" => return vec!["list"],
        "routing-learning" => return vec!["list", "get", "update", "delete"],
        "routing-outcomes" => return vec!["list", "get", "create"],
        _ => {}
    }
    let mut a = vec!["list"];
    if r.has_get {
        a.push("get");
    }
    a.extend(["create", "update", "delete"]);
    a.extend(r.actions.iter().map(|(n, _, _)| *n));
    if r.name == "users" {
        a.extend(["me", "permissions"]);
    }
    if r.name == "signals" || r.name == "model-routers" {
        a.push("presets");
    }
    if r.name == "routing-rules" {
        a.push("test");
    }
    a
}

/// Replace `{name}` in an action suffix with `--query name=value`.
fn fill_placeholders(suffix: &str, query: &[(String, String)]) -> Result<String> {
    let mut out = suffix.to_string();
    while let Some(start) = out.find('{') {
        let end = out[start..]
            .find('}')
            .map(|e| start + e)
            .ok_or_else(|| anyhow::anyhow!("bad action path {suffix}"))?;
        let name = out[start + 1..end].to_string();
        let value = query
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.clone())
            .ok_or_else(|| anyhow::anyhow!("this action needs --query {name}=<value>"))?;
        out.replace_range(start..=end, &encode(&value));
    }
    Ok(out)
}

fn require_body(inv: &Invocation<'_>) -> Result<Value> {
    inv.body
        .clone()
        .ok_or_else(|| anyhow::anyhow!("this action needs --body JSON or --file PATH"))
}

pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_router_targets_wrap_a_bare_array() {
        let r = find("model-routers").unwrap();
        let t = serde_json::json!([{"provider": "openai", "model": "gpt-4.1"}]);
        assert_eq!(
            action_body(r, "targets", Some(t.clone())),
            Some(serde_json::json!({"targets": t}))
        );
        let wrapped = serde_json::json!({"targets": t});
        assert_eq!(
            action_body(r, "targets", Some(wrapped.clone())),
            Some(wrapped)
        );
        assert_eq!(
            action_body(r, "routing", Some(t.clone())),
            Some(t.clone()),
            "only targets"
        );
    }

    #[test]
    fn action_placeholders_come_from_query() {
        let q = vec![("vk".to_string(), "vk 1".to_string())];
        assert_eq!(
            fill_placeholders("/virtual-keys/{vk}", &q).unwrap(),
            "/virtual-keys/vk%201"
        );
        assert!(fill_placeholders("/virtual-keys/{vk}", &[]).is_err());
        assert_eq!(fill_placeholders("/reauth", &[]).unwrap(), "/reauth");
        assert!(find("virtual-mcps").is_some() && find("mcp-sessions").is_some());
        let id = find("identity").unwrap();
        assert_eq!(
            singleton_action(id, "preview").map(|x| x.1),
            Some("/api/governance/identity/preview")
        );
        assert!(actions(find("users").unwrap()).contains(&"assign-profile"));
        let ar = find("adaptive-routing").unwrap();
        assert_eq!(
            singleton_action(ar, "release").map(|x| (x.0, x.1)),
            Some((Method::POST, "/api/adaptive-routing/conditions/clear"))
        );
        assert_eq!(singleton_action(ar, "update").map(|x| x.2), Some(true));
        assert_eq!(
            actions(find("adaptive-incidents").unwrap()),
            vec!["list", "get"]
        );
        let c = find("cluster").unwrap();
        assert_eq!(
            singleton_action(c, "diagnose"),
            Some((Method::POST, "/api/cluster/diagnostics", false))
        );
        assert_eq!(
            actions(c),
            vec!["status", "nodes", "diagnostics", "diagnose", "config"]
        );
        let rs = find("responses-store").unwrap();
        assert_eq!(actions(rs), vec!["status", "clear"]);
        assert_eq!(
            singleton_action(rs, "clear"),
            Some((Method::DELETE, "/api/responses/store", false))
        );
        let s = find("signals").unwrap();
        assert_eq!(
            actions(s),
            vec![
                "list", "get", "create", "update", "delete", "test", "presets"
            ]
        );
        assert_eq!(
            singleton_action(s, "presets").map(|x| x.1),
            Some("/api/routing/signals/presets")
        );
        let mr = find("model-routers").unwrap();
        assert!(actions(mr).contains(&"presets"));
        assert_eq!(
            singleton_action(mr, "presets").map(|x| x.1),
            Some("/api/routing/model-routers/presets")
        );
        assert_eq!(
            singleton_action(find("routing-rules").unwrap(), "test"),
            Some((Method::POST, "/api/routing/rules/test", true))
        );
    }
}
