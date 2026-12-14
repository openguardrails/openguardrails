use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One Agent Gateway (A2A) operation passing through the gateway (Bifrost
/// `BifrostA2ARequest`). The transport binding (JSON-RPC or HTTP+JSON) is
/// already normalized: `params` is the A2A v1 request object as it appears in a
/// JSON-RPC `params` field, e.g. `{"message": {...}}` for `SendMessage`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct A2aRequest {
    /// Registered agent name (the gateway route name).
    pub agent_name: String,
    /// A2A v1 operation name: `SendMessage`, `SendStreamingMessage`, `GetTask`,
    /// `ListTasks`, `CancelTask`, `SubscribeToTask`, push-config operations,
    /// `GetExtendedAgentCard`, or `GetAgentCard` for discovery.
    pub operation: String,
    /// Operation params (A2A v1 JSON field names).
    #[serde(default)]
    pub params: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

impl A2aRequest {
    /// Whether the operation returns a server-sent event stream.
    pub fn is_streaming(&self) -> bool {
        matches!(
            self.operation.as_str(),
            "SendStreamingMessage" | "SubscribeToTask"
        )
    }

    /// Concatenated text parts of the outgoing message (`params.message.parts[].text`),
    /// for guardrails that inspect what a caller asks an agent.
    pub fn message_text(&self) -> String {
        self.params
            .pointer("/message/parts")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn streaming_and_text() {
        let r = A2aRequest {
            operation: "SendStreamingMessage".into(),
            params: json!({"message": {"parts": [{"text": "a"}, {"data": {}}, {"text": "b"}]}}),
            ..Default::default()
        };
        assert!(r.is_streaming());
        assert_eq!(r.message_text(), "a\nb");
    }
}
