//! The evaluate call (`POST /api/guardrails/evaluate`): whoever sits between
//! an agent and the world (a hook, a plugin, an SDK, another gateway) says
//! what it sees and gets back what to do. See [`crate::evaluate`].
//!
//! `apply_to` says what is being looked at:
//! - `input`: a user prompt / messages before the model
//! - `output`: what the model answered
//! - `tool_call`: an agent proposal, regardless of the tool name
//! - `tool_result`: after a tool ran
//! - `mcp_tool_call` / `mcp_tool_result`: a call to an MCP server's tool and
//!   what it returned, as an MCP proxy sees them

use std::collections::HashMap;

use ogr_schemas::{ChatMessage, ChatRequest, ChatResponse, Choice, Role, split_model};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cel::{AgentCallMeta, CelVars, Identity};
use crate::config::{Phase, Target};
use crate::content::{self, Segment};
use crate::decision::{Decision, RuleResult};
use crate::engine::{EvalOutcome, Evaluation, GuardrailEngine};
use crate::policy::Enforced;
use crate::providers::ToolCallRef;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    #[default]
    ToolCall,
    ToolResult,
    Input,
    Output,
    McpToolCall,
    McpToolResult,
}

impl AgentPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::Input => "input",
            Self::Output => "output",
            Self::McpToolCall => "mcp_tool_call",
            Self::McpToolResult => "mcp_tool_result",
        }
    }

    fn mcp(self) -> bool {
        matches!(self, Self::McpToolCall | Self::McpToolResult)
    }
}

/// Request body of `POST /api/guardrails/evaluate` (snake_case and camelCase accepted).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentEvalRequest {
    /// `claude-code`, `codex`, `sdk`, `edge`, …
    #[serde(default)]
    pub surface: String,
    /// What is being looked at (`apply_to`; `phase` is its former name).
    #[serde(default = "default_phase", alias = "apply_to", alias = "applyTo")]
    pub phase: AgentPhase,
    #[serde(default, alias = "toolName")]
    pub tool_name: Option<String>,
    /// The MCP server of the tool (`mcp_tool_call` / `mcp_tool_result`), when
    /// the tool name is not of the form `mcp__server__tool`.
    #[serde(default, alias = "mcpServer", alias = "mcp_client")]
    pub mcp_server: Option<String>,
    #[serde(default, alias = "toolInput")]
    pub tool_input: Option<Value>,
    #[serde(default, alias = "toolResponse", alias = "tool_result")]
    pub tool_response: Option<Value>,
    #[serde(default, alias = "sessionId", alias = "session_id")]
    pub session: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Agent name (defaults to the surface).
    #[serde(default)]
    pub agent: Option<String>,
    /// Conversation for `input` / `output` phases.
    #[serde(default)]
    pub messages: Option<Vec<ChatMessage>>,
    /// Single prompt (input) or model text (output).
    #[serde(default, alias = "prompt")]
    pub content: Option<String>,
    /// `provider/model` for LLM-phase CEL variables.
    #[serde(default)]
    pub model: Option<String>,
    /// Identity for CEL (`headers`, `virtual_key`, `team`, `customer`, `user`).
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub team: Option<String>,
    #[serde(default)]
    pub customer: Option<String>,
    #[serde(default, alias = "virtualKey")]
    pub virtual_key: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

fn default_phase() -> AgentPhase {
    AgentPhase::ToolCall
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentEvalResponse {
    /// What to do: `allow`, `redact`, `soft_block` or `hard_block`.
    #[serde(default)]
    pub action: Enforced,
    /// The same as `action`, under its former name.
    pub decision: Decision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub results: Vec<RuleResult>,
    /// Redacted tool input (when `decision` is `redact` on `tool_call`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_input: Option<Value>,
    /// Redacted tool result / content (when `decision` is `redact`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redaction_mapping: Option<std::collections::BTreeMap<String, String>>,
    /// Placeholder → original value to put back in what comes after (the
    /// model's answer to a redacted request), with [`crate::redact::restore`].
    /// Set by policies that redact with `restore`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<std::collections::BTreeMap<String, String>>,
    pub latency_ms: u64,
}

/// Evaluate an agent event. `outcome` is returned too so callers can log it.
pub async fn evaluate_agent(
    engine: &GuardrailEngine,
    req: AgentEvalRequest,
) -> (AgentEvalResponse, EvalOutcome) {
    let started = std::time::Instant::now();
    let identity = Identity {
        headers: req.headers.clone(),
        virtual_key: req.virtual_key.clone(),
        team: req.team.clone(),
        customer: req.customer.clone(),
        user: req.user.clone(),
        ..Default::default()
    };
    let surface = if req.surface.is_empty() {
        "sdk".to_string()
    } else {
        req.surface.clone()
    };
    let tool_name = req.tool_name.clone().unwrap_or_default();
    let tool_input = req.tool_input.clone().unwrap_or(Value::Object(Map::new()));
    let mut call = ToolCallRef::agent(&tool_name, tool_input.clone());
    if req.phase.mcp() {
        let server = req
            .mcp_server
            .as_deref()
            .or_else(|| call.mcp.as_ref().map(|(c, _)| c.as_str()))
            .unwrap_or_default();
        let tool = call
            .mcp
            .as_ref()
            .map(|(_, t)| t.as_str())
            .unwrap_or(&tool_name);
        call = ToolCallRef::mcp(server, tool, tool_input.clone());
    }
    let meta = AgentCallMeta {
        surface: surface.clone(),
        agent: req.agent.clone().unwrap_or_else(|| surface.clone()),
        session: req.session.clone().unwrap_or_default(),
        cwd: req.cwd.clone().unwrap_or_default(),
        tool_name: tool_name.clone(),
        tool_input: tool_input.clone(),
    };

    // The reported phase chooses the enforcement point, never a name prefix.
    let tool_target = if req.phase.mcp() {
        Target::Mcp
    } else {
        Target::AgentTool
    };
    let tool_matchers = || {
        let vars = if req.phase.mcp() {
            let (c, t) = call.mcp.as_ref().expect("MCP call constructed above");
            CelVars::mcp(&identity, c, t, &tool_input)
        } else {
            CelVars::agent_tool(&identity, &meta)
        };
        vec![(tool_target, vars)]
    };
    let llm_matchers = || {
        let model = req.model.clone().unwrap_or_default();
        let (p, m) = split_model(&model);
        vec![(
            Target::Llm,
            CelVars::llm(&identity, p.unwrap_or(""), m, &Map::new()),
        )]
    };

    // Build content.
    let mut llm_request: Option<ChatRequest> = None;
    let mut llm_response: Option<ChatResponse> = None;
    let mut json_value: Option<Value> = None;
    let (target, phase, matchers, mut segments, calls): (_, _, _, Vec<Segment>, _) = match req.phase
    {
        AgentPhase::ToolCall | AgentPhase::McpToolCall => {
            let segs = content::json_segments(&tool_input);
            json_value = Some(tool_input.clone());
            (
                tool_target,
                Phase::Input,
                tool_matchers(),
                segs,
                vec![call.clone()],
            )
        }
        AgentPhase::ToolResult | AgentPhase::McpToolResult => {
            let resp = req.tool_response.clone().unwrap_or(Value::Null);
            let segs = content::json_segments(&resp);
            json_value = Some(resp);
            (tool_target, Phase::Output, tool_matchers(), segs, vec![])
        }
        AgentPhase::Input => {
            let mut messages = req.messages.clone().unwrap_or_default();
            if let Some(c) = &req.content {
                messages.push(ChatMessage::text(Role::User, c.clone()));
            }
            let r = ChatRequest {
                model: req.model.clone().unwrap_or_default(),
                messages,
                ..Default::default()
            };
            let segs = content::request_segments(&r);
            llm_request = Some(r);
            (Target::Llm, Phase::Input, llm_matchers(), segs, vec![])
        }
        AgentPhase::Output => {
            let text = req.content.clone().or_else(|| {
                req.messages.as_ref().and_then(|m| {
                    m.iter()
                        .rev()
                        .find(|m| m.role == Role::Assistant)
                        .map(|m| m.text_content())
                })
            });
            let resp = ChatResponse {
                choices: vec![Choice {
                    message: ChatMessage::text(Role::Assistant, text.unwrap_or_default()),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let segs = content::response_segments(&resp);
            llm_response = Some(resp);
            (Target::Llm, Phase::Output, llm_matchers(), segs, vec![])
        }
    };

    let outcome = engine
        .evaluate(Evaluation {
            target,
            phase,
            matchers,
            segments: &mut segments,
            tool_calls: calls,
            cwd: req.cwd.clone(),
            request_key: format!(
                "{}:{}:{}",
                req.session.clone().unwrap_or_default(),
                tool_name,
                uuid::Uuid::new_v4()
            ),
            only_rule: None,
            shared_answers: None,
            answer: None,
            origin: Some(crate::findings::Origin {
                surface: surface.clone(),
                agent: req.agent.clone().filter(|a| *a != surface),
                session: req.session.clone(),
                log_id: None,
            }),
        })
        .await;

    let mut resp = AgentEvalResponse {
        action: outcome.decision,
        decision: outcome.decision,
        reason: outcome.reason.clone(),
        results: outcome.results.clone(),
        updated_input: None,
        updated_output: None,
        updated_content: None,
        redaction_mapping: (!outcome.redaction.mapping.is_empty())
            .then(|| outcome.redaction.mapping.clone()),
        restore: (!outcome.redaction.restore.is_empty() && !outcome.decision.is_deny())
            .then(|| outcome.redaction.restore.clone()),
        latency_ms: started.elapsed().as_millis() as u64,
    };
    if outcome.redaction.runtime_changed && !outcome.decision.is_deny() {
        if outcome.decision == Decision::Allow {
            resp.decision = Decision::Redact;
            resp.action = Enforced::Redact;
        }
        match req.phase {
            AgentPhase::ToolCall
            | AgentPhase::ToolResult
            | AgentPhase::McpToolCall
            | AgentPhase::McpToolResult => {
                if let Some(mut v) = json_value {
                    content::write_back_json(&mut v, &segments);
                    if matches!(req.phase, AgentPhase::ToolCall | AgentPhase::McpToolCall) {
                        resp.updated_input = Some(v);
                    } else {
                        resp.updated_output = Some(v);
                    }
                }
            }
            AgentPhase::Input => {
                if let Some(mut r) = llm_request {
                    content::write_back_request(&mut r, &segments);
                    resp.updated_content = r.messages.last().map(|m| m.text_content());
                    resp.updated_output = serde_json::to_value(&r.messages).ok();
                }
            }
            AgentPhase::Output => {
                if let Some(mut r) = llm_response {
                    content::write_back_response(&mut r, &segments);
                    resp.updated_content = r.choices.first().map(|c| c.message.text_content());
                }
            }
        }
    }
    (resp, outcome)
}
