//! Ported from vLLM Semantic Router `pkg/looper/escalate.go` and `pkg/config/escalate_config.go`
//! (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes: the System One accept checks
//! only (`answer_check`, `refusal`), no logprob confidence or self-verification; `order: cost`
//! reads the gateway's model catalog; `order: size` is not ported (OGR has no parameter
//! sizes).
//!
//! Copyright 2025 vLLM Semantic Router.
//!
//! The escalate executor's pure parts: in which order the candidates are
//! tried, and whether an answer is accepted. A cheap model answers first; the
//! System-1 model checks the answer; on a failed check the next model answers.

use serde_json::{Map, Value, json};

/// How an answer is accepted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Accept {
    /// The `answer_check` preset ("Does the answer correctly and completely
    /// answer the request?") with probability at least `gte`.
    AnswerCheck { gte: f64 },
    /// The `refusal` preset does not flag the answer: P(refusal) below the
    /// neutral threshold.
    Refusal,
}

/// The order the candidates are tried in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// As listed.
    #[default]
    Listed,
    /// Cheapest first (the catalog's price for the request); unpriced last.
    Cost,
}

/// What is served when no answer is accepted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OnError {
    /// The last answer that was judged.
    #[default]
    LastAttempt,
    /// An error.
    Fail,
}

/// An escalation's settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Config {
    pub accept: Accept,
    pub order: Order,
    pub on_error: OnError,
}

/// The `answer_check` threshold when none is given.
pub const DEFAULT_GTE: f64 = 0.7;
/// Upstream's neutral threshold for presets without a calibrated one.
pub const NEUTRAL_THRESHOLD: f64 = crate::presets::NEUTRAL_THRESHOLD;

impl Default for Config {
    fn default() -> Self {
        Self {
            accept: Accept::AnswerCheck { gte: DEFAULT_GTE },
            order: Order::Listed,
            on_error: OnError::LastAttempt,
        }
    }
}

impl Config {
    /// Read a normalized `escalate` block (see [`normalize`]).
    pub fn of(v: &Value) -> Self {
        let mut c = Self::default();
        if let Some(gte) = v
            .pointer("/accept/answer_check/gte")
            .and_then(Value::as_f64)
        {
            c.accept = Accept::AnswerCheck { gte };
        } else if v.pointer("/accept/refusal").is_some() {
            c.accept = Accept::Refusal;
        }
        if v.get("order").and_then(Value::as_str) == Some("cost") {
            c.order = Order::Cost;
        }
        if v.get("on_error").and_then(Value::as_str) == Some("fail") {
            c.on_error = OnError::Fail;
        }
        c
    }
}

/// Validate and fill in an `escalate` block: `accept` is
/// `{"answer_check": {"gte": 0..1}}` (default 0.7) or `{"refusal": false}`
/// (upstream: an answer is accepted when the refusal preset does not flag it,
/// so `refusal` must be false); `order` `listed` | `cost`; `on_error`
/// `last_attempt` | `fail`; `model` a System-1 `provider/model` (default the
/// gateway's); `timeout_ms` 100..60000.
pub fn normalize(v: &Value) -> Result<Value, String> {
    let empty = Map::new();
    let o = match v {
        Value::Null => &empty,
        Value::Object(o) => o,
        _ => return Err("escalate must be an object".into()),
    };
    if let Some(k) = o
        .keys()
        .find(|k| !["accept", "order", "on_error", "model", "timeout_ms"].contains(&k.as_str()))
    {
        return Err(format!("escalate: unknown field {k:?}"));
    }
    let accept = match o.get("accept") {
        None | Some(Value::Null) => json!({"answer_check": {"gte": DEFAULT_GTE}}),
        Some(Value::Object(a)) => {
            let check = a.get("answer_check").filter(|v| !v.is_null());
            let refusal = a.get("refusal").filter(|v| !v.is_null());
            if let Some(k) = a
                .keys()
                .find(|k| !["answer_check", "refusal"].contains(&k.as_str()))
            {
                return Err(format!("escalate.accept: unknown field {k:?}"));
            }
            match (check, refusal) {
                (Some(_), Some(_)) => {
                    return Err("escalate.accept names one check: answer_check or refusal".into());
                }
                (Some(c), None) => {
                    let c = c
                        .as_object()
                        .ok_or("escalate.accept.answer_check must be an object {gte}")?;
                    if let Some(k) = c.keys().find(|k| *k != "gte") {
                        return Err(format!("escalate.accept.answer_check: unknown field {k:?}"));
                    }
                    let gte = match c.get("gte") {
                        None | Some(Value::Null) => DEFAULT_GTE,
                        Some(g) => g.as_f64().filter(|g| (0.0..=1.0).contains(g)).ok_or(
                            "escalate.accept.answer_check.gte must be a number between 0 and 1",
                        )?,
                    };
                    json!({"answer_check": {"gte": gte}})
                }
                (None, Some(r)) => {
                    if r != &json!(false) {
                        return Err("escalate.accept.refusal must be false: an answer is accepted when the refusal check does not flag it".into());
                    }
                    json!({"refusal": false})
                }
                (None, None) => json!({"answer_check": {"gte": DEFAULT_GTE}}),
            }
        }
        Some(_) => return Err("escalate.accept must be an object".into()),
    };
    let word = |k: &str, allowed: &[&str], default: &str| -> Result<String, String> {
        match o.get(k) {
            None | Some(Value::Null) => Ok(default.to_string()),
            Some(Value::String(s)) if allowed.contains(&s.trim()) => Ok(s.trim().to_string()),
            Some(_) => Err(format!(
                "escalate.{k} must be one of {}",
                allowed.join(", ")
            )),
        }
    };
    let mut out = Map::new();
    out.insert("accept".into(), accept);
    out.insert(
        "order".into(),
        json!(word("order", &["listed", "cost"], "listed")?),
    );
    out.insert(
        "on_error".into(),
        json!(word("on_error", &["last_attempt", "fail"], "last_attempt")?),
    );
    match o.get("model") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.trim().is_empty() => {}
        Some(Value::String(s)) => {
            let s = s.trim();
            if !s
                .split_once('/')
                .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
            {
                return Err(format!(
                    "escalate.model must be a gateway provider/model, got {s:?}"
                ));
            }
            out.insert("model".into(), json!(s));
        }
        Some(_) => return Err("escalate.model must be a provider/model string".into()),
    }
    match o.get("timeout_ms") {
        None | Some(Value::Null) => {}
        Some(t) => {
            let t = t
                .as_u64()
                .filter(|t| (100..=60_000).contains(t))
                .ok_or("escalate.timeout_ms must be between 100 and 60000")?;
            out.insert("timeout_ms".into(), json!(t));
        }
    }
    Ok(Value::Object(out))
}

/// The order the candidates are tried in, as indices (upstream
/// `escalationOrder`; `sortModelRefsByCost` is a stable sort with unknown
/// costs last).
pub fn order(order: Order, costs: &[Option<f64>]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..costs.len()).collect();
    if order == Order::Cost {
        idx.sort_by(|a, b| {
            let c = |i: &usize| costs[*i].unwrap_or(f64::INFINITY);
            c(a).partial_cmp(&c(b)).unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    idx
}

/// One judged answer: the check's score, the threshold it is compared with,
/// and whether the answer is accepted (upstream `judgeAnswer`). `p` is the
/// check's probability: P(correct and complete) for `answer_check`,
/// P(refusal) for `refusal`.
pub fn judge(accept: Accept, p: f64) -> (f64, f64, bool) {
    match accept {
        Accept::AnswerCheck { gte } => (p, gte, p >= gte),
        Accept::Refusal => (p, NEUTRAL_THRESHOLD, p < NEUTRAL_THRESHOLD),
    }
}

impl Accept {
    /// Names the check in logs and traces.
    pub fn kind(self) -> &'static str {
        match self {
            Accept::AnswerCheck { .. } => "answer_check",
            Accept::Refusal => "refusal",
        }
    }
}

#[cfg(test)]
mod tests {
    //! Upstream `pkg/looper/escalate_test.go` and `escalate_execute_test.go` at 42578dd5b.
    use super::*;

    #[test]
    fn upstream_sort_model_refs_by_cost() {
        // TestSortModelRefsByCost: expensive 30, cheap 0.1, medium 1.0.
        let costs = [Some(30.0), Some(0.1), Some(1.0)];
        assert_eq!(order(Order::Cost, &costs), vec![1, 2, 0]);
    }

    #[test]
    fn upstream_escalate_order() {
        // TestEscalateOrder: listed keeps modelRefs order; cost is cheapest first.
        // (large 30, cheap 0.1, small 1)
        let costs = [Some(30.0), Some(0.1), Some(1.0)];
        for (o, want) in [(Order::Listed, vec![0, 1, 2]), (Order::Cost, vec![1, 2, 0])] {
            assert_eq!(order(o, &costs), want, "{o:?}");
        }
    }

    #[test]
    fn upstream_escalate_order_tries_unknown_price_last() {
        // TestEscalateOrderTriesUnknownSizeAndPriceLast (price half): an
        // unpriced model goes last, ties keep their order.
        let costs = [None, Some(3.0), Some(0.1), Some(1.0), None];
        assert_eq!(order(Order::Cost, &costs), vec![2, 3, 1, 0, 4]);
    }

    #[test]
    fn upstream_accept_checks() {
        // TestEscalateLooperAcceptsByAnswerCheck: 0.4 refused, 0.9 accepted at gte 0.7.
        let check = Accept::AnswerCheck { gte: 0.7 };
        assert!(!judge(check, 0.4).2);
        assert_eq!(judge(check, 0.9), (0.9, 0.7, true));
        // TestEscalateLooperAcceptsByRefusal: P(refusal) 0.8 refused, 0.1 accepted.
        assert!(!judge(Accept::Refusal, 0.8).2);
        assert_eq!(judge(Accept::Refusal, 0.1), (0.1, 0.5, true));
    }

    #[test]
    fn config_is_validated() {
        let n = |v: Value| normalize(&v);
        assert_eq!(
            n(Value::Null).unwrap(),
            json!({"accept": {"answer_check": {"gte": 0.7}}, "order": "listed", "on_error": "last_attempt"})
        );
        let c = Config::of(
            &n(json!({"accept": {"refusal": false}, "order": "cost", "on_error": "fail"})).unwrap(),
        );
        assert_eq!(
            c,
            Config {
                accept: Accept::Refusal,
                order: Order::Cost,
                on_error: OnError::Fail
            }
        );
        // upstream validateEscalateAccept: refusal must be false.
        for (bad, why) in [
            (json!({"accept": {"refusal": true}}), "must be false"),
            (
                json!({"accept": {"refusal": false, "answer_check": {"gte": 0.5}}}),
                "one check",
            ),
            (
                json!({"accept": {"answer_check": {"gte": 2}}}),
                "between 0 and 1",
            ),
            (json!({"order": "size"}), "order"),
            (json!({"model": "judge"}), "provider/model"),
            (json!({"timeout_ms": 5}), "timeout_ms"),
            (json!({"max": 1}), "unknown field"),
        ] {
            let e = n(bad).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }
}
