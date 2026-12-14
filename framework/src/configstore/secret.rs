//! Secret values (Bifrost `schemas.SecretVar`).
//!
//! A secret is stored in its *raw* form: a literal, `env.VAR` or `vault.path`.
//! The API accepts either a plain string or the object form
//! `{"value": "...", "ref": "env.VAR", "type": "env"}` (plus the legacy
//! `{"env_var": "...", "from_env": true}`), and always answers with the object
//! form, redacted.

use serde_json::{Value, json};

/// Normalize an incoming secret (string or SecretVar object) to its raw stored form.
pub fn to_raw(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(o) => {
            let s = |k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let r = s("ref");
            if !r.is_empty() {
                return r;
            }
            if o.get("from_env").and_then(Value::as_bool).unwrap_or(false) {
                let e = s("env_var");
                if !e.is_empty() {
                    return if e.starts_with("env.") {
                        e
                    } else {
                        format!("env.{e}")
                    };
                }
            }
            s("value")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Secret type implied by a raw value.
pub fn kind(raw: &str) -> &'static str {
    if raw.starts_with("env.") {
        "env"
    } else if raw.starts_with("vault.") {
        "vault"
    } else {
        "plain_text"
    }
}

pub fn is_ref(raw: &str) -> bool {
    kind(raw) != "plain_text"
}

/// Resolve a raw secret to its value (`env.VAR` → `$VAR`, unset → empty).
/// Vault references are not supported yet and resolve to empty.
pub fn resolve(raw: &str) -> String {
    if let Some(var) = raw.strip_prefix("env.") {
        return std::env::var(var).unwrap_or_default();
    }
    if raw.starts_with("vault.") {
        return String::new();
    }
    raw.to_string()
}

/// Bifrost's redaction: <= 8 chars → all `*`; otherwise first 4 + 24 `*` + last 4.
pub fn redact_value(v: &str) -> String {
    if v.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = v.chars().collect();
    if chars.len() <= 8 {
        return "*".repeat(chars.len());
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}{}{suffix}", "*".repeat(24))
}

/// Whether an incoming value is a redaction placeholder (meaning "keep the stored value").
pub fn is_redacted(v: &str) -> bool {
    if v.is_empty() {
        return false;
    }
    if v.eq_ignore_ascii_case("<redacted>") || v.eq_ignore_ascii_case("[redacted]") {
        return true;
    }
    let chars: Vec<char> = v.chars().collect();
    if chars.len() <= 8 {
        return chars.iter().all(|c| *c == '*');
    }
    chars.len() == 32 && chars[4..28].iter().all(|c| *c == '*')
}

/// Whether the incoming secret (string or object) asks to keep the stored value.
pub fn incoming_is_redacted(v: &Value) -> bool {
    match v {
        Value::Object(o) => {
            let val = o.get("value").and_then(Value::as_str).unwrap_or("");
            let r = o.get("ref").and_then(Value::as_str).unwrap_or("");
            // A reference is kept as-is (it is the stored form); a masked value is a placeholder.
            r.is_empty() && is_redacted(val)
        }
        Value::String(s) => is_redacted(s),
        _ => false,
    }
}

/// API representation of a stored secret, redacted.
pub fn redacted_json(raw: &str) -> Value {
    let k = kind(raw);
    if k == "plain_text" {
        json!({ "value": redact_value(raw), "type": k })
    } else {
        json!({ "value": redact_value(&resolve(raw)), "ref": raw, "type": k })
    }
}

/// API representation for identifiers (URLs, regions): literal when plain, redacted when a reference.
pub fn redacted_if_secret_json(raw: &str) -> Value {
    if is_ref(raw) {
        redacted_json(raw)
    } else {
        json!({ "value": raw, "type": "plain_text" })
    }
}

/// Whether a JSON object looks like a SecretVar (`{value, ref?, type?}`).
pub fn looks_like_secret_object(v: &Value) -> bool {
    let Value::Object(o) = v else { return false };
    !o.is_empty()
        && o.contains_key("value")
        && o.keys().all(|k| {
            matches!(
                k.as_str(),
                "value" | "ref" | "type" | "env_var" | "from_env"
            )
        })
}

/// Recursively resolve secrets inside provider-specific config objects: strings
/// with `env.` prefixes and SecretVar objects become their resolved value.
pub fn resolve_tree(v: &Value) -> Value {
    match v {
        Value::String(s) if is_ref(s) => Value::String(resolve(s)),
        Value::Object(_) if looks_like_secret_object(v) => Value::String(resolve(&to_raw(v))),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), resolve_tree(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(resolve_tree).collect()),
        other => other.clone(),
    }
}

/// Recursively normalize SecretVar objects inside a config to their raw string
/// form for storage.
pub fn raw_tree(v: &Value) -> Value {
    match v {
        Value::Object(_) if looks_like_secret_object(v) => Value::String(to_raw(v)),
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, v)| (k.clone(), raw_tree(v))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(raw_tree).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_matches_bifrost() {
        assert_eq!(redact_value("abc"), "***");
        assert_eq!(
            redact_value("sk-1234567890abcdef"),
            format!("sk-1{}cdef", "*".repeat(24))
        );
        assert!(is_redacted(&redact_value("sk-1234567890abcdef")));
        assert!(is_redacted("<redacted>"));
        assert!(!is_redacted("sk-real"));
    }

    #[test]
    fn raw_forms() {
        assert_eq!(to_raw(&json!("env.FOO")), "env.FOO");
        assert_eq!(
            to_raw(&json!({"value": "x", "ref": "env.FOO", "type": "env"})),
            "env.FOO"
        );
        assert_eq!(
            to_raw(&json!({"env_var": "FOO", "from_env": true, "value": ""})),
            "env.FOO"
        );
        assert_eq!(to_raw(&json!({"value": "lit"})), "lit");
    }

    #[test]
    fn env_resolution() {
        // SAFETY: test-only env mutation on a unique variable name.
        unsafe { std::env::set_var("OGR_TEST_SECRET_RESOLVE", "s3cret-value") };
        assert_eq!(resolve("env.OGR_TEST_SECRET_RESOLVE"), "s3cret-value");
        let j = redacted_json("env.OGR_TEST_SECRET_RESOLVE");
        assert_eq!(j["ref"], "env.OGR_TEST_SECRET_RESOLVE");
        assert_eq!(j["type"], "env");
        assert_eq!(j["value"], format!("s3cr{}alue", "*".repeat(24)));
    }
}
