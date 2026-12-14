//! Held keys: keys a provider refused, out of rotation until a check serves.
//!
//! The table is copy-on-write behind an `ArcSwap` (changed only when a
//! provider refuses a key or a hold is released); a hold's wait, rung,
//! counters and check slot are atomics, so the request path never locks.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

use ogr_core::FailureClass;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The first rung of the ladder.
pub const LADDER_START_MS: u64 = 30_000;
/// A provider-stated wait is never shorter than this.
pub const MIN_HINT_MS: u64 = 10_000;
/// A check that never reports back frees its slot after this long.
pub const PROBE_TIMEOUT_MS: u64 = 5 * 60_000;
/// A key held again for the same reason within this long resumes its rung.
pub const RESUME_WITHIN_MS: u64 = 10 * 60_000;

/// Longest wait on the ladder for a reason (when the provider gives no hint).
pub fn cap_ms(reason: FailureClass) -> u64 {
    match reason {
        FailureClass::Credential | FailureClass::RegionBlocked => 15 * 60_000,
        FailureClass::Quota | FailureClass::ModelAccess => 5 * 60_000,
        FailureClass::ModelGone => 30 * 60_000,
        _ => 2 * 60_000,
    }
}

/// Whether a refusal holds the whole key (every model) rather than one model.
pub fn whole_key(reason: FailureClass) -> bool {
    matches!(reason, FailureClass::Credential | FailureClass::Quota)
}

/// The wait for a rung: the provider's hint (at least 10 s) as given, else
/// the ladder (30 s doubling to the reason's cap) varied by 10 % either way.
/// Returns `(wait_ms, from_provider)`.
pub fn wait_ms(reason: FailureClass, rung: u8, hint_ms: Option<u64>, jitter: bool) -> (u64, bool) {
    if let Some(h) = hint_ms {
        return (h.max(MIN_HINT_MS), true);
    }
    let base = LADDER_START_MS
        .saturating_mul(1u64 << rung.min(20))
        .min(cap_ms(reason));
    let w = if jitter {
        (base as f64 * rand::rng().random_range(0.9..1.1)) as u64
    } else {
        base
    };
    (w, false)
}

/// The ladder's top rung for a reason (the first that reaches the cap).
pub fn top_rung(reason: FailureClass) -> u8 {
    let mut r = 0;
    while r < 20 && LADDER_START_MS * (1 << r) < cap_ms(reason) {
        r += 1;
    }
    r
}

static TOKENS: AtomicU64 = AtomicU64::new(1);

/// A token that marks one request's claim on a check slot.
pub fn next_token() -> u64 {
    TOKENS.fetch_add(1, Relaxed)
}

#[derive(Debug)]
pub struct Hold {
    pub provider: String,
    pub key_id: String,
    pub key_name: String,
    /// `None`: every model of the key.
    pub model: Option<String>,
    pub reason: FailureClass,
    pub message: String,
    pub since: u64,
    /// Another node saw the refusal first.
    pub from_peer: bool,
    pub until: AtomicU64,
    pub rung: AtomicU8,
    pub wait: AtomicU64,
    pub provider_hint: AtomicBool,
    /// Checks sent (each failed check moves up the ladder).
    pub checks: AtomicU32,
    pub failed_checks: AtomicU32,
    /// Refusals on requests sent after the wait ran out that were not the check.
    pub refused_again: AtomicU32,
    /// The request holding the check slot (0: free), and when it claimed it.
    probe_token: AtomicU64,
    probe_at: AtomicU64,
}

/// What a hold is, for the API, snapshots and other nodes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HoldRecord {
    pub provider: String,
    pub key_id: String,
    #[serde(default)]
    pub key_name: String,
    pub model: Option<String>,
    pub reason: String,
    #[serde(default)]
    pub message: String,
    pub since: u64,
    pub until: u64,
    #[serde(default)]
    pub rung: u8,
    #[serde(default)]
    pub wait_ms: u64,
    #[serde(default)]
    pub provider_hint: bool,
    #[serde(default)]
    pub checks: u32,
    #[serde(default)]
    pub failed_checks: u32,
    #[serde(default)]
    pub refused_again: u32,
}

impl Hold {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: &str,
        key_id: &str,
        key_name: &str,
        model: Option<&str>,
        reason: FailureClass,
        message: &str,
        now: u64,
        rung: u8,
        wait: (u64, bool),
        from_peer: bool,
    ) -> Self {
        Self {
            provider: provider.to_string(),
            key_id: key_id.to_string(),
            key_name: key_name.to_string(),
            model: model.map(String::from),
            reason,
            message: ogr_providers::common::truncate(message, 500),
            since: now,
            from_peer,
            until: AtomicU64::new(now + wait.0),
            rung: AtomicU8::new(rung),
            wait: AtomicU64::new(wait.0),
            provider_hint: AtomicBool::new(wait.1),
            checks: AtomicU32::new(0),
            failed_checks: AtomicU32::new(0),
            refused_again: AtomicU32::new(0),
            probe_token: AtomicU64::new(0),
            probe_at: AtomicU64::new(0),
        }
    }

    pub fn from_record(r: &HoldRecord, from_peer: bool) -> Option<Self> {
        let reason = FailureClass::parse(&r.reason)?;
        let h = Self::new(
            &r.provider,
            &r.key_id,
            &r.key_name,
            r.model.as_deref(),
            reason,
            &r.message,
            r.since,
            r.rung,
            (r.wait_ms, r.provider_hint),
            from_peer,
        );
        h.until.store(r.until, Relaxed);
        h.checks.store(r.checks, Relaxed);
        h.failed_checks.store(r.failed_checks, Relaxed);
        h.refused_again.store(r.refused_again, Relaxed);
        Some(h)
    }

    pub fn record(&self) -> HoldRecord {
        HoldRecord {
            provider: self.provider.clone(),
            key_id: self.key_id.clone(),
            key_name: self.key_name.clone(),
            model: self.model.clone(),
            reason: self.reason.as_str().into(),
            message: self.message.clone(),
            since: self.since,
            until: self.until.load(Relaxed),
            rung: self.rung.load(Relaxed),
            wait_ms: self.wait.load(Relaxed),
            provider_hint: self.provider_hint.load(Relaxed),
            checks: self.checks.load(Relaxed),
            failed_checks: self.failed_checks.load(Relaxed),
            refused_again: self.refused_again.load(Relaxed),
        }
    }

    pub fn due(&self, now: u64) -> bool {
        now >= self.until.load(Relaxed)
    }

    /// Whether a check is in flight on this node (a stale claim does not count).
    pub fn probing(&self, now: u64) -> bool {
        self.probe_token.load(Relaxed) != 0
            && now.saturating_sub(self.probe_at.load(Relaxed)) < PROBE_TIMEOUT_MS
    }

    /// Claim the check slot for one request: due, and no live check in flight.
    pub fn try_claim(&self, now: u64) -> Option<u64> {
        if !self.due(now) || self.probing(now) {
            return None;
        }
        let cur = self.probe_token.load(Relaxed);
        let token = next_token();
        self.probe_token
            .compare_exchange(cur, token, Relaxed, Relaxed)
            .ok()?;
        self.probe_at.store(now, Relaxed);
        Some(token)
    }

    /// Whether `token` holds the check slot.
    pub fn claimed_by(&self, token: u64) -> bool {
        token != 0 && self.probe_token.load(Relaxed) == token
    }

    /// Free the check slot if `token` holds it.
    pub fn free(&self, token: u64) {
        let _ = self
            .probe_token
            .compare_exchange(token, 0, Relaxed, Relaxed);
    }

    /// Hold again: on the next rung (`climb`) or the same one, or for the
    /// provider's new wait.
    pub fn rehold(&self, now: u64, climb: bool, hint_ms: Option<u64>, jitter: bool) {
        let rung = self.rung.load(Relaxed);
        let rung = if climb && hint_ms.is_none() {
            (rung + 1).min(top_rung(self.reason))
        } else {
            rung
        };
        let (w, hinted) = wait_ms(self.reason, rung, hint_ms, jitter);
        self.rung.store(rung, Relaxed);
        self.wait.store(w, Relaxed);
        self.provider_hint.store(hinted, Relaxed);
        self.until.store(now + w, Relaxed);
    }

    pub fn view(&self, now: u64) -> Value {
        json!({
            "provider": self.provider,
            "key_id": self.key_id,
            "key_name": self.key_name,
            "model": self.model,
            "reason": self.reason.as_str(),
            "message": self.message,
            "since": self.since,
            "until": self.until.load(Relaxed),
            "checks": self.checks.load(Relaxed),
            "rung": self.rung.load(Relaxed),
            "wait_ms": self.wait.load(Relaxed),
            "probing": self.probing(now),
            "provider_hint": self.provider_hint.load(Relaxed),
            "from_peer": self.from_peer,
        })
    }
}

/// Holds of one key.
#[derive(Debug, Clone, Default)]
pub struct KeyHolds {
    pub whole: Option<Arc<Hold>>,
    pub models: HashMap<String, Arc<Hold>>,
}

impl KeyHolds {
    pub fn is_empty(&self) -> bool {
        self.whole.is_none() && self.models.is_empty()
    }

    /// The hold that keeps the key off `model`: the whole-key hold first.
    pub fn applicable(&self, model: &str) -> Option<&Arc<Hold>> {
        self.whole.as_ref().or_else(|| self.models.get(model))
    }

    pub fn all(&self) -> impl Iterator<Item = &Arc<Hold>> {
        self.whole.iter().chain(self.models.values())
    }
}

/// provider → key id → holds.
pub type HoldMap = HashMap<String, HashMap<String, KeyHolds>>;

pub fn lookup<'a>(m: &'a HoldMap, provider: &str, key_id: &str) -> Option<&'a KeyHolds> {
    m.get(provider)?.get(key_id)
}

pub fn applicable<'a>(
    m: &'a HoldMap,
    provider: &str,
    key_id: &str,
    model: &str,
) -> Option<&'a Arc<Hold>> {
    lookup(m, provider, key_id)?.applicable(model)
}

pub fn all(m: &HoldMap) -> impl Iterator<Item = &Arc<Hold>> {
    m.values().flat_map(|k| k.values()).flat_map(KeyHolds::all)
}

/// Insert a hold (replacing one of the same scope).
pub fn insert(m: &mut HoldMap, h: Arc<Hold>) {
    let kh = m
        .entry(h.provider.clone())
        .or_default()
        .entry(h.key_id.clone())
        .or_default();
    match &h.model {
        None => kh.whole = Some(h),
        Some(model) => {
            kh.models.insert(model.clone(), h);
        }
    }
}

/// Remove holds matching a release request; returns what was removed.
/// `key_id` without `model` releases every hold of the key; with `model`, the
/// hold of that model only (a whole-key hold needs the key alone).
pub fn remove(
    m: &mut HoldMap,
    provider: Option<&str>,
    key_id: Option<&str>,
    model: Option<&str>,
) -> Vec<Arc<Hold>> {
    let mut out = Vec::new();
    for (p, keys) in m.iter_mut() {
        if provider.is_some_and(|x| x != p) {
            continue;
        }
        for (k, kh) in keys.iter_mut() {
            if key_id.is_some_and(|x| x != k) {
                continue;
            }
            match model {
                Some(model) => {
                    if let Some(h) = kh.models.remove(model) {
                        out.push(h);
                    }
                }
                None => {
                    out.extend(kh.whole.take());
                    out.extend(kh.models.drain().map(|(_, h)| h));
                }
            }
        }
        keys.retain(|_, kh| !kh.is_empty());
    }
    m.retain(|_, keys| !keys.is_empty());
    out
}
