//! Ported from vLLM Semantic Router `pkg/selection/multi_factor.go` and
//! `multi_factor_objective.go` (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes:
//! the weighted objective only (no lexicographic or utility objective, no candidate
//! estimates, no cache affinity); quality is a value the user sets per candidate (no
//! benchmark catalog, no coverage); latency is one figure per candidate (the gateway's
//! adaptive-routing latency average, not a TPOT/TTFT percentile); a known cost of 0
//! (a free or self-hosted model) scores 1 on cost, where upstream's min-max scaling
//! gives 0.5 when every known cost is equal, so a free candidate never loses to one
//! whose price is unknown (an unknown factor is left out of the weighting); when the
//! ceilings and the quality floor together remove every candidate the cause names
//! both (`slo_and_quality_floor`).
//!
//! Copyright 2025 vLLM Semantic Router.
//!
//! The `multi_factor` selector: among a model router's candidates, the one
//! with the best weighted score of quality (higher is better), latency, cost
//! and load (lower is better). Each factor is normalized to [0, 1] over the
//! candidates that report it; a factor no candidate reports is left out and
//! the remaining weights carry the score. Hard ceilings (`Slo`) and a quality
//! floor remove candidates first; when none remains, `on_no_candidates`
//! decides (the cheapest, the first, or fail).
//!
//! Pure: the caller gathers each candidate's figures (`Factors`) from ArcSwap
//! loads and atomics, then calls [`select`].

/// Weights of `score = q*quality + l*latency + c*cost + L*load`. Negative
/// weights become 0, then they are rescaled to sum to 1; all 0 → equal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Weights {
    pub quality: f64,
    pub latency: f64,
    pub cost: f64,
    pub load: f64,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            quality: 0.25,
            latency: 0.25,
            cost: 0.25,
            load: 0.25,
        }
    }
}

impl Weights {
    /// Upstream `normalizeWeights`.
    pub fn normalized(self) -> Self {
        let c = |x: f64| if x.is_finite() && x > 0.0 { x } else { 0.0 };
        let (q, l, co, lo) = (c(self.quality), c(self.latency), c(self.cost), c(self.load));
        let sum = q + l + co + lo;
        if sum <= 0.0 {
            return Self::default();
        }
        Self {
            quality: q / sum,
            latency: l / sum,
            cost: co / sum,
            load: lo / sum,
        }
    }
}

/// Hard ceilings: a candidate over a set ceiling is removed before scoring.
/// A figure a candidate does not report never removes it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Slo {
    pub max_latency_ms: Option<f64>,
    /// Cost of the request as estimated (input and expected output tokens),
    /// in the catalog's currency.
    pub max_cost: Option<f64>,
    pub max_inflight: Option<f64>,
}

/// What to pick when every candidate was removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OnNoCandidates {
    /// The candidate with the lowest known cost (the first when none is known).
    #[default]
    Cheapest,
    First,
    Fail,
}

impl OnNoCandidates {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cheapest" => Some(Self::Cheapest),
            "first" => Some(Self::First),
            "fail" => Some(Self::Fail),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cheapest => "cheapest",
            Self::First => "first",
            Self::Fail => "fail",
        }
    }
}

/// A selector's settings.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Config {
    pub weights: Weights,
    pub slo: Slo,
    /// Candidates without a quality, or below this one, are removed.
    pub quality_min: Option<f64>,
    pub on_no_candidates: OnNoCandidates,
}

/// One candidate's figures; `None` = not known.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Factors {
    pub quality: Option<f64>,
    pub latency_ms: Option<f64>,
    pub cost: Option<f64>,
    /// Requests in flight (0 when not measured: load is always present, as upstream).
    pub load: f64,
}

/// The selection.
#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    /// Index of the chosen candidate.
    pub index: usize,
    /// Score of each candidate (`None`: removed by a ceiling or the floor).
    pub scores: Vec<Option<f64>>,
    /// 1 for a single candidate, else `min(1, gap/best + 0.5)` (upstream).
    pub confidence: f64,
    /// Candidates removed by a ceiling.
    pub dropped: usize,
    /// Why it was chosen, for the routing trail.
    pub reason: String,
}

/// Every candidate was removed and `on_no_candidates` is `fail`.
#[derive(Debug, Clone, PartialEq)]
pub struct NoCandidates {
    pub cause: &'static str,
    pub excluded: usize,
}

impl std::fmt::Display for NoCandidates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "multi_factor excluded all {} candidates by {}",
            self.excluded, self.cause
        )
    }
}

/// Upstream `normalizeDirect`: [min, max] → [0, 1]; 0.5 when all equal.
pub fn normalize_direct(v: f64, min: f64, max: f64) -> f64 {
    if max - min <= 0.0 {
        0.5
    } else {
        (v - min) / (max - min)
    }
}

/// Upstream `normalizeInverted`: [min, max] → [1, 0]; 0.5 when all equal.
pub fn normalize_inverted(v: f64, min: f64, max: f64) -> f64 {
    if max - min <= 0.0 {
        0.5
    } else {
        1.0 - (v - min) / (max - min)
    }
}

fn exceeds(slo: &Slo, f: &Factors) -> bool {
    let over = |v: Option<f64>, ceiling: Option<f64>| match (v, ceiling) {
        (Some(v), Some(c)) if c > 0.0 => v > c,
        _ => false,
    };
    over(f.latency_ms, slo.max_latency_ms)
        || over(f.cost, slo.max_cost)
        || over(Some(f.load), slo.max_inflight)
}

#[derive(Default, Clone, Copy)]
struct Range {
    min: f64,
    max: f64,
    seen: bool,
}

impl Range {
    fn add(&mut self, v: Option<f64>) {
        let Some(v) = v.filter(|v| v.is_finite()) else {
            return;
        };
        if !self.seen {
            *self = Range {
                min: v,
                max: v,
                seen: true,
            };
        } else {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
    }
}

/// Upstream `scoreCandidate`: each present factor normalized over the kept
/// candidates and weighted; the weights of absent factors do not count.
fn score(w: &Weights, f: &Factors, r: &[Range; 4]) -> f64 {
    let mut total = 0.0;
    let mut active = 0.0;
    if w.quality > 0.0
        && r[0].seen
        && let Some(q) = f.quality
    {
        total += w.quality * normalize_direct(q, r[0].min, r[0].max);
        active += w.quality;
    }
    if w.latency > 0.0
        && r[1].seen
        && let Some(l) = f.latency_ms
    {
        total += w.latency * normalize_inverted(l, r[1].min, r[1].max);
        active += w.latency;
    }
    if w.cost > 0.0
        && r[2].seen
        && let Some(c) = f.cost
    {
        // Free is the best cost there is, whatever the others' prices.
        let n = if c <= 0.0 {
            1.0
        } else {
            normalize_inverted(c, r[2].min, r[2].max)
        };
        total += w.cost * n;
        active += w.cost;
    }
    if w.load > 0.0 {
        total += w.load * normalize_inverted(f.load, r[3].min, r[3].max);
        active += w.load;
    }
    if active == 0.0 { 0.0 } else { total / active }
}

/// The cheapest candidate among `of` (upstream `cheapestCandidate`): unknown
/// costs count as infinite, ties keep the earlier one.
fn cheapest(candidates: &[Factors]) -> usize {
    let mut best = 0;
    let mut best_cost = f64::INFINITY;
    for (i, f) in candidates.iter().enumerate() {
        let c = f.cost.unwrap_or(f64::INFINITY);
        if c < best_cost {
            best_cost = c;
            best = i;
        }
    }
    best
}

/// Choose among `candidates` (at least one). `Err` only when every candidate
/// was removed and the policy is `fail`.
pub fn select(cfg: &Config, candidates: &[Factors]) -> Result<Selection, NoCandidates> {
    assert!(!candidates.is_empty(), "select needs a candidate");
    let w = cfg.weights.normalized();
    let mut kept: Vec<usize> = Vec::with_capacity(candidates.len());
    let mut dropped = 0;
    for (i, f) in candidates.iter().enumerate() {
        if exceeds(&cfg.slo, f) {
            dropped += 1;
        } else {
            kept.push(i);
        }
    }
    let no_candidates = |cause: &'static str, excluded: usize| match cfg.on_no_candidates {
        OnNoCandidates::Fail => Err(NoCandidates { cause, excluded }),
        policy => {
            let index = match policy {
                OnNoCandidates::First => 0,
                _ => cheapest(candidates),
            };
            Ok(Selection {
                index,
                scores: vec![None; candidates.len()],
                confidence: 0.0,
                dropped,
                reason: format!(
                    "multi_factor no-candidate policy: all_candidates_excluded_by_{cause}:{}",
                    policy.as_str()
                ),
            })
        }
    };
    if kept.is_empty() {
        return no_candidates("slo", dropped);
    }
    if let Some(floor) = cfg.quality_min {
        let before = kept.len();
        kept.retain(|&i| candidates[i].quality.is_some_and(|q| q >= floor));
        if kept.is_empty() {
            // The ceilings removed some, the floor the rest.
            return if dropped > 0 {
                no_candidates("slo_and_quality_floor", candidates.len())
            } else {
                no_candidates("quality_floor", before)
            };
        }
    }
    let mut ranges = [Range::default(); 4];
    for &i in &kept {
        let f = &candidates[i];
        ranges[0].add(f.quality);
        ranges[1].add(f.latency_ms);
        ranges[2].add(f.cost);
        ranges[3].add(Some(f.load));
    }
    let mut scores = vec![None; candidates.len()];
    let (mut best_i, mut best, mut second) = (kept[0], f64::NEG_INFINITY, f64::NEG_INFINITY);
    for &i in &kept {
        let s = score(&w, &candidates[i], &ranges);
        scores[i] = Some(s);
        if s > best {
            second = best;
            best = s;
            best_i = i;
        } else if s > second {
            second = s;
        }
    }
    let confidence = if kept.len() == 1 {
        1.0
    } else if second.is_finite() && best > 0.0 {
        ((best - second).max(0.0) / best + 0.5).min(1.0)
    } else {
        0.5
    };
    Ok(Selection {
        index: best_i,
        scores,
        confidence,
        dropped,
        reason: format!(
            "multi_factor: weights{{q={:.2} l={:.2} c={:.2} L={:.2}}}, kept={}, dropped={dropped}, score={best:.4}",
            w.quality,
            w.latency,
            w.cost,
            w.load,
            kept.len()
        ),
    })
}

/// Estimated cost of a request: input and expected output tokens at the
/// per-token prices (upstream `estimatedRequestCost`, prices per token here).
pub fn request_cost(input_per_token: f64, output_per_token: f64, input: u64, output: u64) -> f64 {
    input as f64 * input_per_token + output as f64 * output_per_token
}

#[cfg(test)]
mod tests {
    //! Upstream `pkg/selection/multi_factor_test.go` at 42578dd5b, as tables.
    use super::*;

    fn cfg(weights: Weights) -> Config {
        Config {
            weights,
            ..Default::default()
        }
    }

    fn q(v: f64) -> Factors {
        Factors {
            quality: Some(v),
            ..Default::default()
        }
    }

    fn w(quality: f64, latency: f64, cost: f64, load: f64) -> Weights {
        Weights {
            quality,
            latency,
            cost,
            load,
        }
    }

    #[test]
    fn upstream_single_factor_dominance() {
        // (upstream test, weights, candidates, expected index)
        let cases: Vec<(&str, Weights, Vec<Factors>, usize)> = vec![
            (
                "TestMultiFactor_PicksHighestQualityWhenQualityDominant",
                w(1.0, 0.0, 0.0, 0.0),
                vec![q(0.5), q(0.9), q(0.3)],
                1,
            ),
            (
                "TestMultiFactor_PicksCheapestWhenCostDominant",
                w(0.0, 0.0, 1.0, 0.0),
                [30.0, 0.5, 5.0]
                    .iter()
                    .map(|c| Factors {
                        cost: Some(*c),
                        ..Default::default()
                    })
                    .collect(),
                1,
            ),
            (
                "TestMultiFactor_PicksLeastLoadedWhenLoadDominant",
                w(0.0, 0.0, 0.0, 1.0),
                [100.0, 5.0, 50.0]
                    .iter()
                    .map(|l| Factors {
                        load: *l,
                        ..Default::default()
                    })
                    .collect(),
                1,
            ),
            (
                "TestMultiFactor_PicksFastestWhenLatencyDominant",
                w(0.0, 1.0, 0.0, 0.0),
                [500.0, 50.0, 200.0]
                    .iter()
                    .map(|l| Factors {
                        latency_ms: Some(*l),
                        ..Default::default()
                    })
                    .collect(),
                1,
            ),
        ];
        for (name, weights, candidates, want) in cases {
            let s = select(&cfg(weights), &candidates).unwrap();
            assert_eq!(s.index, want, "{name}: {s:?}");
        }
    }

    #[test]
    fn upstream_request_shaped_cost_uses_input_and_expected_output() {
        // TestMultiFactor_RequestShapedCostUsesInputAndExpectedOutput
        let per_m = |x: f64| x / 1_000_000.0;
        let a = request_cost(per_m(1.0), per_m(100.0), 1_000, 100);
        let b = request_cost(per_m(10.0), per_m(1.0), 1_000, 100);
        let cands = [
            Factors {
                cost: Some(a),
                ..Default::default()
            },
            Factors {
                cost: Some(b),
                ..Default::default()
            },
        ];
        assert_eq!(
            select(&cfg(w(0.0, 0.0, 1.0, 0.0)), &cands).unwrap().index,
            1
        );
    }

    #[test]
    fn upstream_slo_and_no_candidate_policies() {
        // TestMultiFactor_SLOExcludesViolators
        let mut c = cfg(w(1.0, 0.0, 0.0, 0.0));
        c.slo.max_latency_ms = Some(100.0);
        let cands = [
            Factors {
                quality: Some(0.99),
                latency_ms: Some(500.0),
                ..Default::default()
            },
            Factors {
                quality: Some(0.3),
                latency_ms: Some(50.0),
                ..Default::default()
            },
        ];
        let s = select(&c, &cands).unwrap();
        assert_eq!((s.index, s.dropped), (1, 1));
        assert!(s.reason.contains("dropped=1"), "{}", s.reason);

        // TestMultiFactor_DefaultCheapestWhenAllSLOExcluded
        let mut c = Config::default();
        c.slo.max_latency_ms = Some(1.0);
        let cands = [
            Factors {
                cost: Some(5.0),
                latency_ms: Some(500.0),
                ..Default::default()
            },
            Factors {
                cost: Some(0.5),
                latency_ms: Some(500.0),
                ..Default::default()
            },
        ];
        let s = select(&c, &cands).unwrap();
        assert_eq!(s.index, 1);
        assert!(s.reason.contains("no-candidate policy"), "{}", s.reason);
        c.on_no_candidates = OnNoCandidates::First;
        assert_eq!(select(&c, &cands).unwrap().index, 0);

        // TestMultiFactor_FailWhenAllSLOExcluded
        c.on_no_candidates = OnNoCandidates::Fail;
        let e = select(&c, &cands).unwrap_err();
        assert_eq!((e.cause, e.excluded), ("slo", 2));
    }

    #[test]
    fn upstream_quality_floor() {
        // TestMultiFactor_CostFirstHonorsQualityFloor (weighted form): the
        // cheapest candidate under the floor is not chosen.
        let mut c = cfg(w(0.0, 0.0, 1.0, 0.0));
        c.quality_min = Some(0.8);
        let cands = [
            Factors {
                quality: Some(0.5),
                cost: Some(0.1),
                ..Default::default()
            },
            Factors {
                quality: Some(0.9),
                cost: Some(3.0),
                ..Default::default()
            },
            Factors {
                quality: None,
                cost: Some(0.01),
                ..Default::default()
            },
        ];
        assert_eq!(select(&c, &cands).unwrap().index, 1);
        c.quality_min = Some(0.95);
        c.on_no_candidates = OnNoCandidates::Fail;
        assert_eq!(select(&c, &cands).unwrap_err().cause, "quality_floor");
        // A ceiling removes one, the floor the others: both are named.
        c.quality_min = Some(0.8);
        c.slo.max_cost = Some(1.0);
        let e = select(&c, &cands).unwrap_err();
        assert_eq!((e.cause, e.excluded), ("slo_and_quality_floor", 3));
        c.on_no_candidates = OnNoCandidates::Cheapest;
        let s = select(&c, &cands).unwrap();
        assert!(
            s.reason
                .contains("all_candidates_excluded_by_slo_and_quality_floor:cheapest"),
            "{}",
            s.reason
        );
    }

    #[test]
    fn a_known_free_cost_scores_best() {
        // Free vs unknown price, equal load: free wins on cost (1.0), where
        // min-max scaling over one known cost would give it 0.5.
        let c = cfg(w(0.0, 0.0, 0.5, 0.5));
        let free = Factors {
            cost: Some(0.0),
            ..Default::default()
        };
        let unknown = Factors::default();
        let s = select(&c, &[unknown, free]).unwrap();
        assert_eq!(s.index, 1);
        assert!(s.scores[1] > s.scores[0], "{:?}", s.scores);
        // Priced candidates keep upstream's scaling: equal prices score 0.5.
        let priced = Factors {
            cost: Some(2.0),
            ..Default::default()
        };
        let s = select(&cfg(w(0.0, 0.0, 1.0, 0.0)), &[priced, priced]).unwrap();
        assert_eq!(s.scores, vec![Some(0.5), Some(0.5)]);
    }

    #[test]
    fn upstream_weights_normalized() {
        // TestMultiFactor_WeightsNormalized
        let n = w(4.0, 2.0, 2.0, 2.0).normalized();
        assert!((n.quality + n.latency + n.cost + n.load - 1.0).abs() < 1e-9);
        assert!((n.quality - 0.4).abs() < 1e-9);
        // TestMultiFactor_AllZeroWeightsResetToEqual
        assert_eq!(w(0.0, 0.0, 0.0, 0.0).normalized(), Weights::default());
        // TestMultiFactor_NegativeWeightClamped
        assert_eq!(w(-1.0, 1.0, 1.0, 1.0).normalized().quality, 0.0);
    }

    #[test]
    fn upstream_single_candidate_and_min_equals_max() {
        // TestMultiFactor_SingleCandidateReturnedDirectly
        let s = select(&Config::default(), &[Factors::default()]).unwrap();
        assert_eq!((s.index, s.confidence), (0, 1.0));
        // TestMultiFactor_NormalizeMinEqualsMax
        assert_eq!(normalize_direct(5.0, 5.0, 5.0), 0.5);
        assert_eq!(normalize_inverted(5.0, 5.0, 5.0), 0.5);
    }

    #[test]
    fn absent_factors_do_not_count() {
        // Only one candidate has a quality: quality still ranks it (normalized
        // over those that have one), the others score on load alone.
        let c = cfg(w(0.5, 0.0, 0.0, 0.5));
        let cands = [
            Factors {
                load: 3.0,
                ..Default::default()
            },
            Factors {
                quality: Some(0.9),
                load: 3.0,
                ..Default::default()
            },
        ];
        let s = select(&c, &cands).unwrap();
        assert_eq!(s.scores, vec![Some(0.5), Some(0.5)]);
        // Equal scores keep the first (upstream's strict greater-than).
        assert_eq!(s.index, 0);
    }
}
