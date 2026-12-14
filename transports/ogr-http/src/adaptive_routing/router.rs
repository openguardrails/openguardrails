//! The engine hook: provider choice per request, key order per target, and
//! what each attempt tells about its key.
//!
//! Everything here runs on the request path: reads are `ArcSwap` loads and
//! atomics. The only lock is taken when a provider refuses a key (a hold).

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use ogr_core::routing::{classify, retry_after};
use ogr_core::{
    AdaptiveRouter, Context, FailureClass, Key, KeyPick, Outcome, ProviderRegistry, RouteTarget,
};
use ogr_governance::affinity::CATALOG_RESOLVED_KEY;
use ogr_schemas::split_model;
use rand::RngExt;
use serde_json::{Map, Value, json};

use super::health::{self, State};
use super::holds::{self, Hold};
use super::settings::RerouteTarget;
use super::{AdaptiveRouting, KEY_DECISIONS, PROVIDER_DECISIONS, decision_index};

/// Per-request notes the router keeps for itself in `ctx.values`.
const PLAN: &str = "_ogr_alb";
/// Prefix of the request-log metadata keys.
pub const META_PREFIX: &str = "ogr_alb_";

fn meta(ctx: &mut Context) -> &mut Map<String, Value> {
    let v = ctx
        .values
        .entry("log_metadata".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !v.is_object() {
        *v = Value::Object(Map::new());
    }
    v.as_object_mut().unwrap()
}

fn set_meta(ctx: &mut Context, key: &str, value: impl Into<String>) {
    meta(ctx).insert(format!("{META_PREFIX}{key}"), Value::String(value.into()));
}

fn plan_notes(ctx: &mut Context) -> &mut Map<String, Value> {
    let v = ctx
        .values
        .entry(PLAN.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !v.is_object() {
        *v = Value::Object(Map::new());
    }
    v.as_object_mut().unwrap()
}

/// Releases a check slot when the request ends without reporting (cancelled).
struct ProbeGuard {
    hold: Arc<Hold>,
    token: u64,
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        self.hold.free(self.token);
    }
}

/// One candidate provider for a model.
struct Candidate {
    provider: String,
    state: State,
    weight: u32,
    due: bool,
}

impl AdaptiveRouting {
    /// Whether a provider has a held key for the model whose wait is over
    /// and no check in flight here.
    fn due_hold(&self, registry: &ProviderRegistry, provider: &str, model: &str, now: u64) -> bool {
        let hm = self.holds.load();
        let Some(keys) = hm.get(provider) else {
            return false;
        };
        let Some(entry) = registry.get(provider) else {
            return false;
        };
        entry
            .config
            .keys
            .iter()
            .filter(|k| k.serves(model))
            .any(|k| {
                keys.get(&k.id)
                    .and_then(|kh| kh.applicable(model))
                    .is_some_and(|h| h.due(now) && !h.probing(now))
            })
    }

    fn candidates(
        &self,
        ctx: &Context,
        registry: &ProviderRegistry,
        model: &str,
        chain: &[RouteTarget],
        now: u64,
    ) -> Vec<Candidate> {
        let mut names = registry.providers_for_bare_model(model);
        for t in chain {
            if t.model == model && !names.contains(&t.provider) {
                names.push(t.provider.clone());
            }
        }
        names
            .into_iter()
            .filter(|p| {
                ctx.allowed_providers
                    .as_ref()
                    .is_none_or(|a| a.iter().any(|x| x == p))
            })
            .map(|p| {
                let (state, weight) = match self.direction(&p, model) {
                    Some(d) => (d.state(), d.weight()),
                    None => (State::Healthy, health::UNMEASURED_WEIGHT),
                };
                let due = state == State::Failed && self.due_hold(registry, &p, model, now);
                Candidate {
                    provider: p,
                    state,
                    weight,
                    due,
                }
            })
            .collect()
    }
}

/// Order usable providers: healthy first, then degraded; within a state, a
/// weighted draw so a better provider gets more traffic but not all of it.
fn rank(mut usable: Vec<&Candidate>) -> Vec<String> {
    let mut out = Vec::with_capacity(usable.len());
    let mut rng = rand::rng();
    usable.sort_by_key(|c| c.state.severity());
    while !usable.is_empty() {
        let tier = usable[0].state.severity();
        let n = usable
            .iter()
            .take_while(|c| c.state.severity() == tier)
            .count();
        let total: u64 = usable[..n].iter().map(|c| c.weight.max(1) as u64).sum();
        let mut r = rng.random_range(0..total);
        let mut idx = 0;
        for (i, c) in usable[..n].iter().enumerate() {
            let w = c.weight.max(1) as u64;
            if r < w {
                idx = i;
                break;
            }
            r -= w;
        }
        out.push(usable.remove(idx).provider.clone());
    }
    out
}

fn push_target(chain: &mut Vec<RouteTarget>, provider: &str, model: &str, added: bool) {
    if !chain
        .iter()
        .any(|t| t.provider == provider && t.model == model)
    {
        chain.push(RouteTarget {
            provider: provider.to_string(),
            model: model.to_string(),
            added,
        });
    }
}

/// Weighted order without replacement.
fn weighted_order(mut items: Vec<(Key, u32)>) -> Vec<Key> {
    let mut rng = rand::rng();
    let mut out = Vec::with_capacity(items.len());
    while !items.is_empty() {
        let total: u64 = items.iter().map(|(_, w)| *w as u64).sum();
        let idx = if total == 0 {
            0
        } else {
            let mut r = rng.random_range(0..total);
            let mut idx = items.len() - 1;
            for (i, (_, w)) in items.iter().enumerate() {
                if r < *w as u64 {
                    idx = i;
                    break;
                }
                r -= *w as u64;
            }
            idx
        };
        out.push(items.remove(idx).0);
    }
    out
}

impl AdaptiveRouter for AdaptiveRouting {
    fn active(&self) -> bool {
        true
    }

    fn plan(
        &self,
        ctx: &mut Context,
        registry: &ProviderRegistry,
        requested: &str,
        targets: &mut Vec<RouteTarget>,
    ) {
        let Some(first) = targets.first().cloned() else {
            return;
        };
        let s = self.settings();
        let now = self.now();
        // A request names its provider when the model it is dispatched with
        // does: the caller's, or the one a routing rule, model router, session
        // lock, virtual-key weight or escalation step pinned (Bifrost: direction
        // selection runs only when nothing upstream set the provider). The
        // model catalog resolver's pick is a default, not a pin: it stays open.
        let named = split_model(requested)
            .0
            .is_some_and(|p| registry.get(p).is_some())
            && ctx.values.get(CATALOG_RESOLVED_KEY).and_then(Value::as_str) != Some(requested);
        let model = first.model.clone();
        let dir_state = self.direction_state(&first.provider, &model);
        let mut excluded: Vec<String> = Vec::new();
        let mut rerouted: Option<RerouteTarget> = None;
        let own: Vec<RouteTarget> = targets[1..].to_vec();
        let prune = |chain: &mut Vec<RouteTarget>, excluded: &mut Vec<String>| {
            chain.retain(|t| {
                let st = self.direction_state(&t.provider, &t.model);
                let keep = st != State::Failed;
                if !keep {
                    excluded.push(format!("{}:failed", t.provider));
                }
                keep
            });
        };

        let decision: &str = if !s.direction_selection_enabled {
            "disabled"
        } else if !named {
            let cands = self.candidates(ctx, registry, &model, targets, now);
            if cands.is_empty() {
                "no_candidates"
            } else {
                for c in cands.iter().filter(|c| c.state == State::Failed) {
                    excluded.push(format!("{}:failed", c.provider));
                }
                let usable: Vec<&Candidate> =
                    cands.iter().filter(|c| c.state != State::Failed).collect();
                let ranked = rank(usable);
                let recheck = cands.iter().find(|c| c.due);
                let mut chain = Vec::new();
                let decision = match (recheck, ranked.first()) {
                    // A held key is due: one request checks it, the healthy ones behind it.
                    (Some(c), _) => {
                        excluded.retain(|e| !e.starts_with(&format!("{}:", c.provider)));
                        push_target(&mut chain, &c.provider, &model, false);
                        "recheck"
                    }
                    (None, Some(best)) => {
                        push_target(&mut chain, best, &model, false);
                        "selected"
                    }
                    // Every provider failed: keep the request's own primary.
                    (None, None) => {
                        push_target(&mut chain, &first.provider, &model, false);
                        "selected"
                    }
                };
                let mut own_chain = own.clone();
                if s.prune_failed_fallbacks {
                    prune(&mut own_chain, &mut excluded);
                }
                for t in own_chain {
                    // The catalog resolver's candidates are re-ranked here.
                    let is_candidate =
                        t.model == model && cands.iter().any(|c| c.provider == t.provider);
                    if !is_candidate {
                        push_target(&mut chain, &t.provider, &t.model, t.added);
                    }
                }
                for p in &ranked {
                    push_target(
                        &mut chain,
                        p,
                        &model,
                        !targets.iter().any(|t| &t.provider == p && t.model == model),
                    );
                }
                *targets = chain;
                decision
            }
        } else if dir_state == State::Failed {
            let due = self.due_hold(registry, &first.provider, &model, now);
            if !s.reroute_failed_directions {
                if let Some(d) = self.direction(&first.provider, &model) {
                    d.kept.fetch_add(1, Relaxed);
                }
                self.counters.kept.fetch_add(1, Relaxed);
                "pinned_kept_failed"
            } else if due {
                // The named provider checks its held key; healthy providers behind it.
                let mut chain = targets.clone();
                let cands = self.candidates(ctx, registry, &model, targets, now);
                let usable: Vec<&Candidate> = cands
                    .iter()
                    .filter(|c| c.state != State::Failed && c.provider != first.provider)
                    .collect();
                for p in rank(usable) {
                    push_target(&mut chain, &p, &model, true);
                }
                *targets = chain;
                "pinned_recheck"
            } else {
                let mut new_primary: Option<RouteTarget> = None;
                let mut target = RerouteTarget::Pool;
                if s.reroute_target == RerouteTarget::Fallbacks {
                    new_primary = own
                        .iter()
                        .find(|t| self.direction_state(&t.provider, &t.model) != State::Failed)
                        .cloned();
                    target = RerouteTarget::Fallbacks;
                }
                if new_primary.is_none() {
                    target = RerouteTarget::Pool;
                    let cands = self.candidates(ctx, registry, &model, targets, now);
                    let usable: Vec<&Candidate> = cands
                        .iter()
                        .filter(|c| c.state != State::Failed && c.provider != first.provider)
                        .collect();
                    new_primary = rank(usable).into_iter().next().map(|p| RouteTarget {
                        provider: p,
                        model: model.clone(),
                        added: true,
                    });
                }
                match new_primary {
                    None => "pinned_no_alternative",
                    Some(np) => {
                        excluded.push(format!("{}:failed", first.provider));
                        let mut chain = vec![np.clone()];
                        let mut own_chain: Vec<RouteTarget> =
                            own.iter().filter(|t| **t != np).cloned().collect();
                        if s.prune_failed_fallbacks {
                            prune(&mut own_chain, &mut excluded);
                        }
                        for t in own_chain {
                            push_target(&mut chain, &t.provider, &t.model, t.added);
                        }
                        // A node's view of a failure can be out of date: keep it last.
                        push_target(&mut chain, &first.provider, &first.model, false);
                        *targets = chain;
                        rerouted = Some(target);
                        "pinned_rerouted"
                    }
                }
            }
        } else {
            let followed = ctx
                .values
                .get("session_followed")
                .and_then(|f| f.get("route"))
                .is_some_and(|r| !r.is_null());
            if s.append_fallbacks_to_pinned {
                let mut chain = vec![first.clone()];
                let mut own_chain = own.clone();
                if s.prune_failed_fallbacks {
                    prune(&mut own_chain, &mut excluded);
                }
                for t in own_chain {
                    push_target(&mut chain, &t.provider, &t.model, t.added);
                }
                let cands = self.candidates(ctx, registry, &model, targets, now);
                let usable: Vec<&Candidate> =
                    cands.iter().filter(|c| c.state != State::Failed).collect();
                for p in rank(usable) {
                    push_target(&mut chain, &p, &model, true);
                }
                *targets = chain;
            }
            if followed {
                "session_affinity"
            } else {
                "pinned"
            }
        };

        self.counters.total.fetch_add(1, Relaxed);
        self.counters.provider_decisions[decision_index(&PROVIDER_DECISIONS, decision)]
            .fetch_add(1, Relaxed);
        if matches!(decision, "selected" | "recheck" | "pinned_rerouted") {
            self.counters.chosen.fetch_add(1, Relaxed);
        }
        let added: Vec<Value> = targets
            .iter()
            .filter(|t| t.added)
            .map(|t| json!(format!("{}/{}", t.provider, t.model)))
            .collect();
        let requested_provider = if named {
            first.provider.clone()
        } else {
            String::new()
        };
        let notes = plan_notes(ctx);
        notes.insert("added".into(), Value::Array(added));
        notes.insert("rerouted".into(), json!(rerouted.is_some()));
        notes.insert("requested_provider".into(), json!(requested_provider));
        notes.insert("model".into(), json!(model));
        set_meta(ctx, "decision", decision);
        set_meta(ctx, "direction_state", dir_state.as_str());
        if named {
            set_meta(ctx, "requested_provider", first.provider.clone());
        }
        set_meta(ctx, "requested_model", model.clone());
        if let Some(t) = targets.first() {
            set_meta(ctx, "refined_model", t.model.clone());
        }
        if let Some(t) = rerouted {
            set_meta(ctx, "rerouted", "true");
            set_meta(ctx, "reroute_target", t.as_str());
        }
        if !excluded.is_empty() {
            excluded.dedup();
            set_meta(ctx, "excluded_providers", excluded.join(","));
        }
        if let Some(r) = &self.node.region {
            set_meta(ctx, "region", r.clone());
        }
    }

    fn order_keys(
        &self,
        ctx: &mut Context,
        provider: &str,
        model: &str,
        keys: Vec<Key>,
        pick: KeyPick<'_>,
    ) -> Vec<Key> {
        let now = self.now();
        // Used as given: a pinned key or a provider with one key.
        let fixed = if pick.rule_pinned {
            Some("rule_pinned")
        } else if pick.caller_pinned {
            Some("caller_pinned")
        } else if keys.len() <= 1 {
            Some("single")
        } else {
            None
        };
        let hm = self.holds.load();
        let mut decisions: Map<String, Value> = Map::new();
        let mut skipped: Vec<String> = Vec::new();
        let ordered: Vec<Key> = if let Some(d) = fixed {
            for k in &keys {
                let d = match holds::applicable(&hm, provider, &k.id, model) {
                    Some(_) => "recheck",
                    None => d,
                };
                decisions.insert(k.id.clone(), json!(d));
            }
            keys
        } else {
            let s = self.settings();
            let mut probe: Option<Key> = None;
            let mut usable: Vec<(Key, u32)> = Vec::new();
            let mut failed: Vec<Key> = Vec::new();
            let mut held: Vec<(Key, u64)> = Vec::new();
            for k in keys {
                if let Some(h) = holds::applicable(&hm, provider, &k.id, model) {
                    if probe.is_none()
                        && let Some(token) = h.try_claim(now)
                    {
                        ctx.guards.push(Arc::new(ProbeGuard {
                            hold: h.clone(),
                            token,
                        }));
                        let tokens = plan_notes(ctx).entry("probes").or_insert_with(|| json!([]));
                        if let Value::Array(a) = tokens {
                            a.push(json!(token));
                        }
                        decisions.insert(k.id.clone(), json!("probe"));
                        probe = Some(k);
                    } else {
                        skipped.push(format!(
                            "{}:held {}",
                            if k.name.is_empty() { &k.id } else { &k.name },
                            h.reason.as_str()
                        ));
                        held.push((k, h.until.load(Relaxed)));
                    }
                    continue;
                }
                if !s.route_selection_enabled {
                    let w = (k.weight.max(0.0) * 1000.0) as u32;
                    usable.push((k, w));
                    continue;
                }
                match self.route(provider, &k.id, model) {
                    Some(r) if r.state() == State::Failed => failed.push(k),
                    Some(r) => {
                        let w = r.weight();
                        usable.push((k, w));
                    }
                    None => usable.push((k, health::UNMEASURED_WEIGHT)),
                }
            }
            let how = if s.route_selection_enabled {
                "weighted"
            } else {
                "static"
            };
            let mut out: Vec<Key> = Vec::new();
            out.extend(probe);
            let mut rest = weighted_order(usable);
            // Session affinity keeps a session on its key, unless it is held or failing.
            if let Some(pref) = pick.preferred
                && let Some(pos) = rest.iter().position(|k| k.id == pref)
            {
                let k = rest.remove(pos);
                rest.insert(0, k);
            }
            for k in &rest {
                decisions.insert(k.id.clone(), json!(how));
            }
            out.extend(rest);
            for k in &failed {
                decisions.insert(k.id.clone(), json!(how));
            }
            out.extend(failed);
            if out.is_empty() {
                // Every key is held: send anyway; the answer counts as a check.
                held.sort_by_key(|(_, until)| *until);
                for (k, _) in &held {
                    decisions.insert(k.id.clone(), json!("recheck"));
                }
                skipped.clear();
                out.extend(held.into_iter().map(|(k, _)| k));
            }
            out
        };
        let notes = plan_notes(ctx);
        let kp = notes
            .entry("keys")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(o) = kp {
            for (k, v) in decisions {
                o.insert(format!("{provider}|{k}"), v);
            }
        }
        if !skipped.is_empty() {
            set_meta(ctx, "excluded_keys", skipped.join(","));
        }
        ordered
    }

    fn model_latency_ms(&self, provider: &str, model: &str) -> Option<f64> {
        let routes = self.routes.load();
        let (mut sum, mut n) = (0.0, 0u32);
        for by_model in routes.get(provider).into_iter().flat_map(|k| k.values()) {
            if let Some(ms) = by_model.get(model).and_then(|r| r.latency_ms()) {
                sum += ms;
                n += 1;
            }
        }
        if n > 0 {
            return Some(sum / n as f64);
        }
        // A keyless provider (or the caller's own credential) has no key routes.
        self.keyless_latency_ms(provider, model)
    }

    fn observe_keyless(&self, provider: &str, model: &str, latency: std::time::Duration) {
        self.record_keyless(provider, model, latency);
    }

    fn report(
        &self,
        ctx: &mut Context,
        provider: &str,
        model: &str,
        key: &Key,
        attempt: usize,
        outcome: Outcome<'_>,
    ) {
        let now = self.now();
        let route = self.route_or_insert(provider, &key.id, model);
        let notes = ctx.values.get(PLAN);
        let planned = notes
            .and_then(|n| n.get("keys"))
            .and_then(|k| k.get(format!("{provider}|{}", key.id)))
            .and_then(Value::as_str)
            .unwrap_or("weighted")
            .to_string();
        let key_decision = if attempt > 0 && planned != "probe" && planned != "recheck" {
            "failover".to_string()
        } else {
            planned
        };
        let added = notes
            .and_then(|n| n.get("added"))
            .and_then(Value::as_array)
            .is_some_and(|a| {
                a.iter()
                    .any(|v| v.as_str() == Some(&format!("{provider}/{model}")))
            });
        let rerouted = notes
            .and_then(|n| n.get("rerouted"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requested_provider = notes
            .and_then(|n| n.get("requested_provider"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let requested_model = notes
            .and_then(|n| n.get("model"))
            .and_then(Value::as_str)
            .unwrap_or(model)
            .to_string();
        let probe_tokens: Vec<u64> = notes
            .and_then(|n| n.get("probes"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        self.counters.key_decisions[decision_index(&KEY_DECISIONS, &key_decision)]
            .fetch_add(1, Relaxed);

        let hold = self.hold_for(provider, &key.id, model);
        let token = hold
            .as_ref()
            .and_then(|h| probe_tokens.iter().copied().find(|t| h.claimed_by(*t)));
        let is_check = token.is_some();
        if let (Some(h), Some(t)) = (&hold, token) {
            h.free(t);
        }

        let mut failure: Option<FailureClass> = None;
        match outcome {
            Outcome::Served { latency } => {
                route.record_ok(now, latency.as_micros() as u64);
                if let Some(h) = &hold {
                    let why = if is_check {
                        "the check served"
                    } else {
                        "a request served"
                    };
                    self.release(
                        Some(provider),
                        Some(&key.id),
                        h.model.as_deref(),
                        why,
                        false,
                    );
                }
                let saved_from = if rerouted {
                    Some(requested_provider.clone())
                } else if added {
                    ctx.values
                        .get("log_metadata")
                        .and_then(|m| m.get(format!("{META_PREFIX}requested_provider")))
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or_else(|| Some(String::new()))
                } else {
                    None
                };
                if let Some(from) = saved_from {
                    self.counters.saved.fetch_add(1, Relaxed);
                    if !from.is_empty()
                        && let Some(d) = self.direction(&from, &requested_model)
                    {
                        d.saved.fetch_add(1, Relaxed);
                    }
                }
            }
            Outcome::Failed(e) => {
                let class = classify(e);
                failure = Some(class);
                if class.counts_against_key() {
                    route.record_err(now);
                    self.counters.failed.fetch_add(1, Relaxed);
                    self.counters.failed_by_class[class.index()].fetch_add(1, Relaxed);
                } else {
                    route.touch(now);
                }
                let hint = retry_after(e).map(|d| d.as_millis() as u64);
                let detail = format!("{} {}", e.status(), class.as_str());
                match (&hold, class.is_refusal()) {
                    (Some(h), true) if h.reason == class => {
                        if is_check {
                            self.rehold(h, true, hint, false, &detail);
                        } else if h.due(now) {
                            // A request sent after the wait ran out: like a failed check.
                            self.rehold(h, true, hint, true, &detail);
                        }
                        // Refusals already in flight when the key was held change nothing.
                    }
                    (Some(h), true) => {
                        if is_check || h.due(now) {
                            // The old refusal no longer applies; record the new one on its own.
                            self.release(
                                Some(provider),
                                Some(&key.id),
                                h.model.as_deref(),
                                &format!("the check answered {detail}"),
                                false,
                            );
                            self.hold(
                                provider,
                                &key.id,
                                &key.name,
                                model,
                                class,
                                &e.error.message,
                                hint,
                            );
                        } else if holds::whole_key(class) && h.model.is_some() {
                            self.hold(
                                provider,
                                &key.id,
                                &key.name,
                                model,
                                class,
                                &e.error.message,
                                hint,
                            );
                        }
                    }
                    (None, true) => {
                        self.hold(
                            provider,
                            &key.id,
                            &key.name,
                            model,
                            class,
                            &e.error.message,
                            hint,
                        );
                    }
                    (Some(h), false) if is_check && class.counts_against_key() => {
                        // A network error or 5xx says nothing about the key: same rung.
                        self.rehold(h, false, None, false, &detail);
                    }
                    _ => {}
                }
            }
        }

        set_meta(ctx, "key_decision", key_decision);
        let st = self
            .route(provider, &key.id, model)
            .map(|r| r.state())
            .unwrap_or(State::Unknown);
        set_meta(ctx, "route_state", st.as_str());
        match failure {
            Some(c) => set_meta(ctx, "failure_class", c.as_str()),
            None => {
                meta(ctx).remove(&format!("{META_PREFIX}failure_class"));
            }
        }
        if added {
            set_meta(ctx, "fallback_added", "true");
        } else {
            meta(ctx).remove(&format!("{META_PREFIX}fallback_added"));
        }
    }
}
