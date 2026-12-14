//! Prometheus metrics (Bifrost `plugins/telemetry`), served at `GET /metrics`.
//!
//! Metric names follow Bifrost with the `bifrost_` prefix renamed to `ogr_`;
//! the default label set is Bifrost's metric-safe enrichment dimensions, so
//! existing Grafana dashboards port by renaming the prefix. A small in-crate
//! registry renders the text exposition format (v0.0.4).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ogr_core::Context;
use ogr_schemas::McpToolCall;

use crate::entry::{Completion, ctx_str};

/// Default labels on every `ogr_*` request metric (Bifrost `defaultBifrostLabelNames`).
pub const BASE_LABELS: &[&str] = &[
    "provider",
    "model",
    "method",
    "alias",
    "app",
    "routing_engine_used",
    "virtual_key_id",
    "virtual_key_name",
    "selected_key_id",
    "selected_key_name",
    "routing_rule_id",
    "routing_rule_name",
    "complexity_tier",
    "complexity_mechanism",
    "team_id",
    "team_name",
    "customer_id",
    "customer_name",
    "business_unit_id",
    "business_unit_name",
    "project_id",
    "project_name",
    "fallback_index",
];

/// Labels on MCP metrics (Bifrost `defaultMCPLabelNames`).
pub const MCP_LABELS: &[&str] = &[
    "mcp_client",
    "mcp_tool_name",
    "mcp_method",
    "error_type",
    "virtual_key_id",
    "virtual_key_name",
    "team_id",
    "team_name",
    "customer_id",
    "customer_name",
    "business_unit_id",
    "business_unit_name",
    "project_id",
    "project_name",
];

const UPSTREAM_LATENCY_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 15.0, 30.0, 45.0, 60.0, 90.0,
    120.0, 180.0, 300.0, 600.0, 900.0,
];
const FIRST_TOKEN_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 60.0, 120.0, 300.0,
];
const MCP_DURATION_BUCKETS: &[f64] = &[
    0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];

type Labels = Vec<String>;

#[derive(Default)]
struct HistogramData {
    counts: Vec<u64>,
    sum: f64,
    count: u64,
}

enum Kind {
    Counter(BTreeMap<Labels, f64>),
    Gauge(BTreeMap<Labels, f64>),
    Histogram(&'static [f64], BTreeMap<Labels, HistogramData>),
}

struct Family {
    name: &'static str,
    help: &'static str,
    labels: Vec<&'static str>,
    kind: Kind,
}

/// Metric handles (indices into the registry).
#[derive(Clone, Copy)]
enum M {
    UpstreamRequests,
    SuccessRequests,
    ErrorRequests,
    UpstreamLatency,
    InputTokens,
    OutputTokens,
    CacheReadTokens,
    Cost,
    FirstToken,
    ActiveRequests,
    McpDuration,
    RoutingDecisions,
}

/// The gateway's Prometheus registry.
pub struct Metrics {
    families: Mutex<Vec<Family>>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

fn with(extra: &[&'static str]) -> Vec<&'static str> {
    let mut v = BASE_LABELS.to_vec();
    v.extend_from_slice(extra);
    v
}

/// One request's slot in the active-requests gauge.
struct ActiveRequest {
    metrics: Arc<Metrics>,
    method: String,
    released: AtomicBool,
}

impl ActiveRequest {
    fn release(&self) {
        if !self.released.swap(true, Ordering::Relaxed) {
            self.metrics
                .add(M::ActiveRequests, vec![self.method.clone()], -1.0);
        }
    }
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.release();
    }
}

impl Metrics {
    pub fn new() -> Self {
        let counter = |name, help, labels| Family {
            name,
            help,
            labels,
            kind: Kind::Counter(BTreeMap::new()),
        };
        let hist = |name, help, labels, buckets| Family {
            name,
            help,
            labels,
            kind: Kind::Histogram(buckets, BTreeMap::new()),
        };
        // Order must match `M`.
        let families = vec![
            counter(
                "ogr_upstream_requests_total",
                "Total number of requests forwarded to upstream providers by the gateway.",
                with(&[]),
            ),
            counter(
                "ogr_success_requests_total",
                "Total number of successful requests forwarded to upstream providers by the gateway.",
                with(&[]),
            ),
            counter(
                "ogr_error_requests_total",
                "Total number of failed requests, by effective status_code and normalized error_type.",
                with(&["status_code", "error_type"]),
            ),
            hist(
                "ogr_upstream_latency_seconds",
                "Latency of requests forwarded to upstream providers by the gateway.",
                with(&["is_success"]),
                UPSTREAM_LATENCY_BUCKETS,
            ),
            counter(
                "ogr_input_tokens_total",
                "Total number of input tokens forwarded to upstream providers by the gateway.",
                with(&[]),
            ),
            counter(
                "ogr_output_tokens_total",
                "Total number of output tokens forwarded to upstream providers by the gateway.",
                with(&[]),
            ),
            counter(
                "ogr_cache_read_input_tokens_total",
                "Total provider-side prompt-cache read (cached) input tokens.",
                with(&[]),
            ),
            counter(
                "ogr_cost_total",
                "Total cost in USD for requests to upstream providers.",
                with(&[]),
            ),
            hist(
                "ogr_stream_first_token_latency_seconds",
                "Latency of the first token of a stream response.",
                with(&[]),
                FIRST_TOKEN_BUCKETS,
            ),
            Family {
                name: "ogr_active_requests",
                help: "Number of LLM requests currently in-flight.",
                labels: vec!["method"],
                kind: Kind::Gauge(BTreeMap::new()),
            },
            hist(
                "ogr_mcp_client_operation_duration_seconds",
                "Duration of an MCP tool call as observed by the gateway (the MCP client).",
                MCP_LABELS.to_vec(),
                MCP_DURATION_BUCKETS,
            ),
            counter(
                "ogr_routing_rule_decisions_total",
                "Routing rule outcomes: matched, unknown_match (on_unknown: match), fast_response, rejected (on_unknown: reject) or no_match.",
                vec!["routing_rule_name", "outcome"],
            ),
        ];
        Self {
            families: Mutex::new(families),
        }
    }

    fn update(&self, m: M, labels: Labels, f: impl FnOnce(&mut Kind, Labels)) {
        let mut fams = self.families.lock().unwrap_or_else(|e| e.into_inner());
        let fam = &mut fams[m as usize];
        debug_assert_eq!(fam.labels.len(), labels.len(), "{}", fam.name);
        f(&mut fam.kind, labels);
    }

    fn add(&self, m: M, labels: Labels, v: f64) {
        self.update(m, labels, |k, l| match k {
            Kind::Counter(map) | Kind::Gauge(map) => *map.entry(l).or_default() += v,
            Kind::Histogram(..) => {}
        });
    }

    fn observe(&self, m: M, labels: Labels, v: f64) {
        self.update(m, labels, |k, l| {
            if let Kind::Histogram(buckets, map) = k {
                let h = map.entry(l).or_insert_with(|| HistogramData {
                    counts: vec![0; buckets.len()],
                    ..Default::default()
                });
                for (i, b) in buckets.iter().enumerate() {
                    if v <= *b {
                        h.counts[i] += 1;
                    }
                }
                h.sum += v;
                h.count += 1;
            }
        });
    }

    fn base_labels(c: &Completion<'_>) -> Labels {
        let ctx = c.ctx;
        let s = |k: &str| ctx_str(ctx, k).unwrap_or_default();
        let engines = ctx
            .values
            .get("routing_engines_used")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        vec![
            c.provider(),
            c.model(),
            c.object(),
            s("alias"),
            s("app"),
            engines,
            ctx.virtual_key_id.clone().unwrap_or_default(),
            s("virtual_key_name"),
            s("selected_key_id"),
            s("selected_key_name"),
            s("routing_rule_id"),
            s("routing_rule_name"),
            s("complexity_tier"),
            s("complexity_mechanism"),
            ctx.team.clone().unwrap_or_default(),
            s("team_name"),
            ctx.customer.clone().unwrap_or_default(),
            s("customer_name"),
            s("business_unit_id"),
            s("business_unit_name"),
            s("project_id"),
            s("project_name"),
            ctx.fallback_index.to_string(),
        ]
    }

    fn method(ctx: &Context, stream: bool) -> String {
        let rt = match (ctx.request_type, stream) {
            (ogr_schemas::RequestType::ChatCompletion, true) => {
                ogr_schemas::RequestType::ChatCompletionStream
            }
            (rt, _) => rt,
        };
        serde_json::to_value(rt)
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default()
    }

    /// A request entered the pipeline.
    /// The request counts as active until it finishes or its context is dropped
    /// (the caller left before the upstream answered).
    pub fn request_started(self: &Arc<Self>, ctx: &mut Context, stream: bool) {
        let method = Self::method(ctx, stream);
        self.add(M::ActiveRequests, vec![method.clone()], 1.0);
        ctx.guards.push(Arc::new(ActiveRequest {
            metrics: self.clone(),
            method,
            released: AtomicBool::new(false),
        }));
    }

    /// A request finished (success or error).
    pub fn request_finished(&self, c: &Completion<'_>) {
        for g in &c.ctx.guards {
            if let Some(g) = g.downcast_ref::<ActiveRequest>() {
                g.release();
            }
        }
        // Set by the governance plugin when routing rules ran.
        if let Some(d) = c.ctx.values.get("routing_decision") {
            let s = |k: &str| d.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            self.add(M::RoutingDecisions, vec![s("rule"), s("outcome")], 1.0);
        }
        let base = Self::base_labels(c);
        self.add(M::UpstreamRequests, base.clone(), 1.0);
        let mut l = base.clone();
        l.push(c.is_success().to_string());
        // The upstream's own time: not plugin hooks, earlier attempts or routing.
        let upstream = c
            .ctx
            .upstream_latency
            .or_else(|| c.ctx.upstream_started_at.map(|t| t.elapsed()))
            .map_or(c.latency_ms / 1000.0, |d| d.as_secs_f64());
        self.observe(M::UpstreamLatency, l, upstream);
        match c.result {
            Ok(_) => {
                self.add(M::SuccessRequests, base.clone(), 1.0);
                if let Some(u) = c.usage() {
                    let tc = ogr_framework::logstore::TokenCounts::from_usage(Some(&u));
                    self.add(M::InputTokens, base.clone(), tc.prompt as f64);
                    self.add(M::OutputTokens, base.clone(), tc.completion as f64);
                    if tc.cached_read > 0 {
                        self.add(M::CacheReadTokens, base.clone(), tc.cached_read as f64);
                    }
                }
                if let Some(cost) = c.cost() {
                    self.add(M::Cost, base, cost);
                }
            }
            Err(e) => {
                let mut l = base;
                l.push(e.status().to_string());
                l.push(e.error.kind.clone().unwrap_or_else(|| "unknown".into()));
                self.add(M::ErrorRequests, l, 1.0);
            }
        }
    }

    /// Time to first streamed chunk.
    pub fn first_token(&self, c: &Completion<'_>, seconds: f64) {
        self.observe(M::FirstToken, Self::base_labels(c), seconds);
    }

    /// An MCP tool call finished.
    pub fn mcp_call(
        &self,
        ctx: &Context,
        call: &McpToolCall,
        error_type: Option<&str>,
        seconds: f64,
    ) {
        let s = |k: &str| ctx_str(ctx, k).unwrap_or_default();
        let labels = vec![
            call.client.clone(),
            call.tool.clone(),
            "tools/call".to_string(),
            error_type.unwrap_or("").to_string(),
            ctx.virtual_key_id.clone().unwrap_or_default(),
            s("virtual_key_name"),
            ctx.team.clone().unwrap_or_default(),
            s("team_name"),
            ctx.customer.clone().unwrap_or_default(),
            s("customer_name"),
            s("business_unit_id"),
            s("business_unit_name"),
            s("project_id"),
            s("project_name"),
        ];
        self.observe(M::McpDuration, labels, seconds);
    }

    /// Render the Prometheus text exposition format.
    pub fn render(&self) -> String {
        let fams = self.families.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        for f in fams.iter() {
            let kind = match f.kind {
                Kind::Counter(_) => "counter",
                Kind::Gauge(_) => "gauge",
                Kind::Histogram(..) => "histogram",
            };
            let _ = writeln!(out, "# HELP {} {}", f.name, f.help);
            let _ = writeln!(out, "# TYPE {} {kind}", f.name);
            match &f.kind {
                Kind::Counter(m) | Kind::Gauge(m) => {
                    for (vals, v) in m {
                        let _ = writeln!(
                            out,
                            "{}{} {}",
                            f.name,
                            label_str(&f.labels, vals, None),
                            fmt_f64(*v)
                        );
                    }
                }
                Kind::Histogram(buckets, m) => {
                    for (vals, h) in m {
                        for (i, b) in buckets.iter().enumerate() {
                            let _ = writeln!(
                                out,
                                "{}_bucket{} {}",
                                f.name,
                                label_str(&f.labels, vals, Some(&fmt_f64(*b))),
                                h.counts[i]
                            );
                        }
                        let _ = writeln!(
                            out,
                            "{}_bucket{} {}",
                            f.name,
                            label_str(&f.labels, vals, Some("+Inf")),
                            h.count
                        );
                        let _ = writeln!(
                            out,
                            "{}_sum{} {}",
                            f.name,
                            label_str(&f.labels, vals, None),
                            fmt_f64(h.sum)
                        );
                        let _ = writeln!(
                            out,
                            "{}_count{} {}",
                            f.name,
                            label_str(&f.labels, vals, None),
                            h.count
                        );
                    }
                }
            }
        }
        out
    }
}

fn fmt_f64(v: f64) -> String {
    if v.is_infinite() {
        if v > 0.0 { "+Inf" } else { "-Inf" }.into()
    } else {
        format!("{v}")
    }
}

fn escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn label_str(names: &[&str], vals: &[String], le: Option<&str>) -> String {
    let mut parts: Vec<String> = names
        .iter()
        .zip(vals)
        .map(|(n, v)| format!("{n}=\"{}\"", escape(v)))
        .collect();
    if let Some(le) = le {
        parts.push(format!("le=\"{le}\""));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{{{}}}", parts.join(","))
    }
}
