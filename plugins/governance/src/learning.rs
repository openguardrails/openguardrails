//! Router learning (design note `docs/design/vllm-sr-port.md`, P4): outcomes of requests
//! teach a routing rule or model router which of its candidates serves best, and Thompson
//! sampling ([`ogr_signals::learning`]) picks among them.
//!
//! - **Subjects.** A rule with two or more targets (`rule:<id>`), or a `targets` /
//!   `multi_factor` model router (`router:<id>`), whose `learning.mode` is `observe` or
//!   `enforce`. Arms are the candidates' routes (`provider/model`).
//! - **Request path.** After the rule or router chose its route (the base), learning scores
//!   every candidate from its counts: `observe` logs what it would pick
//!   (`log_metadata.ogr_learning`) and changes nothing; `enforce` routes to the sampled
//!   winner. Reads are one `ArcSwap` load and a few atomics per candidate; nothing is
//!   locked. With no subject on, nothing runs (one atomic flag).
//! - **Outcomes.** `POST /api/routing/outcomes` against a request log id, or automatically:
//!   on the next human turn of a session, a `user_feedback` answer (`SAT` → success,
//!   `WRONG_ANSWER` / `WANT_DIFFERENT` → failure), a `turn_relation` answer `reask` or a
//!   `reask` predicate (→ failure) about the previous answer becomes that request's outcome,
//!   when the signal was asked anyway (or the subject sets `learning.ask_feedback`). One
//!   outcome per log id. Observe mode learns too, so switching to enforce starts warm.
//! - **State.** Counts per `(subject, route)` in memory, flushed to the config store
//!   ([`ogr_framework::learningstore`]) and loaded at start; in a cluster every outcome is
//!   published on the `routing_learning` topic and a joining node gets every count
//!   (merged per count by maximum), so nodes converge.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use arc_swap::ArcSwap;
use ogr_framework::learningstore::{ArmRow, LearningStore, Outcome};
use ogr_signals::learning::{self as core, Candidate, Choice, Config, Counts, Mode, Rng};
use serde_json::{Map, Value, json};

use crate::complexity::{SESSION_TTL, Sessions};

/// `log_metadata` key of a learning decision.
pub const LOG_KEY: &str = "ogr_learning";
/// Cluster topic the counts travel on.
pub const TOPIC: &str = "routing_learning";
/// Outcome sources.
pub const SOURCE_API: &str = "api";
pub const SOURCE_USER_FEEDBACK: &str = "user_feedback";
pub const SOURCE_TURN_RELATION: &str = "turn_relation";

/// `rule:<id>` / `router:<id>`.
pub fn rule_subject(id: &str) -> String {
    format!("rule:{id}")
}

pub fn router_subject(id: &str) -> String {
    format!("router:{id}")
}

type Key = (String, String);

/// One arm's counts: f64 bits in atomics, so the request path reads without a lock.
#[derive(Default)]
struct Arm {
    successes: AtomicU64,
    failures: AtomicU64,
    updated_ms: AtomicI64,
}

impl Arm {
    fn counts(&self) -> Counts {
        Counts {
            successes: f64::from_bits(self.successes.load(Ordering::Relaxed)),
            failures: f64::from_bits(self.failures.load(Ordering::Relaxed)),
            updated_ms: self.updated_ms.load(Ordering::Relaxed),
        }
    }

    fn set(&self, c: Counts) {
        self.successes
            .store(c.successes.to_bits(), Ordering::Relaxed);
        self.failures.store(c.failures.to_bits(), Ordering::Relaxed);
        self.updated_ms.store(c.updated_ms, Ordering::Relaxed);
    }
}

/// A subject as configured: its learning block, kind, name and candidate routes.
#[derive(Debug, Clone, PartialEq)]
pub struct Subject {
    pub subject: String,
    pub kind: &'static str,
    pub id: String,
    pub name: String,
    pub config: Config,
    pub candidates: Vec<String>,
}

/// A feedback signal whose answers become outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackKind {
    /// The `user_feedback` preset (choice).
    UserFeedback,
    /// The `turn_relation` preset (choice).
    TurnRelation,
    /// The `reask` preset (predicate).
    Reask,
}

impl FeedbackKind {
    pub fn of_preset(p: &str) -> Option<Self> {
        Some(match p {
            "user_feedback" => Self::UserFeedback,
            "turn_relation" => Self::TurnRelation,
            "reask" => Self::Reask,
            _ => return None,
        })
    }

    /// The outcome an answer gives the previous turn (`None`: says nothing).
    pub fn outcome(self, answer: &Value) -> Option<f64> {
        match (self, answer) {
            (Self::UserFeedback, Value::String(s)) => match s.as_str() {
                "SAT" => Some(1.0),
                "WRONG_ANSWER" | "WANT_DIFFERENT" => Some(0.0),
                _ => None,
            },
            (Self::TurnRelation, Value::String(s)) if s == "reask" => Some(0.0),
            (Self::Reask, Value::Bool(true)) => Some(0.0),
            _ => None,
        }
    }

    pub fn source(self) -> &'static str {
        match self {
            Self::UserFeedback => SOURCE_USER_FEEDBACK,
            Self::TurnRelation | Self::Reask => SOURCE_TURN_RELATION,
        }
    }
}

/// A served request of a learning subject, waiting for the session's next turn.
#[derive(Debug, Clone)]
pub struct Pending {
    pub log_id: String,
    pub subject: String,
    pub route: String,
    pub candidates: Vec<String>,
}

/// An outcome to record.
#[derive(Debug, Clone)]
pub struct OutcomeInput {
    pub log_id: String,
    pub subject: String,
    /// The served route.
    pub route: String,
    /// The candidates when the request was routed (empty: the subject's current ones).
    pub candidates: Vec<String>,
    pub value: f64,
    pub reason: Option<String>,
    pub source: String,
}

/// What recording an outcome did.
#[derive(Debug, Clone, PartialEq)]
pub enum Recorded {
    /// Stored (and counted when `outcome.counted`).
    New(Outcome),
    /// The log already had this outcome.
    Duplicate(Outcome),
    /// The log already had another outcome.
    Conflict(Outcome),
}

#[derive(Default)]
struct Configured {
    by_subject: HashMap<String, Subject>,
    /// Feedback signals (by name) whose answers become outcomes.
    feedback: Vec<(String, FeedbackKind)>,
    /// Whether a subject on asks the feedback signals itself.
    asks_feedback: bool,
}

/// Learned counts and the subjects that use them.
#[derive(Default)]
pub struct Learning {
    arms: ArcSwap<HashMap<Key, Arc<Arm>>>,
    configured: ArcSwap<Configured>,
    /// Whether a subject is on (the request path's only cost when none is).
    live: AtomicBool,
    /// Arms changed since the last flush; serializes writes.
    dirty: Mutex<HashSet<Key>>,
    store: OnceLock<LearningStore>,
    pending: Mutex<Sessions<Pending>>,
    /// Publishes a message on the cluster topic (set when clustered).
    publisher: OnceLock<Box<dyn Fn(Value) + Send + Sync>>,
    rng_seed: AtomicU64,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Learning {
    /// Use `store` for persistence and load what it holds.
    pub async fn attach(&self, store: LearningStore) {
        match store.arms().await {
            Ok(rows) => {
                let _w = self.dirty.lock().unwrap();
                let mut map = (**self.arms.load()).clone();
                for r in rows {
                    let arm = map.entry((r.subject, r.route)).or_default();
                    let mut c = arm.counts();
                    c.merge_max(
                        &Counts {
                            successes: r.successes,
                            failures: r.failures,
                            updated_ms: r.updated_ms,
                        },
                        0.0,
                    );
                    arm.set(c);
                }
                self.arms.store(Arc::new(map));
            }
            Err(e) => tracing::warn!(error = %e, "loading router learning state failed"),
        }
        let _ = self.store.set(store);
    }

    pub fn store(&self) -> Option<&LearningStore> {
        self.store.get()
    }

    /// Install the subjects and feedback signals of a reload.
    pub fn configure(&self, subjects: Vec<Subject>, feedback: Vec<(String, FeedbackKind)>) {
        let live = subjects.iter().any(|s| s.config.mode != Mode::Off);
        let asks_feedback = !feedback.is_empty()
            && subjects.iter().any(|s| {
                s.config.mode != Mode::Off && s.config.auto_outcomes && s.config.ask_feedback
            });
        let by_subject = subjects
            .into_iter()
            .map(|s| (s.subject.clone(), s))
            .collect();
        self.configured.store(Arc::new(Configured {
            by_subject,
            feedback,
            asks_feedback,
        }));
        self.live.store(live, Ordering::Relaxed);
    }

    /// Whether any rule or router learns.
    pub fn live(&self) -> bool {
        self.live.load(Ordering::Relaxed)
    }

    /// Whether a subject asks the feedback signals itself (`ask_feedback`).
    pub fn asks_feedback(&self) -> bool {
        self.live() && self.configured.load().asks_feedback
    }

    /// The feedback signals' names.
    pub fn feedback_signals(&self) -> Vec<String> {
        self.configured
            .load()
            .feedback
            .iter()
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// The configured subject.
    pub fn subject(&self, subject: &str) -> Option<Subject> {
        self.configured.load().by_subject.get(subject).cloned()
    }

    /// Every configured subject.
    pub fn subjects(&self) -> Vec<Subject> {
        let mut v: Vec<Subject> = self
            .configured
            .load()
            .by_subject
            .values()
            .cloned()
            .collect();
        v.sort_by(|a, b| a.subject.cmp(&b.subject));
        v
    }

    /// An arm's counts as they stand now.
    pub fn counts(&self, subject: &str, route: &str, half_life_hours: f64) -> Counts {
        self.arms
            .load()
            .get(&(subject.to_string(), route.to_string()))
            .map(|a| a.counts().at(now_ms(), half_life_hours))
            .unwrap_or_default()
    }

    /// Every arm of `subject` (`None`: all), as stored (not forgotten yet).
    pub fn arms(&self, subject: Option<&str>) -> Vec<(String, String, Counts)> {
        let mut v: Vec<(String, String, Counts)> = self
            .arms
            .load()
            .iter()
            .filter(|((s, _), _)| subject.is_none_or(|x| x == s))
            .map(|((s, r), a)| (s.clone(), r.clone(), a.counts()))
            .collect();
        v.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        v
    }

    fn next_rng(&self) -> Rng {
        let n = self.rng_seed.fetch_add(1, Ordering::Relaxed);
        Rng::new(n ^ rand::random::<u64>())
    }

    /// Choose among a subject's candidates (`base`: what the rule or router chose).
    /// `candidates` carry route, quality and cost; their counts are filled here.
    pub fn choose(
        &self,
        subject: &str,
        cfg: &Config,
        mut candidates: Vec<Candidate>,
        base: usize,
    ) -> (Choice, Vec<Candidate>) {
        let arms = self.arms.load();
        let now = now_ms();
        for c in &mut candidates {
            c.counts = arms
                .get(&(subject.to_string(), c.route.clone()))
                .map(|a| a.counts().at(now, cfg.half_life_hours))
                .unwrap_or_default();
        }
        let choice = core::choose(cfg, &candidates, base, &mut self.next_rng());
        (choice, candidates)
    }

    fn apply(&self, subject: &str, route: &str, successes: f64, failures: f64, at_ms: i64) {
        let half_life = self
            .configured
            .load()
            .by_subject
            .get(subject)
            .map_or(core::DEFAULT_HALF_LIFE_HOURS, |s| s.config.half_life_hours);
        let key = (subject.to_string(), route.to_string());
        let mut dirty = self.dirty.lock().unwrap();
        let arm = match self.arms.load().get(&key) {
            Some(a) => a.clone(),
            None => {
                let mut map = (**self.arms.load()).clone();
                let a = map.entry(key.clone()).or_default().clone();
                self.arms.store(Arc::new(map));
                a
            }
        };
        let mut c = arm.counts();
        c.add(successes, failures, at_ms, half_life);
        arm.set(c);
        dirty.insert(key);
    }

    fn merge(&self, subject: &str, route: &str, other: Counts) {
        let key = (subject.to_string(), route.to_string());
        let mut dirty = self.dirty.lock().unwrap();
        let mut map = (**self.arms.load()).clone();
        let arm = map.entry(key.clone()).or_default().clone();
        self.arms.store(Arc::new(map));
        let mut c = arm.counts();
        let before = c;
        c.merge_max(&other, 0.0);
        if c != before {
            arm.set(c);
            dirty.insert(key);
        }
    }

    /// Publish on the cluster topic from now on.
    pub fn set_publisher(&self, f: Box<dyn Fn(Value) + Send + Sync>) {
        let _ = self.publisher.set(f);
    }

    fn publish(&self, msg: Value) {
        if let Some(p) = self.publisher.get() {
            p(msg);
        }
    }

    /// A peer's message on [`TOPIC`].
    pub fn apply_remote(&self, msg: &Value) {
        let s = |k: &str| msg.get(k).and_then(Value::as_str);
        let f = |k: &str| msg.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        match s("type") {
            Some("outcome") => {
                if let (Some(sub), Some(route)) = (s("subject"), s("route")) {
                    let at = msg
                        .get("at_ms")
                        .and_then(Value::as_i64)
                        .unwrap_or_else(now_ms);
                    self.apply(sub, route, f("successes"), f("failures"), at);
                }
            }
            Some("state") => {
                if let (Some(sub), Some(route)) = (s("subject"), s("route")) {
                    self.merge(
                        sub,
                        route,
                        Counts {
                            successes: f("successes"),
                            failures: f("failures"),
                            updated_ms: msg.get("updated_ms").and_then(Value::as_i64).unwrap_or(0),
                        },
                    );
                }
            }
            Some("reset") => self.forget(s("subject")),
            _ => {}
        }
    }

    /// Every arm as `state` messages (for a node that joins).
    pub fn snapshot(&self) -> Vec<Value> {
        self.arms(None)
            .into_iter()
            .map(|(s, r, c)| {
                json!({"type": "state", "subject": s, "route": r, "successes": c.successes, "failures": c.failures, "updated_ms": c.updated_ms})
            })
            .collect()
    }

    fn forget(&self, subject: Option<&str>) {
        let mut dirty = self.dirty.lock().unwrap();
        let mut map = (**self.arms.load()).clone();
        map.retain(|(s, _), _| subject.is_some_and(|x| x != s));
        dirty.retain(|(s, _)| subject.is_some_and(|x| x != s));
        self.arms.store(Arc::new(map));
    }

    /// Forget a subject's counts (`None`: every subject), here, in the store and on peers.
    pub async fn reset(&self, subject: Option<&str>) -> anyhow::Result<u64> {
        let n = self.arms(subject).len() as u64;
        self.forget(subject);
        if let Some(st) = self.store.get() {
            st.delete_arms(subject).await?;
        }
        self.publish(json!({"type": "reset", "subject": subject}));
        Ok(n)
    }

    /// Persist the changed counts.
    pub async fn flush(&self) -> anyhow::Result<()> {
        let Some(st) = self.store.get() else {
            return Ok(());
        };
        let rows: Vec<ArmRow> = {
            let mut dirty = self.dirty.lock().unwrap();
            let arms = self.arms.load();
            dirty
                .drain()
                .filter_map(|k| {
                    let c = arms.get(&k)?.counts();
                    Some(ArmRow {
                        subject: k.0,
                        route: k.1,
                        successes: c.successes,
                        failures: c.failures,
                        updated_ms: c.updated_ms,
                    })
                })
                .collect()
        };
        st.save_arms(&rows).await?;
        Ok(())
    }

    /// Record an outcome: stored once per log id; counted when the route is one of the
    /// subject's candidates and the subject learns.
    pub async fn record(&self, input: OutcomeInput) -> anyhow::Result<Recorded> {
        let subject = self.subject(&input.subject);
        let candidates = if input.candidates.is_empty() {
            subject
                .as_ref()
                .map(|s| s.candidates.clone())
                .unwrap_or_default()
        } else {
            input.candidates.clone()
        };
        let counted = subject.as_ref().is_some_and(|s| s.config.mode != Mode::Off)
            && candidates.contains(&input.route);
        let outcome = Outcome {
            log_id: input.log_id,
            subject: input.subject,
            route: input.route,
            value: input.value,
            reason: input.reason,
            source: input.source,
            counted,
            created_at: now_ms(),
        };
        let Some(st) = self.store.get() else {
            anyhow::bail!("router learning has no store");
        };
        if let Some(existing) = st.insert_outcome(&outcome).await? {
            return Ok(if (existing.value - outcome.value).abs() < 1e-9 {
                Recorded::Duplicate(existing)
            } else {
                Recorded::Conflict(existing)
            });
        }
        if counted {
            let (s, f) = core::outcome_counts(outcome.value);
            self.apply(&outcome.subject, &outcome.route, s, f, outcome.created_at);
            self.publish(json!({
                "type": "outcome",
                "subject": outcome.subject,
                "route": outcome.route,
                "successes": s,
                "failures": f,
                "at_ms": outcome.created_at,
            }));
        }
        Ok(Recorded::New(outcome))
    }

    /// Remember a served request for the session's next turn (`key`: the session plan's key).
    pub fn remember(&self, key: &str, p: Pending) {
        self.pending.lock().unwrap().set(key, p, SESSION_TTL);
    }

    /// The request the previous turn of a session (`anchor`) remembered, taken.
    pub fn take_pending(&self, anchor: &str) -> Option<Pending> {
        self.pending.lock().unwrap().take(anchor)
    }

    /// Whether a session (`anchor`) remembers a request whose subject asks for feedback.
    pub fn pending_asks(&self, anchor: &str) -> bool {
        let Some(p) = self.pending.lock().unwrap().get(anchor) else {
            return false;
        };
        self.subject(&p.subject)
            .is_some_and(|s| s.config.auto_outcomes && s.config.ask_feedback)
    }

    /// The outcome this request's feedback answers (`signals`: the `signals` CEL map) give
    /// the previous turn: `(value, source, reason)`.
    pub fn feedback_outcome(
        &self,
        signals: &Map<String, Value>,
    ) -> Option<(f64, &'static str, String)> {
        let cfg = self.configured.load();
        let mut best: Option<(f64, &'static str, String)> = None;
        for (name, kind) in &cfg.feedback {
            let Some(answer) = signals.get(name) else {
                continue;
            };
            let Some(v) = kind.outcome(answer) else {
                continue;
            };
            let reason = format!(
                "{name} = {}",
                match answer {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                }
            );
            // user_feedback speaks for itself; a re-ask only when it says nothing.
            if best.is_none() || *kind == FeedbackKind::UserFeedback {
                best = Some((v, kind.source(), reason));
            }
            if *kind == FeedbackKind::UserFeedback {
                break;
            }
        }
        best
    }
}

/// The learning trace of a choice, for `log_metadata.ogr_learning`.
pub fn trace(subject: &Subject, choice: &Choice, candidates: &[Candidate]) -> Value {
    let mut o = choice.to_value(candidates);
    o.insert("subject".into(), json!(subject.subject));
    o.insert("name".into(), json!(subject.name));
    o.insert("mode".into(), json!(subject.config.mode.as_str()));
    o.insert("auto_outcomes".into(), json!(subject.config.auto_outcomes));
    o.insert(
        "candidates".into(),
        json!(
            candidates
                .iter()
                .map(|c| c.route.clone())
                .collect::<Vec<_>>()
        ),
    );
    Value::Object(o)
}

/// A subject's state for the API: its config and every candidate's counts and posterior.
pub fn state_json(l: &Learning, s: &Subject) -> Value {
    let now = now_ms();
    let mut routes: Vec<String> = s.candidates.clone();
    for (_, r, _) in l.arms(Some(&s.subject)) {
        if !routes.contains(&r) {
            routes.push(r);
        }
    }
    let mut total = 0.0;
    let arms: Vec<Value> = routes
        .iter()
        .map(|r| {
            let raw = l
                .arms
                .load()
                .get(&(s.subject.clone(), r.clone()))
                .map(|a| a.counts())
                .unwrap_or_default();
            let c = raw.at(now, s.config.half_life_hours);
            total += c.samples();
            let (a, b) = core::posterior(
                &s.config,
                &Candidate {
                    route: r.clone(),
                    quality: None,
                    cost: None,
                    counts: c,
                },
            );
            let round = |x: f64| (x * 10_000.0).round() / 10_000.0;
            json!({
                "route": r,
                "candidate": s.candidates.contains(r),
                "successes": round(c.successes),
                "failures": round(c.failures),
                "samples": round(c.samples()),
                "posterior_mean": round(a / (a + b)),
                "updated_at": (raw.updated_ms > 0).then(|| {
                    chrono::DateTime::from_timestamp_millis(raw.updated_ms).map(|t| t.to_rfc3339())
                }).flatten(),
            })
        })
        .collect();
    json!({
        "subject": s.subject,
        "kind": s.kind,
        "id": s.id,
        "name": s.name,
        "learning": s.config.to_value(),
        "samples": (total * 10_000.0).round() / 10_000.0,
        "warm": total >= s.config.min_samples,
        "arms": arms,
    })
}

/// The subjects of a reload: rules with two or more targets, and `targets` /
/// `multi_factor` routers with two or more candidates (learning off included, so the
/// console can turn it on).
pub fn subjects_of(rules: &[Value], routers: &crate::modelrouter::Routers) -> Vec<Subject> {
    let mut out = Vec::new();
    for d in rules.iter().filter_map(Value::as_object) {
        let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let targets: Vec<String> = d
            .get("targets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|t| t.get("weight").and_then(Value::as_f64).unwrap_or(1.0) >= 0.0)
            .map(|t| {
                let p = t
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let m = t.get("model").and_then(Value::as_str).unwrap_or("").trim();
                crate::modelrouter::candidate_route(p, m)
            })
            .collect();
        if targets.len() < 2 || d.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let config = match Config::parse(d.get("learning")) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(rule = %s("name"), error = %e, "routing rule learning is invalid; it is off");
                Config::default()
            }
        };
        out.push(Subject {
            subject: rule_subject(&s("id")),
            kind: "rule",
            id: s("id"),
            name: s("name"),
            config,
            candidates: targets,
        });
    }
    for r in routers.iter() {
        if r.candidates.len() < 2 || !learns(&r.selector) {
            continue;
        }
        out.push(Subject {
            subject: router_subject(&r.id),
            kind: "router",
            id: r.id.clone(),
            name: r.name.clone(),
            config: r.learning.clone(),
            candidates: r.candidates.iter().map(|c| c.route.clone()).collect(),
        });
    }
    out
}

/// Whether a router's selector chooses one candidate learning can replace.
pub fn learns(selector: &crate::modelrouter::Selector) -> bool {
    matches!(
        selector,
        crate::modelrouter::Selector::Targets | crate::modelrouter::Selector::MultiFactor { .. }
    )
}

/// The feedback signals among the stored signal documents (by preset).
pub fn feedback_of(signals: &[Value]) -> Vec<(String, FeedbackKind)> {
    signals
        .iter()
        .filter(|d| d.get("enabled").and_then(Value::as_bool) != Some(false))
        .filter(|d| d.get("stage").and_then(Value::as_str) != Some("response"))
        .filter_map(|d| {
            let kind = FeedbackKind::of_preset(d.get("preset")?.as_str()?)?;
            Some((d.get("name")?.as_str()?.to_string(), kind))
        })
        .collect()
}

fn log_meta(ctx: &mut ogr_core::Context) -> &mut Map<String, Value> {
    let v = ctx
        .values
        .entry("log_metadata".to_string())
        .or_insert_with(|| json!({}));
    if !v.is_object() {
        *v = json!({});
    }
    v.as_object_mut().unwrap()
}

impl crate::Governance {
    /// The router learning state.
    pub fn learning(&self) -> &Arc<Learning> {
        &self.learning
    }

    /// Price of a candidate for learning's cost penalty (1k tokens in and out).
    fn learning_cost(
        &self,
        ctx: &ogr_core::Context,
        provider: &str,
        model: &str,
        key: Option<&str>,
    ) -> Option<f64> {
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        let q = self.cost_query(
            ctx.virtual_key_id.as_deref(),
            ctx.user.as_deref(),
            key,
            provider,
            model,
            "chat",
            None,
        );
        let usage = ogr_schemas::Usage {
            prompt_tokens: 1000,
            completion_tokens: 1000,
            total_tokens: 2000,
            ..Default::default()
        };
        self.cost_for(&q, &usage)
    }

    /// Learning over a matched rule's targets: the decision, possibly on another target.
    pub(crate) fn learn_rule(
        &self,
        ctx: &mut ogr_core::Context,
        e: &crate::routing::Evaluation<'_>,
        mut d: crate::routing::Decision,
        provider: &str,
        model: &str,
    ) -> crate::routing::Decision {
        if !self.learning.live() {
            return d;
        }
        let subject = rule_subject(&d.rule_id);
        let Some(sub) = self
            .learning
            .subject(&subject)
            .filter(|s| s.config.mode != Mode::Off)
        else {
            return d;
        };
        let Some(rule) = e
            .steps
            .iter()
            .rev()
            .map(|s| s.rule)
            .find(|r| r.id == d.rule_id)
        else {
            return d;
        };
        let targets: Vec<&crate::routing::Target> =
            rule.targets.iter().filter(|t| t.weight >= 0.0).collect();
        if targets.len() < 2 {
            return d;
        }
        let route_of = |t: &crate::routing::Target| {
            (
                t.provider.clone().unwrap_or_else(|| provider.to_string()),
                t.model.clone().unwrap_or_else(|| model.to_string()),
            )
        };
        let base = targets
            .iter()
            .position(|t| {
                let (p, m) = route_of(t);
                p == d.provider && m == d.model && t.key_id == d.key_id
            })
            .unwrap_or(0);
        let candidates: Vec<Candidate> = targets
            .iter()
            .map(|t| {
                let (p, m) = route_of(t);
                Candidate {
                    route: crate::modelrouter::candidate_route(&p, &m),
                    quality: None,
                    cost: self.learning_cost(ctx, &p, &m, t.key_id.as_deref()),
                    counts: Counts::default(),
                }
            })
            .collect();
        let (choice, candidates) = self
            .learning
            .choose(&subject, &sub.config, candidates, base);
        if choice.index != base {
            let (p, m) = route_of(targets[choice.index]);
            crate::affinity::push_log(
                ctx,
                "routing-rule",
                format!(
                    "Router learning: rule '{}' → {} instead of {} ({})",
                    d.rule_name,
                    candidates[choice.index].route,
                    candidates[base].route,
                    choice.reason
                ),
            );
            d.provider = p;
            d.model = m;
            d.key_id = targets[choice.index].key_id.clone();
        }
        log_meta(ctx).insert(LOG_KEY.into(), trace(&sub, &choice, &candidates));
        d
    }

    /// Learning over a router's candidates: the candidate key to route to.
    pub(crate) fn learn_router(
        &self,
        ctx: &mut ogr_core::Context,
        router: &crate::modelrouter::Router,
        key: String,
        provider: &str,
    ) -> String {
        if !self.learning.live()
            || router.learning.mode == Mode::Off
            || router.candidates.len() < 2
            || !learns(&router.selector)
        {
            return key;
        }
        let subject = router_subject(&router.id);
        let Some(sub) = self.learning.subject(&subject) else {
            return key;
        };
        let Some(base) = router.candidates.iter().position(|c| c.key == key) else {
            return key;
        };
        let candidates: Vec<Candidate> = router
            .candidates
            .iter()
            .map(|c| {
                let p = c
                    .target
                    .provider
                    .clone()
                    .unwrap_or_else(|| provider.to_string());
                let m = c.target.model.clone().unwrap_or_default();
                Candidate {
                    route: crate::modelrouter::candidate_route(&p, &m),
                    quality: c.quality,
                    cost: self.learning_cost(ctx, &p, &m, c.target.key_id.as_deref()),
                    counts: Counts::default(),
                }
            })
            .collect();
        let (choice, candidates) = self
            .learning
            .choose(&subject, &sub.config, candidates, base);
        log_meta(ctx).insert(LOG_KEY.into(), trace(&sub, &choice, &candidates));
        if choice.index == base {
            return key;
        }
        crate::affinity::push_log(
            ctx,
            crate::modelrouter::ENGINE,
            format!(
                "Router learning: router '{}' → {} instead of {} ({})",
                router.name, candidates[choice.index].route, candidates[base].route, choice.reason
            ),
        );
        router.candidates[choice.index].key.clone()
    }

    /// After a served request of a learning subject: remember it for the session's next
    /// turn, whose feedback answers may become its outcome.
    pub(crate) fn remember_learning_turn(
        &self,
        ctx: &ogr_core::Context,
        req: &ogr_schemas::ChatRequest,
        ok: bool,
    ) {
        if !ok || !self.learning.live() || self.learning.configured.load().feedback.is_empty() {
            return;
        }
        let Some(meta) = ctx.values.get("log_metadata").and_then(|m| m.get(LOG_KEY)) else {
            return;
        };
        if meta.get("auto_outcomes") != Some(&json!(true)) {
            return;
        }
        let (Some(p), Some(m)) = (&ctx.provider, &ctx.model) else {
            return;
        };
        let plan = crate::signals_session::Plan::from_ctx(ctx)
            .or_else(|| crate::signals_session::Plan::of(ctx, req));
        let Some(plan) = plan else { return };
        let candidates = meta
            .get("candidates")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        self.learning.remember(
            &plan.key,
            Pending {
                log_id: ctx.request_id.clone(),
                subject: meta["subject"].as_str().unwrap_or("").to_string(),
                route: crate::modelrouter::candidate_route(p, m),
                candidates,
            },
        );
    }

    /// On a new human turn whose signals were asked: the previous turn's outcome from this
    /// turn's feedback answers, recorded in the background.
    pub(crate) fn learn_from_feedback(&self, ctx: &mut ogr_core::Context) {
        if !self.learning.live() {
            return;
        }
        let Some(plan) = crate::signals_session::Plan::from_ctx(ctx) else {
            return;
        };
        if plan.tool_loop {
            return;
        }
        let Some(anchor) = plan.anchor.as_deref() else {
            return;
        };
        let Some(signals) = ctx
            .values
            .get(crate::signals::CTX_KEY)
            .and_then(Value::as_object)
        else {
            return;
        };
        let Some((value, source, reason)) = self.learning.feedback_outcome(signals) else {
            return;
        };
        let Some(p) = self.learning.take_pending(anchor) else {
            return;
        };
        if p.log_id == ctx.request_id {
            return;
        }
        log_meta(ctx).insert(
            "ogr_learning_feedback".into(),
            json!({"log_id": p.log_id, "subject": p.subject, "route": p.route, "value": value, "source": source, "reason": reason}),
        );
        let learning = self.learning.clone();
        let input = OutcomeInput {
            log_id: p.log_id,
            subject: p.subject,
            route: p.route,
            candidates: p.candidates,
            value,
            reason: Some(reason),
            source: source.to_string(),
        };
        tokio::spawn(async move {
            if let Err(e) = learning.record(input).await {
                tracing::warn!(error = %e, "recording an automatic routing outcome failed");
            }
        });
    }

    /// Whether this request should ask the feedback signals for learning's sake.
    pub(crate) fn wants_feedback(
        &self,
        ctx: &ogr_core::Context,
        req: &ogr_schemas::ChatRequest,
    ) -> bool {
        if !self.learning.asks_feedback() {
            return false;
        }
        crate::signals_session::Plan::of(ctx, req).is_some_and(|p| {
            !p.tool_loop
                && p.anchor
                    .as_deref()
                    .is_some_and(|a| self.learning.pending_asks(a))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subject(mode: Mode) -> Subject {
        Subject {
            subject: "rule:r1".into(),
            kind: "rule",
            id: "r1".into(),
            name: "r1".into(),
            config: Config {
                mode,
                min_samples: 0.0,
                half_life_hours: 0.0,
                ..Config::default()
            },
            candidates: vec!["p/cheap".into(), "p/frontier".into()],
        }
    }

    async fn learning(mode: Mode) -> Learning {
        let l = Learning::default();
        l.attach(
            LearningStore::new(ogr_framework::db::open_memory().await.unwrap())
                .await
                .unwrap(),
        )
        .await;
        l.configure(vec![subject(mode)], vec![]);
        l
    }

    fn input(log: &str, route: &str, value: f64) -> OutcomeInput {
        OutcomeInput {
            log_id: log.into(),
            subject: "rule:r1".into(),
            route: route.into(),
            candidates: vec![],
            value,
            reason: None,
            source: SOURCE_API.into(),
        }
    }

    #[tokio::test]
    async fn outcomes_count_once_per_log() {
        let l = learning(Mode::Observe).await;
        assert!(
            matches!(l.record(input("a", "p/frontier", 1.0)).await.unwrap(), Recorded::New(o) if o.counted)
        );
        assert!(matches!(
            l.record(input("a", "p/frontier", 1.0)).await.unwrap(),
            Recorded::Duplicate(_)
        ));
        assert!(matches!(
            l.record(input("a", "p/frontier", 0.0)).await.unwrap(),
            Recorded::Conflict(_)
        ));
        assert_eq!(l.counts("rule:r1", "p/frontier", 0.0).successes, 1.0);
        // A route that is not a candidate is stored, not counted.
        assert!(
            matches!(l.record(input("b", "p/other", 0.0)).await.unwrap(), Recorded::New(o) if !o.counted)
        );
        assert_eq!(l.arms(None).len(), 1);
    }

    #[tokio::test]
    async fn counts_survive_a_restart_through_the_store() {
        let pool = ogr_framework::db::open_memory().await.unwrap();
        let l = Learning::default();
        l.attach(LearningStore::new(pool.clone()).await.unwrap())
            .await;
        l.configure(vec![subject(Mode::Enforce)], vec![]);
        for i in 0..3 {
            l.record(input(&format!("l{i}"), "p/cheap", 0.0))
                .await
                .unwrap();
        }
        l.flush().await.unwrap();
        let again = Learning::default();
        again.attach(LearningStore::new(pool).await.unwrap()).await;
        assert_eq!(again.counts("rule:r1", "p/cheap", 0.0).failures, 3.0);
        assert_eq!(again.reset(Some("rule:r1")).await.unwrap(), 1);
        assert!(again.arms(None).is_empty());
    }

    #[tokio::test]
    async fn peers_converge_on_deltas_and_snapshots() {
        let a = learning(Mode::Enforce).await;
        let b = learning(Mode::Enforce).await;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let s2 = sent.clone();
        a.set_publisher(Box::new(move |m| s2.lock().unwrap().push(m)));
        a.record(input("x", "p/frontier", 1.0)).await.unwrap();
        a.record(input("y", "p/frontier", 0.25)).await.unwrap();
        for m in sent.lock().unwrap().iter() {
            b.apply_remote(m);
        }
        let cb = b.counts("rule:r1", "p/frontier", 0.0);
        assert_eq!((cb.successes, cb.failures), (1.25, 0.75));
        // A node that missed everything catches up from a snapshot, without double counting.
        let c = learning(Mode::Enforce).await;
        for m in a.snapshot().iter().chain(b.snapshot().iter()) {
            c.apply_remote(m);
        }
        assert_eq!(
            c.counts("rule:r1", "p/frontier", 0.0),
            a.counts("rule:r1", "p/frontier", 0.0)
        );
        c.apply_remote(&json!({"type": "reset", "subject": "rule:r1"}));
        assert!(c.arms(None).is_empty());
    }

    #[test]
    fn feedback_answers_map_to_outcomes() {
        let l = Learning::default();
        l.configure(
            vec![subject(Mode::Observe)],
            vec![
                ("tr".into(), FeedbackKind::TurnRelation),
                ("fb".into(), FeedbackKind::UserFeedback),
            ],
        );
        let m = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            l.feedback_outcome(&m(json!({"fb": "SAT", "tr": "reask"})))
                .map(|o| o.0),
            Some(1.0)
        );
        assert_eq!(
            l.feedback_outcome(&m(json!({"fb": "NO_FEEDBACK", "tr": "reask"})))
                .map(|o| (o.0, o.1)),
            Some((0.0, SOURCE_TURN_RELATION))
        );
        assert_eq!(
            l.feedback_outcome(&m(json!({"fb": "WRONG_ANSWER"})))
                .map(|o| o.1),
            Some(SOURCE_USER_FEEDBACK)
        );
        assert_eq!(l.feedback_outcome(&m(json!({"tr": "continue"}))), None);
        assert_eq!(FeedbackKind::Reask.outcome(&json!(true)), Some(0.0));
        assert_eq!(FeedbackKind::Reask.outcome(&json!(false)), None);
    }

    #[tokio::test]
    async fn enforce_routes_to_the_better_arm() {
        let l = learning(Mode::Enforce).await;
        for i in 0..30 {
            l.record(input(&format!("g{i}"), "p/frontier", 1.0))
                .await
                .unwrap();
            l.record(input(&format!("b{i}"), "p/cheap", 0.0))
                .await
                .unwrap();
        }
        let s = l.subject("rule:r1").unwrap();
        let cands = s
            .candidates
            .iter()
            .map(|r| Candidate {
                route: r.clone(),
                quality: None,
                cost: None,
                counts: Counts::default(),
            })
            .collect();
        let (choice, cands) = l.choose("rule:r1", &s.config, cands, 0);
        assert_eq!(cands[choice.index].route, "p/frontier");
        let t = trace(&s, &choice, &cands);
        assert_eq!(t["action"], "switch");
        assert_eq!(t["subject"], "rule:r1");
        let st = state_json(&l, &s);
        assert_eq!(st["samples"], 60.0);
        assert_eq!(st["arms"][1]["route"], "p/frontier");
    }
}
