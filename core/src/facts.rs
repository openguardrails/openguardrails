//! Content facts: cheap heuristics about a chat request that routing rules
//! and guardrail conditions read as CEL variables. No model is asked;
//! each fact is computed only when an expression references it.
//!
//! | Variable | Type | Value |
//! | --- | --- | --- |
//! | `input_tokens` | int | prompt size estimate: characters of the messages and tool definitions / 4 (as `count_tokens` estimates) |
//! | `turns` | int | human turns in the conversation (harness-injected text excluded, see [`crate::extract`]) |
//! | `has_image` / `has_audio` | bool | an image / audio part in any message |
//! | `has_tools` | bool | the request defines tools |
//! | `in_tool_loop` | bool | the request continues a tool loop rather than starting a human turn |
//! | `language` | string | ISO 639-1 guess for the latest human text (script, then stopwords); `""` when unsure |
//! | `last_user_text` | string | the latest human text; match keywords with CEL `matches`, e.g. `last_user_text.matches("(?i)refund|invoice")`, or the text functions of [`ogr_signals::cel`] |
//! | `tool_definitions` | int | tools the request defines |
//! | `tool_calls` / `tool_results` | int | assistant tool calls / tool results in the conversation |
//! | `failed_tool_results` | int | failed tool results of the current turn since the last two successes in a row |
//! | `invalid_tool_calls` | int | tool calls of the last assistant turn that miss a required argument (or are not a JSON object) |
//! | `active_tool_loop` | bool | the last message is a tool result or a tool call, or the last user message follows a tool result |
//! | `assistant_turns` | int | assistant messages in the conversation (earlier answers) |
//! | `tool_choice` | string | the request's `tool_choice`: `""` (unset), `auto`, `none`, `required`, or the named function |
//! | `flow_tool_result` | bool | the last message is the result of a workflow (Flow) tool call: its id is `flowtool_<state>__…` |
//!
//! The conversation facts are vLLM Semantic Router's `conversation` signal
//! features ([`ogr_signals::conversation`]).

use ogr_schemas::{ChatRequest, MessageContent};

use serde_json::{Map, Value, json};

use crate::Context;
use crate::extract::{self, Disposition};

pub use ogr_signals::expr::{
    NAMES, code_only, fields_referenced, referenced, references_identifier, signals_referenced,
};

/// The facts read from [`ogr_signals::conversation`].
const CONVERSATION: [&str; 7] = [
    "tool_definitions",
    "tool_calls",
    "tool_results",
    "failed_tool_results",
    "invalid_tool_calls",
    "active_tool_loop",
    "flow_tool_result",
];

/// `Context::values` key holding the facts computed for a request.
pub const CTX_KEY: &str = "ogr_facts";

fn part_kinds(req: &ChatRequest) -> impl Iterator<Item = &str> {
    req.messages.iter().flat_map(|m| match &m.content {
        Some(MessageContent::Parts(p)) => p.iter().map(|p| p.kind.as_str()).collect::<Vec<_>>(),
        _ => Vec::new(),
    })
}

fn is_image(kind: &str) -> bool {
    matches!(kind, "image_url" | "input_image" | "image")
}

fn is_audio(kind: &str) -> bool {
    matches!(kind, "input_audio" | "audio" | "audio_url")
}

/// Prompt size estimate: about four characters per token.
pub fn input_tokens(req: &ChatRequest) -> u64 {
    let mut chars = 0usize;
    for m in &req.messages {
        chars += m.text_content().chars().count();
        for c in m.tool_calls.iter().flatten() {
            chars += c.function.name.as_deref().unwrap_or("").chars().count();
            chars += c
                .function
                .arguments
                .as_deref()
                .unwrap_or("")
                .chars()
                .count();
        }
    }
    if let Some(tools) = &req.tools {
        chars += serde_json::to_string(tools).map(|s| s.len()).unwrap_or(0);
    }
    (chars as u64).div_ceil(4)
}

/// The request's `tool_choice` as one word: `auto`, `none`, `required`, the
/// named function, or `""` when unset.
pub fn tool_choice(req: &ChatRequest) -> String {
    match req.extra.get("tool_choice") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v
            .pointer("/function/name")
            .or_else(|| v.get("name"))
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| {
                // Anthropic `{"type": "any" | "auto" | "none" | "tool"}`.
                match v.get("type").and_then(Value::as_str) {
                    Some("any") => Some("required".into()),
                    Some(t) if t != "function" && t != "tool" => Some(t.to_string()),
                    _ => None,
                }
            })
            .unwrap_or_default(),
        None => String::new(),
    }
}

/// Compute the named facts (unknown names are skipped).
pub fn compute(ctx: &Context, req: &ChatRequest, names: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    let needs_turns = names
        .iter()
        .any(|n| matches!(*n, "turns" | "in_tool_loop" | "language" | "last_user_text"));
    let (texts, disposition) = if needs_turns {
        extract::input(ctx, req)
    } else {
        (Vec::new(), Disposition::Bypass)
    };
    let last = texts.last().cloned().unwrap_or_default();
    let conversation = names.iter().any(|n| CONVERSATION.contains(n)).then(|| {
        let wire = if ctx.integration.as_deref() == Some("anthropic") {
            ogr_signals::conversation::Wire::Anthropic
        } else {
            ogr_signals::conversation::Wire::OpenAi
        };
        ogr_signals::conversation::facts(req, wire)
    });
    let c = conversation.unwrap_or_default();
    for n in names {
        let v = match *n {
            "input_tokens" => json!(input_tokens(req)),
            "turns" => json!(texts.len()),
            "has_image" => json!(part_kinds(req).any(is_image)),
            "has_audio" => json!(part_kinds(req).any(is_audio)),
            "has_tools" => json!(req.tools.as_ref().is_some_and(|t| !t.is_empty())),
            "in_tool_loop" => json!(disposition == Disposition::Continuation),
            "language" => json!(language(&last)),
            "last_user_text" => json!(last),
            "tool_definitions" => json!(c.tool_definitions),
            "tool_calls" => json!(c.tool_calls),
            "tool_results" => json!(c.tool_results),
            "failed_tool_results" => json!(c.failed_tool_results),
            "invalid_tool_calls" => json!(c.invalid_tool_calls),
            "active_tool_loop" => json!(c.active_tool_loop),
            "flow_tool_result" => json!(c.flow_tool_result),
            "assistant_turns" => json!(
                req.messages
                    .iter()
                    .filter(|m| m.role == ogr_schemas::Role::Assistant)
                    .count()
            ),
            "tool_choice" => json!(tool_choice(req)),
            _ => continue,
        };
        out.insert((*n).to_string(), v);
    }
    out
}

/// The named facts: those computed earlier for the request (in `ctx`) and
/// the rest computed now, without storing them.
pub fn read(ctx: &Context, req: &ChatRequest, names: &[&str]) -> Map<String, Value> {
    let mut have = Map::new();
    let cached = ctx.values.get(CTX_KEY).and_then(Value::as_object);
    let mut missing = Vec::new();
    for n in names {
        match cached.and_then(|c| c.get(*n)) {
            Some(v) => {
                have.insert((*n).to_string(), v.clone());
            }
            None => missing.push(*n),
        }
    }
    if !missing.is_empty() {
        have.extend(compute(ctx, req, &missing));
    }
    have
}

/// The facts in `ctx` (computed earlier for the request) plus any of
/// `names` still missing, stored back for later readers.
pub fn ensure(ctx: &mut Context, req: &ChatRequest, names: &[&str]) -> Map<String, Value> {
    let mut have = ctx
        .values
        .get(CTX_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| !have.contains_key(*n))
        .collect();
    if !missing.is_empty() {
        have.extend(compute(ctx, req, &missing));
        ctx.values
            .insert(CTX_KEY.into(), Value::Object(have.clone()));
    }
    have
}

/// A cheap guess of a text's language as an ISO 639-1 code: its dominant
/// script, then (for Latin script) the most frequent stopwords. `""` when
/// the text is too short or nothing stands out.
pub fn language(text: &str) -> &'static str {
    let (mut latin, mut han, mut kana, mut hangul, mut cyrillic, mut arabic) = (0, 0, 0, 0, 0, 0);
    let (mut hebrew, mut greek, mut thai, mut devanagari) = (0, 0, 0, 0);
    for c in text.chars() {
        match c as u32 {
            0x41..=0x5A | 0x61..=0x7A | 0xC0..=0x24F => latin += 1,
            0x3040..=0x30FF => kana += 1,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF => han += 1,
            0xAC00..=0xD7AF | 0x1100..=0x11FF => hangul += 1,
            0x400..=0x4FF => cyrillic += 1,
            0x600..=0x6FF => arabic += 1,
            0x590..=0x5FF => hebrew += 1,
            0x370..=0x3FF => greek += 1,
            0xE00..=0xE7F => thai += 1,
            0x900..=0x97F => devanagari += 1,
            _ => {}
        }
    }
    let scripts = [
        (kana, "ja"),
        (hangul, "ko"),
        (han, "zh"),
        (cyrillic, "ru"),
        (arabic, "ar"),
        (hebrew, "he"),
        (greek, "el"),
        (thai, "th"),
        (devanagari, "hi"),
    ];
    // Japanese mixes kana into Han text.
    if kana > 0 && kana + han >= latin {
        return "ja";
    }
    if let Some((n, code)) = scripts.iter().max_by_key(|(n, _)| *n)
        && *n > 0
        && *n >= latin
    {
        return code;
    }
    if latin < 2 {
        return "";
    }
    const STOPWORDS: &[(&str, &[&str])] = &[
        (
            "en",
            &[
                "the", "and", "is", "are", "to", "of", "you", "what", "how", "this", "with", "for",
                "it", "please", "can", "my",
            ],
        ),
        (
            "es",
            &[
                "el", "la", "los", "las", "que", "es", "por", "para", "con", "una", "como", "qué",
                "del", "pero", "está", "mi", "cómo", "puedo", "de",
            ],
        ),
        (
            "fr",
            &[
                "le", "les", "est", "et", "des", "une", "pour", "que", "avec", "dans", "vous",
                "pas", "je", "ce", "qui",
            ],
        ),
        (
            "de",
            &[
                "der", "die", "das", "und", "ist", "nicht", "ich", "ein", "eine", "mit", "zu",
                "wie", "was", "für", "auf",
            ],
        ),
        (
            "it",
            &[
                "il", "che", "di", "per", "una", "sono", "non", "come", "gli", "della", "questo",
                "con", "è", "anche",
            ],
        ),
        (
            "pt",
            &[
                "o", "os", "que", "não", "uma", "para", "com", "como", "você", "do", "da", "é",
                "mais", "isso",
            ],
        ),
        (
            "nl",
            &[
                "de", "het", "een", "en", "is", "niet", "van", "dat", "ik", "je", "met", "voor",
                "wat", "hoe",
            ],
        ),
    ];
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    // Letters only one of these languages uses count twice.
    const MARKS: &[(&str, &str)] = &[
        ("es", "¿¡ñ"),
        ("pt", "ãõç"),
        ("de", "ßäöü"),
        ("fr", "èêëîœ"),
    ];
    let mark = |code: &str| {
        MARKS
            .iter()
            .filter(|(c, _)| *c == code)
            .map(|(_, m)| 2 * text.chars().filter(|c| m.contains(*c)).count())
            .sum::<usize>()
    };
    let mut best = ("", 0usize);
    let mut tie = false;
    for (code, stop) in STOPWORDS {
        let n = words.iter().filter(|w| stop.contains(&w.as_str())).count() + mark(code);
        if n > best.1 {
            best = (code, n);
            tie = false;
        } else if n == best.1 && n > 0 {
            tie = true;
        }
    }
    if best.1 == 0 || tie { "" } else { best.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::{ChatMessage, ContentPart, RequestType, Role, Tool};

    #[test]
    fn languages() {
        for (text, code) in [
            ("How do I reset my password?", "en"),
            ("¿Cómo puedo cambiar la contraseña de mi cuenta?", "es"),
            ("Je ne peux pas me connecter avec mon compte", "fr"),
            (
                "Wie kann ich das Passwort ändern? Es ist nicht möglich",
                "de",
            ),
            ("请帮我写一个排序算法", "zh"),
            ("パスワードを変更したいです", "ja"),
            ("비밀번호를 바꾸고 싶어요", "ko"),
            ("Как изменить пароль?", "ru"),
            ("ok", ""),
            ("", ""),
        ] {
            assert_eq!(language(text), code, "{text}");
        }
    }

    #[test]
    fn references_skip_strings_and_fields() {
        assert_eq!(
            referenced(r#"turns > 3 && last_user_text.matches("has_image") && x.has_tools"#),
            vec!["turns", "last_user_text"]
        );
    }

    #[test]
    fn computes_only_what_is_asked() {
        let ctx = Context::new(RequestType::ChatCompletion);
        let mut img = ChatMessage::text(Role::User, "");
        img.content = Some(MessageContent::Parts(vec![
            ContentPart {
                kind: "text".into(),
                text: Some("what is this".into()),
                extra: Map::new(),
            },
            ContentPart {
                kind: "image_url".into(),
                text: None,
                extra: Map::new(),
            },
        ]));
        let req = ChatRequest {
            messages: vec![
                ChatMessage::text(Role::User, "hello there"),
                ChatMessage::text(Role::Assistant, "hi"),
                img,
                ChatMessage::text(Role::Assistant, ""),
                ChatMessage::text(Role::Tool, "result"),
            ],
            tools: Some(vec![Tool::default()]),
            ..Default::default()
        };
        let f = compute(&ctx, &req, &NAMES);
        assert_eq!(f["turns"], json!(2));
        assert_eq!(f["in_tool_loop"], json!(true));
        assert_eq!(f["has_image"], json!(true));
        assert_eq!(f["has_audio"], json!(false));
        assert_eq!(f["has_tools"], json!(true));
        assert_eq!(f["last_user_text"], json!("what is this"));
        assert_eq!(f["language"], json!("en"));
        assert!(f["input_tokens"].as_u64().unwrap() > 5);
        assert_eq!(compute(&ctx, &req, &["has_tools"]).len(), 1);
        assert_eq!(f["tool_definitions"], json!(1));
        assert_eq!(f["tool_results"], json!(1));
        assert_eq!(f["failed_tool_results"], json!(0));
        assert_eq!(f["active_tool_loop"], json!(true));
        assert_eq!(f["assistant_turns"], json!(2));
        assert_eq!(f["tool_choice"], json!(""));
        let mut r = req.clone();
        for (choice, want) in [
            (json!("required"), "required"),
            (json!({"type": "function", "function": {"name": "f"}}), "f"),
            (json!({"type": "any"}), "required"),
            (json!({"type": "tool", "name": "g"}), "g"),
        ] {
            r.extra.insert("tool_choice".into(), choice);
            assert_eq!(tool_choice(&r), want);
        }
    }
}
