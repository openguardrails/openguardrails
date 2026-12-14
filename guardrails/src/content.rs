//! Text extraction per phase (with conversation-turn selection) and write-back
//! of redacted text into requests, responses, tool arguments and tool results.

use ogr_schemas::{ChatRequest, ChatResponse, McpToolResult, MessageContent, Role};
use serde_json::Value;

use crate::config::RuleConfig;

/// Where a segment came from (for write-back after redaction).
#[derive(Debug, Clone, PartialEq)]
pub enum Loc {
    /// Free text (API test, hook prompt).
    Plain,
    /// `messages[msg].content` (string) or `content[part].text`.
    Message { msg: usize, part: Option<usize> },
    /// `messages[msg].tool_calls[call].function.arguments`.
    MessageToolArgs { msg: usize, call: usize },
    /// `choices[choice].message.content`.
    Choice { choice: usize },
    /// `choices[choice].message.tool_calls[call].function.arguments`.
    ChoiceToolArgs { choice: usize, call: usize },
    /// A string leaf inside a JSON value (tool arguments / tool input).
    Json(Vec<PathElem>),
    /// `content[part].text` of an MCP tool result.
    ResultPart(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum PathElem {
    Key(String),
    Index(usize),
}

/// One unit of text that providers inspect.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub text: String,
    /// Conversation turn (0 = oldest). Output / tool segments use 0.
    pub turn: usize,
    pub loc: Loc,
    pub changed: bool,
}

impl Segment {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            turn: 0,
            loc: Loc::Plain,
            changed: false,
        }
    }
}

/// A rule's view of the segments: `(global index, text)` pairs.
#[derive(Debug, Clone, Default)]
pub struct TextView<'a> {
    pub items: Vec<(usize, &'a str)>,
}

impl<'a> TextView<'a> {
    pub fn all(segments: &'a [Segment]) -> Self {
        Self::select(segments, |_| true)
    }

    pub fn select(segments: &'a [Segment], keep: impl Fn(&Segment) -> bool) -> Self {
        Self {
            items: segments
                .iter()
                .enumerate()
                .filter(|(_, s)| keep(s) && !s.text.is_empty())
                .map(|(i, s)| (i, s.text.as_str()))
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Concatenated text (bundled judge input).
    pub fn joined(&self) -> String {
        self.items
            .iter()
            .map(|(_, t)| *t)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Split into one view per turn (`per_turn` evaluation).
    pub fn per_turn(&self, segments: &[Segment]) -> Vec<TextView<'a>> {
        let mut out: Vec<(usize, TextView<'a>)> = Vec::new();
        for &(i, t) in &self.items {
            let turn = segments[i].turn;
            match out.iter_mut().find(|(k, _)| *k == turn) {
                Some((_, v)) => v.items.push((i, t)),
                None => out.push((
                    turn,
                    TextView {
                        items: vec![(i, t)],
                    },
                )),
            }
        }
        out.into_iter().map(|(_, v)| v).collect()
    }
}

// ------------------------------------------------------------------ LLM input

/// Every text-bearing part of the conversation, each tagged with its turn.
/// Turns: every message before the current input is its own turn; the
/// current input (trailing messages after the last assistant message) is
/// the final turn.
pub fn request_segments(req: &ChatRequest) -> Vec<Segment> {
    let current_start = current_input_start(req);
    let mut out = Vec::new();
    for (mi, m) in req.messages.iter().enumerate() {
        let turn = mi.min(current_start);
        out.extend(message_segments(m, mi, turn));
    }
    out
}

pub fn message_segments(m: &ogr_schemas::ChatMessage, mi: usize, turn: usize) -> Vec<Segment> {
    let mut out = Vec::new();
    match &m.content {
        Some(MessageContent::Text(t)) => out.push(Segment {
            text: t.clone(),
            turn,
            loc: Loc::Message {
                msg: mi,
                part: None,
            },
            changed: false,
        }),
        Some(MessageContent::Parts(parts)) => {
            for (pi, p) in parts.iter().enumerate() {
                if let Some(t) = &p.text {
                    out.push(Segment {
                        text: t.clone(),
                        turn,
                        loc: Loc::Message {
                            msg: mi,
                            part: Some(pi),
                        },
                        changed: false,
                    });
                }
            }
        }
        None => {}
    }
    if let Some(calls) = &m.tool_calls {
        for (ci, c) in calls.iter().enumerate() {
            if let Some(a) = &c.function.arguments {
                out.push(Segment {
                    text: a.clone(),
                    turn,
                    loc: Loc::MessageToolArgs { msg: mi, call: ci },
                    changed: false,
                });
            }
        }
    }
    out
}

fn current_input_start(req: &ChatRequest) -> usize {
    let n = req.messages.len();
    if n == 0 {
        return 0;
    }
    match req.messages.iter().rposition(|m| m.role == Role::Assistant) {
        Some(i) if i + 1 < n => i + 1,
        Some(i) => i,
        None => 0,
    }
}

/// Which turns a rule sends (Bifrost `send_all_conversation_turns` /
/// `max_turns_to_send`). Returns the lowest turn index included.
pub fn first_selected_turn(rule: &RuleConfig, segments: &[Segment]) -> usize {
    let last_turn = segments.iter().map(|s| s.turn).max().unwrap_or(0);
    let limit = match (rule.send_all_conversation_turns, rule.max_turns_to_send) {
        (Some(true), _) => None,
        (Some(false), n) => Some(n.unwrap_or(0) as usize),
        // Legacy: 0 / unset sends all, positive limits history.
        (None, None) | (None, Some(0)) => None,
        (None, Some(n)) => Some(n as usize),
    };
    match limit {
        None => 0,
        Some(n) => last_turn.saturating_sub(n),
    }
}

pub fn write_back_request(req: &mut ChatRequest, segments: &[Segment]) {
    for s in segments.iter().filter(|s| s.changed) {
        match &s.loc {
            Loc::Message { msg, part } => {
                let Some(m) = req.messages.get_mut(*msg) else {
                    continue;
                };
                match (part, &mut m.content) {
                    (None, Some(MessageContent::Text(t))) => *t = s.text.clone(),
                    (Some(pi), Some(MessageContent::Parts(parts))) => {
                        if let Some(p) = parts.get_mut(*pi) {
                            p.text = Some(s.text.clone());
                        }
                    }
                    _ => {}
                }
            }
            Loc::MessageToolArgs { msg, call } => {
                if let Some(c) = req
                    .messages
                    .get_mut(*msg)
                    .and_then(|m| m.tool_calls.as_mut())
                    .and_then(|c| c.get_mut(*call))
                {
                    c.function.arguments = Some(s.text.clone());
                }
            }
            _ => {}
        }
    }
}

// ----------------------------------------------------------------- LLM output

pub fn response_segments(resp: &ChatResponse) -> Vec<Segment> {
    let mut out = Vec::new();
    for (ci, c) in resp.choices.iter().enumerate() {
        let t = c.message.text_content();
        if !t.is_empty() {
            out.push(Segment {
                text: t,
                turn: 0,
                loc: Loc::Choice { choice: ci },
                changed: false,
            });
        }
        if let Some(calls) = &c.message.tool_calls {
            for (k, tc) in calls.iter().enumerate() {
                if let Some(a) = &tc.function.arguments {
                    out.push(Segment {
                        text: a.clone(),
                        turn: 0,
                        loc: Loc::ChoiceToolArgs {
                            choice: ci,
                            call: k,
                        },
                        changed: false,
                    });
                }
            }
        }
    }
    out
}

pub fn write_back_response(resp: &mut ChatResponse, segments: &[Segment]) {
    for s in segments.iter().filter(|s| s.changed) {
        match &s.loc {
            Loc::Choice { choice } => {
                if let Some(c) = resp.choices.get_mut(*choice) {
                    c.message.content = Some(MessageContent::Text(s.text.clone()));
                }
            }
            Loc::ChoiceToolArgs { choice, call } => {
                if let Some(tc) = resp
                    .choices
                    .get_mut(*choice)
                    .and_then(|c| c.message.tool_calls.as_mut())
                    .and_then(|c| c.get_mut(*call))
                {
                    tc.function.arguments = Some(s.text.clone());
                }
            }
            _ => {}
        }
    }
}

/// Tool calls a model response proposes (`(name, parsed arguments)`), so
/// `agent-action` profiles can judge them on LLM output.
pub fn proposed_tool_calls(resp: &ChatResponse) -> Vec<(String, Value)> {
    resp.choices
        .iter()
        .flat_map(|c| c.message.tool_calls.iter().flatten())
        .filter_map(|tc| {
            let name = tc.function.name.clone()?;
            let args = tc
                .function
                .arguments
                .as_deref()
                .and_then(|a| serde_json::from_str(a).ok())
                .unwrap_or(Value::Null);
            Some((name, args))
        })
        .collect()
}

// ----------------------------------------------------------------- JSON / MCP

/// Every string leaf of a JSON value (tool arguments / agent tool input).
pub fn json_segments(v: &Value) -> Vec<Segment> {
    let mut out = Vec::new();
    walk(v, &mut Vec::new(), &mut out);
    out
}

fn walk(v: &Value, path: &mut Vec<PathElem>, out: &mut Vec<Segment>) {
    match v {
        Value::String(s) => out.push(Segment {
            text: s.clone(),
            turn: 0,
            loc: Loc::Json(path.clone()),
            changed: false,
        }),
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                path.push(PathElem::Index(i));
                walk(x, path, out);
                path.pop();
            }
        }
        Value::Object(o) => {
            for (k, x) in o {
                path.push(PathElem::Key(k.clone()));
                walk(x, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

pub fn write_back_json(v: &mut Value, segments: &[Segment]) {
    for s in segments.iter().filter(|s| s.changed) {
        let Loc::Json(path) = &s.loc else { continue };
        let pointer: String = path
            .iter()
            .map(|p| match p {
                PathElem::Key(k) => format!("/{}", k.replace('~', "~0").replace('/', "~1")),
                PathElem::Index(i) => format!("/{i}"),
            })
            .collect();
        if let Some(slot) = v.pointer_mut(&pointer) {
            *slot = Value::String(s.text.clone());
        }
    }
}

pub fn mcp_result_segments(r: &McpToolResult) -> Vec<Segment> {
    let mut segments: Vec<_> = r
        .content
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            p.get("text").and_then(Value::as_str).map(|t| Segment {
                text: t.to_string(),
                turn: 0,
                loc: Loc::ResultPart(i),
                changed: false,
            })
        })
        .collect();
    if let Some(v) = &r.structured_content {
        segments.extend(json_segments(v));
    }
    segments
}

pub fn write_back_mcp_result(r: &mut McpToolResult, segments: &[Segment]) {
    if let Some(v) = &mut r.structured_content {
        write_back_json(v, segments);
    }
    for s in segments.iter().filter(|s| s.changed) {
        if let Loc::ResultPart(i) = s.loc
            && let Some(Value::Object(o)) = r.content.get_mut(i)
        {
            o.insert("text".into(), Value::String(s.text.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::ChatMessage;
    use serde_json::json;

    fn req() -> ChatRequest {
        serde_json::from_value(json!({
            "model": "openai/gpt-4o",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": "a1", "tool_calls": [
                    {"id": "t", "type": "function", "function": {"name": "bash", "arguments": "{\"cmd\":\"ls\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "t", "content": "out"},
                {"role": "user", "content": [{"type": "text", "text": "q2"}]}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn turns_and_selection() {
        let r = req();
        let segs = request_segments(&r);
        let turns: Vec<_> = segs.iter().map(|s| (s.text.as_str(), s.turn)).collect();
        assert_eq!(
            turns,
            vec![
                ("sys", 0),
                ("q1", 1),
                ("a1", 2),
                ("{\"cmd\":\"ls\"}", 2),
                ("out", 3),
                ("q2", 3)
            ]
        );
        let mut rule = RuleConfig::default();
        assert_eq!(first_selected_turn(&rule, &segs), 0);
        rule.send_all_conversation_turns = Some(false);
        rule.max_turns_to_send = Some(0);
        assert_eq!(first_selected_turn(&rule, &segs), 3);
        rule.max_turns_to_send = Some(1);
        assert_eq!(first_selected_turn(&rule, &segs), 2);
        rule.send_all_conversation_turns = None;
        rule.max_turns_to_send = Some(2);
        assert_eq!(first_selected_turn(&rule, &segs), 1);
        let view = TextView::select(&segs, |s| s.turn >= 3);
        assert_eq!(view.joined(), "out\nq2");
        assert_eq!(TextView::all(&segs).per_turn(&segs).len(), 4);
    }

    #[test]
    fn write_back_roundtrip() {
        let mut r = req();
        let mut segs = request_segments(&r);
        segs[5].text = "[X]".into();
        segs[5].changed = true;
        segs[3].text = "{\"cmd\":\"[Y]\"}".into();
        segs[3].changed = true;
        write_back_request(&mut r, &segs);
        assert_eq!(r.messages[4].text_content(), "[X]");
        assert_eq!(
            r.messages[2].tool_calls.as_ref().unwrap()[0]
                .function
                .arguments
                .as_deref(),
            Some("{\"cmd\":\"[Y]\"}")
        );

        let mut v = json!({"a": ["x", {"b": "y"}], "n": 1});
        let mut segs = json_segments(&v);
        assert_eq!(segs.len(), 2);
        segs[1].text = "z".into();
        segs[1].changed = true;
        write_back_json(&mut v, &segs);
        assert_eq!(v, json!({"a": ["x", {"b": "z"}], "n": 1}));

        let mut resp = ChatResponse {
            choices: vec![ogr_schemas::Choice {
                message: ChatMessage::text(Role::Assistant, "hello"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut segs = response_segments(&resp);
        segs[0].text = "bye".into();
        segs[0].changed = true;
        write_back_response(&mut resp, &segs);
        assert_eq!(resp.choices[0].message.text_content(), "bye");
    }
}
