//! OpenTelemetry trace export over OTLP/HTTP (JSON encoding), one span per
//! request following the GenAI semantic conventions (Bifrost `plugins/otel`,
//! `trace_type: genai_extension`). Off unless configured.

use std::time::Duration;

use chrono::{DateTime, Utc};
use ogr_core::Context;
use ogr_schemas::{McpToolCall, McpToolResult, OgrError};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::config::OtelConfig;
use crate::entry::{Completion, ctx_str};

const BATCH: usize = 256;
const FLUSH_EVERY: Duration = Duration::from_secs(2);

/// Background OTLP exporter. Spans are queued without blocking; when the
/// queue is full they are dropped.
pub struct OtelExporter {
    tx: mpsc::Sender<Value>,
    disable_content: bool,
}

impl OtelExporter {
    pub fn spawn(cfg: OtelConfig) -> Self {
        let (tx, rx) = mpsc::channel(4096);
        let disable_content = cfg.disable_content_logging;
        tokio::spawn(run(cfg, rx));
        Self {
            tx,
            disable_content,
        }
    }

    pub fn export_request(&self, c: &Completion<'_>) {
        // A request that turns content off strips it here too; one that turns
        // it on leaves the exporter to its own setting.
        let content = !self.disable_content && crate::content_override(c.ctx) != Some(true);
        let _ = self.tx.try_send(request_span(c, content));
    }

    pub fn export_mcp(
        &self,
        ctx: &Context,
        call: &McpToolCall,
        result: &Result<McpToolResult, OgrError>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) {
        let _ = self.tx.try_send(mcp_span(
            ctx,
            call,
            result,
            start,
            end,
            !self.disable_content && crate::content_override(ctx) != Some(true),
        ));
    }
}

async fn run(cfg: OtelConfig, mut rx: mpsc::Receiver<Value>) {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.export_timeout_secs))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(%err, "otel: building HTTP client failed; trace export disabled");
            return;
        }
    };
    tracing::info!(endpoint = %cfg.endpoint, "otel: exporting traces over OTLP/HTTP");
    let mut buf: Vec<Value> = Vec::new();
    loop {
        let Some(first) = rx.recv().await else { break };
        buf.push(first);
        let deadline = tokio::time::Instant::now() + FLUSH_EVERY;
        while buf.len() < BATCH {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(s)) => buf.push(s),
                _ => break,
            }
        }
        let body = envelope(&cfg.service_name, std::mem::take(&mut buf));
        let mut req = client.post(&cfg.endpoint).json(&body);
        for (k, v) in &cfg.headers {
            req = req.header(k, v);
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => tracing::warn!(status = %r.status(), "otel: collector rejected spans"),
            Err(err) => tracing::warn!(%err, "otel: exporting spans failed"),
        }
    }
}

/// Wrap spans in an OTLP `ExportTraceServiceRequest`.
pub fn envelope(service_name: &str, spans: Vec<Value>) -> Value {
    json!({
        "resourceSpans": [{
            "resource": {"attributes": [
                attr("service.name", service_name),
                attr("telemetry.sdk.name", "ogr"),
                attr("telemetry.sdk.language", "rust"),
            ]},
            "scopeSpans": [{
                "scope": {"name": "ogr-gateway", "version": env!("CARGO_PKG_VERSION")},
                "spans": spans,
            }],
        }]
    })
}

fn any_value(v: Value) -> Value {
    match v {
        Value::String(s) => json!({"stringValue": s}),
        Value::Bool(b) => json!({"boolValue": b}),
        Value::Number(n) if n.is_i64() || n.is_u64() => json!({"intValue": n.to_string()}),
        Value::Number(n) => json!({"doubleValue": n.as_f64().unwrap_or(0.0)}),
        Value::Array(a) => {
            json!({"arrayValue": {"values": a.into_iter().map(any_value).collect::<Vec<_>>()}})
        }
        other => json!({"stringValue": other.to_string()}),
    }
}

fn attr(key: &str, v: impl Into<Value>) -> Value {
    json!({"key": key, "value": any_value(v.into())})
}

fn rand_hex(bytes: usize) -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    (0..bytes)
        .map(|_| format!("{:02x}", rng.random::<u8>()))
        .collect()
}

/// Trace and parent span ids from a W3C `traceparent` header, else a new trace.
fn trace_ids(ctx: &Context) -> (String, Option<String>) {
    if let Some(tp) = ctx.header("traceparent") {
        let parts: Vec<&str> = tp.split('-').collect();
        if parts.len() >= 3
            && parts[1].len() == 32
            && parts[2].len() == 16
            && parts[1].chars().all(|c| c.is_ascii_hexdigit())
            && parts[2].chars().all(|c| c.is_ascii_hexdigit())
        {
            return (parts[1].to_lowercase(), Some(parts[2].to_lowercase()));
        }
    }
    (rand_hex(16), None)
}

fn nanos(t: DateTime<Utc>) -> String {
    t.timestamp_nanos_opt().unwrap_or(0).to_string()
}

fn identity_attrs(ctx: &Context, attrs: &mut Vec<Value>) {
    let mut push = |k: &str, v: Option<String>| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            attrs.push(attr(k, v));
        }
    };
    push("ogr.request_id", Some(ctx.request_id.clone()));
    push("ogr.virtual_key.id", ctx.virtual_key_id.clone());
    push("ogr.virtual_key.name", ctx_str(ctx, "virtual_key_name"));
    push("ogr.team.id", ctx.team.clone());
    push("ogr.team.name", ctx_str(ctx, "team_name"));
    push("ogr.customer.id", ctx.customer.clone());
    push("ogr.customer.name", ctx_str(ctx, "customer_name"));
    push("ogr.user.id", ctx.user.clone());
    push("ogr.integration", ctx.integration.clone());
}

/// Build one OTLP span for a finished LLM request.
pub fn request_span(c: &Completion<'_>, content: bool) -> Value {
    let (trace_id, parent) = trace_ids(c.ctx);
    let model = c.model();
    let end = c.start + chrono::Duration::microseconds((c.latency_ms * 1000.0) as i64);
    let mut attrs = vec![
        attr("gen_ai.operation.name", "chat"),
        attr("gen_ai.provider.name", c.provider()),
        attr("gen_ai.system", c.provider()),
        attr("gen_ai.request.model", model.clone()),
        attr("ogr.request_type", c.object()),
        attr("ogr.stream", c.stream),
        attr("ogr.fallback_index", c.ctx.fallback_index as i64),
    ];
    for (k, name) in [
        ("temperature", "gen_ai.request.temperature"),
        ("top_p", "gen_ai.request.top_p"),
        ("max_tokens", "gen_ai.request.max_tokens"),
        ("max_completion_tokens", "gen_ai.request.max_tokens"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("seed", "gen_ai.request.seed"),
    ] {
        if let Some(v) = c.req.extra.get(k).filter(|v| v.is_number()) {
            attrs.push(attr(name, v.clone()));
        }
    }
    identity_attrs(c.ctx, &mut attrs);
    let status = match c.result {
        Ok(r) => {
            attrs.push(attr("gen_ai.response.id", r.id.clone()));
            attrs.push(attr("gen_ai.response.model", r.model.clone()));
            let reasons: Vec<Value> = r
                .choices
                .iter()
                .filter_map(|ch| ch.finish_reason.clone().map(Value::String))
                .collect();
            if !reasons.is_empty() {
                attrs.push(attr(
                    "gen_ai.response.finish_reasons",
                    Value::Array(reasons),
                ));
            }
            if let Some(u) = &r.usage {
                attrs.push(attr("gen_ai.usage.input_tokens", u.prompt_tokens));
                attrs.push(attr("gen_ai.usage.output_tokens", u.completion_tokens));
                attrs.push(attr("gen_ai.usage.total_tokens", u.total_tokens));
            }
            if content
                && let Some(ch) = r.choices.first()
                && let Ok(s) = serde_json::to_string(&[&ch.message])
            {
                attrs.push(attr("gen_ai.output.messages", s));
            }
            json!({"code": 1})
        }
        Err(e) => {
            attrs.push(attr(
                "error.type",
                e.error.kind.clone().unwrap_or_else(|| "error".into()),
            ));
            attrs.push(attr("http.response.status_code", e.status() as i64));
            json!({"code": 2, "message": e.error.message})
        }
    };
    if content && let Ok(s) = serde_json::to_string(&c.req.messages) {
        attrs.push(attr("gen_ai.input.messages", s));
    }
    if let Some(cost) = c.cost() {
        attrs.push(attr("ogr.cost", cost));
    }
    let mut span = json!({
        "traceId": trace_id,
        "spanId": rand_hex(8),
        "name": format!("chat {model}"),
        "kind": 3,
        "startTimeUnixNano": nanos(c.start),
        "endTimeUnixNano": nanos(end),
        "attributes": attrs,
        "status": status,
    });
    if let Some(p) = parent {
        span["parentSpanId"] = json!(p);
    }
    span
}

/// Build one OTLP span for an MCP tool call (`execute_tool {name}`).
pub fn mcp_span(
    ctx: &Context,
    call: &McpToolCall,
    result: &Result<McpToolResult, OgrError>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    content: bool,
) -> Value {
    let (trace_id, parent) = trace_ids(ctx);
    let mut attrs = vec![
        attr("gen_ai.operation.name", "execute_tool"),
        attr("gen_ai.tool.name", call.tool.clone()),
        attr("mcp.method.name", "tools/call"),
        attr("mcp.server.name", call.client.clone()),
    ];
    if let Some(id) = &call.call_id {
        attrs.push(attr("gen_ai.tool.call.id", id.clone()));
    }
    identity_attrs(ctx, &mut attrs);
    if content && let Ok(s) = serde_json::to_string(&call.arguments) {
        attrs.push(attr("gen_ai.tool.call.arguments", s));
    }
    let status = match result {
        Ok(r) if !r.is_error => json!({"code": 1}),
        Ok(_) => {
            attrs.push(attr("error.type", "tool_error"));
            json!({"code": 2, "message": "tool returned an error"})
        }
        Err(e) => {
            attrs.push(attr(
                "error.type",
                e.error.kind.clone().unwrap_or_else(|| "error".into()),
            ));
            json!({"code": 2, "message": e.error.message})
        }
    };
    let mut span = json!({
        "traceId": trace_id,
        "spanId": rand_hex(8),
        "name": format!("execute_tool {}", call.tool),
        "kind": 3,
        "startTimeUnixNano": nanos(start),
        "endTimeUnixNano": nanos(end),
        "attributes": attrs,
        "status": status,
    });
    if let Some(p) = parent {
        span["parentSpanId"] = json!(p);
    }
    span
}
