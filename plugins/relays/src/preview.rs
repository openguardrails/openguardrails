//! Usage preview (Bifrost `core/relay/preview.go`): run one hypothetical call
//! through route matching and the usage mapping without sending anything.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::config::RelayConfig;
use crate::routes::{CompiledRelay, StreamMode};
use crate::usage::{
    UsageFields, get_path, is_event_stream, looks_json, read_request_model, split_sse_payloads,
};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UsagePreviewInput {
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub accept: String,
    #[serde(default)]
    pub request_content_type: String,
    #[serde(default)]
    pub request_body: String,
    #[serde(default)]
    pub status_code: u16,
    #[serde(default)]
    pub response_content_type: String,
    #[serde(default)]
    pub response_body: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PreviewTokens {
    pub input: i64,
    pub output: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct UsagePreview {
    pub route_index: Option<usize>,
    pub route_allowed: bool,
    pub billable: bool,
    pub streams: bool,
    pub counted: bool,
    pub model_path: String,
    pub model_source: String,
    pub model: String,
    pub units_source: String,
    pub units_measure: String,
    pub units_path: String,
    pub units: Option<f64>,
    pub units_billed: Option<f64>,
    pub units_block_size: f64,
    pub units_minimum: f64,
    pub cost_per_unit: f64,
    pub cost_per_request: f64,
    pub extracted_cost: Option<f64>,
    pub tokens: Option<PreviewTokens>,
    pub cost: f64,
    pub notes: Vec<String>,
}

pub fn preview_usage(cfg: &RelayConfig, input: &UsagePreviewInput) -> Result<UsagePreview, String> {
    let mut cfg = cfg.clone();
    if cfg.auth.kind.is_empty() {
        cfg.auth.kind = "bearer".into();
    }
    cfg.validate()?;
    let method = match input.method.trim().to_ascii_uppercase() {
        m if m.is_empty() => "POST".to_string(),
        m => m,
    };
    let (path, raw_query) = input.path.split_once('?').unwrap_or((&input.path, ""));
    let path = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .map_err(|e| format!("path: {e}"))?
        .to_string();
    let path = if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
    };
    let status = if input.status_code == 0 {
        200
    } else {
        input.status_code
    };
    if input.response_content_type.is_empty()
        && !input.response_body.is_empty()
        && serde_json::from_str::<serde::de::IgnoredAny>(&input.response_body).is_err()
    {
        return Err("response_content_type is required when the response body is not JSON".into());
    }
    let relay = CompiledRelay::new(cfg.clone());
    let mut headers: HashMap<String, String> = input
        .headers
        .iter()
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.clone()))
        .collect();
    if !input.request_content_type.is_empty() {
        headers
            .entry("content-type".into())
            .or_insert_with(|| input.request_content_type.clone());
    }
    if !input.accept.is_empty() {
        headers
            .entry("accept".into())
            .or_insert_with(|| input.accept.clone());
    }
    let mut content_type = relay
        .header_value("content-type", &headers)
        .unwrap_or("")
        .to_string();
    let plan = relay.plan(&method, &path, &headers);
    let usage = plan.usage.clone();
    let mut out = UsagePreview {
        route_index: plan.index,
        route_allowed: plan.allowed,
        billable: plan.billing,
        ..Default::default()
    };
    out.streams = plan.stream == StreamMode::On
        || (plan.stream == StreamMode::Auto && is_event_stream(&input.response_content_type));
    out.model_path = usage.model_path.clone();
    out.model_source = if usage.model_source.is_empty() {
        "body".into()
    } else {
        usage.model_source.clone()
    };
    out.units_source = usage.units_source.clone();
    out.units_measure = usage.units_measure.clone();
    out.units_path = usage.units_path.clone();
    out.cost_per_unit = usage.cost_per_unit;
    out.cost_per_request = usage.cost_per_request;
    out.units_block_size = usage.units_block_size;
    out.units_minimum = usage.units_minimum;
    if !plan.allowed {
        out.notes.push(if plan.disabled_match {
            "the matching route is disabled: the call is refused with 404".into()
        } else {
            "no route matches and skip_route_check is off: the call is refused with 404".into()
        });
        return Ok(out);
    }
    let mut req_body = std::borrow::Cow::Borrowed(input.request_body.as_bytes());
    match relay.force_body(plan.index, &method, &content_type, &req_body) {
        Ok(None) => {}
        Ok(Some((body, created))) => {
            req_body = body.into();
            if created {
                content_type = "application/json".into();
            }
        }
        Err(e) => {
            out.notes
                .push(format!("the relay refuses this request with 400: {e}"));
            return Ok(out);
        }
    }
    let req_body: &[u8] = &req_body;
    let resp_body = input.response_body.as_bytes();
    if !out.model_path.is_empty() && (out.model_source == "query" || !req_body.is_empty()) {
        match read_request_model(
            &out.model_source,
            req_body,
            &content_type,
            raw_query,
            &out.model_path,
        ) {
            Err(e) => {
                out.notes
                    .push(format!("the relay refuses this request with 400: {e}"));
                return Ok(out);
            }
            Ok(m) if !m.is_empty() => out.model = m,
            Ok(_) if out.model_source == "query" => out.notes.push(format!(
                "no {} parameter in the request query",
                out.model_path
            )),
            Ok(_) if looks_json(&content_type, req_body) => out.notes.push(format!(
                "no string at model path {} in the request body",
                out.model_path
            )),
            Ok(_) => out
                .notes
                .push("the request body is not JSON, so no model is read".into()),
        }
    }
    if !plan.billing {
        out.notes.push(
            "the route is not billable: the call is relayed but neither counted nor charged".into(),
        );
        return Ok(out);
    }
    if let Some(e) = usage.request_body_error(req_body) {
        out.notes
            .push(format!("the relay refuses this request with 400: {e}"));
        return Ok(out);
    }
    if !(200..300).contains(&status) {
        out.notes
            .push("a non-2xx response reports nothing: not counted, not charged".into());
        return Ok(out);
    }
    out.counted = true;
    let no_path = if usage.units_path.is_empty() {
        " and no units path".to_string()
    } else {
        format!(" at path {}", usage.units_path)
    };
    let mut fields = usage.request_units(req_body);
    if usage.bills_units() && usage.from_request() && fields.units.is_none() {
        out.notes.push(format!(
            "no quantity could be read from the request body with measure {}{no_path}",
            usage.units_measure
        ));
    }
    let stream_size = |fields: &mut UsageFields, notes: &mut Vec<String>| {
        if !usage.whole_body_response() {
            return;
        }
        let units = usage.measure_units(&input.response_content_type, resp_body);
        fields.merge(&UsageFields {
            units,
            ..Default::default()
        });
        notes.push(format!(
            "the streamed reply is billed by its size: {} counted as it is forwarded",
            usage.units_measure
        ));
    };
    if out.streams && !is_event_stream(&input.response_content_type) {
        out.notes.push(
            "a non-SSE stream is forwarded unread: nothing is taken from the response body but its size".into(),
        );
        stream_size(&mut fields, &mut out.notes);
    } else if out.streams {
        let events = split_sse_payloads(resp_body);
        let mut carried = 0;
        for ev in &events {
            let f = usage.event_fields(ev);
            if f.any() {
                carried += 1;
                fields.merge(&f);
            }
        }
        out.notes.push(format!(
            "SSE response: {} events, {carried} carried a mapped usage field; each field keeps the last value reported",
            events.len()
        ));
        stream_size(&mut fields, &mut out.notes);
        if usage.ignore_upstream_cost && !usage.cost_path.is_empty() {
            out.notes.push(
                "the upstream-reported cost is ignored: ignore_upstream_cost is on for this endpoint"
                    .into(),
            );
        }
    } else {
        let parsed = usage.parse(&input.response_content_type, resp_body);
        fields.merge(&parsed);
        if usage.bills_units() && !usage.from_request() && parsed.units.is_none() {
            out.notes.push(format!(
                "no quantity could be read from the response body with measure {}{no_path}",
                usage.units_measure
            ));
        }
        if !resp_body.is_empty()
            && !looks_json(&input.response_content_type, resp_body)
            && !usage.whole_body_measure()
        {
            out.notes
                .push("the response body is not JSON, so token and cost paths are not read".into());
        }
        if parsed.input.is_none()
            && parsed.output.is_none()
            && parsed.total.is_none()
            && !resp_body.is_empty()
            && usage.tokens_configured()
        {
            out.notes
                .push("no token counts found in the response body".into());
        }
        let reports_cost = serde_json::from_slice::<serde_json::Value>(resp_body)
            .ok()
            .and_then(|v| get_path(&v, "usage.cost"))
            .is_some();
        if usage.ignore_upstream_cost && (!usage.cost_path.is_empty() || reports_cost) {
            out.notes.push(
                "the upstream-reported cost is ignored: ignore_upstream_cost is on for this endpoint"
                    .into(),
            );
        } else if parsed.cost.is_none() && !usage.cost_path.is_empty() {
            out.notes.push(format!(
                "nothing at cost path {} in the response body",
                usage.cost_path
            ));
        }
    }
    let built = usage.build(&fields);
    if fields.units.is_some() {
        out.units = fields.units;
        out.units_billed = built.billed_units;
    }
    out.extracted_cost = fields.cost;
    if built.total_tokens > 0 {
        out.tokens = Some(PreviewTokens {
            input: built.input_tokens,
            output: built.output_tokens,
            total: built.total_tokens,
        });
    }
    out.cost = built.cost;
    if out.tokens.is_some() {
        out.notes.push(
            "token counts are logged, not priced; the cost is the mapping's (fee, units, reported cost)".into(),
        );
    } else if out.cost == 0.0 {
        out.notes.push(
            "cost is 0: the call counts one request against rate limits but charges no budget"
                .into(),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preview_prices_a_sample() {
        let cfg: RelayConfig = serde_json::from_value(json!({
            "name": "web", "base_url": "https://x",
            "usage": {"cost_per_request": 0.001, "units_path": "usage.credits", "cost_per_unit": 0.008},
            "routes": [{"method": "POST", "path": "/search"}, {"method": "GET", "path": "/r/*"}]
        }))
        .unwrap();
        let p = preview_usage(
            &cfg,
            &UsagePreviewInput {
                method: "post".into(),
                path: "/search?x=1".into(),
                response_body: r#"{"usage":{"credits":4}}"#.into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(p.route_index, Some(0));
        assert!(p.counted);
        assert!((p.cost - 0.033).abs() < 1e-9);
        assert_eq!(p.units_billed, Some(4.0));

        let p = preview_usage(
            &cfg,
            &UsagePreviewInput {
                method: "GET".into(),
                path: "/r/1".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!p.billable && !p.counted);
        let p = preview_usage(
            &cfg,
            &UsagePreviewInput {
                method: "POST".into(),
                path: "/nope".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!p.route_allowed);
        assert!(p.notes[0].contains("404"));
    }

    #[test]
    fn preview_reads_sse_running_totals() {
        let cfg: RelayConfig = serde_json::from_value(json!({
            "name": "s", "base_url": "https://x", "skip_route_check": true,
            "usage": {"units_path": "credits", "cost_per_unit": 1.0}
        }))
        .unwrap();
        let p = preview_usage(
            &cfg,
            &UsagePreviewInput {
                method: "POST".into(),
                path: "/stream".into(),
                response_content_type: "text/event-stream".into(),
                response_body:
                    "data: {\"credits\":1}\n\ndata: {\"x\":1}\n\ndata: {\"credits\":3}\n\n".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(p.streams);
        assert_eq!(p.units, Some(3.0));
        assert!((p.cost - 3.0).abs() < 1e-9);
    }
}
