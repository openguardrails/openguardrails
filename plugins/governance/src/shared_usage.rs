//! Usage sharing between gateway nodes (hooks for clustering).
//!
//! Budgets and rate limits are counted in memory on each node. A cluster
//! keeps them close to cluster-wide totals by exchanging:
//!
//! * deltas: usage this node counted since the last [`Governance::take_usage`],
//!   added on peers by [`Governance::add_remote_usage`] when it falls in their
//!   current window;
//! * states: each counter's window and value, merged by
//!   [`Governance::merge_counter_states`] (max within the same window; nodes
//!   converge on the earliest start of a running window), which repairs lost
//!   deltas and aligns windows that started on different nodes.
//!
//! Sharing is off until [`Governance::share_usage`]; when off, the request
//! path pays one branch.

use chrono::{DateTime, Utc};
use ogr_framework::configstore::governance::{parse_period, parse_time, window_end};

use crate::Governance;

/// Which counter of a budget or rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CounterKind {
    /// A budget's spend.
    Budget,
    /// A rate limit's request count.
    Requests,
    /// A rate limit's token count.
    Tokens,
}

impl CounterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Budget => "budget",
            Self::Requests => "requests",
            Self::Tokens => "tokens",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "budget" => Self::Budget,
            "requests" => Self::Requests,
            "tokens" => Self::Tokens,
            _ => return None,
        })
    }
}

/// Usage counted by one node.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageDelta {
    pub kind: CounterKind,
    pub id: String,
    pub amount: f64,
}

/// A counter's window start and value as one node sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct CounterState {
    pub kind: CounterKind,
    pub id: String,
    pub window: String,
    pub usage: f64,
}

/// Told about API usage resets.
pub type ResetHook = Box<dyn Fn(&[String], &[String]) + Send + Sync>;

/// Per-node sharing state, inside the usage mutex.
#[derive(Default)]
pub(crate) struct Outbox {
    pub(crate) pending: std::collections::HashMap<(CounterKind, String), f64>,
}

impl Outbox {
    pub(crate) fn add(&mut self, kind: CounterKind, id: &str, amount: f64) {
        *self.pending.entry((kind, id.to_string())).or_default() += amount;
    }
}

/// How a remote window relates to ours.
fn merge_window(local: &str, remote: &str, period: &str, now: DateTime<Utc>) -> Merge {
    if local == remote {
        return Merge::Max;
    }
    let (Some(l), Some(r), Some(p)) = (parse_time(local), parse_time(remote), parse_period(period))
    else {
        return Merge::Ignore;
    };
    // The peer's window began earlier and is still running: ours is the same
    // window counted from a later start. Adopt the earlier start.
    if r < l && window_end(r, p) > now {
        Merge::Adopt
    } else {
        Merge::Ignore
    }
}

#[derive(Debug, PartialEq)]
enum Merge {
    Max,
    Adopt,
    Ignore,
}

/// Whether usage counted at `at` belongs to the window starting at `start`.
fn in_window(start: &str, at: DateTime<Utc>) -> bool {
    parse_time(start).is_none_or(|s| at >= s)
}

impl Governance {
    /// Start recording local usage for [`Self::take_usage`].
    pub fn share_usage(&self) {
        let mut u = self.usage.lock().unwrap();
        if u.outbox.is_none() {
            u.outbox = Some(Outbox::default());
        }
    }

    /// Called after [`Self::reset_usage`] (an API reset) so peers reset too.
    pub fn on_usage_reset(&self, hook: impl Fn(&[String], &[String]) + Send + Sync + 'static) {
        let _ = self.reset_hook.set(Box::new(hook) as ResetHook);
    }

    pub(crate) fn notify_reset(&self, budgets: &[String], rate_limits: &[String]) {
        if let Some(h) = self.reset_hook.get() {
            h(budgets, rate_limits);
        }
    }

    /// Usage counted on this node since the last call.
    pub fn take_usage(&self) -> Vec<UsageDelta> {
        let mut u = self.usage.lock().unwrap();
        let Some(o) = u.outbox.as_mut() else {
            return Vec::new();
        };
        let mut out: Vec<UsageDelta> = o
            .pending
            .drain()
            .filter(|(_, a)| *a != 0.0)
            .map(|((kind, id), amount)| UsageDelta { kind, id, amount })
            .collect();
        out.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
        out
    }

    /// Add usage a peer counted at `at` (dropped when it predates our window).
    pub fn add_remote_usage(&self, at: DateTime<Utc>, deltas: &[UsageDelta]) {
        let now = Utc::now();
        let mut g = self.usage.lock().unwrap();
        let u = &mut *g;
        for d in deltas {
            match d.kind {
                CounterKind::Budget => {
                    let Some(b) = u.budgets.get_mut(&d.id) else {
                        continue;
                    };
                    b.maybe_reset(now);
                    if in_window(&b.last_reset, at) {
                        b.current_usage += d.amount;
                        u.dirty_budgets.insert(d.id.clone());
                    }
                }
                CounterKind::Requests | CounterKind::Tokens => {
                    let Some(r) = u.rate_limits.get_mut(&d.id) else {
                        continue;
                    };
                    r.maybe_reset(now);
                    let (start, cur) = if d.kind == CounterKind::Requests {
                        (&r.request_last_reset, &mut r.request_current_usage)
                    } else {
                        (&r.token_last_reset, &mut r.token_current_usage)
                    };
                    if in_window(start, at) {
                        *cur += d.amount.round() as i64;
                        u.dirty_rate_limits.insert(d.id.clone());
                    }
                }
            }
        }
    }

    /// Every counter's current window and value.
    pub fn counter_states(&self) -> Vec<CounterState> {
        let now = Utc::now();
        let mut g = self.usage.lock().unwrap();
        let u = &mut *g;
        let mut out = Vec::new();
        for (id, b) in u.budgets.iter_mut() {
            if b.maybe_reset(now) {
                u.dirty_budgets.insert(id.clone());
            }
            out.push(CounterState {
                kind: CounterKind::Budget,
                id: id.clone(),
                window: b.last_reset.clone(),
                usage: b.current_usage,
            });
        }
        for (id, r) in u.rate_limits.iter_mut() {
            if r.maybe_reset(now) {
                u.dirty_rate_limits.insert(id.clone());
            }
            if r.request_reset_duration.is_some() {
                out.push(CounterState {
                    kind: CounterKind::Requests,
                    id: id.clone(),
                    window: r.request_last_reset.clone(),
                    usage: r.request_current_usage as f64,
                });
            }
            if r.token_reset_duration.is_some() {
                out.push(CounterState {
                    kind: CounterKind::Tokens,
                    id: id.clone(),
                    window: r.token_last_reset.clone(),
                    usage: r.token_current_usage as f64,
                });
            }
        }
        out.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
        out
    }

    /// Merge a peer's counter states (see the module docs). Returns how many
    /// counters changed.
    pub fn merge_counter_states(&self, states: &[CounterState]) -> usize {
        let now = Utc::now();
        let mut g = self.usage.lock().unwrap();
        let u = &mut *g;
        let mut changed = 0;
        for s in states {
            match s.kind {
                CounterKind::Budget => {
                    let Some(b) = u.budgets.get_mut(&s.id) else {
                        continue;
                    };
                    b.maybe_reset(now);
                    let m = merge_window(&b.last_reset, &s.window, &b.reset_duration, now);
                    if m == Merge::Adopt {
                        b.last_reset = s.window.clone();
                    }
                    if m != Merge::Ignore && (m == Merge::Adopt || s.usage > b.current_usage) {
                        b.current_usage = b.current_usage.max(s.usage);
                        u.dirty_budgets.insert(s.id.clone());
                        changed += 1;
                    }
                }
                CounterKind::Requests | CounterKind::Tokens => {
                    let Some(r) = u.rate_limits.get_mut(&s.id) else {
                        continue;
                    };
                    r.maybe_reset(now);
                    let (start, cur, period) = if s.kind == CounterKind::Requests {
                        (
                            &mut r.request_last_reset,
                            &mut r.request_current_usage,
                            r.request_reset_duration.as_deref().unwrap_or(""),
                        )
                    } else {
                        (
                            &mut r.token_last_reset,
                            &mut r.token_current_usage,
                            r.token_reset_duration.as_deref().unwrap_or(""),
                        )
                    };
                    let m = merge_window(start, &s.window, period, now);
                    if m == Merge::Adopt {
                        *start = s.window.clone();
                    }
                    let remote = s.usage.round() as i64;
                    if m != Merge::Ignore && (m == Merge::Adopt || remote > *cur) {
                        *cur = (*cur).max(remote);
                        u.dirty_rate_limits.insert(s.id.clone());
                        changed += 1;
                    }
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_merge_rules() {
        let now = Utc::now();
        let t = |secs: i64| {
            (now - chrono::Duration::seconds(secs))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        assert_eq!(merge_window(&t(5), &t(5), "1h", now), Merge::Max);
        // Peer started 10 s earlier, still running: adopt its start.
        assert_eq!(merge_window(&t(5), &t(15), "1h", now), Merge::Adopt);
        // Peer started later: it adopts ours.
        assert_eq!(merge_window(&t(15), &t(5), "1h", now), Merge::Ignore);
        // Peer's window is over: stale.
        assert_eq!(merge_window(&t(5), &t(7200), "1h", now), Merge::Ignore);
        assert_eq!(merge_window(&t(5), "garbage", "1h", now), Merge::Ignore);
        assert!(in_window(&t(5), now));
        assert!(!in_window(&t(5), now - chrono::Duration::seconds(60)));
        assert!(in_window("", now));
    }
}
