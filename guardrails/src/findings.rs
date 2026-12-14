//! Findings: what the guardrails flagged, kept for a person to review.
//!
//! Every evaluation that ends in something other than `allow`, or in which
//! any detector detected something, becomes one [`NewFinding`]. It carries
//! the original text (before redaction), what the local detectors said, what
//! Ngila said, and the final decision, so a reviewer can tell whether each
//! of them was right. The engine hands findings to a [`FindingSink`] the host
//! installs ([`crate::GuardrailEngine::set_finding_sink`]); the crate itself
//! stores nothing.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Phase, Target};
use crate::content::Segment;
use crate::decision::{Decision, DetectAction, Detection};
use crate::engine::EvalOutcome;
use crate::providers::ToolCallRef;
use crate::redact::Finding as Located;

/// How much original text a finding keeps.
pub const CONTENT_CAP: usize = 16 * 1024;

/// Where an evaluation came from. Not part of the decision.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Origin {
    /// `gateway`, `claude-code`, `codex`, `sdk`, `edge`, …
    pub surface: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The gateway log entry of the request, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_id: Option<String>,
}

/// Who decided what a detection says: the user's own configuration (their
/// lists, patterns and rules) or what OpenGuardrails ships (the catalog,
/// the secrets and privacy detectors, the built-in policies).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    User,
    Builtin,
}

/// What handled a finding; a finding can list several.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum HandledBy {
    /// The user's hard or soft block list.
    UserBlock,
    /// One of the user's exceptions let it through.
    UserAllow,
    /// The user's ask list.
    UserAsk,
    /// Something OpenGuardrails ships (catalog, secrets, privacy, built-in policies).
    Builtin,
    /// Ngila gave an answer (judged, or unsure).
    Ngila,
}

impl HandledBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserBlock => "user_block",
            Self::UserAllow => "user_allow",
            Self::UserAsk => "user_ask",
            Self::Builtin => "builtin",
            Self::Ngila => "ngila",
        }
    }
}

/// One detection of a local detector, with who decided it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalDetection {
    pub action: DetectAction,
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub source: Source,
    /// The user's pattern that matched (`block:`, `allow:`, `ask:` categories).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handled_by: Option<HandledBy>,
}

/// Classify a local detection. `builtin_policy` is whether the policy it
/// came from is one OpenGuardrails ships.
pub fn classify(provider: &str, d: &Detection, builtin_policy: bool) -> LocalDetection {
    let user_list = [
        ("block:", HandledBy::UserBlock),
        ("allow:", HandledBy::UserAllow),
        ("ask:", HandledBy::UserAsk),
    ]
    .into_iter()
    .find_map(|(prefix, h)| d.category.strip_prefix(prefix).map(|p| (p.to_string(), h)));
    let (source, pattern, handled_by) = match user_list {
        Some((p, h)) => (Source::User, Some(p), Some(h)),
        None if d.category.starts_with("destructive:")
            || d.category.starts_with("capability:")
            || matches!(provider, "secrets" | "privacy")
            || builtin_policy =>
        {
            (Source::Builtin, None, Some(HandledBy::Builtin))
        }
        None => (Source::User, None, None),
    };
    LocalDetection {
        action: d.action,
        category: d.category.clone(),
        description: d.description.clone(),
        source,
        pattern,
        handled_by,
    }
}

/// What one local detector said.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalResult {
    pub policy: String,
    /// The built-in policy id, when the policy is one OpenGuardrails ships.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<String>,
    pub provider: String,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub detections: Vec<LocalDetection>,
}

/// How Ngila's answer came about.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NgilaStatus {
    /// Ngila answered.
    Judged,
    /// Ngila was not sure.
    Unsure,
    /// Ngila could not be reached or was too slow.
    Unavailable,
    /// Ngila is not set up (an ask is hard-blocked).
    NotConfigured,
}

/// What Ngila said: as a detector of its own, or judging what a local
/// detector flagged (`escalation`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NgilaResult {
    pub policy: String,
    pub status: NgilaStatus,
    pub escalation: bool,
    pub decision: Decision,
    /// What it named (`scope_creep`, `prompt_injection`, `EMAIL`…).
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A detected span of [`NewFinding::content`], in bytes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub label: String,
}

/// A tool call the finding is about.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub input: Value,
}

/// One finding, before it is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewFinding {
    #[serde(flatten)]
    pub origin: Origin,
    pub target: Target,
    pub phase: Phase,
    /// The policy apply point (`input`, `tool_call`, `mcp_tool_result`, …).
    pub point: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// The policies that said something.
    pub policies: Vec<String>,
    /// What handled it: the user's lists, OpenGuardrails' built-ins, Ngila.
    #[serde(default)]
    pub handled_by: Vec<HandledBy>,
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub local: Vec<LocalResult>,
    pub ngila: Vec<NgilaResult>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub human_reviews: std::collections::BTreeMap<String, String>,
    /// Permission decisions are identified at evaluation time, independently
    /// of subsequent policy renames, edits or deletions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub permission: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub routine: bool,
    /// The original text, before redaction (at most [`CONTENT_CAP`] bytes).
    pub content: String,
    /// Bytes of the full text left out before `content` starts.
    pub content_offset: usize,
    pub truncated: bool,
    pub spans: Vec<Span>,
}

/// Where findings go.
#[async_trait]
pub trait FindingSink: Send + Sync {
    fn include_routine_permissions(&self) -> bool {
        false
    }
    async fn record(&self, finding: NewFinding);
}

pub type SharedSink = Arc<dyn FindingSink>;

/// The policy apply point of a target and phase.
pub fn point(target: Target, phase: Phase) -> &'static str {
    match (target, phase) {
        (Target::Llm, Phase::Input) => "input",
        (Target::Llm, Phase::Output) => "output",
        (Target::AgentTool, Phase::Input) => "tool_call",
        (Target::AgentTool, Phase::Output) => "tool_result",
        (Target::Mcp, Phase::Input) => "mcp_tool_call",
        (Target::Mcp, Phase::Output) => "mcp_tool_result",
    }
}

fn is_ngila(provider: &str) -> bool {
    provider == crate::providers::system_one::PROVIDER_NAME
        || provider == crate::providers::system_one::LEGACY_NAME
}

/// Whether an outcome is worth a finding: not allowed, or something detected.
pub fn notable(outcome: &EvalOutcome) -> bool {
    outcome.decision != Decision::Allow
        || outcome.results.iter().any(|r| {
            r.decision != Decision::Allow
                || r.ask_resolution.is_some()
                || r.profiles
                    .iter()
                    .any(|p| p.decision != Decision::Allow || !p.detections.is_empty())
        })
}

fn permission_rule(rule: &crate::decision::RuleResult) -> bool {
    rule.profiles.iter().any(|p| p.provider == "agent-action")
}

/// A call can match both an action policy and an argument detector. Report
/// their verdicts separately while the engine enforces the strongest one.
pub(crate) fn records(
    origin: Origin,
    builtins: &[(String, String)],
    outcome: &EvalOutcome,
    segments: &[Segment],
    spans: &[Located],
    calls: &[ToolCallRef],
    include_routine: bool,
) -> Vec<NewFinding> {
    let mut rows = Vec::new();
    for permission in [false, true] {
        let mut part = EvalOutcome {
            target: outcome.target,
            phase: outcome.phase,
            ..Default::default()
        };
        for rule in outcome
            .results
            .iter()
            .filter(|r| permission_rule(r) == permission)
        {
            if rule.enforced && rule.decision > part.decision {
                part.decision = rule.decision;
                part.reason = rule.reason.clone();
            }
            part.results.push(rule.clone());
        }
        if part.results.is_empty() {
            continue;
        }
        if notable(&part) {
            rows.push(build(
                origin.clone(),
                builtins,
                &part,
                segments,
                spans,
                calls,
            ));
        } else if permission && include_routine {
            // No raw arguments or content for an unflagged allow.
            let mut row = build(origin.clone(), builtins, &part, &[], &[], &[]);
            row.routine = true;
            row.tool_name = calls.first().map(|c| c.name.clone());
            row.policies = part.results.into_iter().map(|r| r.rule_name).collect();
            rows.push(row);
        }
    }
    rows
}

/// Build the finding for an outcome. `segments` is the content as it was
/// before redaction and `spans` the redaction findings over it. `builtins`
/// maps the names of built-in policies to their ids.
pub fn build(
    origin: Origin,
    builtins: &[(String, String)],
    outcome: &EvalOutcome,
    segments: &[Segment],
    spans: &[Located],
    tool_calls: &[ToolCallRef],
) -> NewFinding {
    let mut local = Vec::new();
    let mut ngila = Vec::new();
    let mut policies: Vec<String> = Vec::new();
    for r in &outcome.results {
        let said = r.decision != Decision::Allow
            || r.ask_resolution.is_some()
            || r.profiles
                .iter()
                .any(|p| p.decision != Decision::Allow || !p.detections.is_empty());
        if !said {
            continue;
        }
        if !policies.contains(&r.rule_name) {
            policies.push(r.rule_name.clone());
        }
        let escalated = r.ask_resolution.is_some();
        let builtin = builtins
            .iter()
            .find(|(name, _)| *name == r.rule_name)
            .map(|(_, id)| id.clone());
        let mut ngila_seen = false;
        for p in &r.profiles {
            if is_ngila(&p.provider) {
                // With an escalation, the profile ran twice: as a detector
                // (escalation_only, saying nothing) and as the judge. The
                // judge is the last one.
                let is_judge = escalated
                    && r.profiles
                        .iter()
                        .rposition(|q| is_ngila(&q.provider))
                        .is_some_and(|i| std::ptr::eq(&r.profiles[i], p));
                if escalated && !is_judge {
                    continue;
                }
                if !escalated
                    && p.decision == Decision::Allow
                    && p.detections.is_empty()
                    && p.error.is_none()
                {
                    continue;
                }
                ngila_seen = true;
                let status = if is_judge {
                    match r.ask_resolution.as_deref() {
                        Some("ngila_unsure_allow" | "ngila_unsure_block") => NgilaStatus::Unsure,
                        Some("ngila_unavailable_allow" | "ngila_unavailable_block") => {
                            NgilaStatus::Unavailable
                        }
                        Some("ngila_not_configured") => NgilaStatus::NotConfigured,
                        _ => NgilaStatus::Judged,
                    }
                } else if let Some(e) = &p.error {
                    if e.starts_with("not set up") {
                        NgilaStatus::NotConfigured
                    } else {
                        NgilaStatus::Unavailable
                    }
                } else {
                    NgilaStatus::Judged
                };
                ngila.push(NgilaResult {
                    policy: r.rule_name.clone(),
                    status,
                    escalation: is_judge,
                    // Show the effective fallback when no review decision was available.
                    decision: if is_judge && status != NgilaStatus::Judged {
                        r.decision
                    } else {
                        p.decision
                    },
                    categories: p.detections.iter().map(|d| d.category.clone()).collect(),
                    reason: p.reason.clone(),
                    error: p.error.clone(),
                });
            } else if p.decision != Decision::Allow || !p.detections.is_empty() || p.error.is_some()
            {
                local.push(LocalResult {
                    policy: r.rule_name.clone(),
                    builtin: builtin.clone(),
                    provider: p.provider.clone(),
                    decision: p.decision,
                    reason: p.reason.clone(),
                    error: p.error.clone(),
                    detections: p
                        .detections
                        .iter()
                        .map(|d| classify(&p.provider, d, builtin.is_some()))
                        .collect(),
                });
            }
        }
        // Flagged, and nobody to judge it.
        if !ngila_seen && r.ask_resolution.as_deref() == Some("ngila_not_configured") {
            ngila.push(NgilaResult {
                policy: r.rule_name.clone(),
                status: NgilaStatus::NotConfigured,
                escalation: true,
                decision: r.decision,
                categories: vec![],
                reason: None,
                error: None,
            });
        }
    }

    let mut handled_by: Vec<HandledBy> = local
        .iter()
        .flat_map(|l| l.detections.iter().filter_map(|d| d.handled_by))
        // Ngila handled it only when it gave an answer to review.
        .chain(
            ngila
                .iter()
                .any(|n| matches!(n.status, NgilaStatus::Judged | NgilaStatus::Unsure))
                .then_some(HandledBy::Ngila),
        )
        .collect();
    handled_by.sort();
    handled_by.dedup();

    // The text, segment after segment. A value the user swapped for a
    // stand-in (their own SSN) is kept as the stand-in: a finding is read by
    // reviewers and can be sent in a report.
    let resolved = crate::redact::resolve_overlaps(spans.to_vec());
    let mut text = String::new();
    let mut all: Vec<Span> = Vec::new();
    for (i, s) in segments.iter().enumerate() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        let mut at = 0;
        for f in resolved.iter().filter(|f| f.segment == i) {
            let (Some(before), Some(raw)) = (s.text.get(at..f.start), s.text.get(f.start..f.end))
            else {
                continue;
            };
            text.push_str(before);
            let start = text.len();
            text.push_str(f.substitute.as_deref().unwrap_or(raw));
            all.push(Span {
                start,
                end: text.len(),
                label: f.entity_type.clone(),
            });
            at = f.end;
        }
        text.push_str(s.text.get(at..).unwrap_or_default());
    }
    let (content, offset, truncated) = window(&text, all.first().map(|s| s.start));
    let end = offset + content.len();
    let spans = all
        .into_iter()
        .filter(|s| s.start >= offset && s.end <= end)
        .map(|s| Span {
            start: s.start - offset,
            end: s.end - offset,
            label: s.label,
        })
        .collect();

    let tool_calls: Vec<ToolCall> = tool_calls
        .iter()
        .map(|c| ToolCall {
            name: c.name.clone(),
            input: cap_json(&c.input),
        })
        .collect();
    NewFinding {
        permission: outcome.results.iter().any(permission_rule),
        routine: false,
        origin,
        target: outcome.target,
        phase: outcome.phase,
        point: point(outcome.target, outcome.phase).into(),
        tool_name: tool_calls.first().map(|c| c.name.clone()),
        tool_calls,
        policies,
        handled_by,
        decision: outcome.decision,
        reason: outcome.reason.clone(),
        local,
        ngila,
        human_reviews: outcome
            .results
            .iter()
            .filter_map(|r| Some((r.rule_name.clone(), r.human_resolution.clone()?)))
            .collect(),
        content,
        content_offset: offset,
        truncated,
        spans,
    }
}

fn floor_char(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// At most [`CONTENT_CAP`] bytes of `text`: around the first span, or the
/// end of it (the latest turn) when nothing was located.
fn window(text: &str, first: Option<usize>) -> (String, usize, bool) {
    if text.len() <= CONTENT_CAP {
        return (text.to_string(), 0, false);
    }
    let start = match first {
        Some(at) => at
            .saturating_sub(CONTENT_CAP / 4)
            .min(text.len() - CONTENT_CAP),
        None => text.len() - CONTENT_CAP,
    };
    let start = floor_char(text, start);
    let end = floor_char(text, start + CONTENT_CAP);
    (text[start..end].to_string(), start, true)
}

fn cap_json(v: &Value) -> Value {
    let s = v.to_string();
    if s.len() <= CONTENT_CAP {
        v.clone()
    } else {
        Value::String(format!("{}…", &s[..floor_char(&s, CONTENT_CAP)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_keeps_the_span() {
        let text = format!("{}SECRET{}", "a".repeat(40_000), "b".repeat(40_000));
        let (c, off, t) = window(&text, Some(40_000));
        assert!(t);
        assert_eq!(c.len(), CONTENT_CAP);
        assert!(c.contains("SECRET"));
        assert_eq!(&text[off..off + c.len()], c);
        let (c, off, _) = window(&text, None);
        assert_eq!(off + c.len(), text.len());
        assert_eq!(window("short", None), ("short".into(), 0, false));
    }

    #[test]
    fn who_decided() {
        let d = |category: &str| Detection {
            action: DetectAction::Block,
            category: category.into(),
            description: None,
        };
        let c = classify("agent-action", &d("block:Bash(make deploy*)"), true);
        assert_eq!(
            (c.source, c.pattern.as_deref(), c.handled_by),
            (
                Source::User,
                Some("Bash(make deploy*)"),
                Some(HandledBy::UserBlock)
            )
        );
        assert_eq!(
            classify("agent-action", &d("allow:Read(**)"), false).handled_by,
            Some(HandledBy::UserAllow)
        );
        assert_eq!(
            classify("agent-action", &d("ask:mcp:*.send_*"), false).handled_by,
            Some(HandledBy::UserAsk)
        );
        assert_eq!(
            classify("agent-action", &d("destructive:db.drop"), false).source,
            Source::Builtin
        );
        assert_eq!(
            classify("secrets", &d("AWS_ACCESS_TOKEN"), false).source,
            Source::Builtin
        );
        assert_eq!(
            classify("regex", &d("ORDER_ID"), false).source,
            Source::User
        );
        assert_eq!(classify("regex", &d("EMAIL"), true).source, Source::Builtin);
    }

    #[test]
    fn points() {
        assert_eq!(point(Target::Mcp, Phase::Output), "mcp_tool_result");
        assert_eq!(point(Target::AgentTool, Phase::Input), "tool_call");
    }
}
