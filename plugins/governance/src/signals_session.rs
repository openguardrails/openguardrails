//! Signals across the requests of a session (design note `docs/design/signals.md`,
//! "Sessions and tool loops"), on the complexity router's machinery: the same
//! human-turn / tool-loop detection ([`crate::extract`]), the same session key
//! (per agent of a session) and the same bounded, expiring session store.
//!
//! - A request that continues a tool loop reuses the answers of the human
//!   turn it serves, so rules route it like that turn; nothing is asked.
//! - `sticky` signals are answered once per session, `max` signals keep the
//!   highest value the session reached.
//! - A signal-driven route never moves a request whose history carries
//!   provider-bound reasoning state to another provider. The provider that
//!   produced it is the session's last route, or, for a Responses request
//!   continued with a local `previous_response_id`, the stored response's
//!   route ([`PREVIOUS_ROUTE_KEY`]).
//! - With `client_config.session_routing` on, a new human turn switches the
//!   session's model only when the proposed route beats the current one by
//!   the switch margin ([`switch_verdict`], ported from vLLM Semantic Router's
//!   session-aware selection).

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use ogr_core::Context;
use ogr_schemas::ChatRequest;
use serde_json::{Value, json};

use crate::complexity::Complexity;
use crate::extract::{self, Disposition};
use crate::signals::{Answer, Kept, Memory, OPT_OUT_HEADER, SessionMode, Signal};

/// `Context::values` key of the request's session plan (internal).
pub(crate) const PLAN_KEY: &str = "ogr_signals_session";
/// `Context::values` key of the route a tool loop keeps (internal).
pub(crate) const KEEP_ROUTE_KEY: &str = "ogr_signals_keep_route";
/// `log_metadata` key recording why a signal-driven route was overridden.
pub const LOCK_LOG_KEY: &str = "ogr_signals_lock";
/// `Context::values` key: `{"route", "model"}` of the stored response a
/// Responses request continues (set by the transport's Responses store).
pub const PREVIOUS_ROUTE_KEY: &str = "ogr_previous_route";
/// `Context::values` key a selector publishes the scores of the routes it
/// chose among under: `{"provider/model": score}`, higher is better. The
/// session switch margin compares the proposed and the current route on them.
pub const ROUTE_SCORES_KEY: &str = "ogr_route_scores";
/// `log_metadata` key recording a session switch judgment.
pub const SWITCH_LOG_KEY: &str = "ogr_session_switch";

/// Why an answer was not asked for this request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reuse {
    /// The human turn this tool loop continues answered it.
    ToolLoop,
    /// The session holds it (`sticky`, or `max` at its highest).
    Session,
}

impl Reuse {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolLoop => "tool_loop",
            Self::Session => "session",
        }
    }
}

/// How the signals stage treats this request's session.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Plan {
    /// Memory key: the session's (per agent), else this conversation turn's.
    pub key: String,
    /// Where the route that served the previous request is remembered.
    pub anchor: Option<String>,
    /// `key` is a session's, so `sticky` and `max` apply.
    pub session: bool,
    /// Fingerprint of the human turns; 0 when there are none.
    pub turn: u64,
    pub tool_loop: bool,
    /// False with `x-ogr-signals-session: off`.
    pub reuse: bool,
}

fn fingerprint(texts: &[String]) -> u64 {
    if texts.is_empty() {
        return 0;
    }
    let mut h = DefaultHasher::new();
    texts.hash(&mut h);
    h.finish().max(1)
}

impl Plan {
    /// `None` for what the complexity router does not classify either (not
    /// a conversation, a harness's background work).
    pub fn of(ctx: &Context, req: &ChatRequest) -> Option<Self> {
        let (texts, d) = extract::input(ctx, req);
        if d == Disposition::Bypass {
            return None;
        }
        let tool_loop = d == Disposition::Continuation;
        let turn = fingerprint(&texts);
        let reuse = !matches!(
            ctx.header(OPT_OUT_HEADER)
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref(),
            Some("off" | "false" | "0")
        );
        if let Some(key) = Complexity::session_key(ctx) {
            return Some(Self {
                anchor: Some(key.clone()),
                key,
                session: true,
                turn,
                tool_loop,
                reuse,
            });
        }
        // No session id: the conversation so far names the turn, and the
        // turn before a new one is the conversation without its last text.
        let turn_key = |fp: u64| {
            json!([
                ctx.virtual_key_id.as_deref().unwrap_or(""),
                ctx.user.as_deref().unwrap_or(""),
                "turn",
                fp.to_string()
            ])
            .to_string()
        };
        let anchor = if tool_loop {
            (turn != 0).then(|| turn_key(turn))
        } else {
            let before = fingerprint(&texts[..texts.len().saturating_sub(1)]);
            (before != 0).then(|| turn_key(before))
        };
        Some(Self {
            key: turn_key(turn),
            anchor,
            session: false,
            turn,
            tool_loop,
            reuse,
        })
    }

    pub fn to_value(&self) -> Value {
        json!({
            "key": self.key,
            "anchor": self.anchor,
            "session": self.session,
            "turn": self.turn.to_string(),
            "tool_loop": self.tool_loop,
            "reuse": self.reuse,
        })
    }

    pub fn from_ctx(ctx: &Context) -> Option<Self> {
        let v = ctx.values.get(PLAN_KEY)?;
        Some(Self {
            key: v["key"].as_str()?.to_string(),
            anchor: v["anchor"].as_str().map(String::from),
            session: v["session"].as_bool()?,
            turn: v["turn"].as_str()?.parse().ok()?,
            tool_loop: v["tool_loop"].as_bool()?,
            reuse: v["reuse"].as_bool()?,
        })
    }
}

/// One signal's answer for this request.
#[derive(Debug, Clone)]
pub(crate) struct Outcome {
    pub signal: Arc<Signal>,
    pub kept: Kept,
    pub latency_ms: u64,
    pub error: Option<String>,
    pub reuse: Option<Reuse>,
    /// What was asked when the session's value replaced it.
    pub answered: Option<Value>,
}

impl Outcome {
    pub fn reused(signal: Arc<Signal>, kept: Kept, why: Reuse) -> Self {
        Self {
            signal,
            kept,
            latency_ms: 0,
            error: None,
            reuse: Some(why),
            answered: None,
        }
    }

    /// The log record (`ogr_signals.<name>`).
    pub fn record(&self) -> Value {
        let mut r = crate::signals::record(
            &self.kept.answer,
            &self.kept.model,
            self.latency_ms,
            self.error.as_deref(),
        );
        if let Some(why) = self.reuse {
            r["reused"] = json!(why.as_str());
        }
        if let Some(a) = &self.answered {
            r["answered"] = a.clone();
        }
        r
    }

    /// The routing trail line.
    pub fn trail(&self) -> String {
        let name = &self.signal.name;
        let a = &self.kept.answer;
        let mut line = match (&a.value, &a.reason) {
            (Some(v), _) => format!(
                "Signal {name} = {v}{}",
                a.probability
                    .map(|p| format!(" (p={p:.2})"))
                    .unwrap_or_default()
            ),
            (None, why) => format!(
                "Signal {name} unknown: {}",
                why.as_deref().unwrap_or("no answer")
            ),
        };
        match (self.reuse, self.answered.is_some()) {
            (Some(Reuse::ToolLoop), _) => {
                line.push_str(", reused from the human turn this tool loop continues")
            }
            (Some(Reuse::Session), false) => line.push_str(&format!(
                ", held by the session ({})",
                self.signal.session.as_str()
            )),
            (Some(Reuse::Session), true) => line.push_str(&format!(
                ", held by the session (max); this turn answered {}",
                self.answered
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_else(|| "nothing".into())
            )),
            (None, _) => {}
        }
        line
    }
}

/// What to do about the wanted signals before asking anything.
#[derive(Debug, Default)]
pub(crate) struct Triage {
    pub reused: Vec<Outcome>,
    pub ask: Vec<Arc<Signal>>,
    /// A tool loop whose human turn's answers are unknown keeps the route
    /// that has been serving it.
    pub keep_route: Option<String>,
}

pub(crate) fn triage(
    plan: Option<&Plan>,
    memory: Option<&Memory>,
    wanted: Vec<Arc<Signal>>,
    default_model: &str,
    requested: &str,
) -> Triage {
    let (Some(p), Some(m)) = (plan, memory) else {
        return Triage {
            ask: wanted,
            ..Default::default()
        };
    };
    if !p.reuse {
        return Triage {
            ask: wanted,
            ..Default::default()
        };
    }
    let mut out = Triage::default();
    let turn_known = p.tool_loop && p.turn != 0 && m.turn_of == p.turn;
    if p.tool_loop
        && !turn_known
        && let Some((served, asked_for)) = &m.route
        && asked_for == requested
    {
        out.keep_route = Some(served.clone());
        return out;
    }
    for s in wanted {
        if turn_known {
            let kept = m.turn.get(&s.name).cloned().unwrap_or_else(|| Kept {
                answer: Answer::unknown("not asked on the human turn this tool loop continues"),
                model: s.model_or(default_model).to_string(),
            });
            out.reused.push(Outcome::reused(s, kept, Reuse::ToolLoop));
            continue;
        }
        if p.session
            && let Some(h) = m.held.get(&s.name)
            && let Some(v) = &h.answer.value
        {
            let hold = match s.session {
                SessionMode::Sticky => true,
                // At the top nothing can raise it: no need to ask.
                SessionMode::Max => s.at_top(v),
                SessionMode::Turn => false,
            };
            if hold {
                out.reused
                    .push(Outcome::reused(s.clone(), h.clone(), Reuse::Session));
                continue;
            }
        }
        out.ask.push(s);
    }
    out
}

/// A `max` signal keeps the session's value when this turn's answer is
/// lower or unknown.
pub(crate) fn hold(plan: Option<&Plan>, memory: Option<&Memory>, o: &mut Outcome) {
    let (Some(p), Some(m)) = (plan, memory) else {
        return;
    };
    if !p.session || !p.reuse || o.signal.session != SessionMode::Max || o.reuse.is_some() {
        return;
    }
    let Some(h) = m.held.get(&o.signal.name) else {
        return;
    };
    // A set: each label at its session high.
    if o.signal.set {
        let merged = crate::signals::merge_max(&o.signal, &h.answer, &o.kept.answer);
        if merged.value != o.kept.answer.value
            || merged.probabilities != o.kept.answer.probabilities
        {
            o.answered = Some(o.kept.answer.value.clone().unwrap_or(Value::Null));
            o.kept = Kept {
                answer: merged,
                model: if o.kept.answer.value.is_some() {
                    o.kept.model.clone()
                } else {
                    h.model.clone()
                },
            };
            o.reuse = Some(Reuse::Session);
        }
        return;
    }
    let Some(held) = h.answer.value.as_ref().and_then(|v| o.signal.rank(v)) else {
        return;
    };
    let now = o.kept.answer.value.as_ref().and_then(|v| o.signal.rank(v));
    if now.is_none_or(|n| held > n) {
        o.answered = Some(o.kept.answer.value.clone().unwrap_or(Value::Null));
        o.kept = h.clone();
        o.reuse = Some(Reuse::Session);
    }
}

/// Remember this request's answers: the turn's, and the session's for
/// `sticky` and `max` signals.
pub(crate) fn remember(p: &Plan, m: &mut Memory, outcomes: &[Outcome]) {
    if p.turn != 0 {
        if m.turn_of != p.turn {
            m.turn.clear();
            m.turn_of = p.turn;
        }
        for o in outcomes {
            m.turn.insert(o.signal.name.clone(), o.kept.clone());
        }
    }
    if !p.session {
        return;
    }
    for o in outcomes {
        let s = &o.signal;
        let Some(v) = &o.kept.answer.value else {
            continue;
        };
        match s.session {
            SessionMode::Turn => {}
            SessionMode::Sticky => {
                m.held
                    .entry(s.name.clone())
                    .or_insert_with(|| o.kept.clone());
            }
            SessionMode::Max if s.set => {
                let merged = match m.held.get(&s.name) {
                    Some(h) => Kept {
                        answer: crate::signals::merge_max(s, &h.answer, &o.kept.answer),
                        model: o.kept.model.clone(),
                    },
                    None => o.kept.clone(),
                };
                m.held.insert(s.name.clone(), merged);
            }
            SessionMode::Max => {
                let higher = m
                    .held
                    .get(&s.name)
                    .and_then(|h| h.answer.value.as_ref())
                    .and_then(|h| s.rank(h))
                    .is_none_or(|h| s.rank(v).is_some_and(|n| n >= h));
                if higher {
                    m.held.insert(s.name.clone(), o.kept.clone());
                }
            }
        }
    }
}

/// The provider of a `provider/model` route.
fn provider(route: &str) -> Option<&str> {
    route
        .split_once('/')
        .map(|(p, _)| p)
        .filter(|p| !p.is_empty())
}

/// Same-provider fallbacks only.
pub(crate) fn same_provider(fallbacks: Option<Vec<String>>, of: &str) -> Option<Vec<String>> {
    let p = provider(of)?;
    let kept: Vec<String> = fallbacks
        .into_iter()
        .flatten()
        .filter(|f| provider(f) == Some(p) && f != of)
        .collect();
    (!kept.is_empty()).then_some(kept)
}

/// Whether moving a request served by `served` to `routed` changes provider.
pub(crate) fn moves_provider(served: &str, routed: &str) -> bool {
    provider(served).is_some_and(|p| provider(routed) != Some(p))
}

// ------------------------------------------------------- switch margin
//
// Ported from vLLM Semantic Router `pkg/selection/session_aware.go` and
// `session_aware_scoring.go` (Apache-2.0) at 42578dd5b; re-implemented in
// Rust, changes: only the stay bias, switch margin and idle reset (no prefix
// cache economics, handoff penalties, switch history or turn priors); the
// tool-loop and provider-state hard locks are the ones above.

/// `client_config.session_routing`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SwitchPolicy {
    /// What a challenger must win by, beyond the stay bias (upstream 0.05).
    pub switch_margin: f64,
    /// What the current route is credited with (upstream 0.10).
    pub stay_bias: f64,
    /// A session idle this long starts afresh: no margin, no bias.
    pub idle_timeout: std::time::Duration,
}

impl Default for SwitchPolicy {
    fn default() -> Self {
        Self {
            switch_margin: 0.05,
            stay_bias: 0.10,
            idle_timeout: std::time::Duration::from_secs(300),
        }
    }
}

impl SwitchPolicy {
    /// The policy when `session_routing.enabled`.
    pub fn of(cc: &Value) -> Option<Self> {
        let v = cc.get("session_routing")?;
        if v.get("enabled").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let d = Self::default();
        let f = |k: &str, d: f64| v.get(k).and_then(Value::as_f64).unwrap_or(d);
        Some(Self {
            switch_margin: f("switch_margin", d.switch_margin),
            stay_bias: f("stay_bias", d.stay_bias),
            idle_timeout: v
                .get("idle_timeout_seconds")
                .and_then(Value::as_u64)
                .map(std::time::Duration::from_secs)
                .unwrap_or(d.idle_timeout),
        })
    }

    /// Check `client_config.session_routing` on `PUT /api/config`.
    pub fn validate(v: &Value) -> Result<(), String> {
        if v.is_null() {
            return Ok(());
        }
        let o = v.as_object().ok_or("session_routing must be an object")?;
        for (k, x) in o {
            if x.is_null() {
                continue;
            }
            match k.as_str() {
                "enabled" if x.is_boolean() => {}
                "switch_margin" | "stay_bias"
                    if x.as_f64().is_some_and(|f| (0.0..=1.0).contains(&f)) => {}
                "idle_timeout_seconds" if x.as_u64().is_some_and(|t| t <= 86_400) => {}
                "enabled" => return Err("session_routing.enabled must be a boolean".into()),
                "switch_margin" | "stay_bias" => {
                    return Err(format!("session_routing.{k} must be between 0 and 1"));
                }
                "idle_timeout_seconds" => {
                    return Err(
                        "session_routing.idle_timeout_seconds must be between 0 and 86400".into(),
                    );
                }
                other => return Err(format!("session_routing: unknown field {other:?}")),
            }
        }
        Ok(())
    }
}

/// Whether a new human turn moves the session from its current route.
#[derive(Debug, Clone, PartialEq)]
pub struct SwitchVerdict {
    pub switch: bool,
    /// The proposed route's score less the current one's and what it must
    /// beat (upstream `NetSwitchAdvantage`); `None` without both scores.
    pub advantage: Option<f64>,
    pub reason: String,
}

/// Judge a proposed switch from `current` to `proposed`: the challenger's
/// score less the switch margin must beat the current route's plus the stay
/// bias; after `idle_timeout` both drop out and the better score wins. With
/// no score for either route there is nothing to weigh and the route stands.
pub fn switch_verdict(
    policy: &SwitchPolicy,
    current: &str,
    proposed: &str,
    scores: Option<&serde_json::Map<String, Value>>,
    idle: Option<std::time::Duration>,
) -> SwitchVerdict {
    let idle_expired = idle.is_some_and(|i| i >= policy.idle_timeout);
    let score = |r: &str| scores.and_then(|s| s.get(r)).and_then(Value::as_f64);
    let (Some(p), Some(c)) = (score(proposed), score(current)) else {
        return SwitchVerdict {
            switch: true,
            advantage: None,
            reason: format!(
                "no scores for both {current} and {proposed}; the switch margin does not apply"
            ),
        };
    };
    let needed = if idle_expired {
        0.0
    } else {
        policy.switch_margin + policy.stay_bias
    };
    let advantage = p - c - needed;
    let reason = format!(
        "{proposed} scores {p:.3}, {current} {c:.3}; a switch needs more than {needed:.3}{}",
        if idle_expired {
            " (session idle: no margin)"
        } else {
            ""
        }
    );
    SwitchVerdict {
        switch: advantage > 0.0,
        advantage: Some(advantage),
        reason,
    }
}

#[cfg(test)]
mod switch_tests {
    use super::*;
    use std::time::Duration;

    fn scores(v: Value) -> serde_json::Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn policy(margin: f64, stay: f64) -> SwitchPolicy {
        SwitchPolicy {
            switch_margin: margin,
            stay_bias: stay,
            idle_timeout: Duration::from_secs(60),
        }
    }

    /// Upstream `selection/session_aware_test.go` at 42578dd5b; each row
    /// names the test it ports.
    #[test]
    fn session_aware_switch_table() {
        struct Case {
            upstream: &'static str,
            policy: SwitchPolicy,
            current: f64,
            frontier: f64,
            idle: Option<Duration>,
            switch: bool,
            advantage: f64,
        }
        let cases = [
            Case {
                upstream: "TestSessionAwareNetSwitchAdvantageUsesAdjustedCurrentScore",
                policy: policy(0.0, 0.10),
                current: 0.50,
                frontier: 0.62,
                idle: None,
                switch: true,
                advantage: 0.02,
            },
            Case {
                upstream: "TestSessionAwareSelectorIdleSessionAllowsBaseSwitch",
                policy: policy(0.0, 0.0),
                current: 0.20,
                frontier: 0.90,
                idle: Some(Duration::from_secs(120)),
                switch: true,
                advantage: 0.70,
            },
            Case {
                upstream: "TestSessionAwareSelectorIdleSessionClearsContinuityPenalty",
                policy: policy(0.05, 0.10),
                current: 0.999,
                frontier: 1.0,
                idle: Some(Duration::from_secs(120)),
                switch: true,
                advantage: 0.001,
            },
            Case {
                upstream: "TestSessionAwareSelectorIdleSessionClearsContinuityPenalty, inside the idle window",
                policy: policy(0.05, 0.10),
                current: 0.999,
                frontier: 1.0,
                idle: Some(Duration::from_secs(10)),
                switch: false,
                advantage: -0.149,
            },
            Case {
                upstream: "DefaultSessionAwareConfig: a 0.14 lead is not enough",
                policy: SwitchPolicy::default(),
                current: 0.40,
                frontier: 0.54,
                idle: None,
                switch: false,
                advantage: -0.01,
            },
            Case {
                upstream: "DefaultSessionAwareConfig: a clear winner switches",
                policy: SwitchPolicy::default(),
                current: 0.40,
                frontier: 0.95,
                idle: None,
                switch: true,
                advantage: 0.40,
            },
        ];
        for c in cases {
            let s = scores(json!({"p/current": c.current, "p/frontier": c.frontier}));
            let v = switch_verdict(&c.policy, "p/current", "p/frontier", Some(&s), c.idle);
            assert_eq!(v.switch, c.switch, "{}: {v:?}", c.upstream);
            assert!(
                (v.advantage.unwrap() - c.advantage).abs() < 1e-9,
                "{}: {v:?}",
                c.upstream
            );
        }
    }

    #[test]
    fn without_both_scores_the_route_stands() {
        let p = SwitchPolicy::default();
        let v = switch_verdict(&p, "a/x", "b/y", None, None);
        assert!(v.switch && v.advantage.is_none());
        let s = scores(json!({"b/y": 0.9}));
        assert!(switch_verdict(&p, "a/x", "b/y", Some(&s), None).switch);
    }

    #[test]
    fn policy_config() {
        assert_eq!(SwitchPolicy::of(&json!({})), None);
        assert_eq!(
            SwitchPolicy::of(&json!({"session_routing": {"enabled": false}})),
            None
        );
        assert_eq!(
            SwitchPolicy::of(&json!({"session_routing": {"enabled": true}})),
            Some(SwitchPolicy::default())
        );
        let p = SwitchPolicy::of(&json!({"session_routing": {"enabled": true,
            "switch_margin": 0.2, "stay_bias": 0, "idle_timeout_seconds": 30}}))
        .unwrap();
        assert_eq!(p.switch_margin, 0.2);
        assert_eq!(p.stay_bias, 0.0);
        assert_eq!(p.idle_timeout, Duration::from_secs(30));
        assert!(SwitchPolicy::validate(&json!({"enabled": true, "switch_margin": 0.1})).is_ok());
        assert!(SwitchPolicy::validate(&json!({"switch_margin": 2})).is_err());
        assert!(SwitchPolicy::validate(&json!({"idle_timeout_seconds": -1})).is_err());
        assert!(SwitchPolicy::validate(&json!({"margin": 0.1})).is_err());
        assert!(SwitchPolicy::validate(&json!("on")).is_err());
    }
}
