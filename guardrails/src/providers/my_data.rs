//! `my-data` provider: the user's own personal data, swapped for stand-ins.
//!
//! The user lists their values (their phone number, their SSN, any string
//! they choose) and a stand-in for each. Wherever a value appears in what
//! goes to the model, the stand-in goes instead; the policy's `restore`
//! puts the real value back in the answer. Everything happens where
//! OpenGuardrails runs: the real values never leave it.
//!
//! Numbers (phone, SSN, card, account) are found however they are written
//! (`415-555-2671`, `(415) 555 2671`, `4155552671`), and the stand-in takes
//! the layout of what it replaces. Other values are found whole, ignoring
//! case.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{ActionSettings, EvalInput, GuardrailProvider, MatchAction, parse};
use crate::decision::{Decision, DetectAction, Detection, ProviderError, Verdict};
use crate::redact::{Finding, RedactionMode, match_digits, number_digits, reshape};

/// A kind of personal data the user can list.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct Kind {
    pub id: &'static str,
    /// What a detection is called.
    pub entity: &'static str,
    /// The stand-in used when the user gives none (`None`: they must).
    pub default_fake: Option<&'static str>,
    /// Found however it is written, digit by digit.
    pub number: bool,
}

/// The kinds, in the order they are offered.
pub const KINDS: &[Kind] = &[
    Kind {
        id: "name",
        entity: "NAME",
        default_fake: Some("Alex Morgan"),
        number: false,
    },
    Kind {
        id: "email",
        entity: "EMAIL",
        default_fake: Some("alex.morgan@example.com"),
        number: false,
    },
    Kind {
        id: "phone",
        entity: "PHONE",
        default_fake: Some("202-555-0143"),
        number: true,
    },
    Kind {
        id: "address",
        entity: "ADDRESS",
        default_fake: Some("100 Example Ave, Springfield, IL 62701"),
        number: false,
    },
    // Retired: issued once, never valid again.
    Kind {
        id: "ssn",
        entity: "US_SSN",
        default_fake: Some("078-05-1120"),
        number: true,
    },
    Kind {
        id: "date_of_birth",
        entity: "DATE_OF_BIRTH",
        default_fake: Some("1990-01-01"),
        number: false,
    },
    // A test card number no bank issues.
    Kind {
        id: "credit_card",
        entity: "CREDIT_CARD",
        default_fake: Some("4111 1111 1111 1111"),
        number: true,
    },
    Kind {
        id: "bank_account",
        entity: "BANK_ACCOUNT",
        default_fake: Some("000123456789"),
        number: true,
    },
    Kind {
        id: "passport",
        entity: "PASSPORT",
        default_fake: Some("P12345678"),
        number: false,
    },
    Kind {
        id: "custom",
        entity: "CUSTOM",
        default_fake: None,
        number: false,
    },
];

pub fn kind(id: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.id == id)
}

/// One of the user's values and its stand-in.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub kind: String,
    pub value: String,
    /// The stand-in; empty: the kind's default.
    #[serde(default)]
    pub fake: String,
    /// What the user calls it ("work phone").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

#[derive(Debug, Deserialize)]
struct MyDataConfig {
    #[serde(default)]
    entries: Vec<Entry>,
    #[serde(flatten)]
    action: ActionSettings,
}

#[derive(Debug, Clone)]
struct Resolved {
    kind: &'static Kind,
    value: String,
    /// The value's digits, for a number: as written, and (a phone number
    /// given with its country code) without it. Longest first.
    digits: Option<Vec<Vec<char>>>,
    fake: String,
}

pub struct MyDataProvider {
    entries: Vec<Resolved>,
    settings: ActionSettings,
}

/// A stand-in no other entry has: the `n`-th variation of `fake`.
fn vary(fake: &str, n: usize, number: bool) -> String {
    if n == 0 {
        return fake.to_string();
    }
    if number {
        // Change the last digits.
        let mut chars: Vec<char> = fake.chars().collect();
        let mut carry = n;
        for c in chars.iter_mut().rev() {
            if carry == 0 {
                break;
            }
            if let Some(d) = c.to_digit(10) {
                let v = d as usize + carry;
                *c = char::from_digit((v % 10) as u32, 10).unwrap_or(*c);
                carry = v / 10;
            }
        }
        return chars.into_iter().collect();
    }
    match fake.split_once('@') {
        Some((user, domain)) => format!("{user}{}@{domain}", n + 1),
        None => format!("{fake} {}", n + 1),
    }
}

impl MyDataProvider {
    pub fn from_config(cfg: &Map<String, Value>) -> Result<Self, String> {
        let c: MyDataConfig = parse(cfg, "my_data")?;
        let mut entries: Vec<Resolved> = Vec::new();
        for e in &c.entries {
            let kind = kind(&e.kind).ok_or_else(|| {
                format!(
                    "my_data: unknown kind {:?} ({})",
                    e.kind,
                    KINDS.iter().map(|k| k.id).collect::<Vec<_>>().join(", ")
                )
            })?;
            let value = e.value.trim().to_string();
            if value.is_empty() {
                continue;
            }
            let fake = match (e.fake.trim(), kind.default_fake) {
                ("", Some(d)) => d.to_string(),
                ("", None) => return Err(format!("my_data: give a stand-in for {value:?}")),
                (f, _) => f.to_string(),
            };
            if fake.eq_ignore_ascii_case(&value) {
                return Err(format!(
                    "my_data: the stand-in for a {} is the value itself",
                    kind.id
                ));
            }
            let digits = if kind.number {
                number_digits(&value).map(|d| {
                    let mut all = vec![d.clone()];
                    if kind.id == "phone" && value.starts_with('+') {
                        // The country code is one to three digits; at least seven stay.
                        for cut in 1..=3 {
                            if d.len() >= cut + 7 {
                                all.push(d[cut..].to_vec());
                            }
                        }
                    }
                    all
                })
            } else {
                None
            };
            // Two values with the same stand-in could not be told apart on the way back.
            let mut n = 0;
            while entries
                .iter()
                .any(|r| r.fake.eq_ignore_ascii_case(&vary(&fake, n, kind.number)))
            {
                n += 1;
            }
            entries.push(Resolved {
                kind,
                value,
                digits,
                fake: vary(&fake, n, kind.number),
            });
        }
        // Longest first, so that a value inside another is not taken first.
        entries.sort_by_key(|r| std::cmp::Reverse(r.value.len()));
        Ok(Self {
            entries,
            settings: c.action,
        })
    }

    /// Where the values are in `text`: (start, end, entry).
    fn scan(&self, text: &str) -> Vec<(usize, usize, usize)> {
        let lower = text.to_lowercase();
        // Lowercasing can change lengths; only then fall back to exact case.
        let folded = lower.len() == text.len();
        let mut out: Vec<(usize, usize, usize)> = Vec::new();
        let free = |out: &Vec<(usize, usize, usize)>, s: usize, e: usize| {
            !out.iter().any(|(a, b, _)| s < *b && *a < e)
        };
        for (idx, r) in self.entries.iter().enumerate() {
            match &r.digits {
                Some(variants) => {
                    for (i, c) in text.char_indices() {
                        let starts = c.is_ascii_digit() || c == '+' || c == '(';
                        let glued = text[..i]
                            .chars()
                            .next_back()
                            .is_some_and(|p| p.is_ascii_digit());
                        if !starts || glued {
                            continue;
                        }
                        if let Some(end) = variants.iter().find_map(|d| match_digits(text, i, d))
                            && free(&out, i, end)
                        {
                            out.push((i, end, idx));
                        }
                    }
                }
                None => {
                    let (hay, needle) = if folded {
                        (lower.as_str(), r.value.to_lowercase())
                    } else {
                        (text, r.value.clone())
                    };
                    let mut from = 0;
                    while let Some(pos) = hay[from..].find(&needle) {
                        let (s, e) = (from + pos, from + pos + needle.len());
                        let word = |c: char| c.is_alphanumeric();
                        let edge_ok = !(needle.starts_with(word)
                            && text[..s].chars().next_back().is_some_and(word))
                            && !(needle.ends_with(word)
                                && text[e..].chars().next().is_some_and(word));
                        if edge_ok && free(&out, s, e) {
                            out.push((s, e, idx));
                        }
                        from = e.max(from + 1);
                    }
                }
            }
        }
        out.sort();
        out
    }
}

#[async_trait]
impl GuardrailProvider for MyDataProvider {
    fn provider_name(&self) -> &str {
        "my-data"
    }

    fn can_block(&self) -> bool {
        self.settings.action == MatchAction::Block
    }

    fn runtime_redacts(&self) -> bool {
        self.settings.action == MatchAction::Redact
            && self.settings.redaction_mode != RedactionMode::LogsOnly
    }

    async fn evaluate(&self, input: &EvalInput<'_>) -> Result<Verdict, ProviderError> {
        let mut v = Verdict::allow();
        if self.entries.is_empty() {
            return Ok(v);
        }
        let mut kinds: Vec<&'static str> = Vec::new();
        for &(seg, text) in &input.view.items {
            for (start, end, idx) in self.scan(text) {
                let r = &self.entries[idx];
                if !kinds.contains(&r.kind.entity) {
                    kinds.push(r.kind.entity);
                }
                if self.settings.action == MatchAction::Redact {
                    let substitute = if r.digits.is_some() {
                        reshape(&text[start..end], &r.fake)
                    } else {
                        r.fake.clone()
                    };
                    v.findings.push(Finding {
                        segment: seg,
                        start,
                        end,
                        entity_type: r.kind.entity.to_string(),
                        strategy: self.settings.redaction_strategy,
                        mode: self.settings.redaction_mode,
                        substitute: Some(substitute),
                    });
                }
            }
        }
        if kinds.is_empty() {
            return Ok(v);
        }
        let (action, decision) = match self.settings.action {
            MatchAction::DetectOnly => (DetectAction::Detect, Decision::Allow),
            MatchAction::Block => (
                DetectAction::Block,
                self.settings.block_as.decision(input.target),
            ),
            MatchAction::Redact if self.settings.redaction_mode == RedactionMode::LogsOnly => {
                (DetectAction::Redact, Decision::Allow)
            }
            MatchAction::Redact => (DetectAction::Redact, Decision::Redact),
        };
        for k in &kinds {
            v.detections.push(Detection {
                action,
                category: format!("my_data:{k}"),
                description: None,
            });
        }
        v.decision = decision;
        if decision != Decision::Allow {
            v.reason = Some(format!(
                "your personal data swapped for stand-ins: {}",
                kinds.join(", ")
            ));
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Phase, Target};
    use crate::content::TextView;
    use crate::redact::{RedactionStrategy, apply, restore};
    use serde_json::json;

    fn provider(entries: Value) -> MyDataProvider {
        let cfg =
            json!({"entries": entries, "action": "redact", "redaction_mode": "runtime_restore"});
        MyDataProvider::from_config(cfg.as_object().unwrap()).unwrap()
    }

    async fn swap(
        p: &MyDataProvider,
        text: &str,
    ) -> (String, std::collections::BTreeMap<String, String>) {
        let mut segs = vec![crate::content::Segment::plain(text)];
        let view = TextView {
            items: vec![(0, text)],
        };
        let input = EvalInput {
            target: Target::Llm,
            phase: Phase::Input,
            view,
            tool_calls: &[],
            cwd: None,
            escalation: false,
            escalation_reason: None,
            shared: None,
            answer: None,
        };
        let v = p.evaluate(&input).await.unwrap();
        let r = apply(&mut segs, v.findings);
        (segs.remove(0).text, r.restore)
    }

    #[tokio::test]
    async fn swaps_and_restores_the_users_values() {
        let p = provider(json!([
            {"kind": "phone", "value": "+1 (415) 555-2671"},
            {"kind": "ssn", "value": "123-45-6789"},
            {"kind": "email", "value": "Ann.Lee@Mail.com"},
            {"kind": "custom", "value": "Project Falcon", "fake": "Project Heron"},
        ]));
        let (sent, back) = swap(
            &p,
            "I'm ann.lee@mail.com, phone 415.555.2671, SSN 123456789. Project Falcon ships; xProject Falconx does not.",
        )
        .await;
        assert_eq!(
            sent,
            "I'm alex.morgan@example.com, phone 202.555.0143, SSN 078051120. Project Heron ships; xProject Falconx does not."
        );
        assert!(!sent.contains("2671") && !sent.contains("6789"));
        assert_eq!(
            restore(
                "Call 202-555-0143 about SSN 078-05-1120 for Project Heron, alex.morgan@example.com.",
                &back
            ),
            "Call 415-555-2671 about SSN 123-45-6789 for Project Falcon, ann.lee@mail.com."
        );
    }

    #[tokio::test]
    async fn two_values_of_a_kind_get_different_stand_ins() {
        let p = provider(json!([
            {"kind": "phone", "value": "415-555-2671"},
            {"kind": "phone", "value": "415-555-9999", "label": "work"},
        ]));
        let (sent, back) = swap(&p, "home 415-555-2671, work 415-555-9999").await;
        assert_eq!(sent, "home 202-555-0143, work 202-555-0144");
        assert_eq!(
            restore(&sent, &back),
            "home 415-555-2671, work 415-555-9999"
        );
        let _ = RedactionStrategy::Replace;
    }

    #[test]
    fn rejects_what_cannot_work() {
        let bad = |entries: Value| {
            MyDataProvider::from_config(json!({"entries": entries}).as_object().unwrap()).is_err()
        };
        assert!(bad(json!([{"kind": "custom", "value": "Falcon"}])));
        assert!(bad(json!([{"kind": "pet", "value": "Rex", "fake": "Max"}])));
        assert!(bad(json!([{"kind": "name", "value": "Alex Morgan"}])));
        assert!(!bad(json!([{"kind": "name", "value": ""}])));
    }
}
