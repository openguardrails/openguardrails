//! Streaming JSON parser plugin (Bifrost `plugins/jsonparser`, name
//! `streaming-json-parser`).
//!
//! For streamed chat completions whose content is JSON (structured outputs,
//! JSON mode), each delta is replaced by the content accumulated so far,
//! completed into valid JSON (closing strings, brackets and braces). A chunk
//! whose accumulated content cannot be made valid is dropped. Logs and other
//! plugins still see the original deltas.
//!
//! Config: `{"usage": "all_requests" | "per_request"}` (default `per_request`).
//! In `per_request` mode the plugin runs only for requests sending
//! `x-ogr-enable-streaming-json-parser: true`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ogr_core::{Context, Plugin};
use ogr_schemas::{ChatChunk, ChatRequest, RequestType};
use serde_json::Value;

pub const PLUGIN_NAME: &str = "streaming-json-parser";
pub const HEADER_ENABLE: &str = "x-ogr-enable-streaming-json-parser";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    AllRequests,
    PerRequest,
}

pub struct JsonParser {
    usage: Usage,
    max_age: Duration,
    acc: Mutex<HashMap<(String, u32), (String, Instant)>>,
}

impl JsonParser {
    pub fn new(cfg: &Value) -> Result<Self, String> {
        let usage = match cfg
            .get("usage")
            .or_else(|| cfg.get("Usage"))
            .and_then(Value::as_str)
            .unwrap_or("per_request")
        {
            "all_requests" => Usage::AllRequests,
            "per_request" | "" => Usage::PerRequest,
            other => {
                return Err(format!(
                    "invalid usage '{other}', must be all_requests or per_request"
                ));
            }
        };
        Ok(Self {
            usage,
            max_age: Duration::from_secs(30 * 60),
            acc: Mutex::new(HashMap::new()),
        })
    }

    fn should_run(&self, ctx: &Context) -> bool {
        if !matches!(
            ctx.request_type,
            RequestType::ChatCompletionStream | RequestType::ResponsesStream
        ) {
            return false;
        }
        match self.usage {
            Usage::AllRequests => true,
            Usage::PerRequest => ctx
                .header(HEADER_ENABLE)
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true")),
        }
    }
}

fn is_valid_json(s: &[u8]) -> bool {
    let t = s.trim_ascii();
    !t.is_empty() && serde_json::from_slice::<serde::de::IgnoredAny>(t).is_ok()
}

/// Complete partial JSON (Bifrost `parsePartialJSON`). Non-JSON input is returned as is.
pub fn parse_partial_json(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() {
        return "{}".into();
    }
    if !s.starts_with('{') && !s.starts_with('[') {
        return s.into();
    }
    if is_valid_json(s.as_bytes()) {
        return s.into();
    }
    complete_json(s)
}

fn complete_json(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut result: Vec<u8> = Vec::with_capacity(bytes.len() + 10);
    let mut stack: Vec<u8> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for &c in bytes {
        result.push(c);
        if escaped {
            escaped = false;
            continue;
        }
        if c == b'\\' {
            escaped = true;
            continue;
        }
        if c == b'"' {
            in_string = !in_string;
            continue;
        }
        if in_string {
            continue;
        }
        match c {
            b'{' => stack.push(b'}'),
            b'[' => stack.push(b']'),
            b'}' | b']' if stack.last() == Some(&c) => {
                stack.pop();
            }
            _ => {}
        }
    }
    if in_string {
        if escaped {
            result.pop();
        }
        result.push(b'"');
    }
    while let Some(c) = stack.pop() {
        result.push(c);
    }
    if is_valid_json(&result) {
        return String::from_utf8_lossy(&result).into_owned();
    }
    // Progressive truncation: longest valid prefix.
    let (mut left, mut right) = (0usize, result.len());
    while left < right {
        let mid = (left + right) / 2;
        if is_valid_json(&result[..mid]) {
            left = mid + 1;
        } else {
            right = mid;
        }
    }
    if left > 0 && is_valid_json(&result[..left - 1]) {
        return String::from_utf8_lossy(&result[..left - 1]).into_owned();
    }
    s.into()
}

#[async_trait]
impl Plugin for JsonParser {
    fn name(&self) -> &str {
        PLUGIN_NAME
    }

    fn stream_use(&self, ctx: &Context, _req: &ogr_schemas::ChatRequest) -> ogr_core::StreamUse {
        // Rewrites chunk text when it runs.
        if self.should_run(ctx) {
            ogr_core::StreamUse::Full
        } else {
            ogr_core::StreamUse::None
        }
    }

    fn transforms_stream(&self, ctx: &Context, _req: &ChatRequest) -> bool {
        self.should_run(ctx)
    }

    fn transform_stream_chunk(&self, ctx: &Context, chunk: &mut ChatChunk) -> bool {
        if !self.should_run(ctx) {
            return true;
        }
        let mut acc = self.acc.lock().unwrap();
        let now = Instant::now();
        acc.retain(|_, (_, t)| now.duration_since(*t) < self.max_age);
        let mut keep = true;
        for c in &mut chunk.choices {
            let key = (ctx.request_id.clone(), c.index);
            if let Some(content) = c.delta.content.as_mut().filter(|s| !s.is_empty()) {
                let entry = acc.entry(key.clone()).or_insert((String::new(), now));
                entry.0.push_str(content);
                let fixed = parse_partial_json(&entry.0);
                if is_valid_json(fixed.as_bytes()) {
                    *content = fixed;
                } else {
                    keep = false;
                }
            }
            if c.finish_reason.is_some() {
                acc.remove(&key);
            }
        }
        keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::{ChunkChoice, Delta};

    #[test]
    fn completes_partial_json() {
        assert_eq!(parse_partial_json(r#"{"a": "he"#), r#"{"a": "he"}"#);
        assert_eq!(parse_partial_json(r#"{"a": [1, 2"#), r#"{"a": [1, 2]}"#);
        assert_eq!(
            parse_partial_json(r#"{"a": {"b": "x\"#),
            r#"{"a": {"b": "x"}}"#
        );
        assert_eq!(parse_partial_json(r#"{"a": 1}"#), r#"{"a": 1}"#);
        assert_eq!(parse_partial_json(""), "{}");
        assert_eq!(parse_partial_json("plain"), "plain");
        // a dangling key cannot be completed: returned as is (the chunk is then dropped)
        assert_eq!(parse_partial_json(r#"{"a": 1, "b"#), r#"{"a": 1, "b"#);
    }

    fn chunk(text: &str, finish: bool) -> ChatChunk {
        ChatChunk {
            choices: vec![ChunkChoice {
                index: 0,
                delta: Delta {
                    content: Some(text.into()),
                    ..Default::default()
                },
                finish_reason: finish.then(|| "stop".into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn rewrites_stream_chunks() {
        let p = JsonParser::new(&serde_json::json!({"usage": "per_request"})).unwrap();
        let mut ctx = Context::new(RequestType::ChatCompletionStream);
        let mut c = chunk(r#"{"name": "Al"#, false);
        assert!(p.transform_stream_chunk(&ctx, &mut c));
        assert_eq!(
            c.choices[0].delta.content.as_deref(),
            Some(r#"{"name": "Al"#),
            "per_request: off without header"
        );
        ctx.headers.insert(HEADER_ENABLE.into(), "true".into());
        let mut c = chunk(r#"{"name": "Al"#, false);
        assert!(p.transform_stream_chunk(&ctx, &mut c));
        assert_eq!(
            c.choices[0].delta.content.as_deref(),
            Some(r#"{"name": "Al"}"#)
        );
        let mut c = chunk(r#"ice", "age": 3"#, false);
        assert!(p.transform_stream_chunk(&ctx, &mut c));
        assert_eq!(
            c.choices[0].delta.content.as_deref(),
            Some(r#"{"name": "Alice", "age": 3}"#)
        );
        let mut c = chunk("}", true);
        assert!(p.transform_stream_chunk(&ctx, &mut c));
        assert!(p.acc.lock().unwrap().is_empty());

        let all = JsonParser::new(&serde_json::json!({"usage": "all_requests"})).unwrap();
        let ctx = Context::new(RequestType::ChatCompletionStream);
        let mut c = chunk("not json", false);
        assert!(
            !all.transform_stream_chunk(&ctx, &mut c),
            "invalid JSON chunks are dropped"
        );
        assert!(JsonParser::new(&serde_json::json!({"usage": "x"})).is_err());
    }
}
