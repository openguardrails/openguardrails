//! Ported from vLLM Semantic Router `pkg/extproc/router_learning_adaptation.go` and
//! `router_learning_runtime.go` (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes:
//! outcomes are success / failure / a score in [0, 1] (no `overprovisioned` / `failed`
//! verdicts, so no overuse or reliability penalty); the prior is seeded by the candidate's
//! user-set quality (no benchmark catalog); counts forget with a half-life; enforcing waits
//! for a minimum number of outcomes instead of forcing cold-start exposure; no latency or
//! cache adjustment and no candidate set wider than the rule's targets or the router's
//! candidates.
//!
//! Router learning: a Beta posterior per (rule or router, candidate route), updated by
//! outcomes, and Thompson sampling among the candidates.
//!
//! - **Prior.** `alpha = w·q + 1`, `beta = w·(1 − q) + 1`, with `q` the candidate's quality
//!   (0.5 when unset) and `w` the prior weight (2): upstream's `SeedWeight`/`QualitySeed`.
//! - **Outcomes.** A success adds 1 to `alpha`, a failure 1 to `beta`; a score `s` adds `s`
//!   and `1 − s`.
//! - **Forgetting.** Counts halve every `half_life_hours` (0: never), so the posterior follows
//!   a model whose quality changes.
//! - **Score.** The posterior mean (observe) or a Beta sample (enforce), minus a cost penalty
//!   `cost_weight · cost / max cost` (0.04, upstream's decision candidate set), plus 0.001 for
//!   the route the rule or router chose itself.
//! - **Winner.** The best score; another candidate replaces the base only when it beats the
//!   base by the extra cost penalty it carries (upstream's `candidateCostMargin`).
//! - **Modes.** `observe` scores by posterior means and changes nothing (the proposal is
//!   logged); `enforce` samples and switches, once the subject holds `min_samples` outcomes
//!   (before that it keeps the base: `warming_up`).

use serde_json::{Map, Value, json};

/// Default prior weight (upstream `SeedWeight`).
pub const DEFAULT_PRIOR_WEIGHT: f64 = 2.0;
/// Default quality seed of a candidate without a quality (upstream `QualitySeed`).
pub const DEFAULT_QUALITY_SEED: f64 = 0.5;
/// Default outcomes a subject needs before `enforce` switches.
pub const DEFAULT_MIN_SAMPLES: f64 = 10.0;
/// Default half-life of an outcome, in hours (one week).
pub const DEFAULT_HALF_LIFE_HOURS: f64 = 168.0;
/// Default cost penalty weight (upstream's decision candidate set).
pub const DEFAULT_COST_WEIGHT: f64 = 0.04;
/// The base route's tie-breaking bonus (upstream).
pub const BASE_BONUS: f64 = 0.001;

/// What learning does for a rule or router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Off,
    /// Score and log what it would pick; change nothing.
    Observe,
    /// Pick among the candidates by Thompson sampling.
    Enforce,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "" | "off" => Self::Off,
            "observe" => Self::Observe,
            "enforce" => Self::Enforce,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Observe => "observe",
            Self::Enforce => "enforce",
        }
    }
}

/// A rule's or router's `learning` block.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub mode: Mode,
    /// Outcomes (after forgetting) the subject needs before `enforce` switches.
    pub min_samples: f64,
    /// Weight of the quality seed in the prior.
    pub prior_weight: f64,
    /// Hours after which an outcome counts half (0: never forget).
    pub half_life_hours: f64,
    /// Weight of the relative cost penalty.
    pub cost_weight: f64,
    /// Turn `user_feedback` / `turn_relation` answers on the next turn into outcomes.
    pub auto_outcomes: bool,
    /// Ask those signals on the next turn for learning's sake even when nothing else reads
    /// them (a System-1 call learning adds; off by default).
    pub ask_feedback: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            min_samples: DEFAULT_MIN_SAMPLES,
            prior_weight: DEFAULT_PRIOR_WEIGHT,
            half_life_hours: DEFAULT_HALF_LIFE_HOURS,
            cost_weight: DEFAULT_COST_WEIGHT,
            auto_outcomes: true,
            ask_feedback: false,
        }
    }
}

const FIELDS: &[&str] = &[
    "mode",
    "min_samples",
    "prior_weight",
    "half_life_hours",
    "cost_weight",
    "auto_outcomes",
    "ask_feedback",
];

impl Config {
    /// Parse a `learning` block (`null` or absent: off). Unknown fields and values out of
    /// range are errors.
    pub fn parse(v: Option<&Value>) -> Result<Self, String> {
        let mut c = Self::default();
        let Some(v) = v.filter(|v| !v.is_null()) else {
            return Ok(c);
        };
        let o = v.as_object().ok_or("learning must be an object")?;
        if let Some(k) = o.keys().find(|k| !FIELDS.contains(&k.as_str())) {
            return Err(format!(
                "learning.{k} is not a field (fields: {})",
                FIELDS.join(", ")
            ));
        }
        if let Some(m) = o.get("mode").filter(|v| !v.is_null()) {
            c.mode = m
                .as_str()
                .and_then(Mode::parse)
                .ok_or("learning.mode must be \"off\", \"observe\" or \"enforce\"")?;
        }
        let num = |k: &str, lo: f64, hi: f64, dflt: f64| -> Result<f64, String> {
            match o.get(k).filter(|v| !v.is_null()) {
                None => Ok(dflt),
                Some(v) => v
                    .as_f64()
                    .filter(|x| x.is_finite() && *x >= lo && *x <= hi)
                    .ok_or_else(|| format!("learning.{k} must be a number from {lo} to {hi}")),
            }
        };
        c.min_samples = num("min_samples", 0.0, 1_000_000.0, DEFAULT_MIN_SAMPLES)?;
        c.prior_weight = num("prior_weight", 0.0, 1000.0, DEFAULT_PRIOR_WEIGHT)?;
        c.half_life_hours = num("half_life_hours", 0.0, 87_600.0, DEFAULT_HALF_LIFE_HOURS)?;
        c.cost_weight = num("cost_weight", 0.0, 1.0, DEFAULT_COST_WEIGHT)?;
        if let Some(a) = o.get("auto_outcomes").filter(|v| !v.is_null()) {
            c.auto_outcomes = a
                .as_bool()
                .ok_or("learning.auto_outcomes must be a boolean")?;
        }
        if let Some(a) = o.get("ask_feedback").filter(|v| !v.is_null()) {
            c.ask_feedback = a
                .as_bool()
                .ok_or("learning.ask_feedback must be a boolean")?;
        }
        Ok(c)
    }

    /// The block with every field (what the API stores and returns).
    pub fn to_value(&self) -> Value {
        json!({
            "mode": self.mode.as_str(),
            "min_samples": self.min_samples,
            "prior_weight": self.prior_weight,
            "half_life_hours": self.half_life_hours,
            "cost_weight": self.cost_weight,
            "auto_outcomes": self.auto_outcomes,
            "ask_feedback": self.ask_feedback,
        })
    }
}

/// Outcome counts of one (subject, route), as of `updated_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Counts {
    pub successes: f64,
    pub failures: f64,
    /// Unix milliseconds of the last change (0: never).
    pub updated_ms: i64,
}

/// How much an outcome `dt_ms` old still counts.
pub fn decay_factor(dt_ms: i64, half_life_hours: f64) -> f64 {
    if half_life_hours <= 0.0 || dt_ms <= 0 {
        return 1.0;
    }
    let hours = dt_ms as f64 / 3_600_000.0;
    0.5f64.powf(hours / half_life_hours)
}

impl Counts {
    pub fn samples(&self) -> f64 {
        self.successes + self.failures
    }

    /// The counts as they stand at `now_ms`, forgotten by the half-life.
    pub fn at(&self, now_ms: i64, half_life_hours: f64) -> Self {
        if self.updated_ms == 0 {
            return *self;
        }
        let f = decay_factor(now_ms - self.updated_ms, half_life_hours);
        Self {
            successes: self.successes * f,
            failures: self.failures * f,
            updated_ms: self.updated_ms.max(now_ms),
        }
    }

    /// Add an outcome made at `at_ms` (an older one counts less; a newer one ages the rest).
    pub fn add(&mut self, successes: f64, failures: f64, at_ms: i64, half_life_hours: f64) {
        if self.updated_ms == 0 || at_ms >= self.updated_ms {
            *self = self.at(at_ms, half_life_hours);
            self.successes += successes;
            self.failures += failures;
            self.updated_ms = at_ms;
        } else {
            let f = decay_factor(self.updated_ms - at_ms, half_life_hours);
            self.successes += successes * f;
            self.failures += failures * f;
        }
        self.successes = self.successes.max(0.0);
        self.failures = self.failures.max(0.0);
    }

    /// Merge a peer's view: per count, the larger one at a common time (a lost delta is
    /// repaired; nothing is counted twice).
    pub fn merge_max(&mut self, other: &Counts, half_life_hours: f64) {
        let at = self.updated_ms.max(other.updated_ms);
        let a = self.at(at, half_life_hours);
        let b = other.at(at, half_life_hours);
        *self = Self {
            successes: a.successes.max(b.successes),
            failures: a.failures.max(b.failures),
            updated_ms: at,
        };
    }
}

/// An outcome: success, failure, or a score in [0, 1] (1 = success).
pub fn outcome_counts(value: f64) -> (f64, f64) {
    let v = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (v, 1.0 - v)
}

/// One candidate as learning sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// `provider/model`.
    pub route: String,
    /// The user-set quality (0–1): the prior's seed.
    pub quality: Option<f64>,
    /// The candidate's price (any unit, compared among the candidates; `None`: unpriced).
    pub cost: Option<f64>,
    /// Its counts, already at the current time.
    pub counts: Counts,
}

/// One candidate's score.
#[derive(Debug, Clone, PartialEq)]
pub struct Scored {
    pub index: usize,
    pub route: String,
    pub score: f64,
    pub posterior_mean: f64,
    pub predicted_quality: f64,
    pub cost_penalty: f64,
    pub samples: f64,
}

/// What learning did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Observe mode: logged only.
    Observe,
    /// The base route stands.
    KeepBase,
    /// Another candidate replaces the base route.
    Switch,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::KeepBase => "keep_base",
            Self::Switch => "switch",
        }
    }
}

/// The outcome of [`choose`].
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// The candidate to route to (the base unless the action is `Switch`).
    pub index: usize,
    pub base: usize,
    /// What learning would pick (the winner), whatever the mode.
    pub proposal: usize,
    pub action: Action,
    /// `observe_only`, `warming_up`, `base_best`, `sampled_win`.
    pub reason: &'static str,
    /// Whether scores are Beta samples (enforce) rather than posterior means.
    pub sampled: bool,
    /// Outcomes the subject holds (every candidate, after forgetting).
    pub samples: f64,
    /// Every candidate's score, best first.
    pub scores: Vec<Scored>,
}

impl Choice {
    /// The `log_metadata.ogr_learning` fields of the choice.
    pub fn to_value(&self, candidates: &[Candidate]) -> Map<String, Value> {
        let r = |x: f64| (x * 10_000.0).round() / 10_000.0;
        let scores: Map<String, Value> = self
            .scores
            .iter()
            .map(|s| {
                (
                    s.route.clone(),
                    json!({
                        "score": r(s.score),
                        "posterior_mean": r(s.posterior_mean),
                        "predicted_quality": r(s.predicted_quality),
                        "cost_penalty": r(s.cost_penalty),
                        "samples": r(s.samples),
                    }),
                )
            })
            .collect();
        let route = |i: usize| candidates.get(i).map(|c| c.route.clone());
        let mut o = Map::new();
        o.insert("base".into(), json!(route(self.base)));
        o.insert("proposal".into(), json!(route(self.proposal)));
        o.insert("chosen".into(), json!(route(self.index)));
        o.insert("action".into(), json!(self.action.as_str()));
        o.insert("reason".into(), json!(self.reason));
        o.insert("sampled".into(), json!(self.sampled));
        o.insert("samples".into(), json!(r(self.samples)));
        o.insert("scores".into(), Value::Object(scores));
        o
    }
}

/// A small, fast pseudo-random generator (xorshift64*), seedable for tests.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // SplitMix64 of the seed, never zero.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Self(z.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in (0, 1).
    pub fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    /// Standard normal (Box-Muller).
    pub fn normal(&mut self) -> f64 {
        let (u1, u2) = (self.uniform(), self.uniform());
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

/// A Gamma(shape, 1) sample (Marsaglia-Tsang, upstream `sampleGamma`).
pub fn sample_gamma(shape: f64, rng: &mut Rng) -> f64 {
    if shape < 1.0 {
        let u = rng.uniform();
        return sample_gamma(shape + 1.0, rng) * u.powf(1.0 / shape);
    }
    let d = shape - 1.0 / 3.0;
    let c = 1.0 / (9.0 * d).sqrt();
    loop {
        let x = rng.normal();
        let v = 1.0 + c * x;
        if v <= 0.0 {
            continue;
        }
        let v = v * v * v;
        let u = rng.uniform();
        if u < 1.0 - 0.0331 * x * x * x * x || u.ln() < 0.5 * x * x + d * (1.0 - v + v.ln()) {
            return d * v;
        }
    }
}

/// A Beta(alpha, beta) sample (upstream `sampleBeta`).
pub fn sample_beta(alpha: f64, beta: f64, rng: &mut Rng) -> f64 {
    let mean = alpha / (alpha + beta);
    if alpha <= 0.0 || beta <= 0.0 {
        return mean;
    }
    let x = sample_gamma(alpha, rng);
    let y = sample_gamma(beta, rng);
    if x <= 0.0 || y <= 0.0 {
        return mean;
    }
    (x / (x + y)).clamp(0.0, 1.0)
}

fn clamp01(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// The posterior `(alpha, beta)` of a candidate.
pub fn posterior(cfg: &Config, c: &Candidate) -> (f64, f64) {
    let q = clamp01(c.quality.unwrap_or(DEFAULT_QUALITY_SEED));
    (
        cfg.prior_weight * q + c.counts.successes + 1.0,
        cfg.prior_weight * (1.0 - q) + c.counts.failures + 1.0,
    )
}

/// Score every candidate (sampled when `rng` is given), best first; ties by route.
pub fn score(
    cfg: &Config,
    candidates: &[Candidate],
    base: usize,
    mut rng: Option<&mut Rng>,
) -> Vec<Scored> {
    let max_cost = candidates
        .iter()
        .filter_map(|c| c.cost)
        .filter(|c| c.is_finite())
        .fold(0.0f64, f64::max);
    let mut out: Vec<Scored> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let (a, b) = posterior(cfg, c);
            let mean = a / (a + b);
            let predicted = match rng.as_deref_mut() {
                Some(r) => sample_beta(a, b, r),
                None => mean,
            };
            let cost_penalty = match c.cost {
                Some(x) if max_cost > 0.0 => cfg.cost_weight * clamp01(x / max_cost),
                _ => 0.0,
            };
            let mut score = predicted - cost_penalty;
            if i == base {
                score += BASE_BONUS;
            }
            Scored {
                index: i,
                route: c.route.clone(),
                score,
                posterior_mean: mean,
                predicted_quality: predicted,
                cost_penalty,
                samples: c.counts.samples(),
            }
        })
        .collect();
    out.sort_by(|x, y| {
        y.score
            .partial_cmp(&x.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| x.route.cmp(&y.route))
    });
    out
}

/// The winner among sorted scores: the best, unless it does not beat the base by the extra
/// cost penalty it carries (upstream `selectRoutingSamplingWinner`).
pub fn winner(scores: &[Scored], base: usize) -> usize {
    let Some(best) = scores.first() else {
        return base;
    };
    let Some(b) = scores.iter().find(|s| s.index == base) else {
        return best.index;
    };
    let margin = (best.cost_penalty - b.cost_penalty).max(0.0);
    if best.index != base && best.score < b.score + margin {
        base
    } else {
        best.index
    }
}

/// Choose among `candidates` given the route the rule or router picked (`base`).
/// `rng` seeds enforce mode's sampling (ignored in observe mode).
pub fn choose(cfg: &Config, candidates: &[Candidate], base: usize, rng: &mut Rng) -> Choice {
    let samples: f64 = candidates.iter().map(|c| c.counts.samples()).sum();
    let warm = samples >= cfg.min_samples;
    let sampled = cfg.mode == Mode::Enforce && warm;
    let scores = score(cfg, candidates, base, sampled.then_some(rng));
    let proposal = winner(&scores, base);
    let (index, action, reason) = match cfg.mode {
        Mode::Off | Mode::Observe => (base, Action::Observe, "observe_only"),
        Mode::Enforce if !warm => (base, Action::KeepBase, "warming_up"),
        Mode::Enforce if proposal == base => (base, Action::KeepBase, "base_best"),
        Mode::Enforce => (proposal, Action::Switch, "sampled_win"),
    };
    Choice {
        index,
        base,
        proposal,
        action,
        reason,
        sampled,
        samples,
        scores,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(route: &str, s: f64, f: f64) -> Candidate {
        Candidate {
            route: route.into(),
            quality: None,
            cost: None,
            counts: Counts {
                successes: s,
                failures: f,
                updated_ms: if s + f > 0.0 { 1 } else { 0 },
            },
        }
    }

    fn enforce() -> Config {
        Config {
            mode: Mode::Enforce,
            min_samples: 0.0,
            ..Config::default()
        }
    }

    /// Upstream `TestRouterLearningAdaptationOnlyCanSwitchWhenProtectionDisabled`
    /// (router_learning_components_test.go, 42578dd5b): frontier with 50 good fits, cheap
    /// with 50 underpowered, base cheap → enforce switches to frontier, `sampled_win`.
    #[test]
    fn adaptation_only_can_switch_when_protection_disabled() {
        for seed in [424242u64, 1, 7, 99] {
            let c = [cand("cheap", 0.0, 50.0), cand("frontier", 50.0, 0.0)];
            let ch = choose(&enforce(), &c, 0, &mut Rng::new(seed));
            assert_eq!(ch.index, 1, "seed {seed}");
            assert_eq!(ch.action, Action::Switch);
            assert_eq!(ch.reason, "sampled_win");
            assert!(ch.sampled);
        }
    }

    /// Upstream `TestRouterLearningDecisionObserveModeRecordsProposalWithoutChangingModel`
    /// (router_learning_selection_test.go): observe keeps the base and records the proposal.
    #[test]
    fn decision_observe_mode_records_proposal_without_changing_model() {
        let c = [cand("cheap", 0.0, 0.0), cand("frontier", 10.0, 0.0)];
        let cfg = Config {
            mode: Mode::Observe,
            ..Config::default()
        };
        let ch = choose(&cfg, &c, 0, &mut Rng::new(1));
        assert_eq!(ch.index, 0);
        assert_eq!(ch.proposal, 1);
        assert_eq!(ch.action, Action::Observe);
        assert_eq!(ch.reason, "observe_only");
        assert!(!ch.sampled, "observe scores by posterior means");
        let v = ch.to_value(&c);
        assert_eq!(v["proposal"], "frontier");
        assert_eq!(v["chosen"], "cheap");
    }

    /// Upstream `TestRouterLearningAdaptationGivesUnobservedCandidateColdStartExposure`,
    /// a deliberate deviation: an unobserved candidate is not forced. With one good fit on
    /// the base and nothing on the other, the posterior means favor the base, and
    /// sampling picks either (exploration comes from the prior's spread).
    #[test]
    fn unobserved_candidate_is_explored_not_forced() {
        let c = [cand("cheap", 1.0, 0.0), cand("frontier", 0.0, 0.0)];
        let mut picks = [0usize; 2];
        let mut rng = Rng::new(7);
        for _ in 0..2000 {
            picks[choose(&enforce(), &c, 0, &mut rng).index] += 1;
        }
        assert!(picks[0] > picks[1], "{picks:?}");
        assert!(
            picks[1] > 200,
            "the unobserved candidate is explored: {picks:?}"
        );
    }

    /// Before `min_samples` outcomes, enforce keeps the base (`warming_up`) and logs the
    /// proposal by posterior means.
    #[test]
    fn enforce_waits_for_min_samples() {
        let c = [cand("cheap", 0.0, 3.0), cand("frontier", 3.0, 0.0)];
        let cfg = Config {
            mode: Mode::Enforce,
            min_samples: 10.0,
            ..Config::default()
        };
        let ch = choose(&cfg, &c, 0, &mut Rng::new(1));
        assert_eq!((ch.index, ch.proposal, ch.reason), (0, 1, "warming_up"));
        assert!(!ch.sampled);
    }

    /// Upstream `selectRoutingSamplingWinner` with `candidateCostMargin`: a pricier
    /// winner must beat the base by its extra cost penalty.
    #[test]
    fn pricier_winner_must_beat_the_base_by_its_extra_cost() {
        let base = Scored {
            index: 0,
            route: "cheap".into(),
            score: 0.60,
            posterior_mean: 0.6,
            predicted_quality: 0.6,
            cost_penalty: 0.0,
            samples: 0.0,
        };
        let pricey = |score: f64| Scored {
            index: 1,
            route: "frontier".into(),
            score,
            posterior_mean: score,
            predicted_quality: score + 0.04,
            cost_penalty: 0.04,
            samples: 0.0,
        };
        assert_eq!(winner(&[pricey(0.63), base.clone()], 0), 0);
        assert_eq!(winner(&[pricey(0.65), base.clone()], 0), 1);
        // A cheaper winner needs no margin.
        let cheap_winner = Scored {
            index: 1,
            cost_penalty: 0.0,
            ..pricey(0.61)
        };
        let costly_base = Scored {
            cost_penalty: 0.04,
            ..base
        };
        assert_eq!(winner(&[cheap_winner, costly_base], 0), 1);
    }

    /// Upstream `scoreRoutingSamplingCandidates`: the posterior seeded by quality, the cost
    /// penalty relative to the dearest candidate, the base's bonus.
    #[test]
    fn scores_follow_the_upstream_formula() {
        let mut a = cand("a", 3.0, 1.0);
        a.quality = Some(0.9);
        a.cost = Some(10.0);
        let mut b = cand("b", 0.0, 0.0);
        b.cost = Some(5.0);
        let cfg = Config::default();
        let s = score(&cfg, &[a, b], 1, None);
        let get = |r: &str| s.iter().find(|x| x.route == r).unwrap().clone();
        // a: alpha = 2·0.9 + 3 + 1 = 5.8, beta = 2·0.1 + 1 + 1 = 2.2 → 0.725.
        assert!((get("a").posterior_mean - 0.725).abs() < 1e-9);
        assert!((get("a").cost_penalty - 0.04).abs() < 1e-9);
        assert!((get("a").score - (0.725 - 0.04)).abs() < 1e-9);
        // b: Beta(2, 2) → 0.5, half the dearest price → 0.02, base bonus.
        assert!((get("b").score - (0.5 - 0.02 + BASE_BONUS)).abs() < 1e-9);
        assert_eq!(s[0].route, "a");
    }

    #[test]
    fn counts_forget_with_the_half_life() {
        let mut c = Counts::default();
        c.add(4.0, 0.0, 1_000, 1.0);
        let later = c.at(1_000 + 3_600_000, 1.0);
        assert!((later.successes - 2.0).abs() < 1e-9);
        c.add(0.0, 1.0, 1_000 + 3_600_000, 1.0);
        assert!((c.successes - 2.0).abs() < 1e-9 && (c.failures - 1.0).abs() < 1e-9);
        // An older outcome arriving late counts less.
        c.add(2.0, 0.0, 1_000, 1.0);
        assert!((c.successes - 3.0).abs() < 1e-9);
        // No forgetting.
        assert_eq!(
            c.at(c.updated_ms + 1_000_000_000, 0.0).successes,
            c.successes
        );
    }

    #[test]
    fn merge_takes_the_larger_count() {
        let mut a = Counts {
            successes: 5.0,
            failures: 1.0,
            updated_ms: 10,
        };
        let b = Counts {
            successes: 3.0,
            failures: 2.0,
            updated_ms: 10,
        };
        a.merge_max(&b, 0.0);
        assert_eq!((a.successes, a.failures), (5.0, 2.0));
    }

    #[test]
    fn outcome_values() {
        assert_eq!(outcome_counts(1.0), (1.0, 0.0));
        assert_eq!(outcome_counts(0.0), (0.0, 1.0));
        assert_eq!(outcome_counts(0.75), (0.75, 0.25));
        assert_eq!(outcome_counts(f64::NAN), (0.0, 1.0));
    }

    #[test]
    fn beta_samples_have_the_right_mean() {
        let mut rng = Rng::new(42);
        for (a, b) in [(2.0, 2.0), (5.8, 2.2), (0.5, 0.5), (51.0, 1.0)] {
            let n = 20_000;
            let mean: f64 = (0..n).map(|_| sample_beta(a, b, &mut rng)).sum::<f64>() / n as f64;
            assert!(
                (mean - a / (a + b)).abs() < 0.01,
                "Beta({a},{b}) mean {mean}"
            );
        }
    }

    #[test]
    fn config_parses_and_validates() {
        assert_eq!(Config::parse(None).unwrap().mode, Mode::Off);
        let c = Config::parse(Some(&json!({"mode": "enforce", "min_samples": 5}))).unwrap();
        assert_eq!((c.mode, c.min_samples), (Mode::Enforce, 5.0));
        assert_eq!(c.half_life_hours, DEFAULT_HALF_LIFE_HOURS);
        for bad in [
            json!({"mode": "apply"}),
            json!({"min_samples": -1}),
            json!({"cost_weight": 2}),
            json!({"strategy": "x"}),
            json!({"auto_outcomes": "yes"}),
            json!("enforce"),
        ] {
            assert!(Config::parse(Some(&bad)).is_err(), "{bad}");
        }
        assert_eq!(Config::parse(Some(&c.to_value())).unwrap(), c);
    }
}
