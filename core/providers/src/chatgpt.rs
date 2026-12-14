//! Codex signed in with ChatGPT: a Responses stream from the ChatGPT backend,
//! paid by the caller's own token. The client gets the upstream's events as
//! they are; each is also read into a canonical chunk so plugins (logging,
//! guardrails) see text, tool calls and usage.

use futures::StreamExt;
use ogr_core::provider::ChunkStream;
use ogr_core::{CallerCredential, Context};
use ogr_schemas::{
    ChatChunk, ChatRequest, ChunkChoice, Delta, FunctionCall, OgrError, ToolCall, Usage,
};
use serde_json::{Value, json};

use crate::common::HttpClient;

/// The only upstream that takes a ChatGPT sign-in token.
pub const BASE_URL: &str = "https://chatgpt.com";

/// The caller's credential if this attempt goes to the ChatGPT backend.
pub fn caller<'a>(ctx: &'a Context, provider: &str) -> Option<&'a CallerCredential> {
    ctx.caller_credential
        .as_deref()
        .filter(|c| c.provider == provider && c.upstream_url.is_some())
}

pub async fn stream(
    http: &HttpClient,
    cred: &CallerCredential,
    req: &ChatRequest,
) -> Result<ChunkStream, OgrError> {
    // The body is opaque (encrypted reasoning, vendor item types), so an edited
    // conversation cannot be written back into it. Refuse rather than send the
    // text a guardrail removed.
    if req.messages != cred.request.messages {
        return Err(OgrError::gateway(
            403,
            "guardrail_intervened",
            "this request needs content changes, which a ChatGPT subscription request cannot carry",
        ));
    }
    let url = cred.upstream_url.clone().unwrap_or_default();
    let mut body = cred.raw_body.clone();
    body["model"] = json!(req.model);
    let events = http
        .send_sse(|c| {
            let mut rb = c.post(&url).header("accept", "text/event-stream");
            for (k, v) in &cred.headers {
                rb = rb.header(k, v);
            }
            rb.json(&body)
        })
        .await?;
    Ok(events
        .map(|ev| {
            let ev = ev?;
            let mut chunk = decode(&ev.data);
            chunk.raw = Some(ev.data);
            Ok(chunk)
        })
        .boxed())
}

/// One Responses event as a canonical chunk (empty when it carries nothing).
pub fn decode(data: &str) -> ChatChunk {
    let Ok(v) = serde_json::from_str::<Value>(data) else {
        return ChatChunk::default();
    };
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let mut out = ChatChunk {
        object: "chat.completion.chunk".into(),
        ..Default::default()
    };
    let mut push = |delta: Delta, finish: Option<String>| {
        out.choices.push(ChunkChoice {
            delta,
            finish_reason: finish,
            ..Default::default()
        });
    };
    match v["type"].as_str().unwrap_or_default() {
        "response.created" => {
            out.id = s(&v["response"]["id"]);
            out.model = s(&v["response"]["model"]);
        }
        "response.output_text.delta" => push(
            Delta {
                content: Some(s(&v["delta"])),
                ..Default::default()
            },
            None,
        ),
        // Whole tool calls: complete in one event, whatever their item type.
        "response.output_item.done" => {
            let item = &v["item"];
            let ty = item["type"].as_str().unwrap_or_default();
            if ty.ends_with("_call") {
                let args = match ty {
                    "function_call" => s(&item["arguments"]),
                    "custom_tool_call" => json!({ "input": item["input"] }).to_string(),
                    _ => item.get("action").unwrap_or(item).to_string(),
                };
                let name = item["name"].as_str().unwrap_or(ty).to_string();
                push(
                    Delta {
                        tool_calls: Some(vec![ToolCall {
                            index: v["output_index"].as_u64().map(|i| i as u32),
                            id: item["call_id"].as_str().map(String::from),
                            kind: Some("function".into()),
                            function: FunctionCall {
                                name: Some(name),
                                arguments: Some(args),
                            },
                        }]),
                        ..Default::default()
                    },
                    None,
                );
            }
        }
        t @ ("response.completed" | "response.incomplete" | "response.failed") => {
            let u = &v["response"]["usage"];
            if u.is_object() {
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                let mut usage = Usage {
                    prompt_tokens: n("input_tokens"),
                    completion_tokens: n("output_tokens"),
                    total_tokens: n("total_tokens"),
                    ..Default::default()
                };
                let cached = &u["input_tokens_details"]["cached_tokens"];
                if cached.is_u64() {
                    usage.extra.insert(
                        "prompt_tokens_details".into(),
                        json!({ "cached_tokens": cached }),
                    );
                }
                out.usage = Some(usage);
            }
            let finish = if t == "response.completed" {
                "stop"
            } else {
                "length"
            };
            out.choices.push(ChunkChoice {
                finish_reason: Some(finish.into()),
                ..Default::default()
            });
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_decode() {
        let c = decode(r#"{"type":"response.output_text.delta","delta":"hi"}"#);
        assert_eq!(c.choices[0].delta.content.as_deref(), Some("hi"));
        let c = decode(
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"c","name":"shell","arguments":"{}"}}"#,
        );
        let t = &c.choices[0].delta.tool_calls.as_ref().unwrap()[0];
        assert_eq!(t.function.name.as_deref(), Some("shell"));
        let c = decode(
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7,"input_tokens_details":{"cached_tokens":3}}}}"#,
        );
        assert_eq!(c.usage.unwrap().total_tokens, 7);
        assert!(decode("not json").choices.is_empty());
    }
}
