//! Forced request body fields (Bifrost `core/relay/bodyoverrides.go`): an
//! operator sets JSON fields on every call, whatever the caller sent.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value;
use serde_json::value::RawValue;

/// Forced fields as a tree of object keys.
#[derive(Debug, Clone)]
enum Node {
    Value(Value),
    Object(BTreeMap<String, Node>),
}

/// Compiled `body_overrides` of one route.
#[derive(Debug, Clone, Default)]
pub struct BodyOverrides(BTreeMap<String, Node>);

/// Letter case folded the way a case-insensitive upstream might read a key.
fn fold(s: &str) -> String {
    s.to_uppercase().to_lowercase()
}

fn segments(path: &str) -> Result<Vec<&str>, String> {
    let segs: Vec<&str> = path.split('.').collect();
    for s in &segs {
        if s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || s.bytes().all(|b| b.is_ascii_digit())
            || *s == "-1"
        {
            return Err(format!(
                "{path:?} is not a dotted path of object keys (letters, digits, _ and -, not all digits)"
            ));
        }
    }
    Ok(segs)
}

impl BodyOverrides {
    /// Compile fields; refuses bad paths, a field set inside another, and paths
    /// that name one key in two letter cases.
    pub fn compile(fields: &BTreeMap<String, Value>) -> Result<Self, String> {
        let mut root = BTreeMap::new();
        for (path, value) in fields {
            let segs = segments(path)?;
            let mut at = &mut root;
            for (i, seg) in segs.iter().enumerate() {
                if let Some(other) = at
                    .keys()
                    .find(|k: &&String| k.as_str() != *seg && fold(k) == fold(seg))
                {
                    return Err(format!(
                        "{path:?} names {seg:?} and another field names {other:?}: keys that differ only by case"
                    ));
                }
                let overlap = || format!("{path:?} overlaps another field");
                if i + 1 == segs.len() {
                    if at.contains_key(*seg) {
                        return Err(overlap());
                    }
                    at.insert(seg.to_string(), Node::Value(value.clone()));
                    break;
                }
                match at
                    .entry(seg.to_string())
                    .or_insert_with(|| Node::Object(BTreeMap::new()))
                {
                    Node::Object(o) => at = o,
                    Node::Value(_) => return Err(overlap()),
                }
            }
        }
        Ok(Self(root))
    }

    /// The fields of a route: its own over the relay's, unless it opts out.
    pub fn for_route(
        relay: &BTreeMap<String, Value>,
        route: &BTreeMap<String, Value>,
        inherit: bool,
    ) -> Result<Self, String> {
        let mut all = if inherit {
            relay.clone()
        } else {
            BTreeMap::new()
        };
        all.extend(route.iter().map(|(k, v)| (k.clone(), v.clone())));
        Self::compile(&all)
    }

    /// The body with every forced field set and whether it was created from
    /// nothing; `None` when the body stays as it is. A body that cannot be
    /// guaranteed to carry the fields is refused.
    pub fn apply(
        &self,
        method: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<Option<(Vec<u8>, bool)>, String> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let blank = body
            .iter()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
        if blank
            && matches!(
                method.to_ascii_uppercase().as_str(),
                "GET" | "HEAD" | "DELETE"
            )
        {
            return Ok(None);
        }
        const NOT_OBJECT: &str =
            "this route sets fields in the request body, which must be a JSON object";
        if !blank && !content_type.is_empty() && !is_json_type(content_type) {
            return Err(format!(
                "{NOT_OBJECT} sent as Content-Type: application/json"
            ));
        }
        let text = match blank {
            true => "{}",
            false => std::str::from_utf8(body).map_err(|_| NOT_OBJECT)?,
        };
        let raw: &RawValue = serde_json::from_str(text).map_err(|_| NOT_OBJECT)?;
        if !raw.get().starts_with('{') {
            return Err(NOT_OBJECT.into());
        }
        let (out, changed) = merge(Some(raw.get()), &self.0, "")?;
        Ok((changed || blank).then(|| (out.into_bytes(), blank)))
    }
}

/// `application/json`, any `+json` or `-json` type, or `application/x-amz-json-*`.
pub fn is_json_type(content_type: &str) -> bool {
    let t = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    t == "application/json"
        || (t.contains('/') && (t.ends_with("+json") || t.ends_with("-json")))
        || t.strip_prefix("application/x-amz-json-")
            .is_some_and(|v| !v.is_empty())
}

/// An object's members in order, duplicates included, values unparsed.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for Members<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Members<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(kv) = m.next_entry::<String, &RawValue>()? {
                    out.push(kv);
                }
                Ok(Members(out))
            }
        }
        d.deserialize_map(V)
    }
}

fn merge(
    object: Option<&str>,
    fields: &BTreeMap<String, Node>,
    at: &str,
) -> Result<(String, bool), String> {
    let members = match object {
        Some(o) => {
            serde_json::from_str::<Members>(o)
                .map_err(|e| format!("the request body: {e}"))?
                .0
        }
        None => Vec::new(),
    };
    let mut changed = object.is_none();
    let mut set: BTreeMap<&str, String> = BTreeMap::new();
    for (key, node) in fields {
        let path = match at {
            "" => key.clone(),
            _ => format!("{at}.{key}"),
        };
        let folded = fold(key);
        let mut same = members.iter().filter(|(k, _)| fold(k) == folded);
        let found = same.next();
        if same.next().is_some() {
            return Err(format!(
                "the request body names {path} more than once (case-insensitively); send it once so the forced value is the one the upstream reads"
            ));
        }
        if let Some((k, _)) = found
            && k != key
        {
            return Err(format!(
                "the request body names {path} with different letter case; use the exact key so the forced value is the one the upstream reads"
            ));
        }
        let have = found.map(|(_, v)| v.get());
        match node {
            Node::Value(v) => {
                let want = v.to_string();
                if have != Some(want.as_str()) {
                    changed = true;
                }
                set.insert(key, want);
            }
            Node::Object(inner) => {
                if have.is_some_and(|h| !h.starts_with('{')) {
                    return Err(format!(
                        "the request body holds a non-object at {path}, where this route sets a field"
                    ));
                }
                let (v, c) = merge(have, inner, &path)?;
                changed |= c;
                set.insert(key, v);
            }
        }
    }
    let mut out = String::from("{");
    let mut push = |k: &str, v: &str| {
        if out.len() > 1 {
            out.push(',');
        }
        out.push_str(&Value::from(k).to_string());
        out.push(':');
        out.push_str(v);
    };
    for (k, v) in &members {
        match set.remove(k.as_str()) {
            Some(forced) => push(k, &forced),
            None => push(k, v.get()),
        }
    }
    for (k, v) in &set {
        push(k, v);
    }
    out.push('}');
    Ok((out, changed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ov(v: Value) -> BodyOverrides {
        BodyOverrides::compile(&serde_json::from_value(v).unwrap()).unwrap()
    }

    fn sent(o: &BodyOverrides, body: &str) -> Result<String, String> {
        Ok(
            match o.apply("POST", "application/json", body.as_bytes())? {
                Some((b, _)) => String::from_utf8(b).unwrap(),
                None => body.to_string(),
            },
        )
    }

    #[test]
    fn sets_replaces_and_leaves_fields() {
        let o = ov(json!({"include_usage": true, "options.depth": 2}));
        assert_eq!(
            sent(&o, r#"{"q": 1.50,"include_usage":false}"#).unwrap(),
            r#"{"q":1.50,"include_usage":true,"options":{"depth":2}}"#
        );
        assert_eq!(
            sent(&o, r#"{"options":{"a":1}}"#).unwrap(),
            r#"{"options":{"a":1,"depth":2},"include_usage":true}"#
        );
        // Already set: forwarded byte for byte.
        let same = r#"{ "include_usage":true, "options":{"depth":2} }"#;
        assert!(
            o.apply("POST", "application/json", same.as_bytes())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn empty_bodies_are_created_except_on_bodyless_methods() {
        let o = ov(json!({"a": 1}));
        assert_eq!(
            o.apply("POST", "", b" \n").unwrap(),
            Some((br#"{"a":1}"#.to_vec(), true))
        );
        assert!(o.apply("get", "", b"").unwrap().is_none());
    }

    #[test]
    fn refuses_bodies_that_could_hide_the_forced_value() {
        let o = ov(json!({"include_usage": true, "o.d": 1}));
        for body in [
            r#"{"include_usage":true,"include_usage":false}"#,
            r#"{"Include_Usage":false}"#,
            r#"{"include_usage":true,"INCLUDE_USAGE":false}"#,
            r#"{"o":[1]}"#,
            r#"{"o":{"d":1,"D":2}}"#,
            r#"{"include_usage":true,"include_usage":false}"#,
            "[1]",
            "a=b",
        ] {
            assert!(sent(&o, body).is_err(), "{body}");
        }
        let e = o.apply("POST", "application/x-www-form-urlencoded", b"a=b");
        assert!(e.is_err());
        assert!(o.apply("POST", "application/x-amz-json-1.1", b"{}").is_ok());
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        let o = ov(json!({"a": 1}));
        let deep = format!("{{\"x\":{}{}}}", "[".repeat(200_000), "]".repeat(200_000));
        let _ = sent(&o, &deep);
    }

    #[test]
    fn validates_paths() {
        for bad in [
            json!({"": 1}),
            json!({"a..b": 1}),
            json!({"a b": 1}),
            json!({"a.0": 1}),
            json!({"a": 1, "A": 2}),
            json!({"a": 1, "a.b": 2}),
            json!({"a.x": 1, "A.y": 2}),
        ] {
            let f = serde_json::from_value(bad.clone()).unwrap();
            assert!(BodyOverrides::compile(&f).is_err(), "{bad}");
        }
        let m = |v: Value| serde_json::from_value::<BTreeMap<String, Value>>(v).unwrap();
        let o =
            BodyOverrides::for_route(&m(json!({"a":1,"b":1})), &m(json!({"a":2})), true).unwrap();
        assert_eq!(sent(&o, "{}").unwrap(), r#"{"a":2,"b":1}"#);
        let o = BodyOverrides::for_route(&m(json!({"b":1})), &m(json!({"a":2})), false).unwrap();
        assert_eq!(sent(&o, "{}").unwrap(), r#"{"a":2}"#);
    }
}
