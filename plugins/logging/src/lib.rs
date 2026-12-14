//! Observability plugin: request logs, Prometheus metrics and OpenTelemetry
//! traces (Bifrost `plugins/logging`, `plugins/telemetry`, `plugins/otel`).
//!
//! One [`LoggingPlugin`] implements both [`Plugin`] and [`McpPlugin`]. It is
//! registered last, so its post-hooks run first on the raw provider result.
//! For each finished request it:
//! - enqueues a log row to the async batched writer (`logs.db`),
//! - updates the `ogr_*` Prometheus metrics,
//! - exports a GenAI span when OTLP export is configured.

pub mod config;
pub mod entry;
pub mod metrics;
pub mod otel;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use ogr_core::{
    Context, DecisionPreOutcome, Engine, McpPlugin, McpPreOutcome, Plugin, PreHookOutcome,
    StreamDecision,
};
use ogr_framework::logstore::{LogEvent, LogStore, LogWriter, WriterConfig, spawn_retention};
use ogr_schemas::{
    ChatRequest, ChatResponse, DecisionRequest, DecisionResponse, McpToolCall, McpToolResult,
    OgrError,
};
use tokio::sync::broadcast;

pub use config::{LoggingConfig, OtelConfig};
use entry::Completion;
pub use metrics::Metrics;
use otel::OtelExporter;

/// The plugin registered on the engine.
pub struct LoggingPlugin {
    writer: Option<LogWriter>,
    content: bool,
    logging_headers: Vec<String>,
    metrics: Arc<Metrics>,
    otel: Option<OtelExporter>,
    /// `request_id/client/tool/call_id` -> start times of in-flight MCP calls.
    mcp_starts: Mutex<HashMap<String, Vec<Instant>>>,
}

impl LoggingPlugin {
    pub fn new(
        writer: Option<LogWriter>,
        cfg: &LoggingConfig,
        metrics: Arc<Metrics>,
        otel: Option<OtelExporter>,
    ) -> Self {
        Self {
            writer,
            content: !cfg.disable_content_logging,
            logging_headers: cfg.logging_headers.clone(),
            metrics,
            otel,
            mcp_starts: Mutex::new(HashMap::new()),
        }
    }

    fn finish(
        &self,
        ctx: &Context,
        req: &ChatRequest,
        result: &Result<ChatResponse, OgrError>,
        stream: bool,
    ) {
        let c = Completion::new(ctx, req, result, stream);
        if stream && let Some(t) = ctx.first_chunk_at {
            let ttft = t.saturating_duration_since(ctx.started_at);
            self.metrics.first_token(&c, ttft.as_secs_f64());
        }
        self.metrics.request_finished(&c);
        if let Some(o) = &self.otel {
            o.export_request(&c);
        }
        // Always drain deferred work for this request (even with the log store
        // disabled) so the registry never grows.
        let pending = ogr_core::deferred::take(&ctx.request_id);
        if let Some(w) = &self.writer {
            let mut log = entry::build_log(&c, self.content_for(ctx), &self.logging_headers);
            if pending.is_empty() {
                w.enqueue(log);
            } else {
                // Background work (monitor-mode guardrails) belongs in this
                // entry: write it once that work finishes, like Bifrost.
                let w = w.clone();
                tokio::spawn(async move {
                    for h in pending {
                        match tokio::time::timeout(std::time::Duration::from_secs(90), h).await {
                            Ok(Ok(values)) => {
                                for (k, v) in values {
                                    if k == "guardrail_debug" {
                                        let target = log
                                            .guardrail_debug
                                            .get_or_insert_with(|| serde_json::json!({}));
                                        ogr_core::deferred::merge(target, v);
                                    }
                                }
                            }
                            Ok(Err(e)) => tracing::warn!(error = %e, "deferred log task failed"),
                            Err(_) => tracing::warn!("deferred log task timed out after 90s"),
                        }
                    }
                    w.enqueue(log);
                });
            }
        }
    }

    /// Whether this request's content is stored: a per-request decision
    /// (`ctx.values["disable_content_logging"]`, set for a project) wins over
    /// `client.disable_content_logging`.
    fn content_for(&self, ctx: &Context) -> bool {
        content_override(ctx).map_or(self.content, |disable| !disable)
    }

    fn mcp_key(ctx: &Context, call: &McpToolCall) -> String {
        format!(
            "{}/{}/{}/{}",
            ctx.request_id,
            call.client,
            call.tool,
            call.call_id.as_deref().unwrap_or("")
        )
    }

    /// Wait until queued log rows are written (tests, shutdown).
    pub async fn flush(&self) {
        if let Some(w) = &self.writer {
            w.flush().await;
        }
    }
}

#[async_trait]
impl Plugin for LoggingPlugin {
    fn name(&self) -> &str {
        "logging"
    }

    fn stream_use(&self, ctx: &Context, _req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        // Text is read only when content logging is on and something stores
        // or exports it (log writer, OTel).
        if self.content_for(ctx) && (self.writer.is_some() || self.otel.is_some()) {
            ogr_core::StreamUse::Full
        } else {
            ogr_core::StreamUse::Summary
        }
    }

    async fn pre_hook(
        &self,
        ctx: &mut Context,
        req: &mut ChatRequest,
    ) -> anyhow::Result<PreHookOutcome> {
        self.metrics.request_started(ctx, req.is_stream());
        Ok(PreHookOutcome::Continue)
    }

    async fn post_hook(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &mut Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<()> {
        self.finish(ctx, req, result, req.is_stream());
        Ok(())
    }

    async fn pre_decision_hook(
        &self,
        ctx: &mut Context,
        _req: &mut DecisionRequest,
    ) -> anyhow::Result<DecisionPreOutcome> {
        self.metrics.request_started(ctx, false);
        Ok(DecisionPreOutcome::Continue)
    }

    /// Decisions are logged like Bifrost does: the input as chat messages,
    /// the questions as params, the answers (JSON) as the output message,
    /// `object = "decisions"`.
    async fn post_decision_hook(
        &self,
        ctx: &mut Context,
        req: &DecisionRequest,
        result: &mut Result<DecisionResponse, OgrError>,
    ) -> anyhow::Result<()> {
        let proxy_req = req.chat_proxy();
        let proxy = result
            .as_ref()
            .map(DecisionResponse::chat_proxy)
            .map_err(Clone::clone);
        self.finish(ctx, &proxy_req, &proxy, false);
        Ok(())
    }

    async fn on_stream_end(
        &self,
        ctx: &mut Context,
        req: &ChatRequest,
        result: &Result<ChatResponse, OgrError>,
    ) -> anyhow::Result<StreamDecision> {
        self.finish(ctx, req, result, true);
        Ok(StreamDecision::Pass)
    }
}

#[async_trait]
impl McpPlugin for LoggingPlugin {
    fn name(&self) -> &str {
        "logging"
    }

    async fn pre_mcp_hook(
        &self,
        ctx: &mut Context,
        call: &mut McpToolCall,
    ) -> anyhow::Result<McpPreOutcome> {
        self.mcp_starts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(Self::mcp_key(ctx, call))
            .or_default()
            .push(Instant::now());
        Ok(McpPreOutcome::Continue)
    }

    async fn post_mcp_hook(
        &self,
        ctx: &mut Context,
        call: &McpToolCall,
        result: &mut Result<McpToolResult, OgrError>,
    ) -> anyhow::Result<()> {
        let started = {
            let mut m = self.mcp_starts.lock().unwrap_or_else(|e| e.into_inner());
            let key = Self::mcp_key(ctx, call);
            let t = m
                .get_mut(&key)
                .and_then(|v| (!v.is_empty()).then(|| v.remove(0)));
            if m.get(&key).is_some_and(Vec::is_empty) {
                m.remove(&key);
            }
            t
        };
        let elapsed = started.map(|t| t.elapsed()).unwrap_or_default();
        let end = Utc::now();
        let start = end - chrono::Duration::from_std(elapsed).unwrap_or_default();
        let error_type = match &*result {
            Ok(r) if !r.is_error => None,
            Ok(_) => Some("tool_error".to_string()),
            Err(e) => Some(e.error.kind.clone().unwrap_or_else(|| "error".into())),
        };
        self.metrics
            .mcp_call(ctx, call, error_type.as_deref(), elapsed.as_secs_f64());
        if let Some(o) = &self.otel {
            o.export_mcp(ctx, call, result, start, end);
        }
        if let Some(w) = &self.writer {
            w.enqueue_mcp(entry::build_mcp_log(
                ctx,
                call,
                result,
                start,
                elapsed.as_secs_f64() * 1000.0,
                self.content_for(ctx),
            ));
        }
        Ok(())
    }
}

/// A per-request content logging decision (`Some(true)`: keep content out).
pub fn content_override(ctx: &Context) -> Option<bool> {
    ctx.values
        .get("disable_content_logging")
        .and_then(serde_json::Value::as_bool)
}

/// Everything the HTTP layer needs: the log store (for the logs APIs), the
/// writer (dropped count, live events), the metrics registry and the plugin.
pub struct Observability {
    pub config: LoggingConfig,
    pub store: Option<LogStore>,
    pub writer: Option<LogWriter>,
    pub metrics: Arc<Metrics>,
    pub plugin: Arc<LoggingPlugin>,
}

impl Observability {
    /// Open `logs.db` (unless `logs_store.enabled` is false), start the writer,
    /// retention cleaner and (if configured) the OTLP exporter.
    pub async fn init(app_dir: &Path, cfg: LoggingConfig) -> anyhow::Result<Arc<Self>> {
        let store = if cfg.logs_store_enabled {
            let path = cfg
                .logs_db_path
                .clone()
                .unwrap_or_else(|| app_dir.join("logs.db"));
            let store = LogStore::open(&path).await?;
            tracing::info!(path = %path.display(), "opened log store");
            spawn_retention(
                store.clone(),
                cfg.log_retention_days,
                Duration::from_secs(3600),
            );
            Some(store)
        } else {
            None
        };
        Ok(Arc::new(Self::with_store(store, cfg)))
    }

    /// Build around an existing store (tests use an in-memory one).
    pub fn with_store(store: Option<LogStore>, cfg: LoggingConfig) -> Self {
        let writer = match (&store, cfg.enable_logging) {
            (Some(s), true) => Some(LogWriter::spawn(s.clone(), WriterConfig::default())),
            _ => None,
        };
        let metrics = Arc::new(Metrics::new());
        let otel = cfg.otel.clone().map(OtelExporter::spawn);
        let plugin = Arc::new(LoggingPlugin::new(
            writer.clone(),
            &cfg,
            metrics.clone(),
            otel,
        ));
        Self {
            config: cfg,
            store,
            writer,
            metrics,
            plugin,
        }
    }

    /// Register the plugin on the engine (LLM and MCP hooks).
    pub fn register(&self, engine: &Engine) {
        engine.add_plugin(self.plugin.clone());
        engine.add_mcp_plugin(self.plugin.clone());
    }

    /// Committed log rows, for live views. `None` when logging is off.
    pub fn subscribe(&self) -> Option<broadcast::Receiver<LogEvent>> {
        self.writer.as_ref().map(LogWriter::subscribe)
    }

    pub fn dropped(&self) -> u64 {
        self.writer.as_ref().map(LogWriter::dropped).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests;
