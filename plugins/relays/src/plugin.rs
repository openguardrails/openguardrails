//! Relay hook surface (Bifrost `schemas.RelayPlugin`): pre-hooks run in
//! registration order once the route is matched and may refuse the call before
//! anything reaches the upstream (governance, guardrails); post-hooks run in
//! reverse order once the reply (or the stream) has ended.

use std::collections::HashMap;
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use ogr_schemas::OgrError;
use serde_json::Value;

use crate::usage::RelayUsage;

/// Per-call context shared by the relay and its plugins.
#[derive(Debug, Clone)]
pub struct RelayContext {
    pub request_id: String,
    pub started_at: Instant,
    /// Virtual key value presented by the caller (`x-ogr-vk`, `Authorization: Bearer sk-ogr-…`).
    pub virtual_key: Option<String>,
    /// Resolved by governance.
    pub virtual_key_id: Option<String>,
    pub virtual_key_name: Option<String>,
    pub team_id: Option<String>,
    pub customer_id: Option<String>,
    /// Limits a relay call answers to, recorded on its log row.
    pub budget_ids: Vec<String>,
    pub rate_limit_ids: Vec<String>,
    /// Lower-cased gateway headers (`x-ogr-*`), which are never forwarded.
    pub gateway_headers: HashMap<String, String>,
    /// Free-form values plugins attach for each other.
    pub values: HashMap<String, Value>,
}

impl RelayContext {
    pub fn new(request_id: String, virtual_key: Option<String>) -> Self {
        Self {
            request_id,
            started_at: Instant::now(),
            virtual_key,
            virtual_key_id: None,
            virtual_key_name: None,
            team_id: None,
            customer_id: None,
            budget_ids: Vec::new(),
            rate_limit_ids: Vec::new(),
            gateway_headers: HashMap::new(),
            values: HashMap::new(),
        }
    }
}

/// One relay call as plugins see it: the route is already matched.
#[derive(Debug, Clone)]
pub struct RelayRequest {
    pub relay_name: String,
    pub method: String,
    /// Decoded path below the relay, rooted (`/v1/search`).
    pub path: String,
    pub raw_query: String,
    /// Lower-cased caller headers, credentials and gateway headers stripped.
    pub headers: HashMap<String, String>,
    pub body: Bytes,
    pub model: String,
    pub route_path: Option<String>,
    pub route_index: Option<usize>,
    pub route_headers: HashMap<String, String>,
    pub billable: bool,
    pub streams: bool,
}

/// What post-hooks receive once the reply has ended.
#[derive(Debug, Clone, Default)]
pub struct RelayResponse {
    pub relay_name: String,
    pub status_code: u16,
    pub headers: Vec<(String, String)>,
    /// Buffered replies: the whole body. Streams: a bounded prefix when content logging is on.
    pub body: Bytes,
    pub streamed: bool,
    /// The caller hung up before a stream ended.
    pub cancelled: bool,
    pub bytes_out: i64,
    pub latency_ms: f64,
    pub upstream_latency_ms: Option<f64>,
    /// Set when the call is counted: a billable route answered 2xx.
    pub usage: Option<RelayUsage>,
}

pub enum RelayPreOutcome {
    Continue,
    /// Answer without calling the upstream.
    ShortCircuit(RelayResponse),
    /// Refuse the call (access denied, budget exhausted, guardrail block).
    Deny(OgrError),
}

#[async_trait]
pub trait RelayPlugin: Send + Sync {
    fn name(&self) -> &str;

    async fn pre_relay_hook(
        &self,
        _ctx: &mut RelayContext,
        _req: &mut RelayRequest,
    ) -> anyhow::Result<RelayPreOutcome> {
        Ok(RelayPreOutcome::Continue)
    }

    /// `resp` is `None` when the upstream was never reached (refusal, transport error).
    async fn post_relay_hook(
        &self,
        _ctx: &mut RelayContext,
        _req: &RelayRequest,
        _resp: Option<&RelayResponse>,
        _err: Option<&OgrError>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}
