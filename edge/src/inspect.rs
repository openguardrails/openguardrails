//! Prompts in chat apps' own APIs (chatgpt.com, claude.ai, Code Assist):
//! where the new prompt is in a request, and how each app shows a refusal.
//! These requests go to the vendor, not to a model through the gateway, so the
//! guardrails see the prompt here and the vendor gets it only if allowed.

use bytes::Bytes;
use hyper::StatusCode;
use ogr_edge_proto::Inspect;
use serde_json::{Value, json};

/// The strings that make up the new prompt, as JSON pointers.
pub fn prompt_fields(format: Inspect, body: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match format {
        Inspect::Chatgpt => {
            // New messages are under `messages`. The state an anonymous
            // mobile-web session sends nests the whole conversation instead,
            // so there the newest user message is the prompt.
            let mut users = Vec::new();
            match body["messages"].as_array() {
                Some(ms) => users.extend(
                    ms.iter()
                        .enumerate()
                        .filter(|(_, m)| m["author"]["role"] == "user")
                        .map(|(i, m)| (format!("/messages/{i}"), m)),
                ),
                None => user_messages(body, String::new(), 0, &mut users),
            }
            if body["messages"].is_null() {
                users.drain(..users.len().saturating_sub(1));
            }
            for (path, m) in users {
                for (j, p) in m["content"]["parts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    if p.is_string() {
                        out.push(format!("{path}/content/parts/{j}"));
                    }
                }
            }
        }
        Inspect::Claude => {
            if body["prompt"].is_string() {
                out.push("/prompt".into());
            }
            // A title request carries the first prompt.
            if body["message_content"].is_string() {
                out.push("/message_content".into());
            }
            // Pasted text and documents arrive as attachments.
            for (i, a) in body["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if a["extracted_content"].is_string() {
                    out.push(format!("/attachments/{i}/extracted_content"));
                }
            }
        }
        // Protobuf, answered by the gateway, which checks it there.
        Inspect::Cursor => {}
        Inspect::Cloudcode => {
            // The whole conversation is resent; earlier turns were checked.
            let none = Vec::new();
            let contents = body["request"]["contents"].as_array().unwrap_or(&none);
            if let Some((i, c)) = contents
                .iter()
                .enumerate()
                .rev()
                .find(|(_, c)| c["role"] == "user" || c["role"].is_null())
            {
                for (j, p) in c["parts"].as_array().into_iter().flatten().enumerate() {
                    if p["text"].is_string() {
                        out.push(format!("/request/contents/{i}/parts/{j}/text"));
                    }
                }
            }
        }
    }
    out
}

/// ChatGPT user messages anywhere in `v`, in document order.
fn user_messages<'a>(v: &'a Value, path: String, depth: usize, out: &mut Vec<(String, &'a Value)>) {
    if depth > 32 {
        return;
    }
    match v {
        Value::Object(o) => {
            if v["author"]["role"] == "user" && v["content"]["parts"].is_array() {
                out.push((path, v));
                return;
            }
            for (k, x) in o {
                let key = k.replace('~', "~0").replace('/', "~1");
                user_messages(x, format!("{path}/{key}"), depth + 1, out);
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                user_messages(x, format!("{path}/{i}"), depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Form fields that carry a JSON document: ChatGPT's anonymous mobile web
/// sends its conversation as `conversationState`.
const FORM_JSON: &[&str] = &["conversationState"];

/// A request body the prompt is read from and written back to.
pub enum Doc {
    Json(Value),
    /// A form, one of whose fields is JSON.
    Form {
        pairs: Vec<(String, String)>,
        at: usize,
        json: Value,
    },
}

impl Doc {
    pub fn parse(content_type: Option<&str>, bytes: &[u8]) -> Option<Doc> {
        let form = content_type.is_some_and(|c| {
            c.split(';').next().is_some_and(|t| {
                t.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            })
        });
        if !form {
            return serde_json::from_slice(bytes).ok().map(Doc::Json);
        }
        let pairs: Vec<(String, String)> = form_urlencoded::parse(bytes).into_owned().collect();
        let (at, json) = pairs.iter().enumerate().find_map(|(i, (k, v))| {
            FORM_JSON
                .contains(&k.as_str())
                .then(|| serde_json::from_str::<Value>(v).ok())
                .flatten()
                .map(|j| (i, j))
        })?;
        Some(Doc::Form { pairs, at, json })
    }

    pub fn json(&self) -> &Value {
        match self {
            Doc::Json(j) | Doc::Form { json: j, .. } => j,
        }
    }

    pub fn json_mut(&mut self) -> &mut Value {
        match self {
            Doc::Json(j) | Doc::Form { json: j, .. } => j,
        }
    }

    /// The body to send, with the JSON as it now is.
    pub fn encode(&self) -> Bytes {
        match self {
            Doc::Json(j) => Bytes::from(j.to_string()),
            Doc::Form { pairs, at, json } => {
                let mut f = form_urlencoded::Serializer::new(String::new());
                for (i, (k, v)) in pairs.iter().enumerate() {
                    if i == *at {
                        f.append_pair(k, &json.to_string());
                    } else {
                        f.append_pair(k, v);
                    }
                }
                Bytes::from(f.finish())
            }
        }
    }
}

/// The prompt as one text, for the guardrails.
pub fn prompt_text(body: &Value, fields: &[String]) -> String {
    fields
        .iter()
        .filter_map(|f| body.pointer(f).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Put the redacted prompt back. Only possible when the prompt is one string:
/// a redacted join of several cannot be split back into its parts.
pub fn replace(body: &mut Value, fields: &[String], text: &str) -> bool {
    let [field] = fields else {
        return false;
    };
    match body.pointer_mut(field) {
        Some(v) => {
            *v = Value::String(text.into());
            true
        }
        None => false,
    }
}

/// A refusal in the shape the app shows to its user.
pub fn refusal(format: Inspect, message: &str) -> (StatusCode, Bytes) {
    let body = match format {
        Inspect::Chatgpt => json!({ "detail": message }),
        Inspect::Claude => json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": message },
        }),
        Inspect::Cloudcode => json!({
            "error": { "code": 400, "message": message, "status": "INVALID_ARGUMENT" },
        }),
        // A Connect error.
        Inspect::Cursor => json!({ "code": "invalid_argument", "message": message }),
    };
    (StatusCode::BAD_REQUEST, Bytes::from(body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chatgpt_prompt() {
        let mut b = json!({
            "action": "next",
            "messages": [{
                "author": {"role": "user"},
                "content": {"content_type": "text", "parts": ["hi im a@b.co"]},
            }],
            "model": "auto",
        });
        let f = prompt_fields(Inspect::Chatgpt, &b);
        assert_eq!(prompt_text(&b, &f), "hi im a@b.co");
        assert!(replace(&mut b, &f, "hi im <EMAIL>"));
        assert_eq!(b["messages"][0]["content"]["parts"][0], "hi im <EMAIL>");
        assert_eq!(b["model"], "auto");
        // Images in a multimodal message are not text.
        let b = json!({"messages": [{"author": {"role": "user"}, "content": {
            "content_type": "multimodal_text",
            "parts": [{"asset_pointer": "file-service://x"}, "what is this"],
        }}]});
        let f = prompt_fields(Inspect::Chatgpt, &b);
        assert_eq!(f, ["/messages/0/content/parts/1"]);
    }

    #[test]
    fn anonymous_mobile_web_state() {
        let state = json!({"conversation": {"mapping": [
            {"message": {"author": {"role": "user"}, "content": {"parts": ["old one"]}}},
            {"message": {"author": {"role": "assistant"}, "content": {"parts": ["answer"]}}},
            {"message": {"author": {"role": "user"}, "content": {"parts": ["mail a@b.co"]}}},
        ]}});
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("model", "auto")
            .append_pair("conversationState", &state.to_string())
            .finish();
        let ct = Some("application/x-www-form-urlencoded; charset=UTF-8");
        let mut d = Doc::parse(ct, body.as_bytes()).unwrap();
        let f = prompt_fields(Inspect::Chatgpt, d.json());
        assert_eq!(prompt_text(d.json(), &f), "mail a@b.co");
        assert!(replace(d.json_mut(), &f, "mail <EMAIL>"));
        let out = d.encode();
        let pairs: Vec<_> = form_urlencoded::parse(&out).into_owned().collect();
        assert_eq!(pairs[0], ("model".into(), "auto".into()));
        let back: Value = serde_json::from_str(&pairs[1].1).unwrap();
        assert_eq!(
            back["conversation"]["mapping"][2]["message"]["content"]["parts"][0],
            "mail <EMAIL>"
        );
        assert_eq!(
            back["conversation"]["mapping"][0]["message"]["content"]["parts"][0],
            "old one"
        );
        // A form without a JSON field, or plain JSON.
        assert!(Doc::parse(ct, b"a=1").is_none());
        assert!(matches!(Doc::parse(None, b"{}"), Some(Doc::Json(_))));
    }

    #[test]
    fn claude_prompt_and_pasted_text() {
        let mut b = json!({
            "prompt": "summarize",
            "attachments": [{"file_name": "", "extracted_content": "secret sk-123"}],
            "files": [],
        });
        let f = prompt_fields(Inspect::Claude, &b);
        assert_eq!(prompt_text(&b, &f), "summarize\n\nsecret sk-123");
        // Two strings: a redaction cannot be put back, so it is refused.
        assert!(!replace(&mut b, &f, "x"));
        let mut b = json!({"prompt": "my email is a@b.co"});
        let f = prompt_fields(Inspect::Claude, &b);
        assert!(replace(&mut b, &f, "my email is <EMAIL>"));
        assert_eq!(b["prompt"], "my email is <EMAIL>");
    }

    #[test]
    fn cloudcode_last_user_turn() {
        let b = json!({"model": "gemini-3-pro", "request": {"contents": [
            {"role": "user", "parts": [{"text": "old"}]},
            {"role": "model", "parts": [{"text": "answer"}]},
            {"role": "user", "parts": [{"text": "new"}, {"inlineData": {}}]},
        ]}});
        let f = prompt_fields(Inspect::Cloudcode, &b);
        assert_eq!(prompt_text(&b, &f), "new");
    }

    #[test]
    fn refusals_in_each_apps_shape() {
        let (s, b) = refusal(Inspect::Chatgpt, "regex pattern matched: Email address");
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["detail"], "regex pattern matched: Email address");
        let v: Value = serde_json::from_slice(&refusal(Inspect::Claude, "no").1).unwrap();
        assert_eq!(v["error"]["message"], "no");
        let v: Value = serde_json::from_slice(&refusal(Inspect::Cloudcode, "no").1).unwrap();
        assert_eq!(v["error"]["status"], "INVALID_ARGUMENT");
    }
}
