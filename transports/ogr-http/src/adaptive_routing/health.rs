//! Key ("route") and provider ("direction") health.
//!
//! The request path only touches atomics: it bumps a route's window counters
//! and reads the state and weight the last tick published. The tick
//! ([`Route::tick`], every [`super::TICK`]) folds the window into EWMAs, moves
//! the state machine and publishes the new state, score and weight.

use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

/// Error EWMA at which a healthy key turns degraded.
const DEGRADE_AT: f64 = 0.10;
/// Error EWMA under which a degraded key settles back to healthy.
const SETTLE_AT: f64 = 0.03;
/// Error EWMA at which a degraded key fails.
const FAIL_AT: f64 = 0.5;
/// A window with at least this many requests, almost all failing, fails a key at once.
const BURST_MIN: u64 = 3;
const BURST_RATE: f64 = 0.8;
/// How long a failed key that is not held stays out before it recovers.
pub const FAILED_COOLDOWN_MS: u64 = 30_000;
/// Share a recovering key starts at, and how much each clean window adds.
pub const RECOVERY_START: f64 = 0.1;
const RECOVERY_STEP: f64 = 0.2;
/// Weight floor (of 1000) for a usable key: every usable key keeps a share.
pub const MIN_WEIGHT: u32 = 20;
/// Weight of a key or provider not measured yet: a fair, full share.
pub const UNMEASURED_WEIGHT: u32 = 1000;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum State {
    Healthy = 0,
    Degraded = 1,
    Failed = 2,
    Recovering = 3,
    Unknown = 4,
}

impl State {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Healthy,
            1 => Self::Degraded,
            2 => Self::Failed,
            3 => Self::Recovering,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Recovering => "recovering",
            Self::Unknown => "unknown",
        }
    }

    /// How bad a state is, for "worst state" roll-ups.
    pub fn severity(self) -> u8 {
        match self {
            Self::Unknown | Self::Healthy => 0,
            Self::Recovering => 1,
            Self::Degraded => 2,
            Self::Failed => 3,
        }
    }

    pub fn worst(a: Self, b: Self) -> Self {
        if b.severity() > a.severity() { b } else { a }
    }
}

/// The parts of a score, each out of 100 (shown on the score chart).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Score {
    pub score: u8,
    pub error_penalty: u8,
    pub latency_penalty: u8,
    pub load_penalty: u8,
    pub recovery_boost: u8,
}

/// What the tick keeps between windows (only the tick locks it).
#[derive(Debug, Clone)]
pub struct Calc {
    pub state: State,
    pub err_ewma: f64,
    pub lat_ewma_ms: f64,
    /// Slow baseline of the key's own latency while healthy.
    pub lat_base_ms: f64,
    pub volume_ewma: f64,
    pub failed_at: u64,
    pub recovery_share: f64,
    pub score: Score,
    /// Worst state since the last history sample.
    pub minute_worst: State,
    /// Requests in the last window (for incident figures).
    pub window_ok: u64,
    pub window_err: u64,
}

impl Default for Calc {
    fn default() -> Self {
        Self {
            state: State::Healthy,
            err_ewma: 0.0,
            lat_ewma_ms: 0.0,
            lat_base_ms: 0.0,
            volume_ewma: 0.0,
            failed_at: 0,
            recovery_share: 1.0,
            score: Score {
                score: 100,
                ..Score::default()
            },
            minute_worst: State::Healthy,
            window_ok: 0,
            window_err: 0,
        }
    }
}

/// One key serving one model on one provider.
#[derive(Debug)]
pub struct Route {
    pub provider: String,
    pub key_id: String,
    pub model: String,
    ok: AtomicU64,
    err: AtomicU64,
    lat_us: AtomicU64,
    lat_n: AtomicU64,
    pub inflight: AtomicI64,
    pub last_used: AtomicU64,
    state: AtomicU8,
    weight: AtomicU32,
    /// The smoothed latency in microseconds as of the last tick (0 = none),
    /// published for request-path readers.
    lat_ewma_us: AtomicU64,
    calc: Mutex<Calc>,
}

/// What the tick needs to know about a route's peers and hold.
#[derive(Debug, Clone, Copy, Default)]
pub struct TickInput {
    pub now: u64,
    /// Held right now (a hold on the key or this model).
    pub held: bool,
    /// Median latency of the other keys for the model, if any were measured.
    pub peer_latency_ms: Option<f64>,
    /// Average in-flight requests of the keys for the model.
    pub peer_inflight: f64,
}

/// What a tick changed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TickOutput {
    pub before: State,
    pub after: State,
    pub ok: u64,
    pub err: u64,
}

impl Route {
    pub fn new(provider: &str, key_id: &str, model: &str) -> Self {
        Self {
            provider: provider.to_string(),
            key_id: key_id.to_string(),
            model: model.to_string(),
            ok: AtomicU64::new(0),
            err: AtomicU64::new(0),
            lat_us: AtomicU64::new(0),
            lat_n: AtomicU64::new(0),
            inflight: AtomicI64::new(0),
            last_used: AtomicU64::new(0),
            state: AtomicU8::new(State::Healthy as u8),
            weight: AtomicU32::new(UNMEASURED_WEIGHT),
            lat_ewma_us: AtomicU64::new(0),
            calc: Mutex::new(Calc::default()),
        }
    }

    pub fn state(&self) -> State {
        State::from_u8(self.state.load(Relaxed))
    }

    pub fn weight(&self) -> u32 {
        self.weight.load(Relaxed)
    }

    /// The smoothed latency in milliseconds as of the last tick, if measured.
    pub fn latency_ms(&self) -> Option<f64> {
        match self.lat_ewma_us.load(Relaxed) {
            0 => None,
            us => Some(us as f64 / 1000.0),
        }
    }

    pub fn calc(&self) -> Calc {
        self.calc.lock().unwrap().clone()
    }

    /// Request path: a served attempt.
    pub fn record_ok(&self, now: u64, latency_us: u64) {
        self.ok.fetch_add(1, Relaxed);
        self.lat_us.fetch_add(latency_us, Relaxed);
        self.lat_n.fetch_add(1, Relaxed);
        self.last_used.store(now, Relaxed);
    }

    /// Request path: an attempt that failed in a way that counts against the key.
    pub fn record_err(&self, now: u64) {
        self.err.fetch_add(1, Relaxed);
        self.last_used.store(now, Relaxed);
    }

    /// Request path: a key that was attempted (for "waiting for traffic").
    pub fn touch(&self, now: u64) {
        self.last_used.store(now, Relaxed);
    }

    /// Mark the key failed right away (a hold), without waiting for the tick.
    pub fn force_failed(&self, now: u64) {
        let mut c = self.calc.lock().unwrap();
        if c.state != State::Failed {
            c.state = State::Failed;
            c.failed_at = now;
        }
        c.minute_worst = State::worst(c.minute_worst, State::Failed);
        self.state.store(State::Failed as u8, Relaxed);
        self.weight.store(0, Relaxed);
    }

    /// A hold was released: the key earns its traffic back.
    pub fn start_recovery(&self) {
        let mut c = self.calc.lock().unwrap();
        c.state = State::Recovering;
        c.recovery_share = RECOVERY_START;
        c.err_ewma = 0.0;
        self.state.store(State::Recovering as u8, Relaxed);
        self.weight.store(
            ((c.score.score as f64) * 10.0 * RECOVERY_START) as u32,
            Relaxed,
        );
    }

    /// Fold the window into the state machine and publish state and weight.
    pub fn tick(&self, input: TickInput) -> TickOutput {
        let ok = self.ok.swap(0, Relaxed);
        let err = self.err.swap(0, Relaxed);
        let lat_us = self.lat_us.swap(0, Relaxed);
        let lat_n = self.lat_n.swap(0, Relaxed);
        let inflight = self.inflight.load(Relaxed).max(0) as f64;
        let mut c = self.calc.lock().unwrap();
        let before = c.state;
        step(&mut c, input, ok, err, lat_us, lat_n, inflight);
        self.state.store(c.state as u8, Relaxed);
        self.weight.store(weight_of(&c), Relaxed);
        self.lat_ewma_us
            .store((c.lat_ewma_ms.max(0.0) * 1000.0) as u64, Relaxed);
        TickOutput {
            before,
            after: c.state,
            ok,
            err,
        }
    }

    /// Clear the worst-state memory after a history sample.
    pub fn take_minute_worst(&self) -> (State, Score) {
        let mut c = self.calc.lock().unwrap();
        let w = State::worst(c.minute_worst, c.state);
        c.minute_worst = c.state;
        (w, c.score)
    }
}

/// The state machine and score for one window (pure, for tests).
pub fn step(
    c: &mut Calc,
    input: TickInput,
    ok: u64,
    err: u64,
    lat_us: u64,
    lat_n: u64,
    inflight: f64,
) {
    let n = ok + err;
    c.window_ok = ok;
    c.window_err = err;
    c.volume_ewma = 0.7 * c.volume_ewma + 0.3 * n as f64;
    let rate = if n > 0 { err as f64 / n as f64 } else { 0.0 };
    if n > 0 {
        // Small windows move the average less.
        let alpha = (n as f64 / (n as f64 + 4.0)).min(0.6);
        c.err_ewma = (1.0 - alpha) * c.err_ewma + alpha * rate;
    }
    if lat_n > 0 {
        let lat = lat_us as f64 / lat_n as f64 / 1000.0;
        c.lat_ewma_ms = if c.lat_ewma_ms == 0.0 {
            lat
        } else {
            0.7 * c.lat_ewma_ms + 0.3 * lat
        };
        if c.state == State::Healthy || c.lat_base_ms == 0.0 {
            c.lat_base_ms = if c.lat_base_ms == 0.0 {
                lat
            } else {
                0.95 * c.lat_base_ms + 0.05 * lat
            };
        }
    }
    let slow = c.lat_ewma_ms > 0.0
        && ((c.lat_base_ms > 0.0 && c.lat_ewma_ms > 3.0 * c.lat_base_ms)
            || input
                .peer_latency_ms
                .is_some_and(|p| p > 0.0 && c.lat_ewma_ms > 2.5 * p));

    let now = input.now;
    let fail = |c: &mut Calc| {
        c.state = State::Failed;
        c.failed_at = now;
    };
    if input.held {
        if c.state != State::Failed {
            fail(c);
        }
    } else {
        match c.state {
            State::Healthy | State::Unknown => {
                if n >= BURST_MIN && rate >= BURST_RATE {
                    fail(c);
                } else if c.err_ewma >= DEGRADE_AT || slow {
                    c.state = State::Degraded;
                } else {
                    c.state = State::Healthy;
                }
            }
            State::Degraded => {
                if (c.err_ewma >= FAIL_AT && n > 0) || (n >= BURST_MIN && rate >= BURST_RATE) {
                    fail(c);
                } else if c.err_ewma < SETTLE_AT && !slow {
                    c.state = State::Healthy;
                }
            }
            State::Failed => {
                if now.saturating_sub(c.failed_at) >= FAILED_COOLDOWN_MS {
                    c.state = State::Recovering;
                    c.recovery_share = RECOVERY_START;
                    c.err_ewma = 0.0;
                }
            }
            State::Recovering => {
                if n > 0 && rate >= 0.5 {
                    fail(c);
                } else if n > 0 && err == 0 {
                    c.recovery_share =
                        (c.recovery_share + RECOVERY_STEP * (n as f64 / 2.0).min(1.0)).min(1.0);
                    if c.recovery_share >= 1.0 {
                        c.state = State::Healthy;
                        c.err_ewma = 0.0;
                    }
                }
            }
        }
    }
    if c.state != State::Recovering {
        c.recovery_share = 1.0;
    }
    c.minute_worst = State::worst(c.minute_worst, c.state);

    let error_penalty = (c.err_ewma * 200.0).clamp(0.0, 100.0);
    let reference = input
        .peer_latency_ms
        .filter(|p| *p > 0.0)
        .unwrap_or(c.lat_base_ms);
    let latency_penalty = if reference > 0.0 && c.lat_ewma_ms > 0.0 {
        ((c.lat_ewma_ms / reference - 1.0) * 50.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let load_penalty = ((inflight - input.peer_inflight).max(0.0) * 20.0).clamp(0.0, 100.0);
    let recovery_boost = if c.state == State::Recovering {
        c.recovery_share * 100.0
    } else {
        0.0
    };
    let mut score = (100.0 - 0.6 * error_penalty - 0.3 * latency_penalty - 0.1 * load_penalty)
        .clamp(0.0, 100.0);
    if c.state == State::Failed {
        score = 0.0;
    }
    c.score = Score {
        score: score.round() as u8,
        error_penalty: error_penalty.round() as u8,
        latency_penalty: latency_penalty.round() as u8,
        load_penalty: load_penalty.round() as u8,
        recovery_boost: recovery_boost.round() as u8,
    };
}

/// Selection weight (of 1000) for a state and score.
pub fn weight_of(c: &Calc) -> u32 {
    let base = c.score.score as f64 * 10.0;
    let w = match c.state {
        State::Failed => return 0,
        State::Healthy | State::Unknown => base,
        State::Degraded => base * 0.5,
        State::Recovering => base * c.recovery_share,
    };
    (w as u32).max(MIN_WEIGHT)
}

/// A provider serving one model: state rolled up from its keys by the tick.
#[derive(Debug)]
pub struct Direction {
    state: AtomicU8,
    /// Average weight of its usable keys (of 1000).
    weight: AtomicU32,
    /// Requests moved off it or served by a fallback routing added (this window).
    pub saved: AtomicU64,
    /// Requests that named it and were kept on it while it failed.
    pub kept: AtomicU64,
    pub minute_worst: AtomicU8,
}

impl Default for Direction {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(State::Healthy as u8),
            weight: AtomicU32::new(UNMEASURED_WEIGHT),
            saved: AtomicU64::new(0),
            kept: AtomicU64::new(0),
            minute_worst: AtomicU8::new(State::Healthy as u8),
        }
    }
}

impl Direction {
    pub fn state(&self) -> State {
        State::from_u8(self.state.load(Relaxed))
    }

    pub fn weight(&self) -> u32 {
        self.weight.load(Relaxed)
    }

    pub fn publish(&self, state: State, weight: u32) {
        self.state.store(state as u8, Relaxed);
        self.weight.store(weight, Relaxed);
        let w = State::worst(State::from_u8(self.minute_worst.load(Relaxed)), state);
        self.minute_worst.store(w as u8, Relaxed);
    }

    pub fn take_minute_worst(&self) -> State {
        let cur = self.state();
        let w = State::from_u8(self.minute_worst.swap(cur as u8, Relaxed));
        State::worst(w, cur)
    }
}

/// Roll a provider's state up from the states of the keys that can serve the
/// model (`None` = never sent a request). Every key failed → failed; some
/// failed or degraded → degraded. A key never tried keeps it out of failed.
pub fn roll_up(keys: &[Option<State>]) -> State {
    if keys.is_empty() {
        return State::Healthy;
    }
    let failed = keys.iter().filter(|s| **s == Some(State::Failed)).count();
    if failed == keys.len() {
        return State::Failed;
    }
    let shaky = keys
        .iter()
        .any(|s| matches!(s, Some(State::Failed | State::Degraded)));
    if shaky {
        State::Degraded
    } else {
        State::Healthy
    }
}
