//! `regex` provider (Bifrost Custom Regex): per-pattern detect_only / block /
//! redact, flags `i`/`m`/`s`, allowed values, built-in PII template.

use std::collections::HashSet;

use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{BlockAs, EvalInput, GuardrailProvider, MatchAction, parse};
use crate::decision::{Decision, DetectAction, Detection, ProviderError, Verdict};
use crate::redact::{Finding, RedactionMode, RedactionStrategy};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PatternConfig {
    pub pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<String>,
    #[serde(default)]
    pub action: MatchAction,
    #[serde(default)]
    pub redaction_strategy: RedactionStrategy,
    #[serde(default)]
    pub redaction_mode: RedactionMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_values: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RegexConfig {
    #[serde(default)]
    patterns: Vec<PatternConfig>,
    /// `"pii"` adds the built-in PII Detection template patterns.
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    block_as: BlockAs,
}

struct Pattern {
    re: Regex,
    description: String,
    entity_type: String,
    action: MatchAction,
    strategy: RedactionStrategy,
    mode: RedactionMode,
    allowed: HashSet<String>,
}

pub struct RegexProvider {
    patterns: Vec<Pattern>,
    block_as: BlockAs,
}

pub fn compile_pattern(pattern: &str, flags: Option<&str>) -> Result<Regex, String> {
    let mut b = RegexBuilder::new(pattern);
    for f in flags.unwrap_or("").chars() {
        match f {
            'i' => b.case_insensitive(true),
            'm' => b.multi_line(true),
            's' => b.dot_matches_new_line(true),
            other => return Err(format!("unsupported regex flag '{other}'")),
        };
    }
    b.size_limit(1 << 22)
        .build()
        .map_err(|e| format!("invalid pattern '{pattern}': {e}"))
}

impl RegexProvider {
    pub fn from_config(cfg: &Map<String, Value>) -> Result<Self, String> {
        let c: RegexConfig = parse(cfg, "regex")?;
        let mut list = c.patterns;
        if c.template.as_deref() == Some("pii") {
            list.extend(pii_template());
        }
        let mut patterns = Vec::with_capacity(list.len());
        for p in list {
            let re = compile_pattern(&p.pattern, p.flags.as_deref())?;
            let description = p.description.clone().unwrap_or_else(|| p.pattern.clone());
            let entity_type = p
                .entity_type
                .clone()
                .or_else(|| p.description.clone())
                .unwrap_or_else(|| "REGEX_MATCH".into());
            patterns.push(Pattern {
                re,
                description,
                entity_type,
                action: p.action,
                strategy: p.redaction_strategy,
                mode: p.redaction_mode,
                allowed: p
                    .allowed_values
                    .iter()
                    .map(|v| v.trim().to_lowercase())
                    .collect(),
            });
        }
        Ok(Self {
            patterns,
            block_as: c.block_as,
        })
    }
}

#[async_trait]
impl GuardrailProvider for RegexProvider {
    fn provider_name(&self) -> &str {
        "regex"
    }

    fn can_block(&self) -> bool {
        self.patterns.iter().any(|p| p.action == MatchAction::Block)
    }

    fn runtime_redacts(&self) -> bool {
        self.patterns
            .iter()
            .any(|p| p.action == MatchAction::Redact && p.mode != RedactionMode::LogsOnly)
    }

    async fn evaluate(&self, input: &EvalInput<'_>) -> Result<Verdict, ProviderError> {
        let mut v = Verdict::allow();
        for p in &self.patterns {
            let mut hit = false;
            for &(seg, text) in &input.view.items {
                for m in p.re.find_iter(text) {
                    if m.is_empty() || p.allowed.contains(&m.as_str().to_lowercase()) {
                        continue;
                    }
                    hit = true;
                    if p.action == MatchAction::Redact {
                        v.findings.push(Finding {
                            segment: seg,
                            start: m.start(),
                            end: m.end(),
                            entity_type: p.entity_type.clone(),
                            strategy: p.strategy,
                            mode: p.mode,
                            substitute: None,
                        });
                    }
                }
            }
            if !hit {
                continue;
            }
            let (action, decision) = match p.action {
                MatchAction::DetectOnly => (DetectAction::Detect, Decision::Allow),
                MatchAction::Block => (DetectAction::Block, self.block_as.decision(input.target)),
                MatchAction::Redact if p.mode == RedactionMode::LogsOnly => {
                    (DetectAction::Redact, Decision::Allow)
                }
                MatchAction::Redact => (DetectAction::Redact, Decision::Redact),
            };
            v.detections.push(Detection {
                action,
                category: p.entity_type.clone(),
                description: Some(p.description.clone()),
            });
            v.merge(Verdict::with(
                decision,
                format!("regex pattern matched: {}", p.description),
            ));
        }
        if v.decision == Decision::Allow {
            v.reason = None;
        }
        Ok(v)
    }
}

/// The built-in PII Detection template (same patterns as Bifrost's UI template).
pub fn pii_template() -> Vec<PatternConfig> {
    let p = |pattern: &str, description: &str, entity: &str, flags: Option<&str>| PatternConfig {
        pattern: pattern.into(),
        description: Some(description.into()),
        entity_type: Some(entity.into()),
        flags: flags.map(String::from),
        action: MatchAction::Redact,
        redaction_strategy: RedactionStrategy::Replace,
        redaction_mode: RedactionMode::Runtime,
        allowed_values: vec![],
    };
    vec![
        p(
            r"\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b",
            "Email address",
            "EMAIL",
            Some("i"),
        ),
        p(
            r"\b(?:\+?1[-.\s]?)?(?:\(?\d{3}\)?[-.\s]?)\d{3}[-.\s]?\d{4}\b",
            "US phone number",
            "PHONE_NUMBER",
            None,
        ),
        p(
            r"\b\d{3}-\d{2}-\d{4}\b",
            "US Social Security Number",
            "US_SSN",
            None,
        ),
        p(
            r"\b(?:\d[ -]?){13,19}\b",
            "Credit card-like number",
            "CREDIT_CARD",
            None,
        ),
        p(
            r"\b(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?:\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}\b",
            "IPv4 address",
            "IP_ADDRESS",
            None,
        ),
    ]
}

/// The PII template as a ready-to-save regex profile config.
pub fn pii_template_config() -> Value {
    json!({ "patterns": pii_template() })
}

#[cfg(test)]
mod tests {
    use super::super::ToolCallRef;
    use super::super::testutil::{input, segs};
    use super::*;
    use crate::config::Target;
    use crate::redact;

    fn provider(v: Value) -> RegexProvider {
        RegexProvider::from_config(v.as_object().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn block_detect_redact() {
        let p = provider(json!({"patterns": [
            {"pattern": "project-x\\d+", "description": "Internal project", "flags": "i"},
            {"pattern": "ticket-\\d+", "action": "detect_only"},
            {"pattern": "\\b\\d{3}-\\d{2}-\\d{4}\\b", "entity_type": "US_SSN", "action": "redact"}
        ]}));
        assert!(p.can_block() && p.runtime_redacts());
        let s = segs(&["see ticket-12 and ssn 123-45-6789"]);
        let v = p.evaluate(&input(Target::Llm, &s, &[])).await.unwrap();
        assert_eq!(v.decision, Decision::Redact);
        assert_eq!(v.findings.len(), 1);
        assert_eq!(v.detections.len(), 2);
        let mut s2 = s.clone();
        redact::apply(&mut s2, v.findings);
        assert_eq!(s2[0].text, "see ticket-12 and ssn [US_SSN]");

        let s = segs(&["about PROJECT-X42"]);
        let v = p.evaluate(&input(Target::Llm, &s, &[])).await.unwrap();
        assert_eq!(v.decision, Decision::HardBlock);
        assert_eq!(
            v.reason.as_deref(),
            Some("regex pattern matched: Internal project")
        );

        let s = segs(&["nothing here"]);
        let v = p.evaluate(&input(Target::Llm, &s, &[])).await.unwrap();
        assert_eq!(v.decision, Decision::Allow);
        assert!(v.detections.is_empty());
    }

    #[tokio::test]
    async fn allowed_values_and_block_as() {
        let p = provider(json!({"block_as": "soft_block", "patterns": [
            {"pattern": "[a-z]+@acme\\.com", "allowed_values": ["Support@acme.com"]}
        ]}));
        let s = segs(&["mail support@acme.com"]);
        let calls: Vec<ToolCallRef> = vec![];
        let v = p.evaluate(&input(Target::Mcp, &s, &calls)).await.unwrap();
        assert_eq!(v.decision, Decision::Allow);
        let s = segs(&["mail bob@acme.com"]);
        let v = p.evaluate(&input(Target::Mcp, &s, &calls)).await.unwrap();
        assert_eq!(v.decision, Decision::SoftBlock);
        // LLM phases cannot soft block.
        let v = p.evaluate(&input(Target::Llm, &s, &calls)).await.unwrap();
        assert_eq!(v.decision, Decision::HardBlock);
    }

    #[tokio::test]
    async fn flags_and_errors() {
        assert!(compile_pattern("a.b", Some("x")).is_err());
        assert!(compile_pattern("(?=x)", None).is_err());
        let re = compile_pattern("^b.c$", Some("ms")).unwrap();
        assert!(re.is_match("a\nb\nc"));
        let p = provider(json!({"template": "pii"}));
        let s = segs(&["mail Alex@Example.com, ip 10.0.0.1, ssn 123-45-6789"]);
        let v = p.evaluate(&input(Target::Llm, &s, &[])).await.unwrap();
        let mut s2 = s.clone();
        redact::apply(&mut s2, v.findings);
        assert_eq!(s2[0].text, "mail [EMAIL], ip [IP_ADDRESS], ssn [US_SSN]");
    }

    #[tokio::test]
    async fn logs_only_does_not_change_decision() {
        let p = provider(json!({"patterns": [
            {"pattern": "secret\\d", "action": "redact", "redaction_mode": "logs_only"}
        ]}));
        assert!(!p.runtime_redacts() && !p.can_block());
        let s = segs(&["secret1"]);
        let v = p.evaluate(&input(Target::Llm, &s, &[])).await.unwrap();
        assert_eq!(v.decision, Decision::Allow);
        assert_eq!(v.findings.len(), 1);
        assert_eq!(v.detections[0].action, DetectAction::Redact);
    }
}
