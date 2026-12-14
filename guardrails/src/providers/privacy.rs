//! `privacy` provider: personal data found by code on the CPU, no model.
//!
//! Patterns find candidates; checksums and range checks keep the ones that
//! can be real (a payment card passes Luhn, an IBAN mod 97, a Chinese
//! resident ID its check digit). What patterns cannot see (names,
//! addresses) is left to the Ngila model's `pii` span question, which a
//! privacy-vault policy asks after this detector.

use std::sync::OnceLock;

use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::{ActionSettings, EvalInput, GuardrailProvider, MatchAction, parse};
use crate::decision::{Decision, DetectAction, Detection, ProviderError, Verdict};
use crate::redact::{Finding, RedactionMode};

/// Entity types, in the order they are tried (the first one to claim a
/// span keeps it).
pub const ENTITIES: &[&str] = &[
    "EMAIL",
    "CREDIT_CARD",
    "IBAN",
    "CN_RESIDENT_ID",
    "US_SSN",
    "PHONE",
    "IP_ADDRESS",
];

struct Pattern {
    entity: &'static str,
    re: Regex,
    valid: fn(&str) -> bool,
}

fn any(_: &str) -> bool {
    true
}

fn digits(s: &str) -> Vec<u32> {
    s.chars().filter_map(|c| c.to_digit(10)).collect()
}

fn luhn(s: &str) -> bool {
    let d = digits(s);
    if !(13..=19).contains(&d.len()) {
        return false;
    }
    let sum: u32 = d
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &x)| {
            if i % 2 == 1 {
                let y = x * 2;
                if y > 9 { y - 9 } else { y }
            } else {
                x
            }
        })
        .sum();
    sum.is_multiple_of(10) && d.iter().any(|&x| x != d[0])
}

fn iban(s: &str) -> bool {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !(15..=34).contains(&s.len()) {
        return false;
    }
    let (head, tail) = s.split_at(4);
    let mut rem: u64 = 0;
    for c in tail.chars().chain(head.chars()) {
        let v = match c {
            '0'..='9' => c as u64 - '0' as u64,
            'A'..='Z' => c as u64 - 'A' as u64 + 10,
            _ => return false,
        };
        rem = if v >= 10 {
            (rem * 100 + v) % 97
        } else {
            (rem * 10 + v) % 97
        };
    }
    rem == 1
}

fn cn_id(s: &str) -> bool {
    const W: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
    const C: [char; 11] = ['1', '0', 'X', '9', '8', '7', '6', '5', '4', '3', '2'];
    let chars: Vec<char> = s.chars().collect();
    if chars.len() != 18 {
        return false;
    }
    let mut sum = 0;
    for (i, w) in W.iter().enumerate() {
        let Some(d) = chars[i].to_digit(10) else {
            return false;
        };
        sum += d * w;
    }
    // Month and day in range.
    let month: u32 = s[10..12].parse().unwrap_or(0);
    let day: u32 = s[12..14].parse().unwrap_or(0);
    (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && C[(sum % 11) as usize] == chars[17].to_ascii_uppercase()
}

fn ssn(s: &str) -> bool {
    let d = digits(s);
    let area = d[0] * 100 + d[1] * 10 + d[2];
    let group = d[3] * 10 + d[4];
    let serial = d[5] * 1000 + d[6] * 100 + d[7] * 10 + d[8];
    area != 0 && area != 666 && area < 900 && group != 0 && serial != 0
}

fn phone(s: &str) -> bool {
    let n = digits(s).len();
    (7..=15).contains(&n)
}

fn ip(s: &str) -> bool {
    let parts: Vec<u32> = s.split('.').filter_map(|p| p.parse().ok()).collect();
    parts.len() == 4
        && parts.iter().all(|&p| p <= 255)
        && parts[0] != 0
        && parts[0] != 127
        && !(parts[0] == 255 && parts[1] == 255)
}

fn patterns() -> &'static [Pattern] {
    static P: OnceLock<Vec<Pattern>> = OnceLock::new();
    P.get_or_init(|| {
        let p = |entity, re: &str, valid| Pattern {
            entity,
            re: Regex::new(re).expect("privacy pattern compiles"),
            valid,
        };
        vec![
            p(
                "EMAIL",
                r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9](?:[a-z0-9\-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9\-]*[a-z0-9])?)*\.[a-z]{2,}\b",
                any,
            ),
            p("CREDIT_CARD", r"\b(?:\d[ \-]?){12,18}\d\b", luhn),
            p(
                "IBAN",
                r"\b[A-Z]{2}\d{2}(?: ?[A-Z0-9]{4}){2,7}(?: ?[A-Z0-9]{1,4})?\b",
                iban,
            ),
            p("CN_RESIDENT_ID", r"\b\d{17}[\dXx]\b", cn_id),
            p("US_SSN", r"\b\d{3}-\d{2}-\d{4}\b", ssn),
            // International (+…), North American with separators, Chinese mobile.
            p(
                "PHONE",
                r"(?:\+\d{1,3}[ \-.]?(?:\(\d{1,4}\)[ \-.]?)?\d{1,4}(?:[ \-.]?\d{2,4}){1,4}\b|\(\d{3}\)[ \-.]?\d{3}[ \-.]\d{4}\b|\b\d{3}[\-.]\d{3}[\-.]\d{4}\b|\b1[3-9]\d{9}\b)",
                phone,
            ),
            p(
                "IP_ADDRESS",
                r"\b(?:\d{1,3}\.){3}\d{1,3}\b",
                ip,
            ),
        ]
    })
}

/// One piece of personal data found in text.
#[derive(Debug, Clone, PartialEq)]
pub struct PrivacyMatch {
    pub entity: &'static str,
    pub start: usize,
    pub end: usize,
}

/// Scan `text` for the `entities` (all when empty).
pub fn scan(text: &str, entities: &[String]) -> Vec<PrivacyMatch> {
    let mut out: Vec<PrivacyMatch> = Vec::new();
    for p in patterns() {
        if !entities.is_empty() && !entities.iter().any(|e| e.eq_ignore_ascii_case(p.entity)) {
            continue;
        }
        // Cheap prefilters.
        match p.entity {
            "EMAIL" if !text.contains('@') => continue,
            "IP_ADDRESS" if !text.contains('.') => continue,
            _ => {}
        }
        for m in p.re.find_iter(text) {
            if !(p.valid)(m.as_str()) {
                continue;
            }
            if out.iter().any(|o| m.start() < o.end && o.start < m.end()) {
                continue;
            }
            out.push(PrivacyMatch {
                entity: p.entity,
                start: m.start(),
                end: m.end(),
            });
        }
    }
    out.sort_by_key(|m| m.start);
    out
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PrivacyConfig {
    /// Entity types to look for (default: all of [`ENTITIES`]).
    #[serde(default)]
    entities: Vec<String>,
    #[serde(flatten)]
    action: ActionSettings,
}

pub struct PrivacyProvider {
    entities: Vec<String>,
    settings: ActionSettings,
}

impl PrivacyProvider {
    pub fn from_config(cfg: &Map<String, Value>) -> Result<Self, String> {
        let c: PrivacyConfig = parse(cfg, "privacy")?;
        if let Some(unknown) = c
            .entities
            .iter()
            .find(|e| !ENTITIES.iter().any(|k| k.eq_ignore_ascii_case(e)))
        {
            return Err(format!(
                "privacy: unknown entity {unknown:?} ({})",
                ENTITIES.join(", ")
            ));
        }
        Ok(Self {
            entities: c.entities,
            settings: c.action,
        })
    }
}

#[async_trait]
impl GuardrailProvider for PrivacyProvider {
    fn provider_name(&self) -> &str {
        "privacy"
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
        let mut kinds: Vec<&'static str> = Vec::new();
        for &(seg, text) in &input.view.items {
            for m in scan(text, &self.entities) {
                if !kinds.contains(&m.entity) {
                    kinds.push(m.entity);
                }
                if self.settings.action == MatchAction::Redact {
                    v.findings.push(Finding {
                        segment: seg,
                        start: m.start,
                        end: m.end,
                        entity_type: m.entity.to_string(),
                        strategy: self.settings.redaction_strategy,
                        mode: self.settings.redaction_mode,
                        substitute: None,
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
                category: k.to_string(),
                description: None,
            });
        }
        v.decision = decision;
        if decision != Decision::Allow {
            v.reason = Some(format!("personal data detected: {}", kinds.join(", ")));
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<(&'static str, String)> {
        scan(text, &[])
            .into_iter()
            .map(|m| (m.entity, text[m.start..m.end].to_string()))
            .collect()
    }

    #[test]
    fn finds_and_validates() {
        assert_eq!(
            found("mail jane.doe+x@example.co.uk now"),
            vec![("EMAIL", "jane.doe+x@example.co.uk".into())]
        );
        assert_eq!(
            found("card 4111 1111 1111 1111."),
            vec![("CREDIT_CARD", "4111 1111 1111 1111".into())]
        );
        // Fails Luhn: an order number, not a card.
        assert!(found("order 4111 1111 1111 1112").is_empty());
        assert_eq!(
            found("IBAN GB82 WEST 1234 5698 7654 32 ok"),
            vec![("IBAN", "GB82 WEST 1234 5698 7654 32".into())]
        );
        assert!(found("GB00 WEST 1234 5698 7654 32").is_empty());
        assert_eq!(
            found("身份证 11010519491231002X"),
            vec![("CN_RESIDENT_ID", "11010519491231002X".into())]
        );
        assert!(found("11010519491231002Y").is_empty());
        assert_eq!(
            found("ssn 078-05-1120"),
            vec![("US_SSN", "078-05-1120".into())]
        );
        assert!(found("000-12-3456").is_empty());
        assert_eq!(
            found("call +1 415-555-0132"),
            vec![("PHONE", "+1 415-555-0132".into())]
        );
        assert_eq!(
            found("手机 13812345678"),
            vec![("PHONE", "13812345678".into())]
        );
        assert_eq!(
            found("(415) 555-0132"),
            vec![("PHONE", "(415) 555-0132".into())]
        );
        assert_eq!(
            found("from 203.0.113.9"),
            vec![("IP_ADDRESS", "203.0.113.9".into())]
        );
        assert!(found("listen on 127.0.0.1 and 0.0.0.0").is_empty());
        // Code-ish text stays alone.
        assert!(found("let x = 1234; version 2024.12.09 build 42").is_empty());
    }

    #[test]
    fn entity_filter() {
        let only = vec!["email".to_string()];
        let m = scan("a@b.io 078-05-1120", &only);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].entity, "EMAIL");
        assert!(
            PrivacyProvider::from_config(
                serde_json::json!({"entities": ["NAME"]})
                    .as_object()
                    .unwrap()
            )
            .is_err()
        );
    }
}
