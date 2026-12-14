//! What adaptive routing saw and did: health over time (one sample a minute
//! per provider·model and key), figures per minute, recent changes, and
//! incidents. Kept in memory on each node; holds, incidents and recent
//! changes are also saved with the routing state (see `bootstrap`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering::Relaxed;

use ogr_core::{FailureClass, ProviderRegistry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::health::{Score, State};
use super::holds::{self, Hold, HoldRecord};
use super::settings::Settings;
use super::{AdaptiveRouting, KEY_DECISIONS, PROVIDER_DECISIONS};

const MINUTE_MS: u64 = 60_000;
const DAY_MS: u64 = 24 * 60 * MINUTE_MS;
/// A recovering incident with no request for this long is waiting for traffic.
const WAITING_AFTER_MS: u64 = 60 * MINUTE_MS;
/// Changes this long before an incident opened are shown with it.
const CHANGES_BEFORE_MS: u64 = 15 * MINUTE_MS;
const MAX_CHANGES: usize = 2000;
const MAX_EVENTS: usize = 500;

/// One minute of one row.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub minute: u64,
    pub state: State,
    /// 0 not held, 1 held, 2 held for a rate limit.
    pub held: u8,
    pub score: Score,
}

/// Figures of one minute.
#[derive(Debug, Clone, Default)]
pub struct MinuteStat {
    pub minute: u64,
    pub total: u64,
    pub chosen: u64,
    pub saved: u64,
    pub failed: u64,
    pub kept: u64,
    pub failed_by_class: Vec<u64>,
    pub provider_decisions: Vec<u64>,
    pub key_decisions: Vec<u64>,
}

/// provider, model, key id (`None`: the provider row).
pub type RowKey = (String, String, Option<String>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Change {
    pub at: u64,
    pub kind: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub key_id: Option<String>,
    pub detail: String,
}

impl Change {
    pub fn settings(at: u64, before: &Settings, after: &Settings) -> Self {
        let (b, a) = (before.to_json(), after.to_json());
        let mut changed = Vec::new();
        if let (Value::Object(b), Value::Object(a)) = (&b, &a) {
            for (k, v) in a {
                if b.get(k) != Some(v) {
                    changed.push(format!(
                        "{k}: {} → {v}",
                        b.get(k).cloned().unwrap_or(Value::Null)
                    ));
                }
            }
        }
        Self {
            at,
            kind: "settings_changed".into(),
            provider: None,
            key_id: None,
            detail: changed.join(", "),
        }
    }
}

/// Something that happened to a hold, waiting for the tick to file it under its incident.
#[derive(Debug, Clone)]
pub struct PendingEvent {
    pub at: u64,
    pub provider: String,
    pub key_id: String,
    pub model: Option<String>,
    pub kind: String,
    pub detail: String,
}

impl PendingEvent {
    pub fn new(at: u64, h: &Hold, kind: &str, detail: String) -> Self {
        Self {
            at,
            provider: h.provider.clone(),
            key_id: h.key_id.clone(),
            model: h.model.clone(),
            kind: kind.into(),
            detail,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Actions {
    pub held_key: bool,
    pub moved_traffic_off: bool,
    pub less_traffic: bool,
    pub checks: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Figures {
    pub requests_failed: u64,
    pub requests_saved: u64,
    pub kept_on_failing: u64,
    pub failed_checks: u32,
    pub refused_again: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub at: u64,
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Attention {
    pub code: String,
    pub why: String,
    pub what_to_do: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Incident {
    pub id: String,
    /// `provider_model`, `key_model` or `key`.
    pub scope: String,
    pub provider: String,
    pub model: Option<String>,
    pub key_id: Option<String>,
    pub key_name: Option<String>,
    pub opened_at: u64,
    pub ended_at: Option<u64>,
    pub status: String,
    /// A failure class, `errors` (a key failing steadily) or `every_key_failed`.
    pub reason: String,
    pub message: Option<String>,
    pub worst_state: State,
    pub state_now: State,
    pub actions: Actions,
    pub figures: Figures,
    pub events: Vec<Event>,
    pub settings: Value,
    #[serde(default)]
    pub attention: Option<Attention>,
    #[serde(default)]
    pub from_peer: bool,
}

pub const OPEN: [&str; 4] = [
    "needs_attention",
    "mitigated",
    "recovering",
    "waiting_for_traffic",
];

impl Incident {
    pub fn open(&self) -> bool {
        OPEN.contains(&self.status.as_str())
    }

    pub fn sid(&self) -> String {
        sid(
            &self.scope,
            &self.provider,
            self.key_id.as_deref(),
            self.model.as_deref(),
        )
    }

    fn duration(&self, now: u64) -> u64 {
        self.ended_at.unwrap_or(now).saturating_sub(self.opened_at)
    }

    fn push(&mut self, at: u64, kind: &str, detail: impl Into<String>) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(Event {
                at,
                kind: kind.into(),
                detail: detail.into(),
            });
        }
    }

    fn cause(&self) -> String {
        match self.reason.as_str() {
            "credential" => "Key rejected",
            "quota" => "Out of quota",
            "model_access" => "No model access",
            "model_gone" => "Model retired",
            "region_blocked" => "Region blocked",
            "rate_limit" => "Rate limited",
            "every_key_failed" => "Every key under it failed",
            _ => "Failing requests",
        }
        .to_string()
    }

    fn what_would_help(&self) -> Vec<Value> {
        let (text, link) = match (
            self.reason.as_str(),
            self.attention.as_ref().map(|a| a.code.as_str()),
        ) {
            (_, Some("kept")) => (
                "Turn on Redirect Away from Failing Providers, and Add Fallbacks When a Provider Is Named",
                "/workspace/adaptive-routing/settings",
            ),
            (_, Some("no_alternative")) => (
                "Add another key to the provider, or a fallback provider to the requests or a routing rule",
                "/workspace/providers",
            ),
            ("credential", _) => (
                "Replace the key in the provider's settings",
                "/workspace/providers",
            ),
            ("quota", _) => (
                "Raise the quota with the provider, or add another key",
                "/workspace/providers",
            ),
            ("rate_limit", _) => (
                "If it keeps happening, give the key more capacity or add another key alongside it",
                "/workspace/providers",
            ),
            ("model_access" | "model_gone" | "region_blocked", _) => (
                "Limit the key to the models it can serve, or route the model to another provider",
                "/workspace/providers",
            ),
            _ => return vec![],
        };
        vec![json!({"text": text, "link": link})]
    }

    pub fn summary(&self, now: u64) -> Value {
        json!({
            "id": self.id,
            "scope": self.scope,
            "provider": self.provider,
            "model": self.model,
            "key_id": self.key_id,
            "key_name": self.key_name,
            "opened_at": self.opened_at,
            "ended_at": self.ended_at,
            "duration_ms": self.duration(now),
            "status": self.status,
            "reason": self.reason,
            "cause": self.cause(),
            "worst_state": self.worst_state,
            "state_now": self.state_now,
            "actions": self.actions,
            "attention": self.attention.as_ref().map(|a| json!({"why": a.why, "what_to_do": a.what_to_do})),
        })
    }
}

fn sid(scope: &str, provider: &str, key: Option<&str>, model: Option<&str>) -> String {
    format!(
        "{scope}|{provider}|{}|{}",
        key.unwrap_or(""),
        model.unwrap_or("")
    )
}

#[derive(Debug, Clone)]
struct Released {
    reason: FailureClass,
    rung: u8,
    at: u64,
    operator: bool,
}

/// One problem seen this tick.
struct Cond {
    scope: &'static str,
    provider: String,
    model: Option<String>,
    key_id: Option<String>,
    reason: String,
    message: Option<String>,
    hold: Option<HoldRecord>,
    from_peer: bool,
}

#[derive(Default)]
pub struct History {
    pub timeline: HashMap<RowKey, VecDeque<Sample>>,
    pub minutes: VecDeque<MinuteStat>,
    pub incidents: Vec<Incident>,
    pub changes: VecDeque<Change>,
    released: HashMap<(String, String, Option<String>), Released>,
    fingerprints: HashMap<(String, String), u64>,
    pub key_names: HashMap<(String, String), String>,
    last_minute: u64,
}

impl History {
    pub fn resume_rung(
        &self,
        provider: &str,
        key_id: &str,
        model: Option<&str>,
        reason: FailureClass,
        now: u64,
    ) -> u8 {
        match self.released.get(&(
            provider.to_string(),
            key_id.to_string(),
            model.map(String::from),
        )) {
            Some(r)
                if !r.operator
                    && r.reason == reason
                    && now.saturating_sub(r.at) <= holds::RESUME_WITHIN_MS =>
            {
                r.rung
            }
            _ => 0,
        }
    }

    pub fn remember_release(&mut self, h: &Hold, now: u64, operator: bool) {
        self.released.insert(
            (h.provider.clone(), h.key_id.clone(), h.model.clone()),
            Released {
                reason: h.reason,
                rung: h.rung.load(Relaxed),
                at: now,
                operator,
            },
        );
    }

    pub fn record_change(&mut self, c: Change) {
        self.changes.push_back(c);
        while self.changes.len() > MAX_CHANGES {
            self.changes.pop_front();
        }
    }

    pub fn after_restore(&mut self) {
        self.incidents.sort_by_key(|i| i.opened_at);
    }

    /// Compare the configured keys with the last tick's: edited keys (their
    /// holds are released) and removed keys (forgotten).
    #[allow(clippy::type_complexity)]
    pub fn diff_keys(
        &mut self,
        seen: &HashMap<(String, String), (u64, String)>,
        registry: &ProviderRegistry,
        now: u64,
    ) -> (Vec<(String, String, String)>, Vec<(String, String)>) {
        let first = self.fingerprints.is_empty();
        let mut edited = Vec::new();
        let mut removed = Vec::new();
        let mut gone_providers = HashSet::new();
        for ((p, k), fp) in &self.fingerprints {
            if !seen.contains_key(&(p.clone(), k.clone())) {
                removed.push((p.clone(), k.clone()));
                if registry.get(p).is_none() {
                    gone_providers.insert(p.clone());
                }
            }
            if let Some((new_fp, name)) = seen.get(&(p.clone(), k.clone()))
                && new_fp != fp
            {
                edited.push((p.clone(), k.clone(), name.clone()));
            }
        }
        if !first {
            for (p, k) in &removed {
                if gone_providers.contains(p) {
                    continue;
                }
                let name = self
                    .key_names
                    .get(&(p.clone(), k.clone()))
                    .cloned()
                    .unwrap_or_else(|| k.clone());
                self.record_change(Change {
                    at: now,
                    kind: "key_removed".into(),
                    provider: Some(p.clone()),
                    key_id: Some(k.clone()),
                    detail: format!("Key {name} was removed"),
                });
            }
            for p in &gone_providers {
                self.record_change(Change {
                    at: now,
                    kind: "provider_removed".into(),
                    provider: Some(p.clone()),
                    key_id: None,
                    detail: format!("Provider {p} was removed"),
                });
            }
            for (p, k, name) in &edited {
                self.record_change(Change {
                    at: now,
                    kind: "key_edited".into(),
                    provider: Some(p.clone()),
                    key_id: Some(k.clone()),
                    detail: format!("Key {name} was edited"),
                });
            }
        }
        self.fingerprints = seen.iter().map(|(k, (fp, _))| (k.clone(), *fp)).collect();
        for (k, (_, name)) in seen {
            if !name.is_empty() {
                self.key_names.insert(k.clone(), name.clone());
            }
        }
        (edited, removed)
    }

    fn key_name(&self, p: &str, k: &str) -> String {
        self.key_names
            .get(&(p.to_string(), k.to_string()))
            .cloned()
            .unwrap_or_else(|| k.to_string())
    }

    /// File this tick's changes: incidents, events, and (once a minute) history.
    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &mut self,
        ar: &AdaptiveRouting,
        registry: &ProviderRegistry,
        settings: &Settings,
        now: u64,
        transitions: &[(String, String, String, State, State)],
        windows: &HashMap<(String, String, String), (u64, u64)>,
        pending: Vec<PendingEvent>,
    ) {
        let routes = ar.routes.load_full();
        let hm = ar.holds.load_full();
        let dirs = ar.directions.load_full();

        // Problems seen now.
        let mut conds: BTreeMap<String, Cond> = BTreeMap::new();
        let mut whole: HashSet<(String, String)> = HashSet::new();
        for h in holds::all(&hm) {
            let scope = if h.model.is_none() {
                "key"
            } else {
                "key_model"
            };
            if h.model.is_none() {
                whole.insert((h.provider.clone(), h.key_id.clone()));
            }
            conds.insert(
                sid(scope, &h.provider, Some(&h.key_id), h.model.as_deref()),
                Cond {
                    scope,
                    provider: h.provider.clone(),
                    model: h.model.clone(),
                    key_id: Some(h.key_id.clone()),
                    reason: h.reason.as_str().into(),
                    message: Some(h.message.clone()),
                    hold: Some(h.record()),
                    from_peer: h.from_peer,
                },
            );
        }
        for (p, keys) in routes.iter() {
            for (k, models) in keys {
                if whole.contains(&(p.clone(), k.clone())) {
                    continue;
                }
                for (m, r) in models {
                    if r.state() == State::Failed && holds::applicable(&hm, p, k, m).is_none() {
                        conds.insert(
                            sid("key_model", p, Some(k), Some(m)),
                            Cond {
                                scope: "key_model",
                                provider: p.clone(),
                                model: Some(m.clone()),
                                key_id: Some(k.clone()),
                                reason: "errors".into(),
                                message: None,
                                hold: None,
                                from_peer: false,
                            },
                        );
                    }
                }
            }
        }
        let mut dir_counts: HashMap<(String, String), (u64, u64)> = HashMap::new();
        for (p, models) in dirs.iter() {
            for (m, d) in models {
                dir_counts.insert(
                    (p.clone(), m.clone()),
                    (d.saved.swap(0, Relaxed), d.kept.swap(0, Relaxed)),
                );
                if d.state() == State::Failed {
                    conds.insert(
                        sid("provider_model", p, None, Some(m)),
                        Cond {
                            scope: "provider_model",
                            provider: p.clone(),
                            model: Some(m.clone()),
                            key_id: None,
                            reason: "every_key_failed".into(),
                            message: None,
                            hold: None,
                            from_peer: false,
                        },
                    );
                }
            }
        }

        // Routes an incident covers.
        let related = |inc: &Incident| -> Vec<(String, String, String)> {
            let mut out = Vec::new();
            if let Some(keys) = routes.get(&inc.provider) {
                for (k, models) in keys {
                    if inc.key_id.as_ref().is_some_and(|ik| ik != k) {
                        continue;
                    }
                    for m in models.keys() {
                        if inc.model.as_ref().is_some_and(|im| im != m) {
                            continue;
                        }
                        out.push((inc.provider.clone(), k.clone(), m.clone()));
                    }
                }
            }
            out
        };
        let route_of = |(p, k, m): &(String, String, String)| {
            routes
                .get(p)
                .and_then(|ks| ks.get(k))
                .and_then(|ms| ms.get(m))
                .cloned()
        };
        let alternatives = |p: &str, m: &str| -> usize {
            let mut names: HashSet<String> =
                registry.providers_for_bare_model(m).into_iter().collect();
            for (dp, models) in dirs.iter() {
                if models.contains_key(m) {
                    names.insert(dp.clone());
                }
            }
            names
                .into_iter()
                .filter(|x| x != p && ar.direction_state(x, m) != State::Failed)
                .count()
        };

        for inc in self.incidents.iter_mut().filter(|i| i.open()) {
            let rel = related(inc);
            let failed: u64 = rel
                .iter()
                .filter_map(|r| windows.get(r))
                .map(|(_, e)| *e)
                .sum();
            inc.figures.requests_failed += failed;
            if inc.scope == "provider_model"
                && let Some((saved, kept)) = inc
                    .model
                    .as_ref()
                    .and_then(|m| dir_counts.get(&(inc.provider.clone(), m.clone())))
            {
                inc.figures.requests_saved += saved;
                inc.figures.kept_on_failing += kept;
            }
            let before_status = inc.status.clone();
            let before_state = inc.state_now;
            match conds.remove(&inc.sid()) {
                Some(c) => {
                    inc.state_now = State::Failed;
                    inc.actions.moved_traffic_off = true;
                    if let Some(h) = &c.hold {
                        inc.actions.held_key = true;
                        inc.actions.checks = inc.actions.checks.max(h.checks);
                        inc.figures.failed_checks = inc.figures.failed_checks.max(h.failed_checks);
                        inc.figures.refused_again = inc.figures.refused_again.max(h.refused_again);
                        inc.reason = h.reason.clone();
                        inc.message = Some(h.message.clone());
                    }
                    inc.attention = attention(inc, settings, || {
                        inc.model
                            .as_deref()
                            .map(|m| alternatives(&inc.provider, m))
                            .unwrap_or(1)
                    });
                    inc.status = if inc.attention.is_some() {
                        "needs_attention"
                    } else {
                        "mitigated"
                    }
                    .into();
                }
                None => {
                    inc.attention = None;
                    let states: Vec<State> =
                        rel.iter().filter_map(route_of).map(|r| r.state()).collect();
                    let gone = match inc.scope.as_str() {
                        "provider_model" => registry.get(&inc.provider).is_none(),
                        _ => states.is_empty(),
                    };
                    let recovering = states.contains(&State::Recovering);
                    let last_used = rel
                        .iter()
                        .filter_map(route_of)
                        .map(|r| r.last_used.load(Relaxed))
                        .max()
                        .unwrap_or(0);
                    if gone {
                        inc.status = "no_longer_observed".into();
                        inc.ended_at = Some(now);
                    } else if recovering {
                        inc.state_now = State::Recovering;
                        inc.actions.less_traffic = true;
                        inc.status = if now.saturating_sub(last_used) >= WAITING_AFTER_MS {
                            "waiting_for_traffic"
                        } else {
                            "recovering"
                        }
                        .into();
                    } else {
                        inc.state_now = states.iter().copied().fold(State::Healthy, State::worst);
                        if inc.state_now == State::Failed {
                            // Failed again but under another scope (e.g. now a whole-key hold).
                            inc.state_now = State::Degraded;
                        }
                        inc.status = "resolved".into();
                        inc.ended_at = Some(now);
                        inc.push(now, "recovered", "Serves its share cleanly again");
                    }
                }
            }
            if !settings.history_enabled && inc.open() {
                inc.status = "no_longer_observed".into();
                inc.ended_at = Some(now);
            }
            inc.worst_state = State::worst(inc.worst_state, inc.state_now);
            if inc.state_now != before_state {
                inc.push(
                    now,
                    "state",
                    format!("{} → {}", before_state.as_str(), inc.state_now.as_str()),
                );
            }
            if inc.status != before_status {
                inc.push(now, "status", format!("{before_status} → {}", inc.status));
            }
        }

        // New problems.
        if settings.history_enabled {
            for (_, c) in conds {
                let key_name = c.key_id.as_ref().map(|k| self.key_name(&c.provider, k));
                let opened_at = c.hold.as_ref().map(|h| h.since).unwrap_or(now);
                let mut inc = Incident {
                    id: uuid::Uuid::new_v4().to_string(),
                    scope: c.scope.into(),
                    provider: c.provider,
                    model: c.model,
                    key_id: c.key_id,
                    key_name,
                    opened_at,
                    ended_at: None,
                    status: "mitigated".into(),
                    reason: c.reason,
                    message: c.message,
                    worst_state: State::Failed,
                    state_now: State::Failed,
                    actions: Actions {
                        held_key: c.hold.is_some(),
                        moved_traffic_off: true,
                        less_traffic: false,
                        checks: c.hold.as_ref().map(|h| h.checks).unwrap_or(0),
                    },
                    figures: Figures::default(),
                    events: Vec::new(),
                    settings: settings.to_json(),
                    attention: None,
                    from_peer: c.from_peer,
                };
                inc.attention = attention(&inc, settings, || {
                    inc.model
                        .as_deref()
                        .map(|m| alternatives(&inc.provider, m))
                        .unwrap_or(1)
                });
                if inc.attention.is_some() {
                    inc.status = "needs_attention".into();
                }
                let what = match inc.scope.as_str() {
                    "provider_model" => "Every key under it failed; traffic moved off".to_string(),
                    _ if inc.actions.held_key => {
                        format!("Held: {}", inc.message.clone().unwrap_or_default())
                    }
                    _ => "Failing steadily; out of rotation".to_string(),
                };
                inc.push(now, "state", what);
                self.incidents.push(inc);
            }
        }

        // Transitions of keys with an incident, and hold events.
        for (p, k, m, before, after) in transitions {
            if let Some(inc) = self.find_open(p, Some(k), Some(m)) {
                inc.push(
                    now,
                    "state",
                    format!("{} {}: {} → {}", k, m, before.as_str(), after.as_str()),
                );
            }
        }
        for ev in pending {
            let model = ev.model.as_deref();
            if let Some(inc) = self.find_open(&ev.provider, Some(&ev.key_id), model) {
                inc.push(ev.at, &ev.kind, ev.detail);
            } else if let Some(inc) = self.incidents.iter_mut().rev().find(|i| {
                i.provider == ev.provider
                    && i.key_id.as_deref() == Some(ev.key_id.as_str())
                    && (model.is_none() || i.model.as_deref() == model)
                    && i.ended_at
                        .is_some_and(|e| ev.at.saturating_sub(e) < 5 * MINUTE_MS)
            }) {
                // A release just after the incident closed still belongs to it.
                inc.push(ev.at, &ev.kind, ev.detail);
            }
        }

        // Once a minute: history and figures.
        let minute = now / MINUTE_MS;
        if minute != self.last_minute {
            self.last_minute = minute;
            let c = &ar.counters;
            let stat = MinuteStat {
                minute,
                total: c.total.swap(0, Relaxed),
                chosen: c.chosen.swap(0, Relaxed),
                saved: c.saved.swap(0, Relaxed),
                failed: c.failed.swap(0, Relaxed),
                kept: c.kept.swap(0, Relaxed),
                failed_by_class: c
                    .failed_by_class
                    .iter()
                    .map(|a| a.swap(0, Relaxed))
                    .collect(),
                provider_decisions: c
                    .provider_decisions
                    .iter()
                    .map(|a| a.swap(0, Relaxed))
                    .collect(),
                key_decisions: c.key_decisions.iter().map(|a| a.swap(0, Relaxed)).collect(),
            };
            if settings.history_enabled {
                self.minutes.push_back(stat);
                for (p, models) in dirs.iter() {
                    for (m, d) in models {
                        let st = d.take_minute_worst();
                        self.sample(
                            (p.clone(), m.clone(), None),
                            minute,
                            st,
                            0,
                            Score {
                                score: (d.weight() / 10).min(100) as u8,
                                ..Score::default()
                            },
                        );
                    }
                }
                for (p, keys) in routes.iter() {
                    for (k, models) in keys {
                        for (m, r) in models {
                            let (st, score) = r.take_minute_worst();
                            let held = match holds::applicable(&hm, p, k, m) {
                                Some(h) if h.reason == FailureClass::RateLimit => 2,
                                Some(_) => 1,
                                None => 0,
                            };
                            self.sample(
                                (p.clone(), m.clone(), Some(k.clone())),
                                minute,
                                st,
                                held,
                                score,
                            );
                        }
                    }
                }
                // Held keys that have not been sent a request here (e.g. held on a peer's word).
                for h in holds::all(&hm) {
                    let models: Vec<String> = match &h.model {
                        Some(m) => vec![m.clone()],
                        None => dirs
                            .get(&h.provider)
                            .map(|ms| ms.keys().cloned().collect())
                            .unwrap_or_default(),
                    };
                    let held = if h.reason == FailureClass::RateLimit {
                        2
                    } else {
                        1
                    };
                    for m in models {
                        let has_route = routes
                            .get(&h.provider)
                            .and_then(|ks| ks.get(&h.key_id))
                            .is_some_and(|ms| ms.contains_key(&m));
                        if !has_route {
                            self.sample(
                                (h.provider.clone(), m, Some(h.key_id.clone())),
                                minute,
                                State::Failed,
                                held,
                                Score::default(),
                            );
                        }
                    }
                }
            }
            let keep_from =
                minute.saturating_sub(settings.history_retention_days * DAY_MS / MINUTE_MS);
            for q in self.timeline.values_mut() {
                while q.front().is_some_and(|s| s.minute < keep_from) {
                    q.pop_front();
                }
            }
            self.timeline.retain(|_, q| !q.is_empty());
            while self.minutes.front().is_some_and(|s| s.minute < keep_from) {
                self.minutes.pop_front();
            }
            let cutoff = keep_from * MINUTE_MS;
            self.incidents
                .retain(|i| i.open() || i.ended_at.unwrap_or(now) >= cutoff);
            while self.changes.front().is_some_and(|c| c.at < cutoff) {
                self.changes.pop_front();
            }
        }
    }

    fn sample(&mut self, row: RowKey, minute: u64, state: State, held: u8, score: Score) {
        self.timeline.entry(row).or_default().push_back(Sample {
            minute,
            state,
            held,
            score,
        });
    }

    fn find_open(
        &mut self,
        provider: &str,
        key: Option<&str>,
        model: Option<&str>,
    ) -> Option<&mut Incident> {
        // The key's own incident (whole key), else the key on this model.
        let whole = sid("key", provider, key, None);
        let on_model = sid("key_model", provider, key, model);
        let idx = self
            .incidents
            .iter()
            .rposition(|i| i.open() && i.sid() == whole)
            .or_else(|| {
                self.incidents
                    .iter()
                    .rposition(|i| i.open() && i.sid() == on_model)
            })?;
        self.incidents.get_mut(idx)
    }

    // -------------------------------------------------------------- views

    /// Figures for a window (and the current minute, still counting).
    fn figures(&self, ar: &AdaptiveRouting, from: u64, to: u64) -> Value {
        let mut total = MinuteStat {
            failed_by_class: vec![0; FailureClass::ALL.len()],
            provider_decisions: vec![0; PROVIDER_DECISIONS.len()],
            key_decisions: vec![0; KEY_DECISIONS.len()],
            ..MinuteStat::default()
        };
        let add = |t: &mut MinuteStat, s: &MinuteStat| {
            t.total += s.total;
            t.chosen += s.chosen;
            t.saved += s.saved;
            t.failed += s.failed;
            t.kept += s.kept;
            for (a, b) in t.failed_by_class.iter_mut().zip(&s.failed_by_class) {
                *a += b;
            }
            for (a, b) in t.provider_decisions.iter_mut().zip(&s.provider_decisions) {
                *a += b;
            }
            for (a, b) in t.key_decisions.iter_mut().zip(&s.key_decisions) {
                *a += b;
            }
        };
        for s in self
            .minutes
            .iter()
            .filter(|s| s.minute * MINUTE_MS + MINUTE_MS > from && s.minute * MINUTE_MS <= to)
        {
            add(&mut total, s);
        }
        if to + MINUTE_MS >= ar.now() {
            let c = &ar.counters;
            add(
                &mut total,
                &MinuteStat {
                    minute: 0,
                    total: c.total.load(Relaxed),
                    chosen: c.chosen.load(Relaxed),
                    saved: c.saved.load(Relaxed),
                    failed: c.failed.load(Relaxed),
                    kept: c.kept.load(Relaxed),
                    failed_by_class: c.failed_by_class.iter().map(|a| a.load(Relaxed)).collect(),
                    provider_decisions: c
                        .provider_decisions
                        .iter()
                        .map(|a| a.load(Relaxed))
                        .collect(),
                    key_decisions: c.key_decisions.iter().map(|a| a.load(Relaxed)).collect(),
                },
            );
        }
        let named = |names: &[&str], v: &[u64]| -> Value {
            Value::Object(
                names
                    .iter()
                    .zip(v)
                    .filter(|(_, n)| **n > 0)
                    .map(|(k, n)| (k.to_string(), json!(n)))
                    .collect(),
            )
        };
        let classes: Vec<&str> = FailureClass::ALL.iter().map(|c| c.as_str()).collect();
        let in_window: Vec<&Incident> = self.window(from, to).collect();
        json!({
            "incidents": in_window.len(),
            "needs_attention": in_window.iter().filter(|i| i.status == "needs_attention").count(),
            "requests_total": total.total,
            "requests_saved": total.saved,
            "requests_failed": total.failed,
            "kept_on_failing": total.kept,
            "failed_by_class": named(&classes, &total.failed_by_class),
            "chosen_by_adaptive": total.chosen,
            "provider_decisions": named(&PROVIDER_DECISIONS, &total.provider_decisions),
            "key_decisions": named(&KEY_DECISIONS, &total.key_decisions),
        })
    }

    fn window(&self, from: u64, to: u64) -> impl Iterator<Item = &Incident> {
        self.incidents
            .iter()
            .filter(move |i| i.opened_at <= to && i.ended_at.is_none_or(|e| e >= from))
    }

    fn buckets(&self, row: &RowKey, from: u64, to: u64, n: u64) -> Vec<Value> {
        let width = ((to - from) / n).max(1);
        let samples = self.timeline.get(row);
        (0..n)
            .map(|i| {
                let start = from + i * width;
                let end = start + width;
                let mut worst: Option<State> = None;
                let mut held = 0u8;
                let mut count = 0u64;
                let mut score = 0u64;
                if let Some(q) = samples {
                    for s in q.iter().filter(|s| {
                        let t = s.minute * MINUTE_MS;
                        t >= start && t < end
                    }) {
                        count += 1;
                        score += s.score.score as u64;
                        worst = Some(worst.map_or(s.state, |w| State::worst(w, s.state)));
                        held = match (held, s.held) {
                            (0, h) => h,
                            (1, _) | (_, 1) => 1,
                            (h, _) => h,
                        };
                    }
                }
                let expected = (width / MINUTE_MS).max(1);
                json!({
                    "t": start,
                    "state": worst,
                    "held": match held { 1 => json!("held"), 2 => json!("rate_limit"), _ => Value::Null },
                    "coverage": if count == 0 { 0.0 } else { (count as f64 / expected as f64).min(1.0) },
                    "score": score.checked_div(count),
                })
            })
            .collect()
    }

    pub fn dashboard(&self, ar: &AdaptiveRouting, q: &ViewQuery) -> Value {
        let (from, to) = (q.from, q.to);
        let n = q.buckets.clamp(1, 500);
        let dirs = ar.directions.load();
        let routes = ar.routes.load();
        let hm = ar.holds.load();
        let now = ar.now();
        // Rows: providers·models with history in the window or measured now.
        let mut pm: BTreeMap<(String, String), HashSet<String>> = BTreeMap::new();
        for ((p, m, k), samples) in &self.timeline {
            if samples.back().is_some_and(|s| s.minute * MINUTE_MS >= from) {
                let e = pm.entry((p.clone(), m.clone())).or_default();
                if let Some(k) = k {
                    e.insert(k.clone());
                }
            }
        }
        for (p, keys) in routes.iter() {
            for (k, models) in keys {
                for m in models.keys() {
                    pm.entry((p.clone(), m.clone()))
                        .or_default()
                        .insert(k.clone());
                }
            }
        }
        // A held key shows on every row of its provider it holds back.
        for h in holds::all(&hm) {
            for ((p, m), keys) in pm.iter_mut() {
                if *p == h.provider && h.model.as_ref().is_none_or(|x| x == m) {
                    keys.insert(h.key_id.clone());
                }
            }
        }
        let mut rows = Vec::new();
        for ((p, m), keys) in pm {
            if q.provider.as_ref().is_some_and(|x| x != &p)
                || q.model.as_ref().is_some_and(|x| x != &m)
            {
                continue;
            }
            let mut held_keys = 0;
            let mut key_rows = Vec::new();
            let mut keys: Vec<String> = keys.into_iter().collect();
            keys.sort();
            for k in keys {
                let hold = holds::applicable(&hm, &p, &k, &m);
                if hold.is_some() {
                    held_keys += 1;
                }
                let state = routes
                    .get(&p)
                    .and_then(|ks| ks.get(&k))
                    .and_then(|ms| ms.get(&m))
                    .map(|r| r.state())
                    .unwrap_or(State::Unknown);
                key_rows.push(json!({
                    "key_id": k,
                    "key_name": self.key_name(&p, &k),
                    "state": if hold.is_some() { State::Failed } else { state },
                    "held": hold.map(|h| h.view(now)),
                    "buckets": self.buckets(&(p.clone(), m.clone(), Some(k.clone())), from, to, n),
                }));
            }
            if q.held_only && held_keys == 0 {
                continue;
            }
            let state = dirs
                .get(&p)
                .and_then(|ms| ms.get(&m))
                .map(|d| d.state())
                .unwrap_or(State::Healthy);
            rows.push(json!({
                "provider": p,
                "model": m,
                "state": state,
                "held_keys": held_keys,
                "buckets": self.buckets(&(p.clone(), m.clone(), None), from, to, n),
                "keys": key_rows,
            }));
        }
        let lane: Vec<Value> = self
            .window(from, to)
            .filter(|i| q.provider.as_ref().is_none_or(|x| x == &i.provider))
            .filter(|i| q.model.as_ref().is_none_or(|x| i.model.as_ref() == Some(x)))
            .map(|i| {
                json!({"id": i.id, "opened_at": i.opened_at, "ended_at": i.ended_at, "status": i.status,
                       "scope": i.scope, "provider": i.provider, "model": i.model,
                       "key_id": i.key_id, "key_name": i.key_name})
            })
            .collect();
        let s = ar.settings();
        json!({
            "from": from,
            "to": to,
            "bucket_ms": ((to - from) / n).max(1),
            "retention_days": s.history_retention_days,
            "history_enabled": s.history_enabled,
            "figures": self.figures(ar, from, to),
            "rows": rows,
            "incidents": lane,
        })
    }

    pub fn score(&self, row: &RowKey, from: u64, to: u64) -> Value {
        let points: Vec<Value> = self
            .timeline
            .get(row)
            .into_iter()
            .flatten()
            .filter(|s| {
                let t = s.minute * MINUTE_MS;
                t >= from && t <= to
            })
            .map(|s| {
                json!({
                    "t": s.minute * MINUTE_MS,
                    "score": s.score.score,
                    "error_penalty": s.score.error_penalty,
                    "latency_penalty": s.score.latency_penalty,
                    "load_penalty": s.score.load_penalty,
                    "recovery_boost": s.score.recovery_boost,
                    "state": s.state,
                })
            })
            .collect();
        json!({ "points": points })
    }

    pub fn incidents_view(&self, ar: &AdaptiveRouting, q: &ViewQuery) -> Value {
        let now = ar.now();
        let window: Vec<&Incident> = self.window(q.from, q.to).collect();
        let text = q.q.as_ref().map(|s| s.to_lowercase());
        let matches = |i: &&Incident| -> bool {
            let eq = |want: &Option<String>, have: Option<&str>| {
                want.as_ref().is_none_or(|w| Some(w.as_str()) == have)
            };
            eq(&q.status, Some(&i.status))
                && eq(&q.provider, Some(&i.provider))
                && eq(&q.model, i.model.as_deref())
                && eq(&q.reason, Some(&i.reason))
                && eq(&q.scope, Some(&i.scope))
                && eq(&q.worst_state, Some(i.worst_state.as_str()))
                && text.as_ref().is_none_or(|t| {
                    i.provider.to_lowercase().contains(t)
                        || i.model
                            .as_deref()
                            .is_some_and(|m| m.to_lowercase().contains(t))
                        || i.key_name
                            .as_deref()
                            .is_some_and(|k| k.to_lowercase().contains(t))
                        || i.key_id
                            .as_deref()
                            .is_some_and(|k| k.to_lowercase().contains(t))
                })
        };
        let mut list: Vec<&Incident> = window.iter().copied().filter(matches).collect();
        match q.sort.as_deref() {
            Some("oldest") => list.sort_by_key(|i| i.opened_at),
            Some("longest") => list.sort_by_key(|i| std::cmp::Reverse(i.duration(now))),
            Some("shortest") => list.sort_by_key(|i| i.duration(now)),
            Some("newest") => list.sort_by_key(|i| std::cmp::Reverse(i.opened_at)),
            _ => list.sort_by_key(|i| {
                (
                    i.status != "needs_attention",
                    !i.open(),
                    std::cmp::Reverse(i.opened_at),
                )
            }),
        }
        let mut resolved: Vec<u64> = list
            .iter()
            .filter(|i| i.status == "resolved")
            .map(|i| i.duration(now))
            .collect();
        resolved.sort();
        let longest = list
            .iter()
            .filter(|i| i.open())
            .max_by_key(|i| i.duration(now))
            .map(|i| json!({"id": i.id, "duration_ms": i.duration(now)}));
        let facet = |f: &dyn Fn(&Incident) -> Option<String>| -> Value {
            let mut m: BTreeMap<String, u64> = BTreeMap::new();
            for i in &window {
                if let Some(v) = f(i) {
                    *m.entry(v).or_default() += 1;
                }
            }
            json!(m)
        };
        json!({
            "incidents": list.iter().map(|i| i.summary(now)).collect::<Vec<_>>(),
            "total": list.len(),
            "window_total": window.len(),
            "figures": {
                "needs_attention": list.iter().filter(|i| i.status == "needs_attention").count(),
                "median_time_to_resolve_ms": resolved.get(resolved.len() / 2).copied().filter(|_| !resolved.is_empty()),
                "longest_ongoing": longest,
            },
            "facets": {
                "status": facet(&|i| Some(i.status.clone())),
                "provider": facet(&|i| Some(i.provider.clone())),
                "model": facet(&|i| i.model.clone()),
                "reason": facet(&|i| Some(i.reason.clone())),
                "scope": facet(&|i| Some(i.scope.clone())),
                "worst_state": facet(&|i| Some(i.worst_state.as_str().to_string())),
            },
        })
    }

    pub fn incident(&self, ar: &AdaptiveRouting, id: &str) -> Option<Value> {
        let i = self.incidents.iter().find(|i| i.id == id)?;
        let now = ar.now();
        let hold = i.key_id.as_ref().and_then(|k| {
            let hm = ar.holds.load();
            let kh = holds::lookup(&hm, &i.provider, k)?;
            match &i.model {
                Some(m) if i.scope == "key_model" => kh.models.get(m).map(|h| h.view(now)),
                _ => kh.whole.as_ref().map(|h| h.view(now)),
            }
        });
        let from = i.opened_at.saturating_sub(CHANGES_BEFORE_MS);
        let to = i.ended_at.unwrap_or(now);
        let changes: Vec<&Change> = self
            .changes
            .iter()
            .filter(|c| c.at >= from && c.at <= to)
            .filter(|c| {
                c.kind == "settings_changed"
                    || (c.provider.as_deref() == Some(&i.provider)
                        && (i.key_id.is_none() || c.key_id.is_none() || c.key_id == i.key_id))
            })
            .collect();
        let mut v = i.summary(now);
        let o = v.as_object_mut()?;
        o.insert("message".into(), json!(i.message));
        o.insert("hold".into(), hold.unwrap_or(Value::Null));
        o.insert("figures".into(), json!(i.figures));
        o.insert("recent_changes".into(), json!(changes));
        o.insert(
            "nodes".into(),
            json!([{
                "node": ar.node.id,
                "region": ar.node.region,
                "state": i.state_now,
                "from_peer": i.from_peer,
            }]),
        );
        o.insert("events".into(), json!(i.events));
        o.insert("what_would_help".into(), json!(i.what_would_help()));
        o.insert("settings".into(), i.settings.clone());
        Some(v)
    }
}

/// Why an incident needs an operator, if it does.
fn attention(
    inc: &Incident,
    s: &Settings,
    alternatives: impl FnOnce() -> usize,
) -> Option<Attention> {
    let a = |code: &str, why: &str, what: &str| {
        Some(Attention {
            code: code.into(),
            why: why.into(),
            what_to_do: what.into(),
        })
    };
    match inc.reason.as_str() {
        "credential" => {
            return a(
                "credential",
                "The provider keeps rejecting the key",
                "Replace the key in the provider's settings. A key change clears the hold and adaptive routing checks the new key on its own. Or release the key to check it now.",
            );
        }
        "quota" => {
            return a(
                "quota",
                "The key is out of quota",
                "Raise the quota with the provider, or release the key once it has room.",
            );
        }
        _ => {}
    }
    if inc.scope != "provider_model" {
        return None;
    }
    if inc.figures.kept_on_failing > 0 && !s.reroute_failed_directions {
        return a(
            "kept",
            "Requests that name the provider keep failing because redirecting is off",
            "Turn on Redirect Away from Failing Providers in the settings.",
        );
    }
    if inc.figures.requests_failed > 0 && alternatives() == 0 {
        return a(
            "no_alternative",
            "Requests are failing with no healthy key or provider to send them to",
            "Add another key to the provider, or a fallback provider to the requests or a routing rule. A provider that is down comes back on its own once it answers again.",
        );
    }
    None
}

/// Query of the dashboard, score and incident views.
#[derive(Debug, Clone, Default)]
pub struct ViewQuery {
    pub from: u64,
    pub to: u64,
    pub buckets: u64,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub held_only: bool,
    pub status: Option<String>,
    pub reason: Option<String>,
    pub scope: Option<String>,
    pub worst_state: Option<String>,
    pub q: Option<String>,
    pub sort: Option<String>,
}
