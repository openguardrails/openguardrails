//! Identity sync engine: turns a user's
//! attributes (sign-in claims or SCIM data) into a role, team and
//! business-unit memberships and access profiles, following the mapping rules
//! of the [`IdentityConfig`].
//!
//! The engine is pure: [`plan`] computes what a user should have, and the
//! HTTP layer applies a plan (creating named teams and business units that do
//! not exist yet) or shows it as a preview.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::configstore::identity::{IdentityConfig, KIND_SCIM_GROUP, Rule};
use crate::configstore::org::{Membership, OrgData, source};
use crate::configstore::{ConfigStore, Result};

// ============================================================ engine

/// The values of `path` (dotted) in `attrs`: strings, numbers and booleans as
/// strings, arrays flattened. `None` when the attribute is absent.
pub fn lookup(attrs: &Map<String, Value>, path: &str) -> Option<Vec<String>> {
    let v = attrs.get(path).or_else(|| {
        let mut parts = path.split('.');
        let mut cur = attrs.get(parts.next()?)?;
        for p in parts {
            cur = cur.get(p)?;
        }
        Some(cur)
    })?;
    let mut out = Vec::new();
    flatten(v, &mut out);
    Some(out)
}

fn flatten(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Number(n) => out.push(n.to_string()),
        Value::Bool(b) => out.push(b.to_string()),
        Value::Array(a) => a.iter().for_each(|x| flatten(x, out)),
        _ => {}
    }
}

/// Match a rule value against an actual value. `Some(capture)` on a match:
/// `*` captures the whole value, `${*}` captures the part it stands for, an
/// exact (case-insensitive) match captures nothing.
pub fn match_value(pattern: &str, actual: &str) -> Option<Option<String>> {
    if pattern == "*" {
        return Some(Some(actual.to_string()));
    }
    if let Some((pre, post)) = pattern.split_once("${*}") {
        let a = actual.to_lowercase();
        let (p, s) = (pre.to_lowercase(), post.to_lowercase());
        if a.len() > p.len() + s.len() && a.starts_with(&p) && a.ends_with(&s) {
            let mid = &actual[pre.len()..actual.len() - post.len()];
            return Some(Some(mid.trim().to_string()));
        }
        return None;
    }
    pattern.eq_ignore_ascii_case(actual).then_some(None)
}

/// The values a rule is matched against: the user's SCIM groups for group
/// rules, otherwise the attribute. `None` when absent.
fn rule_values(rule: &Rule, attrs: &Map<String, Value>, groups: &[String]) -> Option<Vec<String>> {
    if rule.attribute_type.as_deref() == Some("group") {
        return Some(groups.to_vec());
    }
    lookup(attrs, &rule.attribute)
}

/// Targets a rule grants: the rule's target, with `*` / `${*}` in the target
/// replaced by what the value captured.
fn grants(rule: &Rule, target: &str, attrs: &Map<String, Value>, groups: &[String]) -> Vec<String> {
    let Some(values) = rule_values(rule, attrs, groups) else {
        return vec![];
    };
    let mut out = Vec::new();
    for v in &values {
        if let Some(cap) = match_value(&rule.value, v) {
            let name = match (target, cap) {
                ("*" | "${*}", Some(c)) => c,
                (t, _) => t.to_string(),
            };
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// What the role rules decide.
#[derive(Debug, Clone, PartialEq)]
pub enum RoleDecision {
    /// Set this role.
    Set(String),
    /// Keep the current role (no rule applies and no attribute says otherwise).
    Keep,
    /// No rule matches although the attribute is present: refuse.
    Refuse,
}

/// What a user should have after a sync. Teams and business units are names;
/// those that do not exist are created when the plan is applied.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub role: RoleDecision,
    pub teams: Vec<String>,
    pub business_units: Vec<String>,
    pub access_profiles: Vec<String>,
    /// Rule attributes the user has no value for.
    pub missing: Vec<String>,
}

pub fn plan(
    cfg: &IdentityConfig,
    org: &OrgData,
    attrs: &Map<String, Value>,
    groups: &[String],
) -> Plan {
    let c = &cfg.config;
    let mut missing = BTreeSet::new();
    for r in c
        .attribute_role_mappings
        .iter()
        .chain(&c.attribute_team_mappings)
        .chain(&c.attribute_business_unit_mappings)
        .chain(&c.attribute_access_profile_mappings)
    {
        if rule_values(r, attrs, groups).is_none() {
            missing.insert(r.attribute.clone());
        }
    }
    // Role.
    let role = if c.attribute_role_mappings.is_empty() {
        let field = c.roles_field.as_deref().unwrap_or("roles");
        match lookup(attrs, field) {
            Some(names) => names
                .iter()
                .find_map(|n| org.roles.iter().find(|r| r.name.eq_ignore_ascii_case(n)))
                .map(|r| RoleDecision::Set(r.id.clone()))
                .unwrap_or(RoleDecision::Keep),
            None => RoleDecision::Keep,
        }
    } else {
        let mut matched: Vec<&crate::configstore::org::Role> = Vec::new();
        let mut any_present = false;
        for r in &c.attribute_role_mappings {
            if rule_values(r, attrs, groups).is_some() {
                any_present = true;
            }
            let target = r.role.as_deref().unwrap_or("");
            if grants(r, "role", attrs, groups).is_empty() {
                continue;
            }
            if let Some(role) = org
                .roles
                .iter()
                .find(|x| x.name.eq_ignore_ascii_case(target) || x.id == target)
                && !matched.iter().any(|m| m.id == role.id)
            {
                matched.push(role);
            }
        }
        let pick =
            if c.role_resolution_strategy.as_deref() == Some("order") {
                matched.first().copied()
            } else {
                // Most permissions; the earliest rule wins a tie.
                matched.iter().copied().fold(
                    None,
                    |best: Option<&crate::configstore::org::Role>, r| match best {
                        Some(b) if b.permissions.len() >= r.permissions.len() => Some(b),
                        _ => Some(r),
                    },
                )
            };
        match pick {
            Some(r) => RoleDecision::Set(r.id.clone()),
            None if any_present => RoleDecision::Refuse,
            None => RoleDecision::Keep,
        }
    };
    let collect = |rules: &[Rule], pick: fn(&Rule) -> Option<&String>| {
        let mut out: Vec<String> = Vec::new();
        for r in rules {
            let Some(t) = pick(r) else { continue };
            for n in grants(r, t, attrs, groups) {
                if !out.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
                    out.push(n);
                }
            }
        }
        out
    };
    Plan {
        role,
        teams: collect(&c.attribute_team_mappings, |r| r.team.as_ref()),
        business_units: collect(&c.attribute_business_unit_mappings, |r| {
            r.business_unit.as_ref()
        }),
        access_profiles: collect(&c.attribute_access_profile_mappings, |r| {
            r.access_profile.as_ref()
        }),
        missing: missing.into_iter().collect(),
    }
}

/// New memberships after a sync granted `desired` (ids) from `src`: manual
/// memberships stay unless a grant takes them over; synced ones follow the
/// grants.
pub fn sync_memberships(
    current: &[Membership],
    desired: &[String],
    src: &str,
    now: &str,
) -> Vec<Membership> {
    let mut out: Vec<Membership> = current
        .iter()
        .filter(|m| !source::is_synced(&m.source) || desired.contains(&m.id))
        .cloned()
        .collect();
    for m in out.iter_mut() {
        if desired.contains(&m.id) && m.source == source::MANUAL {
            m.source = src.to_string(); // takeover
        }
    }
    for id in desired {
        if !out.iter().any(|m| &m.id == id) {
            out.push(Membership {
                id: id.clone(),
                source: src.to_string(),
                created_at: now.to_string(),
            });
        }
    }
    out
}

/// Team and business-unit names of a plan resolved to ids (case-insensitive);
/// unknown names are returned separately for creation.
pub fn resolve_names<'a>(
    names: &'a [String],
    known: impl Iterator<Item = (&'a str, &'a str)> + Clone,
) -> (Vec<String>, Vec<&'a String>) {
    let mut ids = Vec::new();
    let mut unknown = Vec::new();
    for n in names {
        match known.clone().find(|(_, name)| name.eq_ignore_ascii_case(n)) {
            Some((id, _)) => ids.push(id.to_string()),
            None => unknown.push(n),
        }
    }
    (ids, unknown)
}

/// A user's attributes as SCIM sent them, flattened for rules: core fields,
/// enterprise extension fields and custom extension fields by name.
pub fn scim_attributes(resource: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for k in [
        "userName",
        "displayName",
        "title",
        "userType",
        "externalId",
        "nickName",
        "locale",
    ] {
        if let Some(v) = resource.get(k).filter(|v| !v.is_null()) {
            out.insert(k.into(), v.clone());
        }
    }
    if let Some(n) = resource.get("name") {
        out.insert("name".into(), n.clone());
    }
    if let Some(r) = resource.get("roles").and_then(Value::as_array) {
        let names: Vec<Value> = r.iter().filter_map(|x| x.get("value").cloned()).collect();
        out.insert("roles".into(), Value::Array(names));
    }
    for (k, v) in resource {
        if k.starts_with("urn:")
            && k != "schemas"
            && let Some(ext) = v.as_object()
        {
            for (f, x) in ext {
                if f == "manager" {
                    if let Some(m) = x.get("value") {
                        out.insert("manager".into(), m.clone());
                    }
                } else {
                    out.insert(f.clone(), x.clone());
                }
            }
        }
    }
    out
}

/// A SCIM group: members by user id.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ScimGroup {
    pub id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(default)]
    pub member_ids: Vec<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl ConfigStore {
    pub async fn list_scim_groups(&self) -> Result<Vec<ScimGroup>> {
        self.doc_list(KIND_SCIM_GROUP).await
    }

    pub async fn put_scim_group(&self, g: &ScimGroup) -> Result<()> {
        self.doc_put(KIND_SCIM_GROUP, &g.id, &g.display_name, g)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configstore::identity::remember;
    use crate::configstore::org::{Permission, Role};
    use serde_json::json;

    fn org() -> OrgData {
        let role = |id: &str, name: &str, n: usize| Role {
            id: id.into(),
            name: name.into(),
            permissions: (0..n)
                .map(|i| Permission {
                    resource: format!("R{i}"),
                    operation: "View".into(),
                })
                .collect(),
            ..Default::default()
        };
        OrgData {
            roles: vec![
                role("1", "Admin", 10),
                role("2", "Developer", 5),
                role("3", "Viewer", 1),
            ],
            ..Default::default()
        }
    }

    fn cfg(v: Value) -> IdentityConfig {
        IdentityConfig {
            enabled: true,
            provider: "generic".into(),
            config: serde_json::from_value(v).unwrap(),
            ..Default::default()
        }
    }

    fn attrs(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn values_and_wildcards() {
        assert_eq!(match_value("Engineering", "engineering"), Some(None));
        assert_eq!(match_value("*", "Sales"), Some(Some("Sales".into())));
        assert_eq!(
            match_value(
                "Bifrost Playground: ${*} Team",
                "Bifrost Playground: Alpha Team"
            ),
            Some(Some("Alpha".into()))
        );
        assert_eq!(
            match_value("/${*}", "/Engineering"),
            Some(Some("Engineering".into()))
        );
        assert_eq!(match_value("x", "y"), None);
        let a = attrs(json!({"realm_access": {"roles": ["a", "b"]}, "dept": "Eng"}));
        assert_eq!(
            lookup(&a, "realm_access.roles"),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(lookup(&a, "missing"), None);
    }

    #[test]
    fn roles_by_strategy_and_refusal() {
        let rules = json!({"attributeRoleMappings": [
            {"attribute": "groups", "value": "devs", "role": "developer"},
            {"attribute": "groups", "value": "admins", "role": "admin"}
        ]});
        let c = cfg(rules.clone());
        let a = attrs(json!({"groups": ["devs", "admins"]}));
        assert_eq!(
            plan(&c, &org(), &a, &[]).role,
            RoleDecision::Set("1".into())
        );
        let mut ordered = rules;
        ordered["roleResolutionStrategy"] = json!("order");
        assert_eq!(
            plan(&cfg(ordered), &org(), &a, &[]).role,
            RoleDecision::Set("2".into())
        );
        // Present but unmatched: refused. Absent: kept.
        let a = attrs(json!({"groups": ["sales"]}));
        assert_eq!(plan(&c, &org(), &a, &[]).role, RoleDecision::Refuse);
        assert_eq!(plan(&c, &org(), &Map::new(), &[]).role, RoleDecision::Keep);
        // `*` matches any value only when the attribute is present.
        let star = cfg(
            json!({"attributeRoleMappings": [{"attribute": "dept", "value": "*", "role": "viewer"}]}),
        );
        assert_eq!(
            plan(&star, &org(), &attrs(json!({"dept": "x"})), &[]).role,
            RoleDecision::Set("3".into())
        );
        assert_eq!(
            plan(&star, &org(), &Map::new(), &[]).role,
            RoleDecision::Keep
        );
        // No role rules: the roles claim names a role.
        let none = cfg(json!({}));
        assert_eq!(
            plan(&none, &org(), &attrs(json!({"roles": ["VIEWER"]})), &[]).role,
            RoleDecision::Set("3".into())
        );
    }

    #[test]
    fn teams_units_profiles_and_groups() {
        let c = cfg(json!({
            "attributeTeamMappings": [
                {"attribute": "groups", "value": "Bifrost Playground: ${*} Team", "team": "${*}"},
                {"attribute": "dept", "value": "*", "team": "*"}
            ],
            "attributeBusinessUnitMappings": [{"attribute": "division", "value": "R&D", "businessUnit": "Research"}],
            "attributeAccessProfileMappings": [{"attribute": "displayName", "value": "platform", "accessProfile": "Baseline", "attributeType": "group"}]
        }));
        let a = attrs(
            json!({"groups": ["Bifrost Playground: Alpha Team"], "dept": "Eng", "division": "r&d"}),
        );
        let p = plan(&c, &org(), &a, &["Platform".into()]);
        assert_eq!(p.teams, vec!["Alpha".to_string(), "Eng".to_string()]);
        assert_eq!(p.business_units, vec!["Research".to_string()]);
        assert_eq!(p.access_profiles, vec!["Baseline".to_string()]);
        assert!(p.missing.is_empty());
    }

    #[test]
    fn memberships_follow_the_idp_and_take_over() {
        let m = |id: &str, s: &str| Membership {
            id: id.into(),
            source: s.into(),
            created_at: String::new(),
        };
        let current = vec![m("a", "manual"), m("b", "claims"), m("c", "manual")];
        let out = sync_memberships(&current, &["c".into(), "d".into()], "claims", "t");
        let got: Vec<(&str, &str)> = out
            .iter()
            .map(|m| (m.id.as_str(), m.source.as_str()))
            .collect();
        assert_eq!(got, [("a", "manual"), ("c", "claims"), ("d", "claims")]);
    }

    #[test]
    fn remembered_attributes() {
        let stored = attrs(json!({"dept": "Eng", "groups": ["x"]}));
        let sent = attrs(json!({"groups": []}));
        let m = remember(&stored, &sent);
        assert_eq!(m["dept"], "Eng");
        assert_eq!(m["groups"], json!([]));
    }

    #[test]
    fn issuers_and_validation() {
        let mut c = IdentityConfig {
            enabled: true,
            provider: "keycloak".into(),
            config: serde_json::from_value(
                json!({"clientId": "x", "serverUrl": "https://kc/realms/a", "realm": "a"}),
            )
            .unwrap(),
            ..Default::default()
        };
        assert_eq!(
            c.validate().unwrap_err(),
            "serverUrl must not include /realms/{realm}"
        );
        c.config.server_url = Some("https://kc/".into());
        assert_eq!(c.issuer().unwrap(), "https://kc/realms/a");
        assert!(c.validate().is_ok());
        c.provider = "entra".into();
        c.config.tenant_id = Some("t1".into());
        assert_eq!(
            c.issuer().unwrap(),
            "https://login.microsoftonline.com/t1/v2.0"
        );
        c.provider = "generic".into();
        c.config.issuer_url = Some("http://idp.example.com".into());
        assert_eq!(c.validate().unwrap_err(), "URL scheme must be https");
    }
}
