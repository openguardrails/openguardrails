//! Usage extraction and pricing (Bifrost `core/relay/usage.go`).
//!
//! `cost = cost_per_request + reported cost + billed units × cost_per_unit`.
//! Paths are dotted JSON paths (`usage.credits`, `results.#.credits` sums over
//! an array, a numeric segment indexes an array).

use serde::Serialize;
use serde_json::Value;

use crate::config::RelayUsageConfig;

/// A usage mapping with the relay defaults and a route's overrides merged.
#[derive(Debug, Clone, Default)]
pub struct ResolvedUsage {
    pub model_path: String,
    pub model_source: String,
    pub input_tokens_path: String,
    pub output_tokens_path: String,
    pub total_tokens_path: String,
    pub cost_path: String,
    pub cost_per_request: f64,
    pub units_path: String,
    pub units_source: String,
    pub units_measure: String,
    pub cost_per_unit: f64,
    pub units_block_size: f64,
    pub units_minimum: f64,
    pub ignore_upstream_cost: bool,
}

impl ResolvedUsage {
    pub fn resolve(
        base: Option<&RelayUsageConfig>,
        over: Option<&RelayUsageConfig>,
        ignore_upstream_cost: bool,
    ) -> Self {
        let mut out = ResolvedUsage {
            units_source: "response".into(),
            units_measure: "value".into(),
            ignore_upstream_cost,
            ..Default::default()
        };
        for u in [base, over].into_iter().flatten() {
            let set = |dst: &mut String, src: &String| {
                if !src.is_empty() {
                    *dst = src.clone();
                }
            };
            set(&mut out.model_path, &u.model_path);
            set(&mut out.model_source, &u.model_source);
            set(&mut out.input_tokens_path, &u.input_tokens_path);
            set(&mut out.output_tokens_path, &u.output_tokens_path);
            set(&mut out.total_tokens_path, &u.total_tokens_path);
            set(&mut out.cost_path, &u.cost_path);
            set(&mut out.units_path, &u.units_path);
            set(&mut out.units_source, &u.units_source);
            set(&mut out.units_measure, &u.units_measure);
            if let Some(v) = u.cost_per_request {
                out.cost_per_request = v;
            }
            if let Some(v) = u.cost_per_unit {
                out.cost_per_unit = v;
            }
            if let Some(v) = u.units_block_size {
                out.units_block_size = v;
            }
            if let Some(v) = u.units_minimum {
                out.units_minimum = v;
            }
        }
        out
    }

    pub fn tokens_configured(&self) -> bool {
        !self.input_tokens_path.is_empty()
            || !self.output_tokens_path.is_empty()
            || !self.total_tokens_path.is_empty()
    }

    fn cost_path(&self) -> Option<&str> {
        (!self.ignore_upstream_cost && !self.cost_path.is_empty()).then_some(&self.cost_path)
    }

    pub fn whole_body_measure(&self) -> bool {
        matches!(self.units_measure.as_str(), "body_bytes" | "body_chars")
    }

    pub fn bills_units(&self) -> bool {
        self.cost_per_unit > 0.0 && (!self.units_path.is_empty() || self.whole_body_measure())
    }

    pub fn from_request(&self) -> bool {
        self.units_source == "request"
    }

    /// A streamed reply priced by its size (bytes or characters forwarded).
    pub fn whole_body_response(&self) -> bool {
        self.bills_units() && !self.from_request() && self.whole_body_measure()
    }

    /// Paths worth looking for in each SSE event.
    pub fn event_paths(&self) -> Vec<&str> {
        let mut v: Vec<&str> = [
            &self.total_tokens_path,
            &self.input_tokens_path,
            &self.output_tokens_path,
        ]
        .into_iter()
        .filter(|p| !p.is_empty())
        .map(String::as_str)
        .collect();
        if let Some(c) = self.cost_path() {
            v.push(c);
        }
        if self.bills_units() && !self.from_request() && !self.units_path.is_empty() {
            v.push(&self.units_path);
        }
        v
    }

    /// Units measured on a body.
    pub fn measure_units(&self, content_type: &str, body: &[u8]) -> Option<f64> {
        match self.units_measure.as_str() {
            "body_bytes" => Some(body.len() as f64),
            "body_chars" => Some(String::from_utf8_lossy(body).chars().count() as f64),
            m => {
                if !looks_json(content_type, body) {
                    return None;
                }
                let v: Value = serde_json::from_slice(body).ok()?;
                sum_quantity(&get_path(&v, &self.units_path)?, m == "chars")
            }
        }
    }

    pub fn request_units(&self, body: &[u8]) -> UsageFields {
        let mut f = UsageFields::default();
        if self.bills_units() && self.from_request() {
            f.units = self.measure_units("", body);
        }
        f
    }

    /// Why a request body cannot be billed on, refused with 400 before the call.
    pub fn request_body_error(&self, body: &[u8]) -> Option<String> {
        if !self.bills_units() || !self.from_request() || self.whole_body_measure() {
            return None;
        }
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return Some(format!(
                "this route bills on {} in the request body, which must be JSON",
                self.units_path
            ));
        };
        if has_duplicate_key(body) {
            return Some("the request body names a key more than once (case-insensitively) or nests deeper than 64 levels, so the billed quantity is ambiguous".into());
        }
        if case_variant_only(&v, &self.units_path) {
            return Some(format!(
                "the request body names {} with different letter case; use the exact key so the billed quantity can be read",
                self.units_path
            ));
        }
        if !finite_non_negative(self.unit_charge(&self.request_units(body))) {
            return Some("the billed quantity in the request body is too large to price".into());
        }
        None
    }

    pub fn unit_charge(&self, f: &UsageFields) -> f64 {
        match f.units {
            Some(u) if self.cost_per_unit > 0.0 => self.billed_units(u) * self.cost_per_unit,
            _ => 0.0,
        }
    }

    pub fn billed_units(&self, raw: f64) -> f64 {
        let mut units = raw;
        if self.units_block_size > 0.0 {
            units = (raw / self.units_block_size).ceil();
        }
        if units < self.units_minimum {
            units = self.units_minimum;
        }
        units
    }

    /// Read token, cost and (response-side) unit fields from a body.
    pub fn parse(&self, content_type: &str, body: &[u8]) -> UsageFields {
        let mut f = UsageFields::default();
        if self.bills_units() && !self.from_request() {
            f.units = self.measure_units(content_type, body);
        }
        if body.is_empty() || !looks_json(content_type, body) {
            return f;
        }
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return f;
        };
        let num = |p: &str| {
            (!p.is_empty())
                .then(|| get_path(&v, p))
                .flatten()
                .and_then(|x| x.as_f64())
                .filter(|x| finite_non_negative(*x))
        };
        f.input = num(&self.input_tokens_path);
        f.output = num(&self.output_tokens_path);
        f.total = num(&self.total_tokens_path);
        if let Some(cp) = self.cost_path() {
            f.cost = get_path(&v, cp).and_then(|x| match x {
                Value::Number(n) => n.as_f64().filter(|x| finite_non_negative(*x)),
                Value::Array(a) => {
                    let nums: Vec<f64> = a
                        .iter()
                        .filter_map(Value::as_f64)
                        .filter(|x| finite_non_negative(*x))
                        .collect();
                    (!nums.is_empty())
                        .then(|| nums.iter().sum::<f64>())
                        .filter(|x| finite_non_negative(*x))
                }
                _ => None,
            });
        }
        f
    }

    /// Fields from one SSE event (whole-body units are counted separately).
    pub fn event_fields(&self, event: &[u8]) -> UsageFields {
        let mut f = self.parse("application/json", event);
        if self.whole_body_response() {
            f.units = None;
        }
        f
    }

    /// Price the gathered fields.
    pub fn build(&self, f: &UsageFields) -> RelayUsage {
        let mut u = RelayUsage {
            cost_per_request: self.cost_per_request,
            cost_per_unit: self.cost_per_unit,
            ..Default::default()
        };
        let (input, output) = (f.input.unwrap_or(0.0), f.output.unwrap_or(0.0));
        let total = f
            .total
            .or_else(|| (f.input.is_some() || f.output.is_some()).then_some(input + output));
        if let Some(t) = total.filter(|t| *t > 0.0) {
            u.input_tokens = input as i64;
            u.output_tokens = output as i64;
            u.total_tokens = t as i64;
        }
        let mut cost = self.cost_per_request;
        if let Some(c) = f.cost
            && finite_non_negative(cost + c)
        {
            cost += c;
            u.extracted_cost = Some(c);
        }
        if let Some(units) = f.units {
            u.units = Some(units);
            let billed = self.billed_units(units);
            if finite_non_negative(billed) {
                u.billed_units = Some(billed);
            }
        }
        let charge = self.unit_charge(f);
        if finite_non_negative(charge) && finite_non_negative(cost + charge) {
            cost += charge;
        }
        u.cost = cost;
        u
    }
}

/// What the mapping read from a call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageFields {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub total: Option<f64>,
    pub cost: Option<f64>,
    pub units: Option<f64>,
}

impl UsageFields {
    pub fn any(&self) -> bool {
        self.input.is_some()
            || self.output.is_some()
            || self.total.is_some()
            || self.cost.is_some()
            || self.units.is_some()
    }

    /// Later values win, field by field (SSE running totals).
    pub fn merge(&mut self, o: &UsageFields) {
        for (dst, src) in [
            (&mut self.input, o.input),
            (&mut self.output, o.output),
            (&mut self.total, o.total),
            (&mut self.cost, o.cost),
            (&mut self.units, o.units),
        ] {
            if src.is_some() {
                *dst = src;
            }
        }
    }
}

/// What one counted call costs and what the mapping read to get there.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RelayUsage {
    pub cost: f64,
    pub cost_per_request: f64,
    pub cost_per_unit: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted_cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_units: Option<f64>,
    #[serde(skip_serializing_if = "is_zero")]
    pub input_tokens: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub output_tokens: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub total_tokens: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

pub fn finite_non_negative(f: f64) -> bool {
    f >= 0.0 && f.is_finite()
}

pub fn is_json_content_type(ct: &str) -> bool {
    ct.split(';')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("json")
}

/// A body is read as JSON when its content type says so, or when it has no
/// content type and parses.
pub fn looks_json(content_type: &str, body: &[u8]) -> bool {
    is_json_content_type(content_type)
        || (content_type.is_empty()
            && serde_json::from_slice::<serde::de::IgnoredAny>(body).is_ok())
}

pub fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("text/event-stream")
}

/// Dotted JSON path lookup (gjson subset): `a.b`, `a.0.b`, `a.#.b` maps over an array.
pub fn get_path(v: &Value, path: &str) -> Option<Value> {
    if path.is_empty() {
        return None;
    }
    fn go(v: &Value, segs: &[&str]) -> Option<Value> {
        let Some((first, rest)) = segs.split_first() else {
            return Some(v.clone());
        };
        if *first == "#" {
            let arr = v.as_array()?;
            if rest.is_empty() {
                return Some(Value::from(arr.len()));
            }
            return Some(Value::Array(
                arr.iter().filter_map(|x| go(x, rest)).collect(),
            ));
        }
        match v {
            Value::Object(o) => go(o.get(*first)?, rest),
            Value::Array(a) => go(a.get(first.parse::<usize>().ok()?)?, rest),
            _ => None,
        }
    }
    let segs: Vec<&str> = path.split('.').collect();
    go(v, &segs)
}

/// Sum a quantity: a number (or a string's characters with `chars`), arrays summed.
fn sum_quantity(v: &Value, chars: bool) -> Option<f64> {
    match v {
        Value::Array(a) => {
            let parts: Vec<f64> = a.iter().filter_map(|x| sum_quantity(x, chars)).collect();
            let total: f64 = parts.iter().sum();
            (!parts.is_empty() && total.is_finite()).then_some(total)
        }
        Value::String(s) if chars => Some(s.chars().count() as f64),
        Value::Number(n) if !chars => n.as_f64().filter(|x| finite_non_negative(*x)),
        _ => None,
    }
}

/// The path is absent as written but present in another letter case.
fn case_variant_only(v: &Value, path: &str) -> bool {
    if path.is_empty() || path.contains(['#', '\\', '*', '?', '|', '@', '!']) {
        return false;
    }
    if get_path(v, path).is_some() {
        return false;
    }
    let mut cur = v;
    for seg in path.split('.') {
        let Value::Object(o) = cur else { return false };
        match o.iter().find(|(k, _)| k.eq_ignore_ascii_case(seg)) {
            Some((_, next)) => cur = next,
            None => return false,
        }
    }
    true
}

/// Whether any JSON object names a key twice (case-insensitively), or nesting exceeds 64.
pub fn has_duplicate_key(body: &[u8]) -> bool {
    use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
    struct Check(usize);
    impl<'de> DeserializeSeed<'de> for Check {
        type Value = bool;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<bool, D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Check {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("json")
        }
        fn visit_bool<E>(self, _: bool) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_i64<E>(self, _: i64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_u64<E>(self, _: u64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_f64<E>(self, _: f64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_str<E>(self, _: &str) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_unit<E>(self) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<bool, A::Error> {
            let mut dup = self.0 > 64;
            while let Some(d) = a.next_element_seed(Check(self.0 + 1))? {
                dup |= d;
            }
            Ok(dup)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<bool, A::Error> {
            let mut dup = self.0 > 64;
            let mut seen = std::collections::HashSet::new();
            while let Some(k) = m.next_key::<String>()? {
                dup |= !seen.insert(k.to_lowercase());
                dup |= m.next_value_seed(Check(self.0 + 1))?;
            }
            Ok(dup)
        }
    }
    let mut de = serde_json::Deserializer::from_slice(body);
    Check(0).deserialize(&mut de).unwrap_or(true)
}

/// Read the model from the request (Bifrost `ReadRequestModel`).
pub fn read_request_model(
    source: &str,
    body: &[u8],
    content_type: &str,
    raw_query: &str,
    model_path: &str,
) -> Result<String, String> {
    if source == "query" {
        if model_path.is_empty() || raw_query.is_empty() {
            return Ok(String::new());
        }
        let vals: Vec<String> = url::form_urlencoded::parse(raw_query.as_bytes())
            .filter(|(k, _)| k == model_path)
            .map(|(_, v)| v.trim().to_string())
            .collect();
        return match vals.len() {
            0 => Ok(String::new()),
            1 => Ok(vals[0].clone()),
            _ => Err(format!(
                "relay request query must carry the model parameter at most once ({model_path})"
            )),
        };
    }
    if model_path.is_empty() || body.is_empty() || !looks_json(content_type, body) {
        return Ok(String::new());
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Ok(String::new());
    };
    if !model_path.contains(['\\', '*', '?', '#', '|', '@', '!']) {
        let mut cur = &v;
        for seg in model_path.split('.') {
            let Value::Object(o) = cur else { break };
            let hits: Vec<&Value> = o
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(seg))
                .map(|(_, v)| v)
                .collect();
            if hits.len() > 1 {
                return Err(format!(
                    "relay request body must carry the model key at most once ({model_path})"
                ));
            }
            match hits.first() {
                Some(n) => cur = n,
                None => break,
            }
        }
    }
    Ok(get_path(&v, model_path)
        .and_then(|x| x.as_str().map(|s| s.trim().to_string()))
        .unwrap_or_default())
}

/// Split an SSE payload into the `data:` payloads of its events.
pub fn split_sse_payloads(body: &[u8]) -> Vec<Vec<u8>> {
    let text = String::from_utf8_lossy(body).replace("\r\n", "\n");
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        let data: Vec<&str> = block
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|d| d.strip_prefix(' ').unwrap_or(d))
            .collect();
        if !data.is_empty() {
            let joined = data.join("\n");
            if joined.trim() != "[DONE]" {
                out.push(joined.into_bytes());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn usage(v: Value) -> RelayUsageConfig {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn per_credit_pricing() {
        let u = ResolvedUsage::resolve(
            Some(&usage(
                json!({"cost_per_request": 0.001, "units_path": "usage.credits", "cost_per_unit": 0.008}),
            )),
            None,
            false,
        );
        let f = u.parse("application/json", br#"{"usage":{"credits":4}}"#);
        let r = u.build(&f);
        assert!((r.cost - 0.033).abs() < 1e-9);
        assert_eq!(r.billed_units, Some(4.0));
        // No units read: the fee alone.
        let r = u.build(&u.parse("application/json", b"{}"));
        assert!((r.cost - 0.001).abs() < 1e-9);
    }

    #[test]
    fn blocks_and_minimums_from_request() {
        let u = ResolvedUsage::resolve(
            Some(&usage(
                json!({"units_source": "request", "units_measure": "chars", "units_path": "Text",
                "cost_per_unit": 0.01, "units_block_size": 100, "units_minimum": 3}),
            )),
            None,
            false,
        );
        for (n, cost) in [(50, 0.03), (250, 0.03), (1250, 0.13)] {
            let body = json!({"Text": "x".repeat(n)}).to_string();
            let f = u.request_units(body.as_bytes());
            assert!((u.build(&f).cost - cost).abs() < 1e-9, "{n}");
        }
        assert!(
            u.request_body_error(br#"{"text":"abc"}"#)
                .unwrap()
                .contains("different letter case")
        );
        assert!(
            u.request_body_error(br#"{"Text":"a","text":"b"}"#)
                .is_some()
        );
        assert!(u.request_body_error(b"not json").is_some());
        assert!(u.request_body_error(br#"{"Text":"abc"}"#).is_none());
    }

    #[test]
    fn route_override_and_reported_cost() {
        let base = usage(
            json!({"cost_per_request": 0.0005, "cost_path": "usage.cost", "units_path": "results.#.credits", "cost_per_unit": 0.01}),
        );
        let u = ResolvedUsage::resolve(
            Some(&base),
            Some(&usage(json!({"cost_per_request": 0}))),
            false,
        );
        let body = br#"{"usage":{"cost":0.0021},"results":[{"credits":1},{"credits":2}]}"#;
        let r = u.build(&u.parse("application/json", body));
        assert!((r.cost - (0.0021 + 0.03)).abs() < 1e-9);
        assert_eq!(r.extracted_cost, Some(0.0021));
        let ignored = ResolvedUsage::resolve(Some(&base), None, true);
        let r = ignored.build(&ignored.parse("application/json", body));
        assert!((r.cost - (0.0005 + 0.03)).abs() < 1e-9);
        assert_eq!(r.extracted_cost, None);
    }

    #[test]
    fn tokens_and_whole_body() {
        let u = ResolvedUsage::resolve(
            Some(&usage(
                json!({"input_tokens_path": "u.in", "output_tokens_path": "u.out",
                "units_measure": "body_chars", "cost_per_unit": 0.5}),
            )),
            None,
            false,
        );
        let r = u.build(&u.parse("", br#"{"u":{"in":3,"out":4}}"#));
        assert_eq!(r.total_tokens, 7);
        assert_eq!(r.units, Some(22.0));
        assert!((r.cost - 11.0).abs() < 1e-9);
    }

    #[test]
    fn model_reading() {
        assert_eq!(
            read_request_model(
                "body",
                br#"{"model":" nova "}"#,
                "application/json",
                "",
                "model"
            )
            .unwrap(),
            "nova"
        );
        assert!(
            read_request_model("body", br#"{"model":"a","MODEL":"b"}"#, "", "", "model").is_err()
        );
        assert_eq!(
            read_request_model("query", b"", "", "model=nova-3&x=1", "model").unwrap(),
            "nova-3"
        );
        assert!(read_request_model("query", b"", "", "model=a&model=b", "model").is_err());
    }

    #[test]
    fn sse_split() {
        let ev = split_sse_payloads(b"event: x\ndata: {\"a\":1}\n\ndata: [DONE]\n\n");
        assert_eq!(ev, vec![b"{\"a\":1}".to_vec()]);
    }
}
