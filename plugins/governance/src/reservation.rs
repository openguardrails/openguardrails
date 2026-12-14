//! Ported from vLLM Semantic Router `pkg/spendbudget/ledger.go` (Apache-2.0) at 42578dd5b;
//! re-implemented in Rust, changes: the spend and windows stay in governance's budgets
//! (this ledger holds only what requests in flight reserved), and a request's estimate is
//! its input at the catalog price plus the output it asks for (`max_tokens`; none: the
//! default [`DEFAULT_OUTPUT_TOKENS`]), not a per-route estimator.
//!
//! Spend reservation: a request reserves its estimated cost against every budget it
//! answers to when it is admitted, and gives it back when it ends (its actual cost is
//! charged then, as before). A budget admits a request only while what it has left after
//! the spend **and the reservations of requests in flight** covers the estimate, so
//! concurrent requests cannot overshoot it together. A budget with nothing left refuses
//! even a request estimated at zero (as before). Reservations are per node: in a cluster
//! each node holds back what its own requests in flight may spend.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Output tokens reserved for a request that sets no limit of its own (`max_tokens`,
/// `max_completion_tokens`, `max_output_tokens`): the answer length a `multi_factor`
/// router prices a request at ([`crate::modelrouter::DEFAULT_EXPECTED_OUTPUT_TOKENS`]).
pub const DEFAULT_OUTPUT_TOKENS: u64 = crate::modelrouter::DEFAULT_EXPECTED_OUTPUT_TOKENS;

/// Output tokens a request reserves: its explicit limit, else [`DEFAULT_OUTPUT_TOKENS`].
pub fn output_tokens(extra: &serde_json::Map<String, serde_json::Value>) -> u64 {
    match crate::admission::max_output(extra) {
        0 => DEFAULT_OUTPUT_TOKENS,
        n => n,
    }
}

/// Amounts free of float noise (upstream `Round`).
pub fn round(x: f64) -> f64 {
    (x * 1e9).round() / 1e9
}

/// What a budget has, as admission sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Room {
    pub limit: f64,
    pub spent: f64,
    /// Reserved by requests in flight.
    pub held: f64,
}

impl Room {
    pub fn remaining(&self) -> f64 {
        round(self.limit - self.spent - self.held)
    }
}

/// Why a budget refuses a request of `estimate` (upstream `admit`): nothing left, or not
/// enough for the estimate. `in_flight`: it would fit once the requests in flight settle.
pub fn refuses(room: Room, estimate: f64) -> Option<bool> {
    let remaining = room.remaining();
    if remaining <= 0.0 || estimate > remaining {
        let after = round(room.limit - room.spent);
        Some(after > 0.0 && estimate <= after && room.held > 0.0)
    } else {
        None
    }
}

/// Reservations of requests in flight, per budget id.
#[derive(Default, Debug)]
pub struct Ledger {
    held: Mutex<HashMap<String, f64>>,
}

impl Ledger {
    /// Reserved on `budget`.
    pub fn held(&self, budget: &str) -> f64 {
        self.held
            .lock()
            .unwrap()
            .get(budget)
            .copied()
            .unwrap_or(0.0)
    }

    /// Reserve `amount` on each of `budgets` until the hold is released (or dropped).
    pub fn hold(self: &Arc<Self>, budgets: Vec<String>, amount: f64) -> Hold {
        if amount > 0.0 {
            let mut h = self.held.lock().unwrap();
            for b in &budgets {
                *h.entry(b.clone()).or_default() += amount;
            }
        }
        Hold {
            ledger: self.clone(),
            budgets,
            amount,
            done: AtomicBool::new(amount <= 0.0),
        }
    }
}

/// One request's reservation; released once (explicitly when its cost is charged, or
/// when the request's context drops).
#[derive(Debug)]
pub struct Hold {
    ledger: Arc<Ledger>,
    budgets: Vec<String>,
    amount: f64,
    done: AtomicBool,
}

impl Hold {
    pub fn amount(&self) -> f64 {
        self.amount
    }

    /// Give the reservation back (the first call only).
    pub fn release(&self) {
        if self.done.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut h = self.ledger.held.lock().unwrap();
        for b in &self.budgets {
            if let Some(v) = h.get_mut(b) {
                *v = round(*v - self.amount);
                if *v <= 0.0 {
                    h.remove(b);
                }
            }
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Admission over one budget: reserve when it fits, as upstream `Reserve` does.
    fn reserve(l: &Arc<Ledger>, limit: f64, spent: f64, estimate: f64) -> Option<Hold> {
        let room = Room {
            limit,
            spent,
            held: l.held("b"),
        };
        refuses(room, estimate)
            .is_none()
            .then(|| l.hold(vec!["b".into()], estimate))
    }

    /// A request without an output limit reserves the default output; one with a limit
    /// reserves that limit, whichever field carries it.
    #[test]
    fn output_estimate_defaults_without_a_limit() {
        let m = |v: serde_json::Value| v.as_object().unwrap().clone();
        assert_eq!(output_tokens(&m(serde_json::json!({}))), 256);
        assert_eq!(output_tokens(&m(serde_json::json!({"max_tokens": 20}))), 20);
        assert_eq!(
            output_tokens(&m(serde_json::json!({"max_completion_tokens": 4000}))),
            4000
        );
        assert_eq!(
            output_tokens(&m(serde_json::json!({"max_output_tokens": 7}))),
            7
        );
    }

    /// Upstream `TestConcurrentReservationsNeverExceedTheBudget` (ledger_test.go).
    #[test]
    fn concurrent_reservations_never_exceed_the_budget() {
        let l = Arc::new(Ledger::default());
        let gate = Mutex::new(());
        let admitted: Vec<Hold> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..100)
                .map(|_| {
                    s.spawn(|| {
                        let _g = gate.lock().unwrap();
                        reserve(&l, 10.0, 0.0, 1.0)
                    })
                })
                .collect();
            hs.into_iter().filter_map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(admitted.len(), 10);
        drop(admitted);
        assert_eq!(l.held("b"), 0.0);
    }

    /// Upstream `TestSettleReplacesTheReservationWithTheActualCost`.
    #[test]
    fn settle_replaces_the_reservation_with_the_actual_cost() {
        let l = Arc::new(Ledger::default());
        let h = reserve(&l, 1.0, 0.0, 0.8).unwrap();
        assert!(
            reserve(&l, 1.0, 0.0, 0.3).is_none(),
            "0.8 held leaves no room for 0.3"
        );
        // Settling: the actual cost (0.2) is charged as spend, the hold released.
        h.release();
        h.release();
        assert!(reserve(&l, 1.0, 0.2, 0.3).is_some());
    }

    /// Upstream `TestReleaseReturnsTheReservation`.
    #[test]
    fn release_returns_the_reservation() {
        let l = Arc::new(Ledger::default());
        let h = reserve(&l, 1.0, 0.0, 1.0).unwrap();
        drop(h);
        assert!(reserve(&l, 1.0, 0.0, 1.0).is_some());
    }

    /// Upstream `TestCheckRefusesOnlyAnExhaustedBudget`: a zero estimate is refused only by
    /// a budget with nothing left.
    #[test]
    fn check_refuses_only_an_exhausted_budget() {
        let room = |spent: f64, held: f64| Room {
            limit: 1.0,
            spent,
            held,
        };
        assert_eq!(refuses(room(0.0, 0.0), 0.0), None);
        assert_eq!(refuses(room(0.9, 0.0), 0.0), None);
        assert_eq!(refuses(room(1.2, 0.0), 0.0), Some(false));
        assert_eq!(refuses(room(1.0, 0.0), 0.0), Some(false));
    }

    /// Upstream `TestRefusalTellsInFlightReservationsFromSpend`: a refusal only the requests
    /// in flight cause may clear when they settle; one the spend alone causes may not.
    #[test]
    fn refusal_tells_in_flight_reservations_from_spend() {
        let room = Room {
            limit: 1.0,
            spent: 0.3,
            held: 0.6,
        };
        assert_eq!(refuses(room, 0.5), Some(true));
        assert_eq!(refuses(room, 0.8), Some(false));
        assert_eq!(refuses(room, 0.1), None);
    }
}
