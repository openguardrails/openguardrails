//! Identity sync (Bifrost Enterprise `how-identity-sync-works`). Mapping rules applied on every sign-in and SCIM
//! write, the SCIM token, preview and reconcile.

use axum::{Router, body::Bytes, extract::State, routing::post};
use ogr_framework::configstore::Team;
use ogr_framework::configstore::identity::{IdentityConfig, remember};
use ogr_framework::configstore::identity_mapping::{
    Plan, RoleDecision, plan, resolve_names, sync_memberships,
};
use ogr_framework::configstore::org::{
    BusinessUnit, OrgData, User, generate_api_key, hash_secret, holder, source,
};
use serde_json::{Map, Value, json};

use crate::handlers::config::{ApiErr, ApiResult, err, ok, parse_object};
use crate::handlers::governance::{bool_field, load, new_id, now, opt_str, reload};
use crate::handlers::identity::Caller;
use crate::handlers::org::{audit, load_org};
use crate::state::{AppState, SharedState};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/governance/identity/scim-token",
            post(rotate_scim_token),
        )
        .route("/api/governance/identity/preview", post(preview))
        .route("/api/governance/identity/reconcile", post(reconcile))
}

/// Sign-in with mapping rules: creates or updates the user and applies the
/// plan. `None` refuses. Call under the write lock.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sign_in_user(
    state: &AppState,
    cfg: &IdentityConfig,
    org: &OrgData,
    existing: Option<User>,
    sub: &str,
    email: &str,
    name: &str,
    claims: Map<String, Value>,
) -> Result<Option<String>, ApiErr> {
    let attrs = match (&existing, cfg.scim_only()) {
        (Some(u), true) => u.attributes.clone(),
        (Some(u), false) => remember(&u.attributes, &claims),
        (None, _) => claims.clone(),
    };
    let groups = existing
        .as_ref()
        .map(|u| u.scim_groups.clone())
        .unwrap_or_default();
    let mut p = plan(cfg, org, &attrs, &groups);
    // No rule applies and the user has no role: the default role. (A
    // `Refuse` stays a refusal: the attribute is there but matches no rule.)
    let no_role = p.role == RoleDecision::Keep
        && existing.as_ref().and_then(|u| u.role_id.as_ref()).is_none();
    if no_role
        && let Some(r) = cfg
            .default_role_id
            .as_deref()
            .filter(|r| org.role(r).is_some())
    {
        p.role = RoleDecision::Set(r.to_string());
    }
    let refuses = |u: Option<&User>| match &p.role {
        RoleDecision::Refuse => true,
        RoleDecision::Keep => u.and_then(|u| u.role_id.as_ref()).is_none(),
        RoleDecision::Set(_) => false,
    };
    if existing.is_none() && refuses(None) {
        // Refused users are not created.
        return Ok(None);
    }
    let ts = now();
    let mut u = existing.unwrap_or_else(|| User {
        id: new_id(),
        email: email.to_string(),
        source: "oidc".into(),
        active: true,
        created_at: ts.clone(),
        ..Default::default()
    });
    u.external_id = Some(sub.to_string());
    if !name.is_empty() {
        u.name = name.to_string();
    }
    u.attributes = attrs;
    u.updated_at = ts;
    state.store.put_user(&u).await?;
    let src = if cfg.scim_only() {
        source::SCIM
    } else {
        source::CLAIMS
    };
    let d = apply(state, &u.id, &p, src).await?;
    if d.refused || d.role_after.is_none() {
        return Ok(None);
    }
    Ok(Some(u.id))
}

/// What a sync changed (or would change) for one user.
#[derive(Debug, Default)]
pub(crate) struct Diff {
    pub refused: bool,
    pub role_before: Option<String>,
    pub role_after: Option<String>,
    pub teams_added: Vec<String>,
    pub teams_removed: Vec<String>,
    pub business_units_added: Vec<String>,
    pub business_units_removed: Vec<String>,
    pub profiles_added: Vec<String>,
    pub profiles_removed: Vec<String>,
}

impl Diff {
    fn changed(&self) -> bool {
        self.refused
            || self.role_before != self.role_after
            || !(self.teams_added.is_empty()
                && self.teams_removed.is_empty()
                && self.business_units_added.is_empty()
                && self.business_units_removed.is_empty()
                && self.profiles_added.is_empty()
                && self.profiles_removed.is_empty())
    }

    fn json(&self, org: &OrgData, u: &User) -> Value {
        let role = |id: &Option<String>| {
            id.as_deref()
                .and_then(|r| org.role(r))
                .map(|r| r.name.clone())
        };
        let loses_all = !self.profiles_removed.is_empty()
            && org.copies_of(holder::USER, &u.id).len() + self.profiles_added.len()
                == self.profiles_removed.len();
        json!({
            "user_id": u.id,
            "email": u.email,
            "name": u.name,
            "refused": self.refused,
            "role_before": role(&self.role_before),
            "role_after": role(&self.role_after),
            "teams_added": self.teams_added,
            "teams_removed": self.teams_removed,
            "business_units_added": self.business_units_added,
            "business_units_removed": self.business_units_removed,
            "access_profiles_added": self.profiles_added,
            "access_profiles_removed": self.profiles_removed,
            "loses_all_access_profiles": loses_all,
        })
    }
}

fn team_names(gov: &ogr_framework::configstore::GovernanceData) -> Vec<(String, String)> {
    gov.teams
        .iter()
        .map(|t| (t.id.clone(), t.name.clone()))
        .collect()
}

/// Compare a plan with the user's current state.
pub(crate) fn diff(
    gov: &ogr_framework::configstore::GovernanceData,
    org: &OrgData,
    u: &User,
    p: &Plan,
) -> Diff {
    let mut d = Diff {
        role_before: u.role_id.clone(),
        role_after: match &p.role {
            RoleDecision::Set(r) => Some(r.clone()),
            RoleDecision::Keep => u.role_id.clone(),
            RoleDecision::Refuse => None,
        },
        refused: matches!(p.role, RoleDecision::Refuse)
            || (matches!(p.role, RoleDecision::Keep) && u.role_id.is_none()),
        ..Default::default()
    };
    let teams = team_names(gov);
    let team_name = |id: &str| {
        teams
            .iter()
            .find(|(i, _)| i == id)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| id.to_string())
    };
    let side = |current: &[ogr_framework::configstore::Membership],
                desired: &[String],
                known: &[(String, String)],
                name: &dyn Fn(&str) -> String|
     -> (Vec<String>, Vec<String>) {
        let (ids, unknown) =
            resolve_names(desired, known.iter().map(|(i, n)| (i.as_str(), n.as_str())));
        let mut added: Vec<String> = ids
            .iter()
            .filter(|id| !current.iter().any(|m| &m.id == *id))
            .map(|id| name(id))
            .collect();
        added.extend(unknown.into_iter().map(|n| format!("{n} (new)")));
        let removed = current
            .iter()
            .filter(|m| source::is_synced(&m.source) && !ids.contains(&m.id))
            .map(|m| name(&m.id))
            .collect();
        (added, removed)
    };
    (d.teams_added, d.teams_removed) = side(&u.teams, &p.teams, &teams, &team_name);
    let bus: Vec<(String, String)> = org
        .business_units
        .iter()
        .map(|b| (b.id.clone(), b.name.clone()))
        .collect();
    let bu_name = |id: &str| {
        org.business_unit(id)
            .map(|b| b.name.clone())
            .unwrap_or_else(|| id.to_string())
    };
    (d.business_units_added, d.business_units_removed) =
        side(&u.business_units, &p.business_units, &bus, &bu_name);
    let held = org.copies_of(holder::USER, &u.id);
    let wanted: Vec<&str> = p
        .access_profiles
        .iter()
        .filter_map(|n| {
            org.access_profiles
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(n))
                .map(|a| a.id.as_str())
        })
        .collect();
    d.profiles_added = wanted
        .iter()
        .filter(|id| !held.iter().any(|c| c.profile_id == **id))
        .filter_map(|id| org.access_profile(id).map(|a| a.name.clone()))
        .collect();
    d.profiles_removed = held
        .iter()
        .filter(|c| c.source == source::MAPPING && !wanted.contains(&c.profile_id.as_str()))
        .map(|c| c.name.clone())
        .collect();
    d
}

/// Apply a plan to a user (call under the write lock). Teams and business
/// units named by rules are created when missing. Returns the diff.
pub(crate) async fn apply(
    state: &AppState,
    user_id: &str,
    p: &Plan,
    src: &str,
) -> Result<Diff, ApiErr> {
    let gov = state.store.load_governance().await?;
    let org = state.store.load_org().await?;
    let mut u = org
        .user(user_id)
        .cloned()
        .ok_or_else(|| err(404, "User not found"))?;
    let d = diff(&gov, &org, &u, p);
    let ts = now();
    // Teams.
    let known = team_names(&gov);
    let (mut team_ids, unknown) = resolve_names(
        &p.teams,
        known.iter().map(|(i, n)| (i.as_str(), n.as_str())),
    );
    for name in unknown {
        let t = Team {
            id: new_id(),
            name: name.clone(),
            created_at: ts.clone(),
            updated_at: ts.clone(),
            ..Default::default()
        };
        state.store.put_team(&t).await?;
        team_ids.push(t.id);
    }
    // Business units.
    let known: Vec<(String, String)> = org
        .business_units
        .iter()
        .map(|b| (b.id.clone(), b.name.clone()))
        .collect();
    let (mut bu_ids, unknown) = resolve_names(
        &p.business_units,
        known.iter().map(|(i, n)| (i.as_str(), n.as_str())),
    );
    for name in unknown {
        let b = BusinessUnit {
            id: new_id(),
            name: name.clone(),
            created_at: ts.clone(),
            updated_at: ts.clone(),
            ..Default::default()
        };
        state.store.put_business_unit(&b).await?;
        bu_ids.push(b.id);
    }
    u.teams = sync_memberships(&u.teams, &team_ids, src, &ts);
    u.business_units = sync_memberships(&u.business_units, &bu_ids, src, &ts);
    let role_changed = d.role_after != u.role_id;
    u.role_id = d.role_after.clone();
    u.updated_at = ts;
    state.store.put_user(&u).await?;
    if role_changed {
        crate::handlers::access_profiles::sync_role_profiles(state, user_id).await?;
    }
    // Access profiles from rules: added from mappings, removed when no longer matched.
    let org = state.store.load_org().await?;
    let gov = state.store.load_governance().await?;
    let before = org.copies_of(holder::USER, user_id).len();
    let wanted: Vec<_> = p
        .access_profiles
        .iter()
        .filter_map(|n| {
            org.access_profiles
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(n))
        })
        .collect();
    for c in org.copies_of(holder::USER, user_id) {
        if c.source == source::MAPPING && !wanted.iter().any(|w| w.id == c.profile_id) {
            state.store.delete_copy(&gov, c).await?;
        }
    }
    for w in &wanted {
        crate::handlers::access_profiles::grant(state, &org, user_id, w, source::MAPPING).await?;
    }
    crate::handlers::access_profiles::user_key_lifecycle(state, user_id, before).await?;
    Ok(d)
}

/// Re-evaluate a user from their remembered attributes (SCIM writes,
/// reconcile). Call under the write lock.
pub(crate) async fn resync(state: &AppState, user_id: &str, src: &str) -> Result<Diff, ApiErr> {
    let cfg = state.store.identity_config().await?;
    let org = state.store.load_org().await?;
    let u = org
        .user(user_id)
        .ok_or_else(|| err(404, "User not found"))?;
    let p = plan(&cfg, &org, &u.attributes, &u.scim_groups);
    apply(state, user_id, &p, src).await
}

// ============================================================ API

/// Issue a new SCIM bearer token (the old one stops working). Shown once.
async fn rotate_scim_token(State(state): State<SharedState>, caller: Caller) -> ApiResult {
    let token = format!("ogr-scim-{}", &generate_api_key()[7..]);
    {
        let _w = state.store.write_lock.lock().await;
        let mut cfg = state.store.identity_config().await?;
        cfg.scim_token_hash = Some(hash_secret(&token));
        cfg.scim_token_prefix = Some(token.chars().take(16).collect());
        cfg.updated_at = now();
        state.store.put_identity_config(&cfg).await?;
    }
    audit(
        &state,
        &caller,
        "identity.scim_token_rotated",
        "identity",
        "scim",
        Value::Null,
    )
    .await;
    ok(json!({
        "message": "SCIM token created. Store it now: it is not shown again.",
        "token": token,
    }))
}

/// Users reconcile considers: synced users with stored data, not service accounts.
fn reconcilable(u: &User) -> bool {
    !u.service_account && u.source != source::MANUAL && !u.attributes.is_empty()
}

async fn preview(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let p = if body.is_empty() {
        Map::new()
    } else {
        parse_object(&body)?
    };
    let keep_missing = bool_field(&p, "keep_missing").unwrap_or(false);
    let only = opt_str(&p, "user_id");
    let cfg = state.store.identity_config().await?;
    let gov = load(&state).await?;
    let org = load_org(&state).await?;
    let mut changes = Vec::new();
    let (mut considered, mut skipped) = (0, 0);
    for u in org
        .users
        .iter()
        .filter(|u| only.as_ref().is_none_or(|o| &u.id == o))
    {
        if only.is_none() && !reconcilable(u) {
            continue;
        }
        let pl = plan(&cfg, &org, &u.attributes, &u.scim_groups);
        if keep_missing && !pl.missing.is_empty() {
            skipped += 1;
            continue;
        }
        considered += 1;
        let d = diff(&gov, &org, u, &pl);
        if d.changed() || only.is_some() {
            changes.push(d.json(&org, u));
        }
    }
    if only.is_some() && changes.is_empty() && considered == 0 && skipped == 0 {
        return Err(err(404, "User not found"));
    }
    let total = changes.len();
    changes.truncate(50);
    ok(json!({
        "users_considered": considered,
        "users_skipped": skipped,
        "users_changing": total,
        "sample": changes,
        "rules_version": cfg.updated_at,
    }))
}

async fn reconcile(State(state): State<SharedState>, caller: Caller, body: Bytes) -> ApiResult {
    let p = if body.is_empty() {
        Map::new()
    } else {
        parse_object(&body)?
    };
    let keep_missing = bool_field(&p, "keep_missing").unwrap_or(false);
    if let Some(v) = opt_str(&p, "rules_version") {
        let cfg = state.store.identity_config().await?;
        if v != cfg.updated_at {
            return Err(err(
                409,
                "the mapping rules changed since the preview: preview again",
            ));
        }
    }
    let (mut changed, mut skipped, mut refused) = (0, 0, 0);
    {
        let _w = state.store.write_lock.lock().await;
        let cfg = state.store.identity_config().await?;
        let org = state.store.load_org().await?;
        let src = if cfg.scim_enabled {
            source::SCIM
        } else {
            source::CLAIMS
        };
        for u in org.users.iter().filter(|u| reconcilable(u)) {
            let pl = plan(&cfg, &org, &u.attributes, &u.scim_groups);
            if keep_missing && !pl.missing.is_empty() {
                skipped += 1;
                continue;
            }
            let d = apply(&state, &u.id, &pl, src).await?;
            if d.changed() {
                changed += 1;
            }
            if d.refused {
                refused += 1;
                state.store.delete_user_sessions(&u.id).await?;
            }
        }
    }
    reload(&state).await;
    audit(
        &state,
        &caller,
        "identity.reconciled",
        "identity",
        "users",
        json!({"changed": changed}),
    )
    .await;
    ok(json!({ "users_changed": changed, "users_skipped": skipped, "users_without_role": refused }))
}
