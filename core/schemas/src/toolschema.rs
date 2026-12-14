//! Tool input schemas (Bifrost `core/schemas/toolschema.go`).

use std::collections::HashSet;

use serde_json::{Map, Value, json};

const MAX_DEPTH: usize = 32;
const MAX_BRANCHES: usize = 64;
const MAX_STEPS: usize = 4096;
const KEYWORDS: [&str; 3] = ["oneOf", "anyOf", "allOf"];

/// One object-shaped alternative of a composed schema.
#[derive(Clone, Default)]
struct Branch {
    properties: Map<String, Value>,
    required: Vec<String>,
    closed: bool,
}

/// Whether the schema's root is a `oneOf`, `anyOf` or `allOf`.
pub fn has_root_composition(schema: &Value) -> bool {
    KEYWORDS.iter().any(|k| {
        schema
            .get(k)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    })
}

/// Merge a root-level `oneOf`, `anyOf` or `allOf` into one object schema for
/// providers that reject it: properties are unioned, differing definitions
/// become a property-level `anyOf`, and only fields every alternative requires
/// stay required. What the model is shown, not a validator. A schema too
/// complex to merge is left as declared.
pub fn flatten_root_composition(schema: &mut Value) {
    if !has_root_composition(schema) {
        return;
    }
    let mut steps = MAX_STEPS;
    let Some(branches) = expand(schema, schema, &mut Vec::new(), 0, &mut steps) else {
        return;
    };
    let mut properties: Map<String, Value> = Map::new();
    for b in &branches {
        for (name, def) in &b.properties {
            match properties.get_mut(name) {
                None => {
                    properties.insert(name.clone(), def.clone());
                }
                Some(have) => add_alternative(have, def),
            }
        }
    }
    let required: Vec<&String> = branches
        .first()
        .into_iter()
        .flat_map(|b| &b.required)
        .filter(|r| branches.iter().all(|b| b.required.contains(r)))
        .collect();
    let required = json!(required);
    let closed = !branches.is_empty() && branches.iter().all(|b| b.closed);
    let Some(root) = schema.as_object_mut() else {
        return;
    };
    for k in KEYWORDS {
        root.remove(k);
    }
    root.insert("type".into(), json!("object"));
    root.insert("properties".into(), Value::Object(properties));
    root.remove("required");
    if required.as_array().is_some_and(|r| !r.is_empty()) {
        root.insert("required".into(), required);
    }
    root.remove("additionalProperties");
    if closed {
        root.insert("additionalProperties".into(), json!(false));
    }
}

/// Add `def` to the definitions `have` accepts. The `anyOf` built here is told
/// from a declared one by holding nothing else.
fn add_alternative(have: &mut Value, def: &Value) {
    if have == def {
        return;
    }
    if let Some(alts) = have
        .as_object_mut()
        .filter(|o| o.len() == 1)
        .and_then(|o| o.get_mut("anyOf"))
        .and_then(Value::as_array_mut)
    {
        if !alts.contains(def) {
            alts.push(def.clone());
        }
        return;
    }
    *have = json!({"anyOf": [have.clone(), def]});
}

/// `None`: too complex.
fn expand(
    schema: &Value,
    root: &Value,
    seen: &mut Vec<String>,
    depth: usize,
    steps: &mut usize,
) -> Option<Vec<Branch>> {
    *steps = steps.checked_sub(1)?;
    if depth > MAX_DEPTH {
        return None;
    }
    let Some(o) = schema.as_object() else {
        return Some(vec![Branch::default()]);
    };
    let mut branches = vec![Branch {
        properties: o
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        required: o
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        closed: o.get("additionalProperties") == Some(&Value::Bool(false)),
    }];
    // Keywords beside a local $ref apply together with its target.
    if let Some(r) = o.get("$ref").and_then(Value::as_str)
        && let Some(target) = r.strip_prefix('#').and_then(|p| root.pointer(p))
        && !seen.iter().any(|s| s == r)
    {
        seen.push(r.to_string());
        let target = expand(target, root, seen, depth + 1, steps);
        seen.pop();
        branches = combine(&branches, &target?)?;
    }
    for k in ["oneOf", "anyOf"] {
        let Some(alts) = o.get(k).and_then(Value::as_array) else {
            continue;
        };
        let mut all = Vec::new();
        for a in alts.iter().filter(|a| **a != Value::Bool(false)) {
            all.extend(expand(a, root, seen, depth + 1, steps)?);
            if all.len() > MAX_BRANCHES {
                return None;
            }
        }
        if !all.is_empty() {
            branches = combine(&branches, &all)?;
        }
    }
    for member in o
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let m = expand(member, root, seen, depth + 1, steps)?;
        branches = combine(&branches, &m)?;
    }
    Some(branches)
}

/// Every pair of alternatives, both holding.
fn combine(a: &[Branch], b: &[Branch]) -> Option<Vec<Branch>> {
    if a.len() * b.len() > MAX_BRANCHES {
        return None;
    }
    let mut out = Vec::with_capacity(a.len() * b.len());
    for x in a {
        for y in b {
            let mut m = x.clone();
            for (name, def) in &y.properties {
                match m.properties.get_mut(name) {
                    None => {
                        m.properties.insert(name.clone(), def.clone());
                    }
                    Some(have) if have != def => {
                        *have = json!({"allOf": [have.clone(), def]});
                    }
                    Some(_) => {}
                }
            }
            let known: HashSet<String> = m.required.iter().cloned().collect();
            m.required
                .extend(y.required.iter().filter(|r| !known.contains(*r)).cloned());
            m.closed |= y.closed;
            out.push(m);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(mut v: Value) -> Value {
        flatten_root_composition(&mut v);
        v
    }

    #[test]
    fn unions_properties_and_intersects_required() {
        let v = flat(
            json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"],
            "oneOf":[
                {"properties":{"a":{"type":"string"},"k":{"const":"a"}},"required":["a","k"]},
                {"properties":{"b":{"type":"integer"},"k":{"const":"b"}},"required":["b","k"]}]}),
        );
        assert_eq!(
            v,
            json!({"type":"object","properties":{"id":{"type":"string"},"a":{"type":"string"},
                "k":{"anyOf":[{"const":"a"},{"const":"b"}]},"b":{"type":"integer"}},
                "required":["id","k"]})
        );
    }

    #[test]
    fn all_of_and_local_refs() {
        let v = flat(
            json!({"allOf":[{"$ref":"#/$defs/A"},{"properties":{"b":{"type":"string"}},"required":["b"]}],
            "$defs":{"A":{"type":"object","properties":{"a":{"type":"string"}},"required":["a"]}}}),
        );
        assert!(v.get("allOf").is_none() && v.get("$defs").is_some());
        assert_eq!(v["required"], json!(["a", "b"]));
        assert_eq!(v["properties"]["a"]["type"], "string");
    }

    #[test]
    fn self_reference_and_complex_schemas_terminate() {
        let v = flat(json!({"anyOf":[{"$ref":"#"},{"properties":{"a":{}}}]}));
        assert!(v.get("anyOf").is_none());
        // Too many alternatives: left as declared.
        let alt: Vec<Value> = (0..70)
            .map(|i| json!({"properties":{format!("p{i}"):{}}}))
            .collect();
        let big = json!({"oneOf": alt});
        assert_eq!(flat(big.clone()), big);
    }

    #[test]
    fn plain_schema_is_untouched() {
        let v = json!({"type":"object","properties":{"a":{"anyOf":[{"type":"string"},{"type":"null"}]}}});
        assert_eq!(flat(v.clone()), v);
    }
}
