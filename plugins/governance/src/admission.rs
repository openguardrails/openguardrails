//! Ported from vLLM Semantic Router `pkg/extproc/context_window_admission.go` (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes: the gateway's character estimate (the proxy count's band) plus the requested output, over the route and its fallbacks, windows from the model catalog.
//!
//! Context-window admission (`client_config.context_admission`): after the
//! routing rules, model routers and session locks, a request is not sent to a
//! route whose context window cannot hold it. The count is the content fact
//! `input_tokens` (characters / 4) plus the output the request asks for
//! (`max_tokens` / `max_completion_tokens`); the window is the model catalog's
//! `max_input_tokens`. As upstream does for a count with a proxy tokenizer,
//! a band of `margin` (default 0.30) decides nothing. Only the input is an
//! estimate (the requested output is exact), so the band applies to the
//! input against the room the output leaves, `room = window − output`:
//!
//! - an input at or below `room × (1 − margin)` fits;
//! - an input at or above `room × (1 + margin)`, or an output that alone
//!   fills the window, exceeds, and the route is dropped;
//! - in between the backend decides.
//!
//! Without a requested output this is upstream's band around the window.
//!
//! A dropped primary route hands the request to the first fallback that is
//! not dropped; dropped fallbacks leave the chain. When every route is
//! dropped the request is refused with `400 context_length_exceeded`, naming
//! the widest window. A route whose window the catalog does not know fits.
//! Off by default; when off it costs one config read.

use serde_json::{Value, json};

/// Default band around a window for the gateway's estimate (upstream
/// `DefaultContextWindowProxyMargin`).
pub const DEFAULT_MARGIN: f64 = 0.30;
/// `log_metadata` key of the check.
pub const LOG_KEY: &str = "ogr_context_admission";

/// Upstream `contextWindowVerdict` (the verdicts a count can give).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Fits,
    InBand,
    Exceeds,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fits => "fits",
            Self::InBand => "in_band",
            Self::Exceeds => "exceeds",
        }
    }
}

/// Upstream `bandVerdict`: place `tokens` against `window` and the band of
/// `margin` around it.
pub fn band_verdict(window: u64, tokens: u64, margin: f64) -> Verdict {
    let (w, t) = (window as f64, tokens as f64);
    if t <= w * (1.0 - margin) {
        Verdict::Fits
    } else if t >= w * (1.0 + margin) {
        Verdict::Exceeds
    } else {
        Verdict::InBand
    }
}

/// Place an estimated `input` plus an exact `output` against `window`: the
/// band of `margin` applies to the input only, in the room the output leaves.
pub fn verdict(window: u64, input: u64, output: u64, margin: f64) -> Verdict {
    if output >= window {
        return Verdict::Exceeds;
    }
    band_verdict(window - output, input, margin)
}

/// `client_config.context_admission`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub margin: f64,
}

impl Settings {
    /// The settings when `context_admission.enabled`.
    pub fn of(cc: &Value) -> Option<Self> {
        let v = cc.get("context_admission")?;
        if v.get("enabled").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        Some(Self {
            margin: v
                .get("margin")
                .and_then(Value::as_f64)
                .unwrap_or(DEFAULT_MARGIN),
        })
    }

    /// Check `client_config.context_admission` on `PUT /api/config`.
    pub fn validate(v: &Value) -> Result<(), String> {
        if v.is_null() {
            return Ok(());
        }
        let o = v.as_object().ok_or("context_admission must be an object")?;
        for (k, x) in o {
            if x.is_null() {
                continue;
            }
            match k.as_str() {
                "enabled" if x.is_boolean() => {}
                "enabled" => return Err("context_admission.enabled must be a boolean".into()),
                "margin" if x.as_f64().is_some_and(|m| (0.0..=1.0).contains(&m)) => {}
                "margin" => return Err("context_admission.margin must be between 0 and 1".into()),
                other => return Err(format!("context_admission: unknown field {other:?}")),
            }
        }
        Ok(())
    }
}

/// One route's check.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub route: String,
    /// `None` when the catalog does not know the model's window.
    pub window: Option<u64>,
    pub verdict: Verdict,
}

/// What admission does to a route and its fallbacks.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Every route the catalog knows fits or is in band: nothing changes.
    Unchanged,
    /// Routes were dropped: the new primary and fallback chain.
    Rerouted {
        model: String,
        fallbacks: Vec<String>,
    },
    /// Every route exceeds its window: the widest one.
    Refused { window: u64 },
}

/// Judge the primary route and its fallbacks for a request of an estimated
/// `input` and an exact `output`.
pub fn admit(
    primary: &str,
    fallbacks: &[String],
    input: u64,
    output: u64,
    margin: f64,
    window_of: impl Fn(&str) -> Option<u64>,
) -> (Outcome, Vec<Checked>) {
    let mut checked = Vec::new();
    for route in std::iter::once(primary).chain(fallbacks.iter().map(String::as_str)) {
        if checked.iter().any(|c: &Checked| c.route == route) {
            continue;
        }
        let window = window_of(route).filter(|w| *w > 0);
        let verdict = window.map_or(Verdict::Fits, |w| verdict(w, input, output, margin));
        checked.push(Checked {
            route: route.to_string(),
            window,
            verdict,
        });
    }
    if checked.iter().all(|c| c.verdict != Verdict::Exceeds) {
        return (Outcome::Unchanged, checked);
    }
    let mut kept = checked
        .iter()
        .filter(|c| c.verdict != Verdict::Exceeds)
        .map(|c| c.route.clone());
    let Some(model) = kept.next() else {
        let window = checked.iter().filter_map(|c| c.window).max().unwrap_or(0);
        return (Outcome::Refused { window }, checked);
    };
    let fallbacks = kept.collect();
    (Outcome::Rerouted { model, fallbacks }, checked)
}

/// The output a request reserves: `max_completion_tokens` or `max_tokens`.
pub fn max_output(extra: &serde_json::Map<String, Value>) -> u64 {
    ["max_completion_tokens", "max_tokens", "max_output_tokens"]
        .iter()
        .find_map(|k| extra.get(*k).and_then(Value::as_u64))
        .unwrap_or(0)
}

/// The refusal (upstream `contextLengthFailure`, OpenAI's wording).
pub fn refusal_message(window: u64, tokens: u64, input: u64, output: u64) -> String {
    format!(
        "This model's maximum context length is {window} tokens. However, your request has an estimated {tokens} tokens ({input} in the messages, {output} for the completion). Please reduce the length of the messages or the completion."
    )
}

/// The log record of a check.
pub fn record(checked: &[Checked], input: u64, output: u64, margin: f64) -> Value {
    json!({
        "input_tokens": input,
        "max_output": output,
        "margin": margin,
        "routes": checked.iter().map(|c| json!({
            "route": c.route,
            "window": c.window,
            "verdict": c.verdict.as_str(),
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upstream `TestBandVerdicts` (`extproc/context_window_admission_test.go`
    /// at 42578dd5b), both count kinds: the exact margin 0.03 and the proxy
    /// margin 0.30 around a 1,000,000-token window.
    #[test]
    fn band_verdicts() {
        use Verdict::*;
        let exact = [
            (969_999, Fits),
            (970_000, Fits),
            (970_001, InBand),
            (1_000_000, InBand),
            (1_029_999, InBand),
            (1_030_000, Exceeds),
        ];
        for (tokens, want) in exact {
            assert_eq!(
                band_verdict(1_000_000, tokens, 0.03),
                want,
                "exact {tokens}"
            );
        }
        let proxy = [
            (699_999, Fits),
            (700_000, Fits),
            (700_001, InBand),
            (1_030_000, InBand),
            (1_299_999, InBand),
            (1_300_000, Exceeds),
        ];
        for (tokens, want) in proxy {
            assert_eq!(
                band_verdict(1_000_000, tokens, 0.30),
                want,
                "proxy {tokens}"
            );
        }
    }

    fn windows(route: &str) -> Option<u64> {
        match route {
            "a/small" => Some(8_000),
            "b/mid" => Some(32_000),
            "c/large" => Some(200_000),
            _ => None,
        }
    }

    /// Upstream `TestFallbackSkipsACandidateTheRoutersCountRulesOut` and
    /// `TestAPromptInTheBandOfTheWindowReachesTheBackend`, on routes.
    #[test]
    fn admission_table() {
        let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        struct Case {
            name: &'static str,
            primary: &'static str,
            fallbacks: Vec<String>,
            tokens: u64,
            want: Outcome,
        }
        let cases = [
            Case {
                name: "fits: unchanged",
                primary: "a/small",
                fallbacks: f(&["b/mid"]),
                tokens: 1_000,
                want: Outcome::Unchanged,
            },
            Case {
                name: "in band: the backend decides",
                primary: "a/small",
                fallbacks: vec![],
                tokens: 9_000,
                want: Outcome::Unchanged,
            },
            Case {
                name: "primary exceeds: the next route that fits takes it",
                primary: "a/small",
                fallbacks: f(&["b/mid", "c/large"]),
                tokens: 20_000,
                want: Outcome::Rerouted {
                    model: "b/mid".into(),
                    fallbacks: f(&["c/large"]),
                },
            },
            Case {
                name: "a fallback that exceeds leaves the chain",
                primary: "c/large",
                fallbacks: f(&["a/small", "b/mid"]),
                tokens: 20_000,
                want: Outcome::Rerouted {
                    model: "c/large".into(),
                    fallbacks: f(&["b/mid"]),
                },
            },
            Case {
                name: "unknown windows fit",
                primary: "a/small",
                fallbacks: f(&["x/unknown"]),
                tokens: 50_000,
                want: Outcome::Rerouted {
                    model: "x/unknown".into(),
                    fallbacks: vec![],
                },
            },
            Case {
                name: "nothing fits: refused with the widest window",
                primary: "a/small",
                fallbacks: f(&["b/mid", "c/large"]),
                tokens: 400_000,
                want: Outcome::Refused { window: 200_000 },
            },
        ];
        for c in cases {
            let (got, _) = admit(
                c.primary,
                &c.fallbacks,
                c.tokens,
                0,
                DEFAULT_MARGIN,
                windows,
            );
            assert_eq!(got, c.want, "{}", c.name);
        }
    }

    /// The requested output is exact: the band applies to the input estimate.
    #[test]
    fn output_is_not_banded() {
        use Verdict::*;
        // An output larger than the window exceeds whatever the input.
        assert_eq!(verdict(262_144, 5, 300_000, DEFAULT_MARGIN), Exceeds);
        assert_eq!(verdict(262_144, 0, 262_144, DEFAULT_MARGIN), Exceeds);
        // 300k on its own would sit in the band around 262,144.
        assert_eq!(band_verdict(262_144, 300_005, DEFAULT_MARGIN), InBand);
        // Room 1,000 after the output: the input's band is 700..1,300.
        assert_eq!(verdict(11_000, 700, 10_000, DEFAULT_MARGIN), Fits);
        assert_eq!(verdict(11_000, 701, 10_000, DEFAULT_MARGIN), InBand);
        assert_eq!(verdict(11_000, 1_299, 10_000, DEFAULT_MARGIN), InBand);
        assert_eq!(verdict(11_000, 1_300, 10_000, DEFAULT_MARGIN), Exceeds);
        // No output: upstream's band around the window.
        assert_eq!(verdict(1_000_000, 700_000, 0, DEFAULT_MARGIN), Fits);
        assert_eq!(verdict(1_000_000, 1_300_000, 0, DEFAULT_MARGIN), Exceeds);
        let routes = ["c/large".to_string()];
        let (got, _) = admit("a/small", &routes, 5, 30_000, DEFAULT_MARGIN, windows);
        assert_eq!(
            got,
            Outcome::Rerouted {
                model: "c/large".into(),
                fallbacks: vec![]
            },
            "a/small cannot hold 30k of output, even in the band"
        );
    }

    #[test]
    fn settings_and_output() {
        assert_eq!(Settings::of(&json!({})), None);
        assert_eq!(
            Settings::of(&json!({"context_admission": {"enabled": true}})),
            Some(Settings {
                margin: DEFAULT_MARGIN
            })
        );
        assert_eq!(
            Settings::of(&json!({"context_admission": {"enabled": true, "margin": 0.1}})),
            Some(Settings { margin: 0.1 })
        );
        assert!(Settings::validate(&json!({"enabled": true, "margin": 0.5})).is_ok());
        assert!(Settings::validate(&json!({"margin": 1.5})).is_err());
        assert!(Settings::validate(&json!({"window": 1})).is_err());
        let extra = json!({"max_tokens": 100}).as_object().unwrap().clone();
        assert_eq!(max_output(&extra), 100);
        let extra = json!({"max_completion_tokens": 7, "max_tokens": 100})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(max_output(&extra), 7);
        assert_eq!(max_output(&serde_json::Map::new()), 0);
        assert!(refusal_message(8000, 9000, 8000, 1000).contains("8000 tokens"));
    }
}
