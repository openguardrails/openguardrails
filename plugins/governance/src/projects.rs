//! Projects at request time (Bifrost Enterprise `projects`; data model in
//! `ogr_framework::projects`).
//!
//! A request names at most one project, with `x-ogr-project-id` or
//! `x-ogr-project-name` (Bifrost's `x-bf-project-id` / `x-bf-project-name`
//! are accepted too). If an id header is present at all it decides, even when
//! empty. The project is resolved once, when the caller is admitted, and
//! everything downstream reads the resolved project from the context:
//!
//! 1. Unknown, or not admitting the caller (explicit roster without them): 403
//!    `access_blocked`, `project "<name>" not found. …` (one answer for both).
//! 2. Disabled or expired: 403 `access_blocked`.
//! 3. Access composes per `access_rule` (`intersect` / `union`), for providers,
//!    models, keys, MCP tools and relays.
//! 4. `accounting_mode` picks the ledgers: the project's (and the member's
//!    slices), the caller's, or both. Model configs (deployment caps) always apply.

use std::collections::{HashMap, HashSet};

use ogr_core::Context;
use ogr_framework::configstore::{VirtualKey, VkProviderConfig};
use ogr_framework::projects::{
    Project, ProjectData, ProjectMember, accounting, rule, scope_global, scope_model,
    scope_provider,
};
use ogr_schemas::OgrError;
use serde_json::{Value, json};

use crate::{Chain, Snapshot, decision, refuse};

/// Headers that name a project by id (first present wins).
pub const ID_HEADERS: &[&str] = &["x-ogr-project-id", "x-bf-project-id"];
/// Headers that name a project by name.
pub const NAME_HEADERS: &[&str] = &["x-ogr-project-name", "x-bf-project-name"];

/// `Context::values`: the resolved project's id (what every consumer reads).
pub const CTX_PROJECT: &str = "governance_project";
/// `Context::values`: the project's MCP grant for the MCP manager (same
/// string as `ogr_mcp::manager::CTX_PROJECT_MCP_ACCESS`):
/// `{"project_id", "project_name", "access_rule", "mcp_configs", "virtual_mcps"}`.
pub const CTX_PROJECT_MCP_ACCESS: &str = "mcp-project-access";
/// `Context::values`: a per-request content logging decision (`true` keeps
/// content out of logs, `false` stores it) read by the logging plugin.
pub const CTX_DISABLE_CONTENT_LOGGING: &str = "disable_content_logging";

/// Projects and rosters as of the last reload.
#[derive(Default)]
pub(crate) struct Index {
    by_id: HashMap<String, Project>,
    by_name: HashMap<String, String>,
    members: HashMap<String, Vec<ProjectMember>>,
}

impl Index {
    pub(crate) fn build(d: ProjectData) -> Self {
        let mut i = Index::default();
        for m in d.members {
            i.members.entry(m.project_id.clone()).or_default().push(m);
        }
        for p in d.projects {
            i.by_name.insert(p.name.clone(), p.id.clone());
            i.by_id.insert(p.id.clone(), p);
        }
        i
    }
}

/// What a request named.
#[derive(Debug, Clone, PartialEq)]
pub enum Named {
    None,
    Id(String),
    Name(String),
}

/// Read the project headers (`get` returns a header's value when present).
pub fn named(get: impl Fn(&str) -> Option<String>) -> Named {
    if let Some(v) = ID_HEADERS.iter().find_map(|h| get(h)) {
        return Named::Id(v.trim().to_string());
    }
    match NAME_HEADERS.iter().find_map(|h| get(h)) {
        Some(v) => Named::Name(v.trim().to_string()),
        None => Named::None,
    }
}

/// A project a request is scoped to, and the caller's place on its roster.
#[derive(Clone, Copy)]
pub(crate) struct Resolved<'a> {
    pub project: &'a Project,
    pub member: Option<&'a ProjectMember>,
}

fn not_found(label: &str) -> OgrError {
    refuse(
        403,
        decision::ACCESS_BLOCKED,
        format!("project \"{label}\" not found. It does not exist or does not admit this request."),
    )
}

/// Resolve what a request named against the roster. `user` is the user behind
/// the caller's virtual key (a key owned by anyone else, or no key, is no user).
pub(crate) fn resolve<'a>(
    idx: &'a Index,
    named: &Named,
    user: Option<&str>,
) -> Result<Option<Resolved<'a>>, OgrError> {
    let (label, found) = match named {
        Named::None => return Ok(None),
        Named::Id(v) => (v, idx.by_id.get(v)),
        Named::Name(v) => (v, idx.by_name.get(v).and_then(|id| idx.by_id.get(id))),
    };
    let p = found.ok_or_else(|| not_found(label))?;
    let member = user.and_then(|u| idx.members.get(&p.id)?.iter().find(|m| m.user_id == u));
    if !p.is_open() && member.is_none() {
        return Err(not_found(label));
    }
    if !p.is_active {
        return Err(refuse(
            403,
            decision::ACCESS_BLOCKED,
            format!("project \"{}\" is disabled", p.name),
        ));
    }
    if p.expired(chrono::Utc::now()) {
        return Err(refuse(
            403,
            decision::ACCESS_BLOCKED,
            format!("project \"{}\" has expired", p.name),
        ));
    }
    Ok(Some(Resolved {
        project: p,
        member: if p.is_open() { None } else { member },
    }))
}

/// Resolve the project a request names (once) and stamp it on the context.
pub(crate) fn admit(
    ctx: &mut Context,
    snap: &Snapshot,
    vk: Option<&VirtualKey>,
) -> Result<(), OgrError> {
    if ctx.values.contains_key(CTX_PROJECT) {
        return Ok(());
    }
    let named = named(|h| ctx.header(h).map(String::from));
    let user = user_of(snap, vk);
    let Some(r) = resolve(&snap.projects, &named, user.as_deref())? else {
        return Ok(());
    };
    stamp(ctx, r.project);
    Ok(())
}

/// The user a virtual key authenticates (its owner, when the owner is a user).
pub(crate) fn user_of(snap: &Snapshot, vk: Option<&VirtualKey>) -> Option<String> {
    vk.and_then(|vk| snap.principal_of_vk(vk).user)
}

fn stamp(ctx: &mut Context, p: &Project) {
    ctx.values.insert(CTX_PROJECT.into(), json!(p.id));
    ctx.values.insert("project_id".into(), json!(p.id));
    ctx.values.insert("project_name".into(), json!(p.name));
    if let Some(d) = p.disable_content_logging {
        ctx.values
            .insert(CTX_DISABLE_CONTENT_LOGGING.into(), json!(d));
    }
    ctx.values.insert(
        CTX_PROJECT_MCP_ACCESS.into(),
        json!({
            "project_id": p.id,
            "project_name": p.name,
            "access_rule": p.access_rule,
            "mcp_configs": p.mcp_configs,
            "virtual_mcps": p.virtual_mcps,
        }),
    );
}

/// The project a context was scoped to at admission.
pub(crate) fn of_ctx<'a>(snap: &'a Snapshot, ctx: &Context) -> Option<Resolved<'a>> {
    let id = ctx.values.get(CTX_PROJECT)?.as_str()?;
    let p = snap.projects.by_id.get(id)?;
    let member = ctx
        .user
        .as_deref()
        .and_then(|u| {
            snap.projects
                .members
                .get(id)?
                .iter()
                .find(|m| m.user_id == u)
        })
        .filter(|_| !p.is_open());
    Some(Resolved { project: p, member })
}

// ------------------------------------------------------------- access

/// What the caller may reach on their own (key, profiles), as `authorize`
/// computed it.
pub(crate) struct CallerAccess<'a> {
    /// No virtual key: governance does not restrict the caller.
    pub unrestricted: bool,
    /// Provider policies (the key's own unless locked, then the profiles').
    pub pcs: Vec<&'a VkProviderConfig>,
    /// The key's own provider policies (for key restrictions).
    pub own: &'a [VkProviderConfig],
    /// Providers opened by profiles (all their keys).
    pub profile_providers: HashSet<String>,
    pub allow_all: bool,
    pub profile_all: bool,
    pub vk_allow_all: bool,
}

impl CallerAccess<'_> {
    fn knows_provider(&self, p: &str) -> bool {
        self.unrestricted || self.allow_all || self.pcs.iter().any(|pc| pc.provider == p)
    }

    /// The same answer `authorize` gives without a project.
    fn allows(&self, snap: &Snapshot, p: &str, m: &str) -> bool {
        if self.unrestricted {
            return true;
        }
        let matching: Vec<_> = self.pcs.iter().filter(|pc| pc.provider == p).collect();
        if matching.is_empty() {
            self.allow_all
        } else {
            matching.iter().any(|pc| snap.allows_model(pc, m)) || self.profile_all
        }
    }

    /// The caller holds no access at all: nothing of theirs can be charged.
    fn holds_nothing(&self) -> bool {
        !self.unrestricted && self.pcs.is_empty() && !self.allow_all
    }

    fn weight(&self, p: &str) -> Option<f64> {
        self.pcs
            .iter()
            .find(|pc| pc.provider == p)
            .and_then(|pc| pc.weight)
    }

    /// Keys of `p` the caller may use (`None`: all of them).
    fn keys(&self, p: &str) -> Option<HashSet<String>> {
        if !self.knows_provider(p) {
            return Some(HashSet::new());
        }
        if self.unrestricted
            || !self.own.iter().any(|pc| !pc.allows_all_keys())
            || self.profile_providers.contains(p)
            || self.profile_all
        {
            return None;
        }
        match self.own.iter().find(|pc| pc.provider == p) {
            Some(pc) if pc.allows_all_keys() => None,
            Some(pc) => Some(pc.key_ids.iter().cloned().collect()),
            None if self.vk_allow_all => None,
            None => Some(HashSet::new()),
        }
    }
}

fn combine(rule_: &str, caller: bool, project: bool) -> bool {
    match rule_ {
        rule::INTERSECT => caller && project,
        rule::UNION => caller || project,
        // An unknown rule must never widen a request.
        _ => false,
    }
}

/// Key sets: `None` is every key.
fn combine_keys(
    rule_: &str,
    a: Option<HashSet<String>>,
    b: Option<HashSet<String>>,
) -> Option<HashSet<String>> {
    match rule_ {
        rule::INTERSECT => match (a, b) {
            (None, x) | (x, None) => x,
            (Some(a), Some(b)) => Some(a.intersection(&b).cloned().collect()),
        },
        rule::UNION => match (a, b) {
            (None, _) | (_, None) => None,
            (Some(a), Some(b)) => Some(a.union(&b).cloned().collect()),
        },
        _ => Some(HashSet::new()),
    }
}

/// Enforce a scoped request's access to `prefix/bare` (or pick the provider of
/// a bare model) and narrow providers and keys. Returns the target provider.
pub(crate) fn authorize_access(
    ctx: &mut Context,
    req: &mut ogr_schemas::ChatRequest,
    snap: &Snapshot,
    r: Resolved<'_>,
    caller: &CallerAccess<'_>,
    prefix: Option<String>,
    bare: &str,
) -> Result<Option<String>, OgrError> {
    let p = r.project;
    let rule_ = p.access_rule.as_str();
    if caller.holds_nothing() && p.accounting_mode != accounting::PROJECT_ONLY {
        return Err(refuse(
            403,
            decision::ACCESS_BLOCKED,
            format!(
                "project \"{}\" charges the caller's own budgets (accounting mode {}), but this virtual key holds no access to charge",
                p.name, p.accounting_mode
            ),
        ));
    }
    let combined =
        |prov: &str, m: &str| combine(rule_, caller.allows(snap, prov, m), p.allows(prov, m));
    // Providers either side names, the caller's first (their weights lead).
    let mut named: Vec<String> = Vec::new();
    for prov in caller
        .pcs
        .iter()
        .map(|pc| pc.provider.clone())
        .chain(p.provider_configs.iter().map(|pc| pc.provider_name.clone()))
    {
        if !named.contains(&prov) {
            named.push(prov);
        }
    }
    // Union with a caller who may use every provider leaves providers open.
    let open = rule_ == rule::UNION && (caller.unrestricted || caller.allow_all);
    let mut target = prefix.clone();
    match &prefix {
        Some(prov) => {
            if !combined(prov, bare) {
                let known = caller.knows_provider(prov) || p.provider(prov).is_some();
                return Err(if known {
                    refuse(
                        403,
                        decision::MODEL_BLOCKED,
                        format!(
                            "model {bare} is not allowed for provider {prov} in project '{}'",
                            p.name
                        ),
                    )
                } else {
                    refuse(
                        403,
                        decision::PROVIDER_BLOCKED,
                        format!("provider {prov} is not allowed in project '{}'", p.name),
                    )
                });
            }
        }
        None => {
            let candidates: Vec<&String> =
                named.iter().filter(|prov| combined(prov, bare)).collect();
            if candidates.is_empty() {
                if !open {
                    return Err(refuse(
                        403,
                        decision::MODEL_BLOCKED,
                        format!("model {bare} is not allowed in project '{}'", p.name),
                    ));
                }
            } else {
                let weights: Vec<f64> = candidates
                    .iter()
                    .map(|prov| {
                        p.provider(prov)
                            .and_then(|pc| pc.weight)
                            .or_else(|| caller.weight(prov))
                            .unwrap_or(1.0)
                            .max(0.0)
                    })
                    .collect();
                let idx = crate::weighted_pick(&weights);
                let chosen = candidates[idx].clone();
                req.model = format!("{chosen}/{bare}");
                if req.fallbacks.is_none() && candidates.len() > 1 {
                    req.fallbacks = Some(
                        candidates
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| *i != idx)
                            .map(|(_, prov)| format!("{prov}/{bare}"))
                            .collect(),
                    );
                }
                target = Some(chosen);
            }
        }
    }
    if !open {
        let mut pool = named.clone();
        if caller.allow_all || caller.unrestricted {
            let mut all: Vec<&String> = snap.provider_keys.keys().collect();
            all.sort();
            for prov in all {
                if !pool.contains(prov) {
                    pool.push(prov.clone());
                }
            }
        }
        ctx.allowed_providers = Some(
            pool.into_iter()
                .filter(|prov| combined(prov, bare))
                .collect(),
        );
    }
    // Keys: per provider, the caller's and the project's sets composed.
    let mut narrowed = false;
    let mut ids: Vec<String> = Vec::new();
    let mut providers: Vec<&String> = snap.provider_keys.keys().collect();
    providers.sort();
    for prov in providers {
        let all = &snap.provider_keys[prov];
        let project_keys = match p.provider(prov) {
            Some(pc) => pc.keys().map(|k| k.iter().cloned().collect()),
            None => Some(HashSet::new()),
        };
        match combine_keys(rule_, caller.keys(prov), project_keys) {
            None => ids.extend(all.iter().cloned()),
            Some(set) => {
                if all.iter().any(|k| !set.contains(k)) {
                    narrowed = true;
                }
                ids.extend(all.iter().filter(|k| set.contains(*k)).cloned());
            }
        }
    }
    if narrowed {
        ctx.allowed_key_ids = Some(match ctx.allowed_key_ids.take() {
            Some(pinned) => pinned.into_iter().filter(|k| ids.contains(k)).collect(),
            None => ids,
        });
    }
    Ok(target)
}

// ------------------------------------------------------------- accounting

/// Level labels in refusals name the tier: `project 'eval' budget exceeded`,
/// `project 'eval' (provider anthropic) …`, `project member share 'eval' …`.
fn label(p: &Project, scope: &str, member: bool) -> String {
    let kind = if member {
        "project_member_share"
    } else {
        "project"
    };
    let tier = match scope.split_once(':') {
        Some(("provider", prov)) => format!(" (provider {prov})"),
        Some(("model", m)) => format!(" (model {m})"),
        _ => String::new(),
    };
    format!("{kind} '{}'{tier}", p.name)
}

/// The project's counters (and the member's slices of them) a request on
/// `provider/models` answers to.
pub(crate) fn project_counters(
    r: Resolved<'_>,
    provider: Option<&str>,
    models: &[&str],
    chain: &mut Chain,
) {
    let p = r.project;
    let mut scopes = vec![scope_global()];
    if let Some(prov) = provider {
        scopes.push(scope_provider(prov));
        for m in models.iter().filter(|m| !m.is_empty()) {
            let s = scope_model(prov, m);
            if !scopes.contains(&s) {
                scopes.push(s);
            }
        }
    }
    for s in &scopes {
        for id in p.budget_ids.get(s).into_iter().flatten() {
            chain.budgets.push((label(p, s, false), id.clone()));
            if let Some(m) = r.member
                && let Some(sh) = m.budget_shares.iter().find(|x| &x.source_budget_id == id)
            {
                chain
                    .budgets
                    .push((label(p, s, true), sh.budget_id.clone()));
            }
        }
        if let Some(id) = p.rate_limit_ids.get(s) {
            chain.rate_limits.push((label(p, s, false), id.clone()));
            if let Some(m) = r.member
                && let Some(sh) = m
                    .rate_limit_shares
                    .iter()
                    .find(|x| &x.source_rate_limit_id == id)
            {
                chain
                    .rate_limits
                    .push((label(p, s, true), sh.rate_limit_id.clone()));
            }
        }
    }
}

/// The chain of a scoped request: which ledgers its accounting mode charges.
/// `caller` is the caller's own chain (key, profiles, groups, model configs).
pub(crate) fn scoped_chain(
    caller: Chain,
    r: Resolved<'_>,
    provider: Option<&str>,
    models: &[&str],
) -> Chain {
    let mut c = caller;
    match r.project.accounting_mode.as_str() {
        accounting::PRINCIPAL_ONLY => return c,
        accounting::PROJECT_ONLY => {
            // Deployment-wide caps (model configs) still apply.
            c.budgets.retain(|(l, _)| l == "model_config");
            c.rate_limits.retain(|(l, _)| l == "model_config");
        }
        _ => {}
    }
    project_counters(r, provider, models, &mut c);
    c
}

// ------------------------------------------------------------- relays

/// A relay call scoped to a project.
#[derive(Debug, Clone)]
pub struct RelayScope {
    pub project_id: String,
    pub project_name: String,
    /// The counters the call answers to (replacing the caller's chain).
    pub chain: Chain,
}

fn relay_granted(grants: &[Value], relay: &str) -> bool {
    grants
        .iter()
        .any(|g| g.get("relay_name").and_then(Value::as_str) == Some(relay))
}

impl crate::Governance {
    /// Scope a relay call to the project its headers name (`None`: none named).
    /// `caller_granted` is whether the caller may call the relay on their own
    /// (`true` without a key); `caller_chain` the caller's relay chain.
    pub fn relay_project(
        &self,
        headers: &HashMap<String, String>,
        vk: Option<&VirtualKey>,
        relay: &str,
        caller_granted: bool,
        caller_chain: Chain,
    ) -> Result<Option<RelayScope>, OgrError> {
        let snap = self.snap.load();
        let named = named(|h| headers.get(h).cloned());
        let user = user_of(&snap, vk);
        let Some(r) = resolve(&snap.projects, &named, user.as_deref())? else {
            return Ok(None);
        };
        let p = r.project;
        if !combine(
            &p.access_rule,
            caller_granted,
            relay_granted(&p.relay_grants, relay),
        ) {
            return Err(refuse(
                403,
                "relay_blocked",
                format!("Relay '{relay}' is not allowed for project '{}'", p.name),
            ));
        }
        Ok(Some(RelayScope {
            project_id: p.id.clone(),
            project_name: p.name.clone(),
            chain: scoped_chain(caller_chain, r, None, &[]),
        }))
    }
}
