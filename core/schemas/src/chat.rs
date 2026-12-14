use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// OpenAI-compatible chat completion request (canonical form).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    /// Fallback models (`provider/model`) tried in order when the primary fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallbacks: Option<Vec<String>>,
    /// All other parameters (temperature, max_tokens, tool_choice, response_format, …).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ChatRequest {
    pub fn is_stream(&self) -> bool {
        self.stream.unwrap_or(false)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Reasoning text some providers return (`reasoning_content`, `reasoning`).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ChatMessage {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(MessageContent::Text(text.into())),
            ..Default::default()
        }
    }

    /// Concatenated plain text of the message content (text parts only).
    pub fn text_content(&self) -> String {
        self.content
            .as_ref()
            .map(|c| c.to_text())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    Developer,
    #[default]
    User,
    Assistant,
    Tool,
    Function,
}

/// Message content: either a plain string or an array of typed parts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl MessageContent {
    pub fn to_text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|p| p.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// One content part (`{"type":"text","text":...}`, `{"type":"image_url",...}`, …).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Tool {
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<FunctionDef>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn function_type() -> String {
    "function".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FunctionDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FunctionCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// JSON-encoded arguments string (may be partial in stream deltas).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Non-streaming chat completion response.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChatResponse {
    #[serde(default)]
    pub id: String,
    #[serde(default = "chat_completion_object")]
    pub object: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub model: String,
    pub choices: Vec<Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn chat_completion_object() -> String {
    "chat.completion".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Choice {
    #[serde(default)]
    pub index: u32,
    pub message: ChatMessage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One streaming chunk (`chat.completion.chunk`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChatChunk {
    #[serde(default)]
    pub id: String,
    #[serde(default = "chat_chunk_object")]
    pub object: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub choices: Vec<ChunkChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
    /// The upstream's original SSE `data:` payload this chunk was parsed from,
    /// when it is already OpenAI chat-chunk JSON. Lets an OpenAI-shaped client
    /// get the upstream bytes verbatim instead of a re-serialization. Anything
    /// that changes the chunk must clear it (the engine does so for
    /// transforming plugins).
    #[serde(skip)]
    pub raw: Option<String>,
}

fn chat_chunk_object() -> String {
    "chat.completion.chunk".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChunkChoice {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub delta: Delta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Delta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Folds streaming chunks into a complete [`ChatResponse`]. Used by logging,
/// guardrails (output phase) and stream-to-nonstream conversion.
#[derive(Debug, Default, Clone)]
pub struct ChunkAccumulator {
    resp: ChatResponse,
}

impl ChunkAccumulator {
    pub fn push(&mut self, chunk: &ChatChunk) {
        if self.resp.id.is_empty() {
            self.resp.id = chunk.id.clone();
            self.resp.created = chunk.created;
            self.resp.model = chunk.model.clone();
        }
        if let Some(u) = &chunk.usage {
            self.resp.usage = Some(u.clone());
        }
        for c in &chunk.choices {
            let idx = c.index as usize;
            while self.resp.choices.len() <= idx {
                let i = self.resp.choices.len() as u32;
                self.resp.choices.push(Choice {
                    index: i,
                    message: ChatMessage {
                        role: Role::Assistant,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let choice = &mut self.resp.choices[idx];
            if let Some(text) = &c.delta.content {
                match &mut choice.message.content {
                    Some(MessageContent::Text(s)) => s.push_str(text),
                    _ => choice.message.content = Some(MessageContent::Text(text.clone())),
                }
            }
            for (k, v) in &c.delta.extra {
                if let Some(s) = v.as_str() {
                    let entry = choice
                        .message
                        .extra
                        .entry(k.clone())
                        .or_insert_with(|| Value::String(String::new()));
                    if let Value::String(acc) = entry {
                        acc.push_str(s);
                    }
                }
            }
            if let Some(tcs) = &c.delta.tool_calls {
                let calls = choice.message.tool_calls.get_or_insert_with(Vec::new);
                for tc in tcs {
                    let i = tc.index.unwrap_or(calls.len() as u32) as usize;
                    while calls.len() <= i {
                        calls.push(ToolCall {
                            index: Some(calls.len() as u32),
                            kind: Some("function".into()),
                            ..Default::default()
                        });
                    }
                    let slot = &mut calls[i];
                    if tc.id.is_some() {
                        slot.id = tc.id.clone();
                    }
                    if let Some(n) = &tc.function.name {
                        slot.function.name = Some(n.clone());
                    }
                    if let Some(a) = &tc.function.arguments {
                        slot.function
                            .arguments
                            .get_or_insert_with(String::new)
                            .push_str(a);
                    }
                }
            }
            if c.finish_reason.is_some() {
                choice.finish_reason = c.finish_reason.clone();
            }
        }
    }

    pub fn finish(self) -> ChatResponse {
        let mut r = self.resp;
        r.object = "chat.completion".into();
        for c in &mut r.choices {
            if let Some(tcs) = &mut c.message.tool_calls {
                for tc in tcs {
                    tc.index = None;
                }
            }
        }
        r
    }

    pub fn snapshot(&self) -> ChatResponse {
        self.clone().finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_roundtrips_unknown_fields() {
        let v = json!({"model":"m","messages":[{"role":"user","content":"hi"}],"temperature":0.2,"stream":true});
        let r: ChatRequest = serde_json::from_value(v.clone()).unwrap();
        assert!(r.is_stream());
        assert_eq!(r.extra["temperature"], json!(0.2));
        assert_eq!(serde_json::to_value(&r).unwrap(), v);
    }

    #[test]
    fn accumulates_text_and_tool_calls() {
        let chunks = [
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"}}]}),
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"content":"lo"}}]}),
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t1","type":"function","function":{"name":"bash","arguments":"{\"cmd\":"}}]}}]}),
            json!({"id":"c1","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]},"finish_reason":"tool_calls"}]}),
        ];
        let mut acc = ChunkAccumulator::default();
        for c in chunks {
            acc.push(&serde_json::from_value(c).unwrap());
        }
        let r = acc.finish();
        assert_eq!(r.choices[0].message.text_content(), "Hello");
        let tc = &r.choices[0].message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.function.name.as_deref(), Some("bash"));
        assert_eq!(tc.function.arguments.as_deref(), Some("{\"cmd\":\"ls\"}"));
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
    }
}
