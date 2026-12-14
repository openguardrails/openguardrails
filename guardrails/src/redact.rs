//! Redaction: span findings → replacement text, with the modes `runtime`,
//! `logs_only`, `runtime_reversible` and `runtime_restore`, and [`restore`]
//! to put the original values back.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::content::Segment;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RedactionStrategy {
    /// `[EMAIL]`
    #[default]
    Replace,
    /// `[EMAIL:****************]`
    Mask,
    /// `[EMAIL:8c7dd922ad47494f]`
    Hash,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RedactionMode {
    /// Rewrite live content (and therefore logs) with the strategy.
    #[default]
    Runtime,
    /// Leave live content raw; logs get reversible placeholders.
    LogsOnly,
    /// Live content and logs get reversible placeholders (`[EMAIL-1]`); who
    /// may read the logs can reveal the values.
    #[serde(alias = "runtime+reversible_logs", alias = "runtime_reversible_logs")]
    RuntimeReversible,
    /// Reversible placeholders that the caller puts back in what comes after
    /// (a model's answer to a redacted request): see [`restore`].
    RuntimeRestore,
}

impl RedactionMode {
    /// Whether live content is rewritten.
    pub fn runtime(self) -> bool {
        self != Self::LogsOnly
    }
}

/// A span to redact inside one content segment (byte offsets).
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub segment: usize,
    pub start: usize,
    pub end: usize,
    pub entity_type: String,
    pub strategy: RedactionStrategy,
    pub mode: RedactionMode,
    /// Text to put in place of the value instead of a placeholder: a
    /// stand-in the user chose (a fake phone number for theirs). Restored
    /// like a placeholder.
    pub substitute: Option<String>,
}

/// What redaction did to one phase.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RedactionReport {
    /// Whether live content changed (runtime / runtime_reversible).
    pub runtime_changed: bool,
    /// Reversible placeholder → original value (for reveal in logs).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mapping: BTreeMap<String, String>,
    /// Raw value → placeholder pairs the logging plugin must apply to stored
    /// content (logs_only findings, whose live content stayed raw).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log_replacements: Vec<(String, String)>,
    /// Text → original value the caller should put back with [`restore`]
    /// (`runtime_restore` findings): a placeholder without its brackets
    /// (`EMAIL-1`), or a substitute as it was sent (a fake phone number).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub restore: BTreeMap<String, String>,
}

/// Numbers reversible placeholders per entity type, reusing the same
/// placeholder for repeated values.
#[derive(Default)]
pub struct Placeholders {
    counters: HashMap<String, usize>,
    by_value: HashMap<(String, String), String>,
}

impl Placeholders {
    fn get(&mut self, entity: &str, raw: &str) -> String {
        let key = (entity.to_string(), raw.to_string());
        if let Some(p) = self.by_value.get(&key) {
            return p.clone();
        }
        let n = self.counters.entry(entity.to_string()).or_insert(0);
        *n += 1;
        let p = format!("{entity}-{n}");
        self.by_value.insert(key, p.clone());
        p
    }
}

/// Replacement text for the non-reversible runtime mode.
pub fn replacement(entity: &str, raw: &str, strategy: RedactionStrategy) -> String {
    match strategy {
        RedactionStrategy::Replace => format!("[{entity}]"),
        RedactionStrategy::Mask => format!("[{entity}:{}]", "*".repeat(raw.chars().count())),
        RedactionStrategy::Hash => {
            let digest = Sha256::digest(raw.as_bytes());
            format!("[{entity}:{}]", &hex::encode(digest)[..16])
        }
    }
}

/// Resolve overlapping findings into a non-overlapping set (earliest start
/// wins; on ties the longer span wins).
pub fn resolve_overlaps(mut findings: Vec<Finding>) -> Vec<Finding> {
    findings.sort_by(|a, b| {
        (a.segment, a.start, std::cmp::Reverse(a.end)).cmp(&(
            b.segment,
            b.start,
            std::cmp::Reverse(b.end),
        ))
    });
    let mut out: Vec<Finding> = Vec::with_capacity(findings.len());
    for f in findings {
        if f.start >= f.end {
            continue;
        }
        if let Some(last) = out.last()
            && last.segment == f.segment
            && f.start < last.end
        {
            continue;
        }
        out.push(f);
    }
    out
}

/// Apply findings to segments in place. Returns what changed.
pub fn apply(segments: &mut [Segment], findings: Vec<Finding>) -> RedactionReport {
    apply_with(segments, findings, &mut Placeholders::default())
}

/// Use one namespace across the tool results and input of a model request.
pub fn apply_with(
    segments: &mut [Segment],
    findings: Vec<Finding>,
    ph: &mut Placeholders,
) -> RedactionReport {
    let findings = resolve_overlaps(findings);
    let mut report = RedactionReport::default();
    // Compute replacements in forward order (stable placeholder numbering),
    // then splice each segment from the end.
    let mut per_segment: BTreeMap<usize, Vec<(usize, usize, String)>> = BTreeMap::new();
    for f in &findings {
        let Some(seg) = segments.get(f.segment) else {
            continue;
        };
        let Some(raw) = seg.text.get(f.start..f.end) else {
            continue;
        };
        match f.mode {
            RedactionMode::Runtime => {
                per_segment.entry(f.segment).or_default().push((
                    f.start,
                    f.end,
                    replacement(&f.entity_type, raw, f.strategy),
                ));
            }
            RedactionMode::RuntimeReversible | RedactionMode::RuntimeRestore
                if f.substitute.is_some() =>
            {
                let sub = f.substitute.clone().unwrap_or_default();
                report.mapping.insert(sub.clone(), raw.to_string());
                if f.mode == RedactionMode::RuntimeRestore {
                    report.restore.insert(sub.clone(), raw.to_string());
                }
                per_segment
                    .entry(f.segment)
                    .or_default()
                    .push((f.start, f.end, sub));
            }
            RedactionMode::RuntimeReversible | RedactionMode::RuntimeRestore => {
                let p = ph.get(&f.entity_type, raw);
                report.mapping.insert(p.clone(), raw.to_string());
                if f.mode == RedactionMode::RuntimeRestore {
                    report.restore.insert(p.clone(), raw.to_string());
                }
                per_segment
                    .entry(f.segment)
                    .or_default()
                    .push((f.start, f.end, format!("[{p}]")));
            }
            RedactionMode::LogsOnly => {
                let p = ph.get(&f.entity_type, raw);
                report.mapping.insert(p.clone(), raw.to_string());
                let pair = (raw.to_string(), format!("[{p}]"));
                if !report.log_replacements.contains(&pair) {
                    report.log_replacements.push(pair);
                }
            }
        }
    }
    for (idx, mut edits) in per_segment {
        edits.sort_by_key(|e| std::cmp::Reverse(e.0));
        let seg = &mut segments[idx];
        for (s, e, rep) in edits {
            seg.text.replace_range(s..e, &rep);
        }
        seg.changed = true;
        report.runtime_changed = true;
    }
    report
}

/// Put the original values back: every `[PLACEHOLDER]` and every
/// substitute of `mapping` (as [`RedactionReport::restore`] gives it) found
/// in `text`. A substitute made of digits is also found written another way
/// (`555-010-4821`, `(555) 010 4821`, `5550104821`), and the original's
/// digits are put back in that layout. A pure function: the caller keeps the
/// mapping of a redacted request and applies it to the answer; the
/// guardrails hold no state.
pub fn restore(text: &str, mapping: &BTreeMap<String, String>) -> String {
    if mapping.is_empty() {
        return text.to_string();
    }
    // Longest first, so that a substitute inside another does not win.
    let mut literal: Vec<(&str, &str)> = mapping
        .iter()
        .filter(|(k, _)| !is_placeholder(k))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    literal.sort_by_key(|(k, _)| std::cmp::Reverse(k.len()));
    let numbers: Vec<(Vec<char>, &str)> = literal
        .iter()
        .filter_map(|(k, v)| number_digits(k).map(|d| (d, *v)))
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    'outer: while i < text.len() {
        let rest = &text[i..];
        if let Some(after) = rest.strip_prefix('[')
            && let Some(close) = after.find(']')
            && let Some(v) = mapping
                .get(&after[..close])
                .filter(|_| is_placeholder(&after[..close]))
        {
            out.push_str(v);
            i += close + 2;
            continue;
        }
        for (k, v) in &literal {
            if !k.is_empty() && rest.starts_with(k) && at_boundary(text, i, i + k.len()) {
                out.push_str(v);
                i += k.len();
                continue 'outer;
            }
        }
        if !number_starts(text, i) {
            for (digits, v) in &numbers {
                if let Some(end) = match_digits(text, i, digits) {
                    out.push_str(&reshape(&text[i..end], v));
                    i = end;
                    continue 'outer;
                }
            }
        }
        let c = rest.chars().next().unwrap_or(' ');
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// `EMAIL-1`, `US_SSN-12`: what [`apply`] numbers.
fn is_placeholder(k: &str) -> bool {
    k.rsplit_once('-').is_some_and(|(e, n)| {
        !e.is_empty()
            && e.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
    })
}

/// Characters a number may be written with between its digits.
pub(crate) fn number_separator(c: char) -> bool {
    matches!(c, ' ' | '-' | '.' | '(' | ')' | '/' | '+')
}

/// The digits of a value that is a number written with separators (at least
/// six digits), or `None`.
pub(crate) fn number_digits(v: &str) -> Option<Vec<char>> {
    let digits: Vec<char> = v.chars().filter(char::is_ascii_digit).collect();
    (digits.len() >= 6 && v.chars().all(|c| c.is_ascii_digit() || number_separator(c)))
        .then_some(digits)
}

/// Whether `i` is in the middle of a number (a digit right before it).
fn number_starts(text: &str, i: usize) -> bool {
    text[..i]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_digit())
}

/// Whether a match at `start..end` is a whole value: not glued to letters or
/// digits on either side when it starts or ends with one.
fn at_boundary(text: &str, start: usize, end: usize) -> bool {
    let word = |c: char| c.is_alphanumeric();
    let first = text[start..end].chars().next().is_some_and(word);
    let last = text[start..end].chars().next_back().is_some_and(word);
    !(first && text[..start].chars().next_back().is_some_and(word))
        && !(last && text[end..].chars().next().is_some_and(word))
}

/// Where `digits` match at `start`, separators allowed between them, as a
/// whole number (no digit right after). Returns the end.
pub(crate) fn match_digits(text: &str, start: usize, digits: &[char]) -> Option<usize> {
    let mut want = digits.iter().peekable();
    let mut end = start;
    let mut first = true;
    for (off, c) in text[start..].char_indices() {
        if want.peek().is_none() {
            break;
        }
        if c.is_ascii_digit() {
            if Some(&&c) != want.peek() {
                return None;
            }
            want.next();
            end = start + off + 1;
        } else if !first && number_separator(c) && c != '+' {
            continue;
        } else if first && (c == '+' || c == '(') {
            // A leading `+` or `(` stays outside the digits.
            continue;
        } else {
            return None;
        }
        first = false;
    }
    if want.peek().is_some()
        || text[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(end)
}

/// `value`'s digits in `layout`'s places, when they have as many; else
/// `value` as it is.
pub(crate) fn reshape(layout: &str, value: &str) -> String {
    let digits: Vec<char> = value.chars().filter(char::is_ascii_digit).collect();
    if digits.len() != layout.chars().filter(char::is_ascii_digit).count() {
        return value.to_string();
    }
    let mut d = digits.into_iter();
    layout
        .chars()
        .map(|c| {
            if c.is_ascii_digit() {
                d.next().unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_puts_values_back() {
        let mut segs = vec![seg("mail a@b.co and c@d.io")];
        let r = apply(
            &mut segs,
            vec![
                f(5, 11, "EMAIL", RedactionMode::RuntimeRestore),
                f(16, 22, "EMAIL", RedactionMode::RuntimeRestore),
            ],
        );
        assert_eq!(segs[0].text, "mail [EMAIL-1] and [EMAIL-2]");
        assert_eq!(r.restore.len(), 2);
        assert_eq!(
            restore(
                "I wrote to [EMAIL-2], not [EMAIL-1]; [x] and [EMAIL-9] stay",
                &r.restore
            ),
            "I wrote to c@d.io, not a@b.co; [x] and [EMAIL-9] stay"
        );
        assert_eq!(restore("[[EMAIL-1]]", &r.restore), "[a@b.co]");
        // Reversible logs alone ask for nothing to be put back.
        let mut segs = vec![seg("mail a@b.co")];
        let r = apply(
            &mut segs,
            vec![f(5, 11, "EMAIL", RedactionMode::RuntimeReversible)],
        );
        assert!(r.restore.is_empty() && !r.mapping.is_empty());
    }

    #[test]
    fn substitutes_go_in_and_come_back_in_any_layout() {
        let text = "call 415-555-2671 or mail ann@x.io";
        let mut segs = vec![seg(text)];
        let sub = |start, end, s: &str| Finding {
            substitute: Some(s.into()),
            ..f(start, end, "PHONE", RedactionMode::RuntimeRestore)
        };
        let r = apply(
            &mut segs,
            vec![sub(5, 17, "202-555-0143"), sub(26, 34, "alex@example.com")],
        );
        assert_eq!(segs[0].text, "call 202-555-0143 or mail alex@example.com");
        assert_eq!(
            restore(
                "Called (202) 555 0143 and 2025550143; wrote alex@example.com.",
                &r.restore
            ),
            "Called (415) 555 2671 and 4155552671; wrote ann@x.io."
        );
        // Not inside a longer number or word.
        assert_eq!(
            restore("12025550143 xalex@example.com", &r.restore),
            "12025550143 xalex@example.com"
        );
    }

    fn seg(t: &str) -> Segment {
        Segment::plain(t)
    }

    fn f(start: usize, end: usize, entity: &str, mode: RedactionMode) -> Finding {
        Finding {
            segment: 0,
            start,
            end,
            entity_type: entity.into(),
            strategy: RedactionStrategy::Replace,
            mode,
            substitute: None,
        }
    }

    #[test]
    fn strategies() {
        assert_eq!(
            replacement("EMAIL", "a@b.co", RedactionStrategy::Replace),
            "[EMAIL]"
        );
        assert_eq!(
            replacement("EMAIL", "a@b.co", RedactionStrategy::Mask),
            "[EMAIL:******]"
        );
        let h = replacement("EMAIL", "a@b.co", RedactionStrategy::Hash);
        assert_eq!(h.len(), "[EMAIL:]".len() + 16);
        assert_eq!(h, replacement("EMAIL", "a@b.co", RedactionStrategy::Hash));
    }

    #[test]
    fn runtime_and_reversible_and_logs_only() {
        let text = "mail a@b.co and c@d.io and a@b.co";
        let mut segs = vec![seg(text)];
        let r = apply(&mut segs, vec![f(5, 11, "EMAIL", RedactionMode::Runtime)]);
        assert!(r.runtime_changed);
        assert_eq!(segs[0].text, "mail [EMAIL] and c@d.io and a@b.co");

        let mut segs = vec![seg(text)];
        let r = apply(
            &mut segs,
            vec![
                f(5, 11, "EMAIL", RedactionMode::RuntimeReversible),
                f(16, 22, "EMAIL", RedactionMode::RuntimeReversible),
                f(27, 33, "EMAIL", RedactionMode::RuntimeReversible),
            ],
        );
        assert_eq!(segs[0].text, "mail [EMAIL-1] and [EMAIL-2] and [EMAIL-1]");
        assert_eq!(r.mapping["EMAIL-2"], "c@d.io");

        let mut segs = vec![seg(text)];
        let r = apply(&mut segs, vec![f(5, 11, "EMAIL", RedactionMode::LogsOnly)]);
        assert!(!r.runtime_changed);
        assert_eq!(segs[0].text, text);
        assert_eq!(
            r.log_replacements,
            vec![("a@b.co".to_string(), "[EMAIL-1]".to_string())]
        );
    }

    #[test]
    fn overlaps_resolved() {
        let out = resolve_overlaps(vec![
            f(0, 5, "A", RedactionMode::Runtime),
            f(0, 10, "B", RedactionMode::Runtime),
            f(8, 12, "C", RedactionMode::Runtime),
            f(12, 14, "D", RedactionMode::Runtime),
        ]);
        let names: Vec<_> = out.iter().map(|f| f.entity_type.as_str()).collect();
        assert_eq!(names, vec!["B", "D"]);
    }
}
