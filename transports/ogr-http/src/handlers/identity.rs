//! Who is calling the management API, what they may do (RBAC) and which
//! records they may see (data access control). Bifrost Enterprise
//! `rbac`, `data-access-control` and `view-as-user`; see
//! `docs/design/governance.md`.
//!
//! The auth middleware resolves a [`Caller`] for every request and stores it
//! in the request extensions; handlers take it as an extractor and build an
//! [`Access`] from the organization snapshot.

use std::collections::HashSet;

use axum::extract::FromRequestParts;
use axum::http::{Method, request::Parts};
use ogr_framework::configstore::org::{OrgData, Permission, Role, User};
use ogr_framework::configstore::{GovernanceData, VirtualKey};

use crate::state::AppState;

// ============================================================ catalog

/// RBAC resources (the dashboard's `RbacResource` enum).
pub const RESOURCES: &[&str] = &[
    "GuardrailsConfig",
    "GuardrailsProviders",
    "GuardrailRules",
    "UserProvisioning",
    "Cluster",
    "Settings",
    "Users",
    "Logs",
    "Observability",
    "Dashboard",
    "VirtualKeys",
    "ModelProvider",
    "Plugins",
    "MCPGateway",
    "AgentGateway",
    "AgentLogs",
    "Relays",
    "RelayLogs",
    "VirtualMCPs",
    "MCPLogs",
    "AdaptiveRouter",
    "AuditLogs",
    "Customers",
    "BusinessUnits",
    "Teams",
    "RBAC",
    "Governance",
    "RoutingRules",
    "Routers",
    "AccessProfiles",
    "Projects",
    "APIKeys",
    "Inference",
    "Metrics",
    "FeatureFlags",
    "CircuitBreaker",
    "Devices",
    "Inventory",
    "EdgeConfig",
    "SkillsRepository",
    "Notifications",
    "BackgroundJobs",
    "Alerting",
    "Datasheet",
    "Sandboxes",
    "SandboxConfig",
];

pub const OPERATIONS: &[&str] = &[
    "View",
    "Create",
    "Update",
    "Delete",
    "Download",
    "Reveal",
    "CreateStandalone",
    "ViewAs",
];

/// Operations a resource supports.
pub fn operations_of(resource: &str) -> Vec<&'static str> {
    let mut ops = vec!["View", "Create", "Update", "Delete"];
    match resource {
        "Logs" | "MCPLogs" | "AgentLogs" | "RelayLogs" => {
            ops = vec!["View", "Delete", "Download", "Reveal"];
        }
        "AuditLogs" => ops = vec!["View", "Download"],
        "Settings" | "AdaptiveRouter" | "BackgroundJobs" => ops = vec!["View", "Update"],
        "Observability" | "Dashboard" | "Metrics" => ops = vec!["View"],
        "VirtualKeys" => ops.push("CreateStandalone"),
        "Users" => ops.push("ViewAs"),
        _ => {}
    }
    ops
}

/// Every `(resource, operation)` permission, in a stable order; a
/// permission's id is its index + 1.
pub fn all_permissions() -> Vec<Permission> {
    RESOURCES
        .iter()
        .flat_map(|r| {
            operations_of(r).into_iter().map(move |o| Permission {
                resource: r.to_string(),
                operation: o.to_string(),
            })
        })
        .collect()
}

pub fn permission_id(p: &Permission) -> Option<usize> {
    all_permissions().iter().position(|x| x == p).map(|i| i + 1)
}

/// Resources a Developer may change (others: view only).
const DEVELOPER_CRUD: &[&str] = &[
    "ModelProvider",
    "Plugins",
    "VirtualKeys",
    "MCPGateway",
    "AgentGateway",
    "VirtualMCPs",
    "Relays",
    "GuardrailsConfig",
    "GuardrailsProviders",
    "GuardrailRules",
    "RoutingRules",
    "Routers",
    "SkillsRepository",
    "Projects",
    "APIKeys",
    "Inference",
    "Sandboxes",
];

/// Default permissions of the system roles.
pub fn system_role_permissions(name: &str) -> Vec<Permission> {
    let p = |r: &str, o: &str| Permission {
        resource: r.into(),
        operation: o.into(),
    };
    match name {
        "Admin" => all_permissions(),
        "Developer" => all_permissions()
            .into_iter()
            .filter(|x| match x.operation.as_str() {
                "View" => !matches!(
                    x.resource.as_str(),
                    "RBAC" | "UserProvisioning" | "AuditLogs" | "BackgroundJobs"
                ),
                "ViewAs" | "Reveal" => false,
                _ => DEVELOPER_CRUD.contains(&x.resource.as_str()),
            })
            .collect(),
        "Viewer" => RESOURCES
            .iter()
            .filter(|r| {
                !matches!(
                    **r,
                    "RBAC" | "UserProvisioning" | "AuditLogs" | "BackgroundJobs"
                )
            })
            .map(|r| p(r, "View"))
            .collect(),
        _ => Vec::new(),
    }
}

pub const SYSTEM_ROLES: &[(&str, &str, &str)] = &[
    ("1", "Admin", "Full access to all resources and operations"),
    (
        "2",
        "Developer",
        "CRUD access to technical resources, view access to logs and cluster",
    ),
    ("3", "Viewer", "Read-only access to all resources"),
];

/// Data access scopes.
pub const SCOPES: &[&str] = &[
    "own-data",
    "team-data",
    "business-unit-data",
    "customer-data",
    "all-data",
];

/// Resources a role may give a per-resource scope.
pub const DAC_RESOURCES: &[&str] = &[
    "Logs",
    "MCPLogs",
    "AuditLogs",
    "VirtualKeys",
    "Users",
    "Teams",
    "Customers",
    "BusinessUnits",
    "RBAC",
    "APIKeys",
    "AccessProfiles",
    "RoutingRules",
    "Routers",
    "GuardrailsConfig",
    "MCPGateway",
    "AgentGateway",
    "AgentLogs",
    "RelayLogs",
    "VirtualMCPs",
    "Projects",
];

// ============================================================ route map

/// The permission a management request needs (`None`: any signed-in caller).
pub fn required(method: &Method, path: &str) -> Option<(&'static str, &'static str)> {
    let p = path.trim_end_matches('/');
    if !p.starts_with("/api/") {
        return None;
    }
    // Self-service and session endpoints.
    if p.starts_with("/api/session/")
        || p == "/api/version"
        || p == "/api/governance/users/me"
        || p.starts_with("/api/governance/users/me/")
        || p == "/api/users/me"
        || p.starts_with("/api/users/me/")
    {
        return None;
    }
    if p == "/api/governance/users/view-as" {
        return Some(("Users", "ViewAs"));
    }
    // A user's projects, and project rosters: adding members creates them.
    if p.starts_with("/api/governance/users/") && p.ends_with("/projects") {
        return Some(("Projects", "View"));
    }
    if p.starts_with("/api/governance/projects/")
        && p.ends_with("/members")
        && *method == Method::POST
    {
        return Some(("Projects", "Create"));
    }
    const MAP: &[(&str, &str)] = &[
        ("/api/governance/rbac", "RBAC"),
        ("/api/governance/identity", "UserProvisioning"),
        ("/api/governance/access-profiles", "AccessProfiles"),
        ("/api/governance/users", "Users"),
        ("/api/governance/business-units", "BusinessUnits"),
        ("/api/governance/teams", "Teams"),
        ("/api/governance/customers", "Customers"),
        ("/api/governance/org-chart", "BusinessUnits"),
        ("/api/governance/virtual-keys", "VirtualKeys"),
        ("/api/governance/api-keys", "APIKeys"),
        ("/api/governance/audit-logs", "AuditLogs"),
        ("/api/governance/projects", "Projects"),
        ("/api/governance/routing-rules", "RoutingRules"),
        ("/api/routing", "RoutingRules"),
        ("/api/governance/model-routers", "Routers"),
        ("/api/model-routers", "Routers"),
        ("/api/governance", "Governance"),
        ("/api/scim", "UserProvisioning"),
        ("/api/logs", "Logs"),
        ("/api/mcp-logs", "MCPLogs"),
        ("/api/relay-logs", "RelayLogs"),
        ("/api/agents/history", "AgentLogs"),
        ("/api/agents", "AgentGateway"),
        ("/api/relays", "Relays"),
        ("/api/mcp/virtual-mcps", "VirtualMCPs"),
        ("/api/mcp/tool-groups", "VirtualMCPs"),
        ("/api/mcp", "MCPGateway"),
        ("/api/oauth", "MCPGateway"),
        ("/api/guardrails/providers", "GuardrailsProviders"),
        ("/api/guardrails/rules", "GuardrailRules"),
        ("/api/sandboxes/templates", "SandboxConfig"),
        ("/api/sandboxes/settings", "SandboxConfig"),
        ("/api/sandboxes", "Sandboxes"),
        ("/api/permissions", "GuardrailsConfig"),
        ("/api/guardrails", "GuardrailsConfig"),
        ("/api/models/datasheet", "Datasheet"),
        ("/api/providers", "ModelProvider"),
        ("/api/keys", "ModelProvider"),
        ("/api/models", "ModelProvider"),
        ("/api/pricing", "ModelProvider"),
        ("/api/plugins", "Plugins"),
        ("/api/skills", "SkillsRepository"),
        ("/api/edge/devices", "Devices"),
        ("/api/edge/apps", "Inventory"),
        ("/api/edge/mcp-servers", "Inventory"),
        ("/api/edge/approvals", "Inventory"),
        ("/api/edge", "EdgeConfig"),
        ("/api/notifications", "Notifications"),
        ("/api/async-jobs", "BackgroundJobs"),
        ("/api/webhooks", "Alerting"),
        ("/api/alerting", "Alerting"),
        ("/api/cluster", "Cluster"),
        ("/api/adaptive-routing", "AdaptiveRouter"),
        ("/api/metrics", "Observability"),
        ("/api/observability", "Observability"),
        ("/api/dashboard", "Dashboard"),
    ];
    let (prefix, resource) = MAP
        .iter()
        .find(|(prefix, _)| p == *prefix || p.starts_with(&format!("{prefix}/")))
        .map(|(x, r)| (*x, *r))
        .unwrap_or(("", "Settings"));
    let last = p.rsplit('/').next().unwrap_or("");
    let op = match *method {
        Method::GET | Method::HEAD | Method::OPTIONS => "View",
        Method::DELETE => "Delete",
        Method::PUT | Method::PATCH => "Update",
        Method::POST if resource == "Sandboxes" && last == "exec" => "Update",
        Method::POST
            if matches!(
                p,
                "/api/edge/approvals" | "/api/edge/ca" | "/api/edge/enrollment-tokens"
            ) =>
        {
            "Update"
        }
        // A policy POST can replace an existing policy. Batch reviews edit
        // existing records. Match the editor's Update check on every alias.
        Method::POST if resource == "GuardrailsConfig" && matches!(last, "policies" | "review") => {
            "Update"
        }
        // POST to the collection itself creates one.
        _ if p == prefix => "Create",
        _ => match last {
            // Reads sent as POST.
            "search" | "filterdata" | "histogram" | "rankings" | "stats" | "evaluate"
            | "preview" | "inspect" | "usage-preview" | "verify" => "View",
            "export" | "download" => "Download",
            "rotate" | "propagate" | "activate" | "deactivate" | "reset" | "usage-reset"
            | "migrate" | "override" | "users" | "members" | "customers" | "roles"
            | "access-profile" | "access-profiles" | "role" | "password" | "teams"
            | "business-units" | "virtual-keys" | "clear" | "clear-by-key" | "recalculate-cost"
            | "force-sync" | "reconcile" => {
                if resource == "VirtualKeys" && last == "virtual-keys" {
                    "Create"
                } else {
                    "Update"
                }
            }
            _ => "Create",
        },
    };
    // Membership and profile assignment change the parent entity.
    let op = if op == "Create"
        && matches!(
            resource,
            "Teams" | "BusinessUnits" | "Customers" | "Users" | "AccessProfiles" | "RBAC"
        )
        && p.matches('/').count() > 4
        && !p.ends_with("/clone")
        && !p.ends_with("/duplicate")
    {
        "Update"
    } else {
        op
    };
    Some((resource, op))
}

// ============================================================ caller

#[derive(Debug, Clone, PartialEq)]
pub enum Who {
    /// Dashboard auth is off: everything is open (Bifrost OSS default).
    Open,
    /// The local admin (username/password, `OGR_ADMIN_API_KEY`).
    LocalAdmin,
    /// A user (session or personal API key).
    User(String),
}

#[derive(Debug, Clone)]
pub struct Caller {
    pub who: Who,
    pub via_api_key: bool,
    /// Set while viewing as another user: the real actor.
    pub actor: Option<Who>,
}

impl Default for Caller {
    fn default() -> Self {
        Caller {
            who: Who::Open,
            via_api_key: false,
            actor: None,
        }
    }
}

impl Caller {
    pub fn user_id(&self) -> Option<&str> {
        match &self.who {
            Who::User(u) => Some(u),
            _ => None,
        }
    }

    /// The id recorded as creator / actor (`local-admin` for the admin).
    pub fn actor_id(&self) -> String {
        match self.actor.as_ref().unwrap_or(&self.who) {
            Who::User(u) => u.clone(),
            Who::LocalAdmin => "local-admin".into(),
            Who::Open => "anonymous".into(),
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Caller>()
            .cloned()
            .unwrap_or_default())
    }
}

// ============================================================ access

/// What a caller may do and see, resolved against the org snapshot.
pub struct Access {
    pub caller: Caller,
    pub user: Option<User>,
    pub role: Option<Role>,
}

impl Access {
    pub fn of(state: &AppState, caller: &Caller) -> Access {
        let org = state.governance.org();
        Access::from_org(&org, caller)
    }

    pub fn from_org(org: &OrgData, caller: &Caller) -> Access {
        let user = caller.user_id().and_then(|u| org.user(u)).cloned();
        let role = user
            .as_ref()
            .and_then(|u| u.role_id.as_deref())
            .and_then(|r| org.role(r))
            .cloned();
        Access {
            caller: caller.clone(),
            user,
            role,
        }
    }

    /// The local admin or open mode: every permission, all data.
    pub fn unrestricted(&self) -> bool {
        matches!(self.caller.who, Who::Open | Who::LocalAdmin)
    }

    pub fn can(&self, resource: &str, operation: &str) -> bool {
        self.unrestricted()
            || self
                .role
                .as_ref()
                .is_some_and(|r| r.allows(resource, operation))
    }

    /// The caller's data scope for a resource (invalid values fail closed).
    pub fn scope(&self, resource: &str) -> &str {
        if self.unrestricted() {
            return "all-data";
        }
        let Some(role) = &self.role else {
            return "own-data";
        };
        let s = role
            .entity_dac
            .get(resource)
            .and_then(|v| v.as_str())
            .unwrap_or(&role.dac);
        SCOPES
            .iter()
            .find(|x| **x == s)
            .copied()
            .unwrap_or("own-data")
    }

    /// `{Resource: {Operation: bool}}` for the dashboard.
    pub fn permissions_json(&self) -> serde_json::Value {
        let mut out = serde_json::Map::new();
        for r in RESOURCES {
            let mut ops = serde_json::Map::new();
            for o in OPERATIONS {
                ops.insert((*o).into(), self.can(r, o).into());
            }
            // The dashboard also asks for "Read".
            ops.insert("Read".into(), self.can(r, "View").into());
            out.insert((*r).into(), ops.into());
        }
        out.into()
    }

    pub fn visibility(&self, gov: &GovernanceData, org: &OrgData, resource: &str) -> Visibility {
        match &self.user {
            None if self.unrestricted() => Visibility::all(),
            None => Visibility::default(),
            Some(_) if self.scope(resource) == "all-data" => Visibility::all(),
            Some(u) => crate::handlers::dac::compute(gov, org, u, self.scope(resource)),
        }
    }
}

/// The records a caller may see. `all` short-circuits every check.
#[derive(Debug, Default, Clone)]
pub struct Visibility {
    pub all: bool,
    pub users: HashSet<String>,
    pub teams: HashSet<String>,
    pub business_units: HashSet<String>,
    pub customers: HashSet<String>,
    pub virtual_keys: HashSet<String>,
    /// Records created by these users are visible (own data and up).
    pub creators: HashSet<String>,
}

impl Visibility {
    pub fn all() -> Self {
        Visibility {
            all: true,
            ..Default::default()
        }
    }

    pub fn sees_user(&self, id: &str) -> bool {
        self.all || self.users.contains(id)
    }
    pub fn sees_team(&self, id: &str) -> bool {
        self.all || self.teams.contains(id)
    }
    pub fn sees_business_unit(&self, id: &str) -> bool {
        self.all || self.business_units.contains(id)
    }
    pub fn sees_customer(&self, id: &str) -> bool {
        self.all || self.customers.contains(id)
    }
    pub fn sees_vk(&self, vk: &VirtualKey) -> bool {
        self.all || self.virtual_keys.contains(&vk.id)
    }
    /// Shared-library records (skills, profiles, …): ownerless ones are
    /// visible to everyone.
    pub fn sees_created(&self, created_by: Option<&str>) -> bool {
        self.all || created_by.is_none_or(|c| self.creators.contains(c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_map() {
        let r = |m: Method, p: &str| required(&m, p);
        assert_eq!(
            r(Method::POST, "/api/sandboxes"),
            Some(("Sandboxes", "Create"))
        );
        assert_eq!(
            r(Method::POST, "/api/sandboxes/instances/id/exec"),
            Some(("Sandboxes", "Update"))
        );
        assert_eq!(
            r(Method::DELETE, "/api/sandboxes/instances/id"),
            Some(("Sandboxes", "Delete"))
        );
        assert_eq!(
            r(Method::PUT, "/api/sandboxes/templates/base"),
            Some(("SandboxConfig", "Update"))
        );
        assert_eq!(
            r(Method::PUT, "/api/sandboxes/settings"),
            Some(("SandboxConfig", "Update"))
        );
        assert_eq!(
            r(Method::POST, "/api/edge/enrollment-tokens"),
            Some(("EdgeConfig", "Update"))
        );
        assert_eq!(
            r(Method::POST, "/api/edge/approvals"),
            Some(("Inventory", "Update"))
        );
        for path in [
            "/api/permissions/policies",
            "/api/guardrails/content/policies",
            "/api/guardrails/policies",
            "/api/permissions/decisions/review",
            "/api/guardrails/content/findings/review",
            "/api/guardrails/findings/review",
        ] {
            assert_eq!(r(Method::POST, path), Some(("GuardrailsConfig", "Update")));
        }
        assert_eq!(
            r(Method::GET, "/api/permissions/decisions"),
            Some(("GuardrailsConfig", "View"))
        );
        assert_eq!(
            r(Method::PUT, "/api/permissions/policies/agent-action"),
            Some(("GuardrailsConfig", "Update"))
        );
        assert_eq!(
            r(Method::DELETE, "/api/permissions/policies/name"),
            Some(("GuardrailsConfig", "Delete"))
        );
        assert_eq!(
            r(Method::GET, "/api/governance/users"),
            Some(("Users", "View"))
        );
        assert_eq!(r(Method::GET, "/api/governance/users/me/permissions"), None);
        assert_eq!(
            r(Method::POST, "/api/governance/users/view-as"),
            Some(("Users", "ViewAs"))
        );
        assert_eq!(
            r(Method::POST, "/api/governance/teams/t1/members"),
            Some(("Teams", "Update"))
        );
        assert_eq!(
            r(Method::POST, "/api/governance/teams"),
            Some(("Teams", "Create"))
        );
        assert_eq!(
            r(Method::POST, "/api/governance/virtual-keys/v/rotate"),
            Some(("VirtualKeys", "Update"))
        );
        assert_eq!(r(Method::DELETE, "/api/logs"), Some(("Logs", "Delete")));
        assert_eq!(r(Method::POST, "/api/logs/stats"), Some(("Logs", "View")));
        assert_eq!(r(Method::PUT, "/api/config"), Some(("Settings", "Update")));
        assert_eq!(
            r(Method::POST, "/api/governance/access-profiles/p/clone"),
            Some(("AccessProfiles", "Create"))
        );
        assert_eq!(r(Method::GET, "/api/session/is-auth-enabled"), None);
        assert_eq!(
            r(Method::POST, "/api/governance/projects"),
            Some(("Projects", "Create"))
        );
        assert_eq!(
            r(Method::GET, "/api/governance/projects/p"),
            Some(("Projects", "View"))
        );
        assert_eq!(
            r(Method::POST, "/api/governance/projects/p/members"),
            Some(("Projects", "Create"))
        );
        assert_eq!(
            r(Method::PUT, "/api/governance/projects/p/members/m"),
            Some(("Projects", "Update"))
        );
        assert_eq!(
            r(Method::DELETE, "/api/governance/projects/p/members/m"),
            Some(("Projects", "Delete"))
        );
        assert_eq!(
            r(Method::GET, "/api/governance/users/u/projects"),
            Some(("Projects", "View"))
        );
    }

    #[test]
    fn system_roles() {
        let admin = system_role_permissions("Admin");
        let dev = system_role_permissions("Developer");
        let viewer = system_role_permissions("Viewer");
        assert!(admin.len() > dev.len() && dev.len() > viewer.len());
        let has = |ps: &[Permission], r: &str, o: &str| {
            ps.iter().any(|p| p.resource == r && p.operation == o)
        };
        assert!(has(&admin, "Users", "ViewAs"));
        assert!(!has(&dev, "Users", "ViewAs"));
        assert!(has(&dev, "VirtualKeys", "CreateStandalone"));
        assert!(has(&dev, "Logs", "View") && !has(&dev, "Logs", "Delete"));
        assert!(!has(&viewer, "VirtualKeys", "Create"));
    }
}
