//! `secrets` provider (Bifrost Secrets Detection): embedded Gitleaks-style
//! rules, entropy checks, `ignored_secret_keywords` allowlist.

use std::sync::OnceLock;

use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::secrets_rules::{RULES, RuleDef};
use super::{ActionSettings, EvalInput, GuardrailProvider, MatchAction, parse};
use crate::decision::{Decision, DetectAction, Detection, ProviderError, Verdict};
use crate::redact::{Finding, RedactionMode};

struct Compiled {
    def: &'static RuleDef,
    re: Regex,
}

fn compiled() -> &'static [Compiled] {
    static C: OnceLock<Vec<Compiled>> = OnceLock::new();
    C.get_or_init(|| {
        RULES
            .iter()
            .filter_map(|def| match Regex::new(def.regex) {
                Ok(re) => Some(Compiled { def, re }),
                Err(e) => {
                    tracing::error!(rule = def.id, error = %e, "invalid embedded secret rule");
                    None
                }
            })
            .collect()
    })
}

/// Ids of the embedded rules.
pub fn rule_ids() -> Vec<&'static str> {
    RULES.iter().map(|r| r.id).collect()
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SecretsConfig {
    #[serde(default)]
    ignored_secret_keywords: Vec<String>,
    #[serde(flatten)]
    action: ActionSettings,
}

pub struct SecretsProvider {
    ignored: Vec<String>,
    settings: ActionSettings,
}

/// One secret found in text.
#[derive(Debug, Clone, PartialEq)]
pub struct SecretMatch {
    pub rule_id: &'static str,
    pub start: usize,
    pub end: usize,
}

/// Shannon entropy in bits per character.
pub fn shannon_entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut counts = std::collections::HashMap::new();
    let mut n = 0usize;
    for c in s.chars() {
        *counts.entry(c).or_insert(0usize) += 1;
        n += 1;
    }
    counts
        .values()
        .map(|&c| {
            let p = c as f64 / n as f64;
            -p * p.log2()
        })
        .sum()
}

/// Values that look like assignments of placeholders, not secrets.
fn is_placeholder(rule: &str, secret: &str) -> bool {
    let l = secret.to_lowercase();
    // Documentation placeholders, for every rule: `sk-ogr-...`, `ghp_xxxx…`,
    // `<token>`, `$TOKEN`, `${TOKEN}`, `your-api-key`, `example`.
    const DOC: &[&str] = &[
        "...",
        "…",
        "xxxx",
        "<",
        ">",
        "$",
        "your_",
        "your-",
        "example",
        "placeholder",
        "redacted",
        "changeme",
    ];
    if DOC.iter().any(|d| l.contains(d)) {
        return true;
    }
    if !rule.starts_with("generic") && rule != "curl-auth-header" {
        return false;
    }
    const STOP: &[&str] = &[
        "example",
        "xxxx",
        "changeme",
        "your_",
        "your-",
        "placeholder",
        "redacted",
        "dummy",
        "<",
        "${",
        "process.env",
        "os.environ",
        "getenv",
        "true",
        "false",
        "null",
        "undefined",
    ];
    if STOP.iter().any(|s| l.contains(s)) {
        return true;
    }
    // Generic rules need some digits; pure identifiers are variable names.
    !secret.chars().any(|c| c.is_ascii_digit())
}

/// Scan `text` with every embedded rule, dropping ignored and low-entropy hits.
pub fn scan(text: &str, ignored: &[String]) -> Vec<SecretMatch> {
    let lower = text.to_lowercase();
    let mut out: Vec<SecretMatch> = Vec::new();
    for c in compiled() {
        if !c.def.keywords.is_empty() && !c.def.keywords.iter().any(|k| lower.contains(k)) {
            continue;
        }
        for caps in c.re.captures_iter(text) {
            let Some(m) = caps.get(c.def.group).or_else(|| caps.get(0)) else {
                continue;
            };
            let secret = m.as_str();
            if secret.is_empty() {
                continue;
            }
            if c.def.entropy > 0.0 && shannon_entropy(secret) < c.def.entropy {
                continue;
            }
            if is_placeholder(c.def.id, secret) {
                continue;
            }
            let sl = secret.to_lowercase();
            if ignored.iter().any(|k| sl.contains(k.as_str())) {
                continue;
            }
            // A more specific rule already covers this span.
            if out.iter().any(|o| m.start() < o.end && o.start < m.end()) {
                continue;
            }
            out.push(SecretMatch {
                rule_id: c.def.id,
                start: m.start(),
                end: m.end(),
            });
        }
    }
    out.sort_by_key(|m| m.start);
    out
}

impl SecretsProvider {
    pub fn from_config(cfg: &Map<String, Value>) -> Result<Self, String> {
        let c: SecretsConfig = parse(cfg, "secrets")?;
        let mut ignored: Vec<String> = c
            .ignored_secret_keywords
            .iter()
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        ignored.sort();
        ignored.dedup();
        Ok(Self {
            ignored,
            settings: c.action,
        })
    }
}

#[async_trait]
impl GuardrailProvider for SecretsProvider {
    fn provider_name(&self) -> &str {
        "secrets"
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
            for m in scan(text, &self.ignored) {
                if !kinds.contains(&m.rule_id) {
                    kinds.push(m.rule_id);
                }
                if self.settings.action == MatchAction::Redact {
                    v.findings.push(Finding {
                        segment: seg,
                        start: m.start,
                        end: m.end,
                        entity_type: m.rule_id.to_uppercase().replace('-', "_"),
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
            v.reason = Some(format!("secret detected: {}", kinds.join(", ")));
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{input, segs};
    use super::*;
    use crate::config::Target;
    use serde_json::json;

    fn ids(text: &str) -> Vec<&'static str> {
        scan(text, &[]).into_iter().map(|m| m.rule_id).collect()
    }

    #[test]
    fn all_embedded_rules_compile() {
        for r in RULES {
            if let Err(e) = Regex::new(r.regex) {
                panic!("rule {} does not compile: {e}", r.id);
            }
        }
        assert_eq!(compiled().len(), RULES.len());
        assert!(rule_ids().len() > 60);
    }

    #[test]
    fn detects_common_families() {
        let anth = format!(
            "sk-ant-api03-{}AA",
            &"aB3dE5gH7jK9mN1pQ3sT5vX7zA9cE1gI3kM5oQ7sU9wY1aC3eG5iK7mO9qS1uW3yA5cE7gI9kM1oQ3sU5wY7aC9eG1iK3mO5qS7"
                [..93]
        );
        let cases: Vec<(String, &str)> = vec![
            ("key AKIAQYLPMN5HHHFPZAM2 here".into(), "aws-access-token"),
            ("token ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789".into(), "github-pat"),
            (format!("glpat-{}", ('a'..='t').collect::<String>()), "gitlab-pat"),
            ("xoxb-1234567890123-1234567890123-aBcDeFgHiJkL".into(), "slack-bot-token"),
            ("sk_test_0123456789 ".into(), "stripe-access-token"),
            ("AIzaSyD-9tSrke72PouQMnMX-a7eZSW0jkFMBWY".into(), "gcp-api-key"),
            (anth, "anthropic-api-key"),
            (
                "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA0Z3VS5JJcds3xfn/ygWyF8PbnGy0AHB7MaLqzfH1QkmGQz8T\n-----END RSA PRIVATE KEY-----".into(),
                "private-key",
            ),
            (
                "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c".into(),
                "jwt",
            ),
            ("db_password = \"Xk29fLq81mZp04Rt\"".into(), "generic-api-key"),
            (format!("OPENAI_API_KEY=sk-proj-{}", "Ab3De5Gh7Jk9Mn1Pq3St5Vx7Za9Ce1Gi3Km5Oq7Su9Wy1Ac3Eg5"), "openai-project-api-key"),
        ];
        for (text, want) in cases {
            let got = ids(&text);
            assert!(
                got.contains(&want),
                "{want} not found in {got:?} for {text}"
            );
        }
    }

    #[test]
    fn avoids_obvious_false_positives() {
        assert!(ids("api_key = process.env.API_KEY").is_empty());
        assert!(ids("token: YOUR_TOKEN_HERE_PLEASE").is_empty());
        assert!(ids("password = getPasswordFromVault").is_empty());
        assert!(ids("hello world, nothing secret here").is_empty());
        // Ignored keywords suppress matches.
        assert!(scan("AKIAQYLPMN5HHHFPZAM2", &["fpzam".into()]).is_empty());
    }

    #[tokio::test]
    async fn actions() {
        let s = segs(&["here: ghp_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"]);
        let block = SecretsProvider::from_config(&Map::new()).unwrap();
        assert!(block.can_block());
        let v = block.evaluate(&input(Target::Llm, &s, &[])).await.unwrap();
        assert_eq!(v.decision, Decision::HardBlock);
        assert!(v.reason.unwrap().contains("github-pat"));

        let red = SecretsProvider::from_config(
            json!({"action": "redact", "redaction_mode": "runtime_reversible"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        let v = red.evaluate(&input(Target::Llm, &s, &[])).await.unwrap();
        assert_eq!(v.decision, Decision::Redact);
        let mut s2 = s.clone();
        let rep = crate::redact::apply(&mut s2, v.findings);
        assert_eq!(s2[0].text, "here: [GITHUB_PAT-1]");
        assert!(rep.mapping.contains_key("GITHUB_PAT-1"));

        let det =
            SecretsProvider::from_config(json!({"action": "detect_only"}).as_object().unwrap())
                .unwrap();
        let v = det.evaluate(&input(Target::Llm, &s, &[])).await.unwrap();
        assert_eq!(v.decision, Decision::Allow);
        assert_eq!(v.detections[0].action, DetectAction::Detect);
    }
}

#[cfg(test)]
mod placeholder_tests {
    use super::*;

    #[test]
    fn doc_placeholders_are_not_secrets() {
        for text in [
            r#"curl http://h/v1 -H "Authorization: Bearer sk-ogr-..." -d '{}'"#,
            r#"curl http://h/v1 -H "Authorization: Bearer <your-virtual-key>""#,
            "OPENAI_API_KEY=sk-proj-xxxxxxxxxxxxxxxxxxxxxxxx",
        ] {
            assert!(scan(text, &[]).is_empty(), "{text}");
        }
        // A real-looking token in the same position is still caught.
        let real = r#"curl http://h/v1 -H "Authorization: Bearer sk-ogr-9f8Kq2LmZx7Vb4Np1Rt6""#;
        assert!(!scan(real, &[]).is_empty());
    }
}
