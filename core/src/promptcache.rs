//! Automatic prompt-cache breakpoints (Bifrost `core/promptcache`).
//!
//! When a provider's config carries `prompt_cache: {"auto_inject": true}` and
//! the request has no cache markers of its own, the engine marks the first
//! cacheable content block (or the configured `cache_control_injection_points`)
//! on the copy of the request it sends to that provider. Evaluated per attempt,
//! so a fallback to another provider uses that provider's own config.
//!
//! Markers: `cache_control: {"type":"ephemeral"[, "ttl":"1h"]}` for Claude
//! (Anthropic, Vertex, OpenRouter, custom Anthropic-based providers) and
//! `prompt_cache_breakpoint: {}` for OpenAI/Azure gpt-5.6 and later. Every
//! other model is left alone (implicit caching providers).
//!
//! Per request, `x-ogr-prompt-cache-auto-inject: true|false` overrides `auto_inject`.

use ogr_schemas::{ChatMessage, ChatRequest, ContentPart, MessageContent, Role};
use serde_json::{Map, Value, json};

use crate::Context;
use crate::provider::ProviderConfig;

/// Anthropic's ceiling on `cache_control` blocks per request.
pub const MAX_MARKERS: usize = 4;
pub const HEADER_AUTO_INJECT: &str = "x-ogr-prompt-cache-auto-inject";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    CacheControl,
    Breakpoint,
}

/// Validate a `prompt_cache` block (management API). Errors start with
/// `prompt cache validation failed`, like Bifrost.
pub fn validate(v: &Value) -> Result<(), String> {
    if v.is_null() {
        return Ok(());
    }
    let fail = |m: String| Err(format!("prompt cache validation failed: {m}"));
    let Some(o) = v.as_object() else {
        return fail("prompt_cache must be an object".into());
    };
    if let Some(t) = o.get("ttl").filter(|t| !t.is_null())
        && t.as_str() != Some("1h")
    {
        return fail(format!(
            "unsupported ttl {t}; the only accepted value is \"1h\""
        ));
    }
    for p in o
        .get("cache_control_injection_points")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(l) = p.get("location").and_then(Value::as_str)
            && l != "message"
        {
            return fail(format!(
                "unsupported location {l:?}; only \"message\" is supported"
            ));
        }
        if let Some(r) = p.get("role").and_then(Value::as_str)
            && !matches!(r, "system" | "developer" | "user" | "assistant")
        {
            return fail(format!("unknown role {r:?}"));
        }
    }
    Ok(())
}

/// Provider family: the custom provider's base type, else the provider name.
fn family<'a>(provider: &'a str, cfg: &'a ProviderConfig) -> &'a str {
    cfg.custom_provider_config
        .as_ref()
        .map(|c| c.base_provider_type.as_str())
        .unwrap_or(provider)
}

fn marker_for(family: &str, model: &str) -> Option<Marker> {
    let m = model.to_ascii_lowercase();
    match family {
        "anthropic" => Some(Marker::CacheControl),
        "vertex" | "openrouter" if m.contains("claude") => Some(Marker::CacheControl),
        "openai" | "azure" if gpt_56_or_later(&m) => Some(Marker::Breakpoint),
        _ => None,
    }
}

/// `gpt-5.6…`, `gpt-5.7…`, `gpt-6…` and later.
pub fn gpt_56_or_later(m: &str) -> bool {
    let Some(rest) = m.rsplit('/').next().and_then(|s| s.strip_prefix("gpt-")) else {
        return false;
    };
    let mut it = rest.split(|c: char| !c.is_ascii_digit());
    let major: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    major > 5 || (major == 5 && minor >= 6)
}

fn has_marker(map: &Map<String, Value>) -> bool {
    map.contains_key("cache_control") || map.contains_key("prompt_cache_breakpoint")
}

/// Whether the caller already placed markers anywhere.
fn caller_marked(req: &ChatRequest) -> bool {
    req.messages.iter().any(|m| {
        has_marker(&m.extra)
            || matches!(&m.content, Some(MessageContent::Parts(ps)) if ps.iter().any(|p| has_marker(&p.extra)))
    }) || req
        .tools
        .iter()
        .flatten()
        .any(|t| has_marker(&t.extra) || t.function.as_ref().is_some_and(|f| has_marker(&f.extra)))
}

fn cacheable(p: &ContentPart) -> bool {
    matches!(
        p.kind.as_str(),
        "text" | "image_url" | "image" | "file" | "input_text" | "input_image" | "input_file"
    )
}

fn marker_value(marker: Marker, ttl: Option<&str>) -> (&'static str, Value) {
    match marker {
        Marker::CacheControl => {
            let mut v = json!({"type": "ephemeral"});
            if let Some(t) = ttl {
                v["ttl"] = json!(t);
            }
            ("cache_control", v)
        }
        Marker::Breakpoint => ("prompt_cache_breakpoint", json!({})),
    }
}

/// Mark the first (`last == false`) or last cacheable block of a message.
/// A plain-string message is promoted to one text part. Returns whether a mark was placed.
fn mark_message(msg: &mut ChatMessage, last: bool, key: &str, val: &Value) -> bool {
    match msg.content.take() {
        Some(MessageContent::Text(s)) => {
            if s.is_empty() {
                msg.content = Some(MessageContent::Text(s));
                return false;
            }
            let mut part = ContentPart {
                kind: "text".into(),
                text: Some(s),
                ..Default::default()
            };
            part.extra.insert(key.into(), val.clone());
            msg.content = Some(MessageContent::Parts(vec![part]));
            true
        }
        Some(MessageContent::Parts(mut parts)) => {
            let idx = if last {
                parts.iter().rposition(cacheable)
            } else {
                parts.iter().position(cacheable)
            };
            let marked = if let Some(i) = idx {
                parts[i].extra.insert(key.into(), val.clone());
                true
            } else {
                false
            };
            msg.content = Some(MessageContent::Parts(parts));
            marked
        }
        None => false,
    }
}

fn role_name(r: Role) -> &'static str {
    match r {
        Role::System => "system",
        Role::Developer => "developer",
        Role::User | Role::Tool | Role::Function => "user",
        Role::Assistant => "assistant",
    }
}

/// Apply auto-injection to the request about to be sent to `provider`.
/// Returns the number of markers placed.
pub fn apply(ctx: &Context, provider: &str, cfg: &ProviderConfig, req: &mut ChatRequest) -> usize {
    let pc = cfg.extra.get("prompt_cache");
    let mut auto = pc
        .and_then(|p| p.get("auto_inject"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(h) = ctx.header(HEADER_AUTO_INJECT) {
        auto = h.trim().eq_ignore_ascii_case("true");
    }
    if !auto {
        return 0;
    }
    let Some(marker) = marker_for(family(provider, cfg), &req.model) else {
        return 0;
    };
    if caller_marked(req) {
        return 0;
    }
    let ttl = pc
        .and_then(|p| p.get("ttl"))
        .and_then(Value::as_str)
        .filter(|t| *t == "1h" && marker == Marker::CacheControl);
    let (key, val) = marker_value(marker, ttl);
    let points: Vec<&Value> = pc
        .and_then(|p| p.get("cache_control_injection_points"))
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();

    if points.is_empty() {
        for m in req.messages.iter_mut() {
            if mark_message(m, false, key, &val) {
                return 1;
            }
        }
        return 0;
    }

    let n = req.messages.len() as i64;
    let mut placed = 0;
    let mut marked_idx = std::collections::HashSet::new();
    'points: for p in points {
        let role = p.get("role").and_then(Value::as_str);
        let index = p.get("index").and_then(Value::as_i64);
        if role.is_none() && index.is_none() {
            continue;
        }
        let targets: Vec<usize> = match index {
            Some(i) => {
                let i = if i < 0 { n + i } else { i };
                if i < 0 || i >= n {
                    continue;
                }
                vec![i as usize]
            }
            None => (0..req.messages.len()).collect(),
        };
        for i in targets {
            if placed >= MAX_MARKERS {
                break 'points;
            }
            if role.is_some_and(|r| r != role_name(req.messages[i].role)) {
                continue;
            }
            if marked_idx.contains(&i) {
                continue;
            }
            if mark_message(&mut req.messages[i], true, key, &val) {
                marked_idx.insert(i);
                placed += 1;
            }
        }
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::RequestType;

    fn cfg(v: Value) -> ProviderConfig {
        serde_json::from_value(json!({ "prompt_cache": v })).unwrap()
    }

    fn req(model: &str) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            messages: vec![
                ChatMessage::text(Role::System, "sys"),
                ChatMessage::text(Role::User, "u1"),
                ChatMessage::text(Role::Assistant, "a1"),
                ChatMessage::text(Role::User, "u2"),
            ],
            ..Default::default()
        }
    }

    fn ctx() -> Context {
        Context::new(RequestType::ChatCompletion)
    }

    fn marks(r: &ChatRequest, key: &str) -> Vec<usize> {
        r.messages
            .iter()
            .enumerate()
            .filter(|(_, m)| matches!(&m.content, Some(MessageContent::Parts(p)) if p.iter().any(|p| p.extra.contains_key(key))))
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn injects_first_block_on_anthropic() {
        let mut r = req("claude-sonnet-4-5");
        let c = cfg(json!({"auto_inject": true, "ttl": "1h"}));
        assert_eq!(apply(&ctx(), "anthropic", &c, &mut r), 1);
        assert_eq!(marks(&r, "cache_control"), vec![0]);
        let Some(MessageContent::Parts(p)) = &r.messages[0].content else {
            panic!()
        };
        assert_eq!(
            p[0].extra["cache_control"],
            json!({"type":"ephemeral","ttl":"1h"})
        );
    }

    #[test]
    fn off_by_default_and_header_override() {
        let mut r = req("claude-x");
        assert_eq!(
            apply(&ctx(), "anthropic", &ProviderConfig::default(), &mut r),
            0
        );
        let mut c = ctx();
        c.headers.insert(HEADER_AUTO_INJECT.into(), "true".into());
        assert_eq!(
            apply(&c, "anthropic", &ProviderConfig::default(), &mut r),
            1
        );
        let mut r = req("claude-x");
        c.headers.insert(HEADER_AUTO_INJECT.into(), "false".into());
        assert_eq!(
            apply(&c, "anthropic", &cfg(json!({"auto_inject": true})), &mut r),
            0
        );
    }

    #[test]
    fn caller_markers_win_and_gates() {
        let c = cfg(json!({"auto_inject": true}));
        let mut r = req("claude-x");
        r.messages[1].content = Some(MessageContent::Parts(vec![ContentPart {
            kind: "text".into(),
            text: Some("x".into()),
            extra: json!({"cache_control": {"type":"ephemeral"}})
                .as_object()
                .unwrap()
                .clone(),
        }]));
        assert_eq!(apply(&ctx(), "anthropic", &c, &mut r), 0);
        assert_eq!(apply(&ctx(), "gemini", &c, &mut req("gemini-2.5-pro")), 0);
        assert_eq!(apply(&ctx(), "openai", &c, &mut req("gpt-4o")), 0);
        let mut r = req("gpt-5.6-mini");
        assert_eq!(apply(&ctx(), "openai", &c, &mut r), 1);
        assert_eq!(marks(&r, "prompt_cache_breakpoint"), vec![0]);
        assert_eq!(
            apply(&ctx(), "openrouter", &c, &mut req("anthropic/claude-3.7")),
            1
        );
    }

    #[test]
    fn injection_points() {
        let c = cfg(
            json!({"auto_inject": true, "cache_control_injection_points": [
                {"location": "message", "role": "system"},
                {"location": "message", "index": -1},
                {"location": "message", "index": 99},
                {"location": "message"}
            ]}),
        );
        let mut r = req("claude-x");
        assert_eq!(apply(&ctx(), "anthropic", &c, &mut r), 2);
        assert_eq!(marks(&r, "cache_control"), vec![0, 3]);
        let c = cfg(
            json!({"auto_inject": true, "cache_control_injection_points": [{"role": "user"}, {"role": "assistant"}, {"role": "system"}, {"index": 0}]}),
        );
        let mut r = req("claude-x");
        r.messages.push(ChatMessage::text(Role::User, "u3"));
        r.messages.push(ChatMessage::text(Role::User, "u4"));
        assert_eq!(apply(&ctx(), "anthropic", &c, &mut r), 4);
    }

    #[test]
    fn validates() {
        assert!(validate(&json!({"auto_inject": true, "ttl": "1h"})).is_ok());
        assert!(
            validate(&json!({"auto_inject": true, "ttl": "5m"}))
                .unwrap_err()
                .starts_with("prompt cache validation failed")
        );
        assert!(validate(&json!({"cache_control_injection_points": [{"role": "bot"}]})).is_err());
        assert!(
            validate(&json!({"cache_control_injection_points": [{"location": "tool"}]})).is_err()
        );
        assert!(validate(&Value::Null).is_ok());
    }
}
