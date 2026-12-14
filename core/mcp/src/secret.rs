//! `SecretVar`: a value that is either plain text or a reference (`env.VAR`,
//! `vault.path`) resolved at use time. Wire-compatible with Bifrost's
//! `schemas.SecretVar` (`{"value": "...", "ref": "env.X", "type": "env"}`), and
//! also accepts a bare string (`"env.GITHUB_TOKEN"` or a literal).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretVar {
    /// Literal value (for plain text) — for references this is empty in storage
    /// and resolved from the environment by [`SecretVar::resolve`].
    pub value: String,
    /// `env.VAR` / `vault.path` reference, empty for plain text.
    pub reference: String,
}

impl SecretVar {
    pub fn plain(v: impl Into<String>) -> Self {
        Self::parse(&v.into())
    }

    /// Parse a bare string: `env.X` / `vault.X` become references.
    pub fn parse(s: &str) -> Self {
        if s.starts_with("env.") || s.starts_with("vault.") {
            Self {
                value: String::new(),
                reference: s.to_string(),
            }
        } else {
            Self {
                value: s.to_string(),
                reference: String::new(),
            }
        }
    }

    pub fn kind(&self) -> &'static str {
        if self.reference.starts_with("env.") {
            "env"
        } else if self.reference.starts_with("vault.") {
            "vault"
        } else {
            "plain_text"
        }
    }

    pub fn is_reference(&self) -> bool {
        !self.reference.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.value.trim().is_empty() && self.reference.trim().is_empty()
    }

    /// The effective value: env references read the process environment at
    /// call time; vault references are not supported yet and resolve empty.
    pub fn resolve(&self) -> String {
        if let Some(var) = self.reference.strip_prefix("env.") {
            return std::env::var(var).unwrap_or_default();
        }
        if self.reference.starts_with("vault.") {
            return String::new();
        }
        self.value.clone()
    }

    /// Redacted copy for API responses (Bifrost's `Redacted`): short values are
    /// all stars; longer ones keep 4 chars at each end around 24 stars.
    /// References keep the reference and redact the resolved value.
    pub fn redacted(&self) -> Self {
        let v = if self.is_reference() {
            self.resolve()
        } else {
            self.value.clone()
        };
        let value = if v.is_empty() {
            String::new()
        } else if v.chars().count() <= 8 {
            "*".repeat(v.chars().count())
        } else {
            let chars: Vec<char> = v.chars().collect();
            let prefix: String = chars[..4].iter().collect();
            let suffix: String = chars[chars.len() - 4..].iter().collect();
            format!("{prefix}{}{suffix}", "*".repeat(24))
        };
        Self {
            value,
            reference: self.reference.clone(),
        }
    }

    /// Whether this looks like a value previously returned by [`Self::redacted`]
    /// (sending it back on update keeps the stored secret).
    pub fn is_redacted(&self) -> bool {
        if self.is_reference() {
            return false;
        }
        let v = &self.value;
        if v.is_empty() {
            return false;
        }
        let n = v.chars().count();
        if n <= 8 {
            return v.chars().all(|c| c == '*');
        }
        if n == 32 {
            let chars: Vec<char> = v.chars().collect();
            if chars[4..28].iter().all(|c| *c == '*') {
                return true;
            }
        }
        v.eq_ignore_ascii_case("<redacted>") || v.eq_ignore_ascii_case("[redacted]")
    }
}

impl Serialize for SecretVar {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = serde_json::Map::new();
        m.insert("value".into(), Value::String(self.value.clone()));
        if !self.reference.is_empty() {
            m.insert("ref".into(), Value::String(self.reference.clone()));
        }
        m.insert("type".into(), Value::String(self.kind().into()));
        m.serialize(s)
    }
}

impl<'de> Deserialize<'de> for SecretVar {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Ok(match v {
            Value::String(s) => Self::parse(&s),
            Value::Object(o) => {
                let get = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let value = get("value");
                let reference = get("ref");
                let env_var = get("env_var");
                let from_env = o.get("from_env").and_then(Value::as_bool).unwrap_or(false);
                if !reference.is_empty() {
                    Self {
                        value: if get("type") == "plain_text" {
                            value
                        } else {
                            String::new()
                        },
                        reference,
                    }
                } else if from_env && !env_var.is_empty() {
                    let r = if env_var.starts_with("env.") {
                        env_var
                    } else {
                        format!("env.{env_var}")
                    };
                    Self {
                        value: String::new(),
                        reference: r,
                    }
                } else if get("type") == "env" || get("type") == "vault" {
                    Self::parse(&value)
                } else {
                    Self {
                        value,
                        reference: String::new(),
                    }
                }
            }
            Value::Null => Self::default(),
            other => Self {
                value: other.to_string(),
                reference: String::new(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_resolve() {
        // SAFETY: test-only env mutation on a unique variable name.
        unsafe { std::env::set_var("OGR_MCP_TEST_SECRET", "s3cr3t-value-long") };
        let s: SecretVar = serde_json::from_str(r#""env.OGR_MCP_TEST_SECRET""#).unwrap();
        assert_eq!(s.resolve(), "s3cr3t-value-long");
        assert_eq!(s.kind(), "env");
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["ref"], "env.OGR_MCP_TEST_SECRET");
        assert_eq!(j["type"], "env");
        let back: SecretVar = serde_json::from_value(j).unwrap();
        assert_eq!(back, s);

        let p: SecretVar = serde_json::from_str(r#"{"value":"abc","type":"plain_text"}"#).unwrap();
        assert_eq!(p.resolve(), "abc");
        assert!(p.redacted().is_redacted());
        let long = SecretVar::plain("Bearer abcdefghijklmnop");
        assert_eq!(long.redacted().value.len(), 32);
        assert!(long.redacted().is_redacted());
        assert!(!long.is_redacted());
    }
}
