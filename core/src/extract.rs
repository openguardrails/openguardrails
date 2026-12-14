//! What a complexity classifier reads from a request (Bifrost
//! `plugins/routing/complexity/extract.go`): the human-authored user turns,
//! without what coding harnesses inject, and whether the request is a new
//! human turn or continues an earlier one (a tool loop).
//!
//! The gateway's `routing_input` setting (vLLM Semantic Router's
//! `global.router.routing_input`, [`ogr_signals::routing_input`]) applies
//! first: user messages matching a skip pattern are not human turns, and
//! strip blocks are cut from the text routing reads.

use std::sync::Arc;

use arc_swap::ArcSwapOption;
use ogr_schemas::{ChatMessage, ChatRequest, MessageContent, RequestType, Role};
use ogr_signals::routing_input::{Selector, UserText, Walk};
use serde_json::Value;

use crate::Context;

static ROUTING_INPUT: ArcSwapOption<Selector> = ArcSwapOption::const_empty();

/// Install the gateway's `routing_input` (`None`: route on every user message as sent).
pub fn set_routing_input(selector: Option<Selector>) {
    ROUTING_INPUT.store(selector.map(Arc::new));
}

/// The installed `routing_input`, if any.
pub fn routing_input() -> Option<Arc<Selector>> {
    ROUTING_INPUT.load_full()
}

/// Whether a message carries only text (no media, no tool results).
pub fn text_only(m: &ChatMessage) -> bool {
    match &m.content {
        Some(MessageContent::Parts(p)) => p
            .iter()
            .all(|p| matches!(p.kind.as_str(), "text" | "input_text")),
        _ => true,
    }
}

/// The user messages of a request as routing input reads them.
pub fn user_texts(req: &ChatRequest) -> Vec<UserText> {
    req.messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User)
        .map(|(index, m)| UserText {
            index,
            text: m.text_content(),
            text_only: text_only(m),
        })
        .collect()
}

/// A walk of the installed `routing_input` over a request's user messages.
pub fn routing_walk<'a>(selector: Option<&'a Selector>, req: &ChatRequest) -> Walk<'a> {
    match selector {
        Some(s) => s.walk(&user_texts(req)),
        None => Walk::none(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Not a conversation, or a harness's background work: not classified.
    Bypass,
    /// Continues an earlier human turn: reuses that turn's tier when known.
    Continuation,
    /// A new human turn.
    Classifiable,
}

#[derive(Clone, Copy, PartialEq)]
enum Harness {
    Unknown,
    ClaudeCode,
    Codex,
}

enum Kind {
    Human(String),
    /// Ignored; an earlier human turn stays the subject.
    Context,
    /// Drives an internal request, which must not inherit an older prompt.
    Housekeeping,
}

const CLAUDE_CONTEXT: &[(&str, &str)] = &[("<system-reminder>", "</system-reminder>")];
const CLAUDE_HOUSEKEEPING: &[(&str, &str)] = &[
    ("<local-command-caveat>", "</local-command-caveat>"),
    ("<local-command-stdout>", "</local-command-stdout>"),
    ("<local-command-stderr>", "</local-command-stderr>"),
    ("<command-name>", "</command-name>"),
    ("<command-message>", "</command-message>"),
    ("<command-args>", "</command-args>"),
];
const CLAUDE_RECAP: &str = "The user stepped away and is coming back.";
const CODEX_CONTEXT: &[(&str, &str)] = &[
    ("# AGENTS.md instructions", "</INSTRUCTIONS>"),
    ("<environment_context>", "</environment_context>"),
    ("<skill>", "</skill>"),
    ("<turn_aborted>", "</turn_aborted>"),
    ("<subagent_notification>", "</subagent_notification>"),
    ("<codex_internal_context", "</codex_internal_context>"),
    ("<goal_context>", "</goal_context>"),
    ("<recommended_plugins>", "</recommended_plugins>"),
];
const CODEX_HOUSEKEEPING: &[(&str, &str)] = &[("<user_shell_command>", "</user_shell_command>")];

fn harness(ctx: &Context) -> Harness {
    let ua = ctx
        .header("user-agent")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let has = |ids: &[&str]| ids.iter().any(|i| ua.contains(i));
    if has(&["claude-cli", "claude-code", "claude-vscode"]) {
        Harness::ClaudeCode
    } else if has(&[
        "codex-cli",
        "codex-tui",
        "codex-desktop",
        "codex desktop/",
        "codex/",
    ]) {
        Harness::Codex
    } else {
        Harness::Unknown
    }
}

/// Codex's `x-codex-turn-metadata` names background work.
fn codex_background(ctx: &Context) -> bool {
    ctx.header("x-codex-turn-metadata")
        .and_then(|m| serde_json::from_str::<Value>(m).ok())
        .and_then(|v| v["request_kind"].as_str().map(str::to_ascii_lowercase))
        .is_some_and(|k| matches!(k.trim(), "prewarm" | "compaction" | "memory"))
}

/// Remove complete `open…close` fragments, keeping the words around one apart.
/// An unclosed fragment is kept.
fn strip(text: &str, tags: &[(&str, &str)]) -> (String, bool) {
    let mut text = text.to_string();
    let mut removed = false;
    for (open, close) in tags {
        let mut out = String::new();
        let mut rest = text.as_str();
        let mut hit = false;
        let mut push = |frag: &str| {
            if frag.is_empty() {
                return;
            }
            if !out.is_empty()
                && !out.ends_with(char::is_whitespace)
                && !frag.starts_with(char::is_whitespace)
            {
                out.push(' ');
            }
            out.push_str(frag);
        };
        while let Some(start) = rest.find(open) {
            let after = &rest[start + open.len()..];
            let Some(end) = after.find(close) else { break };
            push(&rest[..start]);
            rest = &after[end + close.len()..];
            hit = true;
        }
        push(rest);
        if hit {
            text = out;
            removed = true;
        }
    }
    (text.trim().to_string(), removed)
}

fn kind(text: &str, harness: Harness) -> Kind {
    let text = text.trim();
    if text.is_empty() {
        return Kind::Context;
    }
    let (context, housekeeping) = match harness {
        Harness::Unknown => return Kind::Human(text.to_string()),
        Harness::ClaudeCode if text.starts_with(CLAUDE_RECAP) => return Kind::Housekeeping,
        Harness::ClaudeCode => (CLAUDE_CONTEXT, CLAUDE_HOUSEKEEPING),
        Harness::Codex => (CODEX_CONTEXT, CODEX_HOUSEKEEPING),
    };
    let (text, _) = strip(text, context);
    let (text, internal) = strip(&text, housekeeping);
    if !text.is_empty() {
        Kind::Human(text)
    } else if internal {
        Kind::Housekeeping
    } else {
        Kind::Context
    }
}

/// The request's human turns, oldest first, and how it is classified,
/// through the installed `routing_input`.
pub fn input(ctx: &Context, req: &ChatRequest) -> (Vec<String>, Disposition) {
    input_with(ctx, req, ROUTING_INPUT.load_full().as_deref())
}

/// [`input`] through the given `routing_input` selector.
pub fn input_with(
    ctx: &Context,
    req: &ChatRequest,
    selector: Option<&Selector>,
) -> (Vec<String>, Disposition) {
    let harness = harness(ctx);
    let responses = match ctx.request_type {
        RequestType::ChatCompletion | RequestType::ChatCompletionStream => false,
        RequestType::Responses | RequestType::ResponsesStream | RequestType::TextCompletion => true,
        _ => return (Vec::new(), Disposition::Bypass),
    };
    if harness == Harness::Codex && codex_background(ctx) {
        return (Vec::new(), Disposition::Bypass);
    }
    let mut walk = routing_walk(selector, req);
    let mut texts = Vec::new();
    let mut housekeeping = false;
    // Whether something other than a human turn came last.
    let mut trailing = true;
    for (index, m) in req.messages.iter().enumerate() {
        match m.role {
            Role::System | Role::Developer => {}
            Role::User => {
                let mut text = m.text_content();
                if selector.is_some() && !text.is_empty() {
                    let (routed, skipped) = walk.user_message(index, &text, text_only(m));
                    if skipped || routed.trim().is_empty() {
                        // Not routing text: like harness context, the
                        // earlier human turn stays the subject.
                        continue;
                    }
                    text = routed;
                }
                if text.trim().is_empty() {
                    // One turn can arrive as several items (an image after its
                    // text) in the Responses and Anthropic shapes.
                    trailing |= !responses && ctx.integration.as_deref() != Some("anthropic");
                    continue;
                }
                match kind(&text, harness) {
                    Kind::Human(t) => {
                        texts.push(t);
                        housekeeping = false;
                        trailing = false;
                    }
                    Kind::Context => {}
                    Kind::Housekeeping => {
                        housekeeping = true;
                        trailing = true;
                    }
                }
            }
            _ => trailing = true,
        }
    }
    if housekeeping || texts.is_empty() {
        return (Vec::new(), Disposition::Continuation);
    }
    let d = if trailing {
        Disposition::Continuation
    } else {
        Disposition::Classifiable
    };
    (texts, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogr_schemas::ChatMessage;

    fn run(ua: &str, msgs: &[(Role, &str)]) -> (Vec<String>, Disposition) {
        run_with(ua, msgs, None)
    }

    fn run_with(
        ua: &str,
        msgs: &[(Role, &str)],
        selector: Option<&Selector>,
    ) -> (Vec<String>, Disposition) {
        let mut ctx = Context::new(RequestType::ChatCompletion);
        ctx.headers.insert("user-agent".into(), ua.into());
        let req = ChatRequest {
            messages: msgs
                .iter()
                .map(|(r, t)| ChatMessage::text(*r, *t))
                .collect(),
            ..Default::default()
        };
        input_with(&ctx, &req, selector)
    }

    #[test]
    fn human_turns_and_continuations() {
        use Disposition::*;
        let (t, d) = run("x", &[(Role::System, "s"), (Role::User, "hi")]);
        assert_eq!((t, d), (vec!["hi".to_string()], Classifiable));
        let (t, d) = run(
            "x",
            &[
                (Role::User, "fix it"),
                (Role::Assistant, ""),
                (Role::Tool, "out"),
            ],
        );
        assert_eq!((t, d), (vec!["fix it".to_string()], Continuation));
        assert_eq!(run("x", &[(Role::System, "s")]).1, Continuation);
    }

    #[test]
    fn harness_text_is_not_human() {
        use Disposition::*;
        let ua = "claude-cli/2.1 (external)";
        let (t, d) = run(
            ua,
            &[(Role::User, "<system-reminder>ctx</system-reminder>do it")],
        );
        assert_eq!((t, d), (vec!["do it".to_string()], Classifiable));
        // A reminder alone leaves the earlier human turn the subject.
        let (t, d) = run(
            ua,
            &[
                (Role::User, "do it"),
                (Role::User, "<system-reminder>x</system-reminder>"),
            ],
        );
        assert_eq!((t, d), (vec!["do it".to_string()], Classifiable));
        let (t, d) = run(
            ua,
            &[
                (Role::User, "do it"),
                (Role::User, "<command-name>/clear</command-name>"),
            ],
        );
        assert_eq!((t.len(), d), (0, Continuation));
        // Other clients' markup is theirs.
        let (t, _) = run(
            "curl",
            &[(Role::User, "<system-reminder>x</system-reminder>")],
        );
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn strip_keeps_words_apart_and_unclosed_tags() {
        let tags = &[("<a>", "</a>")];
        assert_eq!(strip("x<a>1</a>y", tags), ("x y".into(), true));
        assert_eq!(strip("x<a>1", tags), ("x<a>1".into(), false));
    }

    #[test]
    fn routing_input_skips_and_strips_user_text() {
        use Disposition::*;
        let sel = Selector::new(&["^Client context:"], &[("<m>", "</m>")]).unwrap();
        let (t, d) = run_with(
            "x",
            &[
                (Role::User, "<m>memory</m> real question"),
                (Role::User, "Client context: tz=UTC"),
            ],
            Some(&sel),
        );
        let (t2, _) = run_with("x", &[(Role::User, "Client context: only")], Some(&sel));
        assert_eq!((t, d), (vec!["real question".to_string()], Classifiable));
        // Nothing else left: routing reads the last user message as sent.
        assert_eq!(t2, vec!["Client context: only".to_string()]);
    }

    #[test]
    fn codex_background_and_embeddings_bypass() {
        let mut ctx = Context::new(RequestType::Responses);
        ctx.headers
            .insert("user-agent".into(), "codex-cli/1".into());
        ctx.headers.insert(
            "x-codex-turn-metadata".into(),
            r#"{"request_kind":"compaction"}"#.into(),
        );
        let req = ChatRequest {
            messages: vec![ChatMessage::text(Role::User, "hi")],
            ..Default::default()
        };
        assert_eq!(input(&ctx, &req).1, Disposition::Bypass);
        let ctx = Context::new(RequestType::Embedding);
        assert_eq!(input(&ctx, &req).1, Disposition::Bypass);
    }
}
