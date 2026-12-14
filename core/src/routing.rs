//! Health-aware routing hook.
//!
//! The engine asks an installed [`AdaptiveRouter`] three things per request:
//! to adjust the chain of `(provider, model)` targets ([`AdaptiveRouter::plan`]),
//! to order the keys of each target ([`AdaptiveRouter::order_keys`]), and to
//! record how each key attempt ended ([`AdaptiveRouter::report`]). With no
//! router installed, or one that is not [`AdaptiveRouter::active`], the engine
//! routes exactly as before (weighted keys, the request's own fallbacks).
//!
//! The policy itself lives in `transports/ogr-http/src/adaptive_routing`; this
//! module only holds the hook and the failure classes every policy needs.

use std::time::Duration;

use ogr_schemas::OgrError;

use crate::Context;
use crate::provider::{Key, ProviderRegistry};

/// How a failed attempt is classified (Bifrost `failure_class`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FailureClass {
    /// The provider rejected the credential (401, most 403s).
    Credential,
    /// The key's account is out of credit or quota.
    Quota,
    /// The key cannot reach this model.
    ModelAccess,
    /// The model was retired.
    ModelGone,
    /// The provider refuses the region.
    RegionBlocked,
    /// Rate limited (429, or a 5xx that reports a rate limit).
    RateLimit,
    /// Network errors and 5xx without a rate limit.
    Transient,
    Timeout,
    /// The request itself was at fault (invalid parameter, context too long).
    CallerFault,
    Cancelled,
    Unknown,
}

impl FailureClass {
    pub const ALL: [FailureClass; 11] = [
        Self::Credential,
        Self::Quota,
        Self::ModelAccess,
        Self::ModelGone,
        Self::RegionBlocked,
        Self::RateLimit,
        Self::Transient,
        Self::Timeout,
        Self::CallerFault,
        Self::Cancelled,
        Self::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Credential => "credential",
            Self::Quota => "quota",
            Self::ModelAccess => "model_access",
            Self::ModelGone => "model_gone",
            Self::RegionBlocked => "region_blocked",
            Self::RateLimit => "rate_limit",
            Self::Transient => "transient",
            Self::Timeout => "timeout",
            Self::CallerFault => "caller_fault",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }

    pub fn index(self) -> usize {
        self as usize
    }

    /// A refusal: the provider will answer the same way until something
    /// changes, so the key is held rather than measured.
    pub fn is_refusal(self) -> bool {
        matches!(
            self,
            Self::Credential
                | Self::Quota
                | Self::ModelAccess
                | Self::ModelGone
                | Self::RegionBlocked
                | Self::RateLimit
        )
    }

    /// Whether the failure counts against the key that served it.
    pub fn counts_against_key(self) -> bool {
        self.is_refusal() || matches!(self, Self::Transient | Self::Timeout)
    }
}

fn has_any(hay: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| hay.contains(n))
}

/// Classify a failed attempt (Bifrost "how failures are classified").
pub fn classify(e: &OgrError) -> FailureClass {
    let kind = e.error.kind.as_deref().unwrap_or("");
    if kind == "timeout" {
        return FailureClass::Timeout;
    }
    if kind == "network_error" {
        return FailureClass::Transient;
    }
    if e.is_ogr_error {
        // Raised by the gateway (validation, budgets, guardrails): no key would do better.
        return match e.status() {
            499 => FailureClass::Cancelled,
            _ => FailureClass::CallerFault,
        };
    }
    let text = format!(
        "{} {} {}",
        e.error.message.to_ascii_lowercase(),
        e.error.code.as_deref().unwrap_or("").to_ascii_lowercase(),
        kind.to_ascii_lowercase()
    );
    let rate_limit = has_any(
        &text,
        &[
            "rate limit",
            "rate_limit",
            "ratelimit",
            "too many requests",
            "throttl",
        ],
    );
    let quota = has_any(
        &text,
        &[
            "insufficient_quota",
            "quota exceeded",
            "exceeded your current quota",
            "credit balance",
            "billing",
            "payment required",
            "out of credit",
        ],
    );
    let gone = has_any(
        &text,
        &[
            "deprecated",
            "decommissioned",
            "retired",
            "no longer available",
            "end of life",
        ],
    );
    let model_access = has_any(
        &text,
        &[
            "model_not_found",
            "does not have access",
            "do not have access",
            "not have access to model",
            "deploymentnotfound",
            "deployment not found",
            "model not found",
            "does not exist",
        ],
    );
    let region = has_any(
        &text,
        &[
            "region",
            "country",
            "territory",
            "unsupported_country",
            "location is not supported",
        ],
    );
    match e.status() {
        401 => FailureClass::Credential,
        402 => FailureClass::Quota,
        403 if region => FailureClass::RegionBlocked,
        403 if model_access => FailureClass::ModelAccess,
        403 if quota => FailureClass::Quota,
        403 => FailureClass::Credential,
        404 | 410 if gone => FailureClass::ModelGone,
        410 => FailureClass::ModelGone,
        404 if model_access => FailureClass::ModelAccess,
        408 | 504 => FailureClass::Timeout,
        429 if quota => FailureClass::Quota,
        429 => FailureClass::RateLimit,
        499 => FailureClass::Cancelled,
        s if s >= 500 && rate_limit => FailureClass::RateLimit,
        s if s >= 500 => FailureClass::Transient,
        400 | 404 | 409 | 413 | 415 | 422 => FailureClass::CallerFault,
        _ => FailureClass::Unknown,
    }
}

/// The wait the provider asked for (`Retry-After`, `retry-after-ms`), which
/// the HTTP client records as `extra_fields.retry_after_ms`.
pub fn retry_after(e: &OgrError) -> Option<Duration> {
    e.extra_fields
        .as_ref()?
        .get("retry_after_ms")?
        .as_u64()
        .map(Duration::from_millis)
}

/// One `(provider, model)` target of a request's chain.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteTarget {
    pub provider: String,
    pub model: String,
    /// Added by the router (not one of the request's own targets).
    pub added: bool,
}

/// What the engine knows about a target's keys before the router orders them.
#[derive(Debug, Clone, Default)]
pub struct KeyPick<'a> {
    /// A routing rule or model router pinned the key for this route.
    pub rule_pinned: bool,
    /// The caller pinned the key (`x-ogr-api-key-id`).
    pub caller_pinned: bool,
    /// Session affinity prefers this key when it is usable.
    pub preferred: Option<&'a str>,
}

/// How one key attempt ended.
#[derive(Debug, Clone, Copy)]
pub enum Outcome<'a> {
    /// Served (for streams: the stream opened). `latency` is the attempt's own.
    Served {
        latency: Duration,
    },
    Failed(&'a OgrError),
}

/// A health-aware routing policy. Every method runs on the request path:
/// implementations must not block (no locks held across awaits, no I/O).
pub trait AdaptiveRouter: Send + Sync {
    /// Whether the policy acts at all. When false the engine routes as if no
    /// router were installed.
    fn active(&self) -> bool;

    /// Adjust the request's chain (primary first). `requested` is the model
    /// the request asked for (`provider/model` when it names a provider);
    /// `targets` arrive resolved but not yet filtered by the virtual key's
    /// allowed providers; the engine filters after this call.
    fn plan(
        &self,
        ctx: &mut Context,
        registry: &ProviderRegistry,
        requested: &str,
        targets: &mut Vec<RouteTarget>,
    );

    /// Whether a failed attempt should move on to the target's next key even
    /// though the error is not retryable (a refused key: another may serve).
    fn rotate_on(&self, err: &OgrError) -> bool {
        classify(err).is_refusal()
    }

    /// Order the usable keys of one target (best first). `keys` arrive
    /// filtered (enabled, serving the model, allowed, pinned).
    fn order_keys(
        &self,
        ctx: &mut Context,
        provider: &str,
        model: &str,
        keys: Vec<Key>,
        pick: KeyPick<'_>,
    ) -> Vec<Key>;

    /// Record how the `attempt`-th key attempt on a target ended.
    fn report(
        &self,
        ctx: &mut Context,
        provider: &str,
        model: &str,
        key: &Key,
        attempt: usize,
        outcome: Outcome<'_>,
    );

    /// The measured latency of a `(provider, model)` in milliseconds (the
    /// average of its keys' smoothed latency), for selectors that weigh it
    /// (a model router's `multi_factor`). Atomics only; `None` = unmeasured.
    fn model_latency_ms(&self, _provider: &str, _model: &str) -> Option<f64> {
        None
    }

    /// A served attempt without a stored key (a keyless provider, the
    /// caller's own credential): no key to keep health for, but its latency
    /// still measures the `(provider, model)` for [`Self::model_latency_ms`].
    fn observe_keyless(&self, _provider: &str, _model: &str, _latency: Duration) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(status: u16, msg: &str) -> OgrError {
        OgrError::upstream(status, msg, None)
    }

    #[test]
    fn classifies_provider_answers() {
        use FailureClass::*;
        let cases = [
            (up(401, "Incorrect API key provided"), Credential),
            (up(403, "Your key is suspended"), Credential),
            (
                up(403, "Country, region, or territory not supported"),
                RegionBlocked,
            ),
            (
                up(
                    429,
                    "You exceeded your current quota, please check your plan and billing",
                ),
                Quota,
            ),
            (up(402, "payment"), Quota),
            (up(429, "Rate limit reached for requests"), RateLimit),
            (up(503, "rate limit exceeded, slow down"), RateLimit),
            (up(529, "Overloaded"), Transient),
            (up(500, "boom"), Transient),
            (up(504, "gateway timeout"), Timeout),
            (
                up(
                    404,
                    "The model `gpt-9` does not exist or you do not have access to it.",
                ),
                ModelAccess,
            ),
            (up(404, "The model gpt-3 has been deprecated"), ModelGone),
            (up(410, "gone"), ModelGone),
            (up(400, "context length exceeded"), CallerFault),
            (up(418, "teapot"), Unknown),
            (OgrError::bad_request("bad"), CallerFault),
        ];
        for (e, want) in cases {
            assert_eq!(classify(&e), want, "{}: {}", e.status(), e.error.message);
        }
        let mut t = up(502, "x");
        t.error.kind = Some("timeout".into());
        assert_eq!(classify(&t), Timeout);
        t.error.kind = Some("network_error".into());
        assert_eq!(classify(&t), Transient);
        assert!(RateLimit.is_refusal() && RateLimit.counts_against_key());
        assert!(Timeout.counts_against_key() && !Timeout.is_refusal());
        assert!(!CallerFault.counts_against_key() && !Cancelled.counts_against_key());
        assert!(!Unknown.counts_against_key());
        for c in FailureClass::ALL {
            assert_eq!(FailureClass::parse(c.as_str()), Some(c));
            assert_eq!(FailureClass::ALL[c.index()], c);
        }
    }

    #[test]
    fn reads_retry_after() {
        let mut e = up(429, "slow");
        assert_eq!(retry_after(&e), None);
        e.extra_fields = Some(serde_json::json!({"retry_after_ms": 1500}));
        assert_eq!(retry_after(&e), Some(Duration::from_millis(1500)));
    }
}
