//! Who a request answers to (Bifrost Enterprise "what every request is
//! charged against"; `docs/design/governance.md`).
//!
//! A virtual key has at most one owner: a user, team, business unit or
//! customer. From the owner come
//! - the **groups above it** (a user's teams, business units, and every
//!   customer of those, each once; an entity and its customers), each charged
//!   with its legacy limits and its access profile copy;
//! - the **personal profiles** (a user owner's copies), of which exactly one
//!   pays per request: the first that allows the model and has room.
//!
//! Access adds up: the key may use what any personal or group profile allows,
//! plus its own provider configs when its owner holds no profile (a key whose
//! owner holds one is locked to its profiles).

use std::collections::HashMap;

use ogr_framework::configstore::org::{ProfileCopy, User, holder};
use ogr_framework::configstore::{VirtualKey, VkOwner, VkProviderConfig};
use serde_json::{Value, json};

use super::{Chain, Snapshot, UsageState, check_limits};

/// A group a request is charged to.
#[derive(Debug, Clone, PartialEq)]
pub struct Level {
    /// `team`, `business_unit` or `customer`.
    pub kind: &'static str,
    pub id: String,
    pub name: String,
}

/// The owner side of a request.
#[derive(Debug, Default)]
pub struct Principal<'a> {
    pub user: Option<&'a User>,
    /// Groups charged, in order: owner entity (or the user's teams, then
    /// business units), then customers.
    pub groups: Vec<Level>,
    /// The user owner's own profile copies (oldest first).
    pub personal: Vec<&'a ProfileCopy>,
    /// Profile copies of the groups above (each group holds at most one).
    pub group_copies: Vec<(&'a Level, &'a ProfileCopy)>,
    /// The owner holds a profile: the key's own policy and limits are unused.
    pub governed: bool,
}

impl Snapshot {
    fn level(&self, kind: &'static str, id: &str) -> Option<Level> {
        let name = match kind {
            holder::TEAM => self.teams.get(id)?.name.clone(),
            holder::BUSINESS_UNIT => self.business_units.get(id)?.name.clone(),
            holder::CUSTOMER => self.customers.get(id)?.name.clone(),
            _ => return None,
        };
        Some(Level {
            kind,
            id: id.to_string(),
            name,
        })
    }

    fn customers_of(&self, kind: &str, id: &str) -> Vec<String> {
        match kind {
            holder::TEAM => self
                .teams
                .get(id)
                .map(|t| t.customer_ids())
                .unwrap_or_default(),
            holder::BUSINESS_UNIT => self
                .business_units
                .get(id)
                .map(|b| b.customer_ids.clone())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Active, unexpired copies a holder has (oldest first).
    pub(crate) fn copies(&self, kind: &str, id: &str) -> Vec<&ProfileCopy> {
        let now = chrono::Utc::now();
        self.copies
            .get(&(kind.to_string(), id.to_string()))
            .map(|v| {
                v.iter()
                    .filter(|c| c.is_active)
                    .filter(|c| {
                        c.expires_at
                            .as_deref()
                            .and_then(ogr_framework::configstore::governance::parse_time)
                            .is_none_or(|t| t > now)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The groups a user answers to: teams, business units, then the
    /// customers of those (each once).
    pub(crate) fn user_groups(&self, user: &User) -> Vec<Level> {
        let mut out: Vec<Level> = Vec::new();
        for t in user.team_ids() {
            out.extend(self.level(holder::TEAM, t));
        }
        for b in user.business_unit_ids() {
            out.extend(self.level(holder::BUSINESS_UNIT, b));
        }
        let mut customers: Vec<String> = Vec::new();
        for l in &out {
            for c in self.customers_of(l.kind, &l.id) {
                if !customers.contains(&c) {
                    customers.push(c);
                }
            }
        }
        out.extend(
            customers
                .iter()
                .filter_map(|c| self.level(holder::CUSTOMER, c)),
        );
        out
    }

    /// The groups an entity-owned key answers to: the entity, then its customers.
    fn entity_groups(&self, kind: &'static str, id: &str) -> Vec<Level> {
        let mut out: Vec<Level> = self.level(kind, id).into_iter().collect();
        if kind != holder::CUSTOMER {
            out.extend(
                self.customers_of(kind, id)
                    .iter()
                    .filter_map(|c| self.level(holder::CUSTOMER, c)),
            );
        }
        out
    }

    /// Who a virtual key answers to.
    pub(crate) fn principal_of_vk(&self, vk: &VirtualKey) -> PrincipalOwned {
        let (user, groups, owner_kind) = match vk.owner() {
            VkOwner::User(u) => match self.users.get(u) {
                Some(user) => (Some(user.id.clone()), self.user_groups(user), holder::USER),
                None => (None, Vec::new(), holder::USER),
            },
            VkOwner::Team(t) => (None, self.entity_groups(holder::TEAM, t), holder::TEAM),
            VkOwner::BusinessUnit(b) => (
                None,
                self.entity_groups(holder::BUSINESS_UNIT, b),
                holder::BUSINESS_UNIT,
            ),
            VkOwner::Customer(c) => (
                None,
                self.entity_groups(holder::CUSTOMER, c),
                holder::CUSTOMER,
            ),
            VkOwner::None => (None, Vec::new(), ""),
        };
        PrincipalOwned {
            user,
            groups,
            owner_kind,
        }
    }

    /// The principal of a user acting without a virtual key (signed in).
    #[allow(dead_code)] // identity-inferred requests (user API keys at inference)
    pub(crate) fn principal_of_user(&self, user_id: &str) -> PrincipalOwned {
        PrincipalOwned {
            user: self.users.get(user_id).map(|u| u.id.clone()),
            groups: self
                .users
                .get(user_id)
                .map(|u| self.user_groups(u))
                .unwrap_or_default(),
            owner_kind: holder::USER,
        }
    }

    pub(crate) fn resolve<'a>(&'a self, p: &'a PrincipalOwned) -> Principal<'a> {
        let user = p.user.as_deref().and_then(|u| self.users.get(u));
        let personal = user
            .map(|u| self.copies(holder::USER, &u.id))
            .unwrap_or_default();
        let group_copies: Vec<(&Level, &ProfileCopy)> = p
            .groups
            .iter()
            .filter_map(|l| {
                self.copies(l.kind, &l.id)
                    .into_iter()
                    .next()
                    .map(|c| (l, c))
            })
            .collect();
        let governed = match p.owner_kind {
            holder::USER => !personal.is_empty(),
            "" => false,
            // The owner entity is the first group.
            _ => group_copies
                .first()
                .is_some_and(|(l, _)| l.kind == p.owner_kind && p.groups.first() == Some(*l)),
        };
        Principal {
            user,
            groups: p.groups.clone(),
            personal,
            group_copies,
            governed,
        }
    }

    /// Whether a profile allows `provider/model` (seeing through key aliases;
    /// `allow_all_providers` covers configured providers).
    pub(crate) fn profile_allows(&self, c: &ProfileCopy, provider: &str, model: &str) -> bool {
        match c.policy.provider(provider) {
            Some(pc) => self.allows_model(&pc.as_vk_provider_config(), model),
            None => c.policy.allow_all_providers && self.provider_keys.contains_key(provider),
        }
    }
}

/// [`Principal`] before borrowing the snapshot's copies.
#[derive(Debug, Clone, Default)]
pub struct PrincipalOwned {
    pub user: Option<String>,
    pub groups: Vec<Level>,
    pub owner_kind: &'static str,
}

impl<'a> Principal<'a> {
    /// Every profile copy the request may draw access from.
    pub fn all_copies(&self) -> impl Iterator<Item = &&'a ProfileCopy> {
        self.personal
            .iter()
            .chain(self.group_copies.iter().map(|(_, c)| c))
    }

    /// Provider policies the profiles grant (all keys of the provider).
    pub fn profile_provider_configs(&self) -> Vec<VkProviderConfig> {
        let mut out: Vec<VkProviderConfig> = Vec::new();
        for c in self.all_copies() {
            for pc in &c.policy.provider_configs {
                out.push(pc.as_vk_provider_config());
            }
        }
        out
    }

    pub fn any_allow_all_providers(&self) -> bool {
        self.all_copies().any(|c| c.policy.allow_all_providers)
    }

    /// MCP grants of the profiles (`[{mcp_client_id|mcp_client_name, tools_to_execute}]`).
    pub fn profile_mcp_configs(&self) -> Vec<Value> {
        self.all_copies()
            .flat_map(|c| c.policy.mcp_configs.iter().cloned())
            .collect()
    }

    pub fn profile_relay_allowed(&self, relay: &str) -> Option<&'a ProfileCopy> {
        self.all_copies()
            .find(|c| {
                c.policy
                    .relay_grants
                    .iter()
                    .any(|g| g.get("relay_name").and_then(Value::as_str) == Some(relay))
            })
            .copied()
    }
}

/// Level label of a copy's counters (used in refusal messages:
/// `team_access_profile 'Team Pool' budget exceeded`).
fn copy_level(kind: &str, c: &ProfileCopy) -> String {
    let k = match kind {
        holder::USER => "access_profile".to_string(),
        k => format!("{k}_access_profile"),
    };
    format!("{k} '{}'", c.name)
}

/// The counters of a profile copy that a request on `provider/models` uses.
pub(crate) fn copy_counters(
    kind: &str,
    c: &ProfileCopy,
    provider: Option<&str>,
    models: &[&str],
    chain: &mut Chain,
) {
    let level = copy_level(kind, c);
    let mut scopes = vec!["global".to_string()];
    if let Some(p) = provider {
        scopes.push(format!("provider:{p}"));
        for m in models.iter().filter(|m| !m.is_empty()) {
            scopes.push(format!("model:{p}/{m}"));
        }
    }
    for s in &scopes {
        for id in c.budget_ids.get(s).into_iter().flatten() {
            if !chain.budgets.iter().any(|(_, b)| b == id) {
                chain.budgets.push((level.clone(), id.clone()));
            }
        }
        if let Some(id) = c.rate_limit_ids.get(s)
            && !chain.rate_limits.iter().any(|(_, r)| r == id)
        {
            chain.rate_limits.push((level.clone(), id.clone()));
        }
    }
}

/// Group levels' counters: legacy limits and profile copies.
pub(crate) fn group_counters(
    snap: &Snapshot,
    p: &Principal<'_>,
    provider: Option<&str>,
    models: &[&str],
    chain: &mut Chain,
) {
    for l in &p.groups {
        let (budgets, rl) = match l.kind {
            holder::TEAM => (
                snap.team_budgets.get(&l.id),
                snap.teams.get(&l.id).and_then(|t| t.rate_limit_id.clone()),
            ),
            holder::BUSINESS_UNIT => (
                snap.bu_budgets.get(&l.id),
                snap.business_units
                    .get(&l.id)
                    .and_then(|b| b.rate_limit_id.clone()),
            ),
            holder::CUSTOMER => (
                snap.customer_budgets.get(&l.id),
                snap.customers
                    .get(&l.id)
                    .and_then(|c| c.rate_limit_id.clone()),
            ),
            _ => (None, None),
        };
        for id in budgets.into_iter().flatten() {
            chain.budgets.push((l.kind.to_string(), id.clone()));
        }
        if let Some(r) = rl {
            chain.rate_limits.push((l.kind.to_string(), r));
        }
    }
    for (l, c) in &p.group_copies {
        copy_counters(l.kind, c, provider, models, chain);
    }
}

/// Pick the personal profile that pays: the first (oldest) that allows the
/// model and whose counters have room. `None` when none can pay (group
/// profiles then pay alone).
pub(crate) fn paying_personal<'a>(
    snap: &Snapshot,
    p: &Principal<'a>,
    provider: Option<&str>,
    models: &[&str],
    usage: &mut UsageState,
) -> Option<&'a ProfileCopy> {
    let model = models.first().copied().unwrap_or("");
    p.personal
        .iter()
        .filter(|c| match provider {
            Some(prov) => snap.profile_allows(c, prov, model),
            None => {
                c.policy.allow_all_providers
                    || c.policy
                        .provider_configs
                        .iter()
                        .any(|pc| pc.allows_model(model))
            }
        })
        .find(|c| {
            let mut ch = Chain::default();
            copy_counters(holder::USER, c, provider, models, &mut ch);
            check_limits(usage, &ch).is_ok()
        })
        .copied()
}

/// Identity values a request carries for logs (user, business unit).
pub(crate) fn stamp_user(ctx: &mut ogr_core::Context, p: &Principal<'_>) {
    if let Some(u) = p.user {
        ctx.user = Some(u.id.clone());
        ctx.values.insert(
            "user_name".into(),
            json!(if u.name.is_empty() { &u.email } else { &u.name }),
        );
        ctx.values.insert("user_email".into(), json!(u.email));
    }
    let first = |kind: &str| p.groups.iter().find(|l| l.kind == kind);
    if ctx.team.is_none()
        && let Some(t) = first(holder::TEAM)
    {
        ctx.team = Some(t.id.clone());
        ctx.values.insert("team_name".into(), json!(t.name));
    }
    if let Some(b) = first(holder::BUSINESS_UNIT) {
        ctx.values.insert("business_unit_id".into(), json!(b.id));
        ctx.values
            .insert("business_unit_name".into(), json!(b.name));
    }
    if ctx.customer.is_none()
        && let Some(c) = first(holder::CUSTOMER)
    {
        ctx.customer = Some(c.id.clone());
        ctx.values.insert("customer_name".into(), json!(c.name));
    }
    let ids = |kind: &str| -> Vec<&str> {
        p.groups
            .iter()
            .filter(|l| l.kind == kind)
            .map(|l| l.id.as_str())
            .collect()
    };
    ctx.values
        .insert("team_ids".into(), json!(ids(holder::TEAM)));
    ctx.values.insert(
        "business_unit_ids".into(),
        json!(ids(holder::BUSINESS_UNIT)),
    );
    ctx.values
        .insert("customer_ids".into(), json!(ids(holder::CUSTOMER)));
}

/// Index of copies by holder (oldest first).
pub(crate) fn index_copies(copies: &[ProfileCopy]) -> HashMap<(String, String), Vec<ProfileCopy>> {
    let mut m: HashMap<(String, String), Vec<ProfileCopy>> = HashMap::new();
    for c in copies {
        m.entry((c.holder_kind.clone(), c.holder_id.clone()))
            .or_default()
            .push(c.clone());
    }
    for v in m.values_mut() {
        v.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    }
    m
}
