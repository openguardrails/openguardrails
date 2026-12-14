//! Log entry types (Bifrost `framework/logstore/tables.go`: `Log`, `MCPToolLog`,
//! `SearchFilters`, `PaginationOptions`, `SearchResult`, `SearchStats`).
//!
//! The JSON shape of [`Log`] and [`McpToolLog`] matches what Bifrost's API
//! returns (field names, omitempty rules), so the forked Console renders it
//! unchanged.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Log row status values.
pub const STATUS_PROCESSING: &str = "processing";
pub const STATUS_SUCCESS: &str = "success";
pub const STATUS_ERROR: &str = "error";
pub const STATUS_CANCELLED: &str = "cancelled";

/// One LLM request log row.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Log {
    pub id: String,
    pub parent_request_id: Option<String>,
    pub timestamp: DateTime<Utc>,
    /// Request type (`chat_completion`, `chat_completion_stream`, `embedding`, …).
    pub object: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default)]
    pub number_of_retries: i64,
    #[serde(default)]
    pub fallback_index: i64,
    #[serde(default)]
    pub selected_key_id: String,
    #[serde(default)]
    pub selected_key_name: String,
    pub virtual_key_id: Option<String>,
    pub virtual_key_name: Option<String>,
    pub routing_rule_id: Option<String>,
    pub routing_rule_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_router_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_router_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complexity_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complexity_mechanism: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complexity_score: Option<f64>,
    /// One routing decision per line: `[unix ms] [engine] [level] - message`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_engine_logs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub team_id: Option<String>,
    pub team_name: Option<String>,
    pub customer_id: Option<String>,
    pub customer_name: Option<String>,
    pub business_unit_id: Option<String>,
    pub business_unit_name: Option<String>,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_engines_used: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_names: Option<Vec<String>>,

    // Content (JSON; dropped when content logging is disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_history: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_message: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_summary: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_debug: Option<Value>,
    /// Guardrail results (`{judge_calls, detections, interventions}`), written by
    /// the guardrails plugin via `Context::values["guardrail_debug"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardrail_debug: Option<Value>,

    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_details: Option<Value>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub raw_request: String,
    #[serde(default)]
    pub raw_response: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default)]
    pub is_large_payload_request: bool,
    #[serde(default)]
    pub is_large_payload_response: bool,
    #[serde(default)]
    pub content_hidden: bool,
    pub created_at: DateTime<Utc>,

    // Aggregates over fallback children (roots_only list responses).
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub child_count: i64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub children_cost: f64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub children_tokens: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

impl Log {
    /// Token counts denormalized from `token_usage` for aggregation.
    pub fn token_counts(&self) -> TokenCounts {
        TokenCounts::from_usage(self.token_usage.as_ref())
    }
}

/// Prompt/completion/total/cached-read token counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub prompt: i64,
    pub completion: i64,
    pub total: i64,
    pub cached_read: i64,
}

impl TokenCounts {
    /// Read counts from an OpenAI-shaped usage object (`prompt_tokens`, …,
    /// `prompt_tokens_details.cached_tokens` or `.cached_read_tokens`).
    pub fn from_usage(usage: Option<&Value>) -> Self {
        let Some(u) = usage else {
            return Self::default();
        };
        let n = |p: &str| u.pointer(p).and_then(Value::as_i64).unwrap_or(0);
        let prompt = n("/prompt_tokens");
        let completion = n("/completion_tokens");
        let mut total = n("/total_tokens");
        if total == 0 {
            total = prompt + completion;
        }
        let cached_read = u
            .pointer("/prompt_tokens_details/cached_read_tokens")
            .or_else(|| u.pointer("/prompt_tokens_details/cached_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        Self {
            prompt,
            completion,
            total,
            cached_read,
        }
    }
}

/// One MCP tool execution log row (Bifrost `MCPToolLog`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpToolLog {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_label: String,
    pub virtual_key_id: Option<String>,
    pub virtual_key_name: Option<String>,
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_name: Option<String>,
    pub customer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_name: Option<String>,
    pub business_unit_id: Option<String>,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    pub created_at: DateTime<Utc>,
}

/// Search filters for LLM logs (subset of Bifrost `SearchFilters` that this
/// gateway records; unknown filters are ignored by the HTTP layer).
#[derive(Debug, Clone, Default)]
pub struct SearchFilters {
    pub providers: Vec<String>,
    pub models: Vec<String>,
    pub aliases: Vec<String>,
    pub status: Vec<String>,
    pub objects: Vec<String>,
    pub parent_request_id: Option<String>,
    pub selected_key_ids: Vec<String>,
    pub virtual_key_ids: Vec<String>,
    pub routing_rule_ids: Vec<String>,
    pub model_router_ids: Vec<String>,
    pub complexity_tiers: Vec<String>,
    pub complexity_mechanisms: Vec<String>,
    pub team_ids: Vec<String>,
    pub customer_ids: Vec<String>,
    pub user_ids: Vec<String>,
    pub business_unit_ids: Vec<String>,
    pub project_ids: Vec<String>,
    pub stop_reasons: Vec<String>,
    pub tool_call_names: Vec<String>,
    pub apps: Vec<String>,
    pub user_agents: Vec<String>,
    pub session_id: Option<String>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub min_latency: Option<f64>,
    pub max_latency: Option<f64>,
    pub min_tokens: Option<i64>,
    pub max_tokens: Option<i64>,
    pub min_cost: Option<f64>,
    pub max_cost: Option<f64>,
    pub missing_cost_only: bool,
    /// `blocked` (guardrail interventions) and/or `detected` (detections).
    pub guardrail_outcomes: Vec<String>,
    pub content_search: Option<String>,
    pub request_id: Option<String>,
    /// Hide fallback-child rows (rows with a parent_request_id).
    pub roots_only: bool,
    /// `metadata_<key>=v1,v2` filters: any value per key, every key.
    pub metadata: Vec<(String, Vec<String>)>,
}

/// Filters for MCP tool logs.
#[derive(Debug, Clone, Default)]
pub struct McpSearchFilters {
    pub tool_names: Vec<String>,
    pub server_labels: Vec<String>,
    pub status: Vec<String>,
    pub virtual_key_ids: Vec<String>,
    pub llm_request_ids: Vec<String>,
    pub user_ids: Vec<String>,
    pub team_ids: Vec<String>,
    pub customer_ids: Vec<String>,
    pub business_unit_ids: Vec<String>,
    pub project_ids: Vec<String>,
    pub apps: Vec<String>,
    pub user_agents: Vec<String>,
    pub session_id: Option<String>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub min_latency: Option<f64>,
    pub max_latency: Option<f64>,
    pub content_search: Option<String>,
}

/// Pagination (Bifrost `PaginationOptions`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Pagination {
    pub limit: i64,
    pub offset: i64,
    /// `timestamp`, `latency`, `tokens`, `cost`.
    pub sort_by: String,
    /// `asc` or `desc`.
    pub order: String,
    pub total_count: i64,
}

impl Default for Pagination {
    fn default() -> Self {
        Self {
            limit: 50,
            offset: 0,
            sort_by: "timestamp".into(),
            order: "desc".into(),
            total_count: 0,
        }
    }
}

/// Aggregate statistics (Bifrost `SearchStats`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SearchStats {
    pub total_requests: i64,
    pub success_rate: f64,
    pub user_facing_success_rate: f64,
    pub user_facing_total_requests: i64,
    pub average_latency: f64,
    pub total_tokens: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_cost: f64,
}

/// `GET /api/logs` response.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SearchResult {
    pub logs: Vec<Log>,
    pub pagination: Pagination,
    pub stats: SearchStats,
    pub has_logs: bool,
}

/// `GET /api/mcp-logs` response.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpSearchResult {
    pub logs: Vec<McpToolLog>,
    pub pagination: Pagination,
    pub has_logs: bool,
}

/// MCP tool log statistics (Bifrost `MCPToolLogStats`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpStats {
    pub total_executions: i64,
    pub success_count: i64,
    pub error_count: i64,
    pub cancelled_count: i64,
    pub success_rate: f64,
    pub average_latency: f64,
    pub total_cost: f64,
}
