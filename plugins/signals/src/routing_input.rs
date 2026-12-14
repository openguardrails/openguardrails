//! Ported from vLLM Semantic Router `pkg/routinginput/routinginput.go` and
//! `pkg/config/routing_input.go` (Apache-2.0) at 42578dd5b; re-implemented in Rust, changes: the
//! compiled selector lives in the gateway's config (no process-wide cache), regexes are the `regex`
//! crate (RE2 syntax).
//!
//! `routing_input` chooses the user text routing reads. A user message whose
//! text matches a skip pattern is not routing text and not a human turn (a
//! message that also carries images, audio or tool results is never
//! skipped); strip blocks cut `start…end` spans out of the routing text,
//! markers included. When nothing would be left, routing reads the last user
//! message with text instead. The request sent to the model is unchanged, and
//! guard questions (jailbreak, PII, safety) keep reading everything.

use regex::Regex;
use serde_json::{Value, json};

pub const MAX_SKIP_PATTERNS: usize = 32;
pub const MAX_PATTERN_BYTES: usize = 1024;
pub const MAX_STRIP_BLOCKS: usize = 32;
pub const MAX_MARKER_BYTES: usize = 256;

/// One block type: literal, case-sensitive start and end markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripBlock {
    pub start: String,
    pub end: String,
}

/// A compiled `routing_input` configuration.
#[derive(Debug, Clone)]
pub struct Selector {
    skip: Vec<Regex>,
    blocks: Vec<StripBlock>,
}

impl Selector {
    /// Compile `{skip_user_messages_matching: [..], strip_blocks: [{start, end}]}`.
    /// `Ok(None)` when it changes nothing. Errors name the field.
    pub fn from_config(v: &Value) -> Result<Option<Self>, String> {
        const P: &str = "routing_input";
        if v.is_null() {
            return Ok(None);
        }
        let o = v.as_object().ok_or(format!(
            "{P} must be an object {{skip_user_messages_matching, strip_blocks}}"
        ))?;
        if let Some(k) = o
            .keys()
            .find(|k| !matches!(k.as_str(), "skip_user_messages_matching" | "strip_blocks"))
        {
            return Err(format!("{P}: unknown field {k:?}"));
        }
        let list = |k: &str| -> Result<Vec<Value>, String> {
            match o.get(k) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(a)) => Ok(a.clone()),
                Some(_) => Err(format!("{P}.{k} must be an array")),
            }
        };
        let patterns = list("skip_user_messages_matching")?;
        if patterns.len() > MAX_SKIP_PATTERNS {
            return Err(format!(
                "{P}.skip_user_messages_matching: at most {MAX_SKIP_PATTERNS} patterns are allowed, got {}",
                patterns.len()
            ));
        }
        let mut skip = Vec::new();
        for (i, p) in patterns.iter().enumerate() {
            let field = format!("{P}.skip_user_messages_matching[{i}]");
            let p = p.as_str().ok_or(format!("{field}: must be a string"))?;
            if p.trim().is_empty() {
                return Err(format!("{field}: pattern must not be empty"));
            }
            if p.len() > MAX_PATTERN_BYTES {
                return Err(format!(
                    "{field}: pattern must be at most {MAX_PATTERN_BYTES} bytes"
                ));
            }
            let re = Regex::new(p).map_err(|e| format!("{field}: invalid RE2 pattern: {e}"))?;
            if re.is_match("") {
                return Err(format!(
                    "{field}: pattern matches empty text, so it would skip every user message"
                ));
            }
            skip.push(re);
        }
        let raw_blocks = list("strip_blocks")?;
        if raw_blocks.len() > MAX_STRIP_BLOCKS {
            return Err(format!(
                "{P}.strip_blocks: at most {MAX_STRIP_BLOCKS} blocks are allowed, got {}",
                raw_blocks.len()
            ));
        }
        let mut blocks = Vec::new();
        for (i, b) in raw_blocks.iter().enumerate() {
            let marker = |name: &str| -> Result<String, String> {
                let field = format!("{P}.strip_blocks[{i}].{name}");
                let m = b.get(name).and_then(Value::as_str).unwrap_or("");
                if m.trim().is_empty() {
                    return Err(format!("{field}: marker must not be empty"));
                }
                if m.len() > MAX_MARKER_BYTES {
                    return Err(format!(
                        "{field}: marker must be at most {MAX_MARKER_BYTES} bytes"
                    ));
                }
                Ok(m.to_string())
            };
            blocks.push(StripBlock {
                start: marker("start")?,
                end: marker("end")?,
            });
        }
        if skip.is_empty() && blocks.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self { skip, blocks }))
    }

    /// A selector from compiled parts (tests, importers).
    pub fn new(skip: &[&str], blocks: &[(&str, &str)]) -> Result<Self, String> {
        Self::from_config(&json!({
            "skip_user_messages_matching": skip,
            "strip_blocks": blocks.iter().map(|(s, e)| json!({"start": s, "end": e})).collect::<Vec<_>>(),
        }))
        .map(|s| s.unwrap_or(Self { skip: vec![], blocks: vec![] }))
    }

    /// Whether a user message with this text is left out of the routing text.
    pub fn skips_message(&self, text: &str) -> bool {
        !text.is_empty() && self.skip.iter().any(|r| r.is_match(text))
    }

    /// Cut the blocks from `text` in one left-to-right pass. The earliest
    /// start marker opens a block (the block listed first wins a tie), the
    /// first end marker after it closes it; a start marker without an end
    /// marker after it stays. Returns the rest (trimmed when a block was
    /// cut) and the cut blocks with their markers.
    pub fn strip(&self, text: &str) -> (String, Vec<String>) {
        if self.blocks.is_empty() || text.is_empty() {
            return (text.to_string(), Vec::new());
        }
        // Next start of each block at or after `position`; None = none left.
        let mut next: Vec<Option<Option<usize>>> = vec![None; self.blocks.len()];
        let mut kept = String::new();
        let mut removed = Vec::new();
        let (mut kept_from, mut position) = (0, 0);
        loop {
            let mut chosen: Option<(usize, usize)> = None;
            for (i, b) in self.blocks.iter().enumerate() {
                let at = match next[i] {
                    Some(None) => continue,
                    Some(Some(at)) if at >= position => at,
                    _ => match text[position..].find(&b.start) {
                        None => {
                            next[i] = Some(None);
                            continue;
                        }
                        Some(off) => {
                            next[i] = Some(Some(position + off));
                            position + off
                        }
                    },
                };
                if chosen.is_none_or(|(_, s)| at < s) {
                    chosen = Some((i, at));
                }
            }
            let Some((i, start)) = chosen else { break };
            let b = &self.blocks[i];
            let body = start + b.start.len();
            let Some(off) = text[body..].find(&b.end) else {
                next[i] = Some(None);
                continue;
            };
            let end = body + off + b.end.len();
            kept.push_str(&text[kept_from..start]);
            removed.push(text[start..end].to_string());
            kept_from = end;
            position = end;
        }
        if removed.is_empty() {
            return (text.to_string(), removed);
        }
        kept.push_str(&text[kept_from..]);
        (kept.trim().to_string(), removed)
    }

    /// Start a walk over a request's user messages. When the selector would
    /// leave none of them with routing text, the walk routes on the last one
    /// with text instead.
    pub fn walk<'a>(&'a self, messages: &[UserText]) -> Walk<'a> {
        Walk {
            selector: Some(self),
            turns: Vec::new(),
            keep: self.fallback(messages),
        }
    }

    fn fallback(&self, messages: &[UserText]) -> Option<usize> {
        let mut last = None;
        for m in messages.iter().rev() {
            if m.text.is_empty() {
                continue;
            }
            if last.is_none() {
                last = Some(m.index);
            }
            if m.text_only && self.skips_message(&m.text) {
                continue;
            }
            if !self.strip(&m.text).0.is_empty() {
                return None;
            }
        }
        last
    }
}

/// One user message as routing input reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserText {
    pub index: usize,
    pub text: String,
    /// Text is all the message carries (no media, no tool results).
    pub text_only: bool,
}

/// What routing input changed in one request. The removed text is for the
/// guard questions; never log it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub skipped_messages: usize,
    pub stripped_blocks: usize,
    /// Routing read the last user message with text because nothing else was left.
    pub fallback: bool,
    /// The user message the routing text came from.
    pub message_index: Option<usize>,
    pub stripped: Vec<String>,
    pub excluded_current: Vec<String>,
    pub excluded_prior: Vec<String>,
}

impl Outcome {
    pub fn changed(&self) -> bool {
        self.skipped_messages > 0 || self.stripped_blocks > 0
    }
}

#[derive(Debug, Clone)]
struct Turn {
    index: usize,
    text: String,
    routed: String,
    skipped: bool,
    stripped: Vec<String>,
}

/// A walk over the user messages of one request, in order.
#[derive(Debug, Clone)]
pub struct Walk<'a> {
    selector: Option<&'a Selector>,
    turns: Vec<Turn>,
    keep: Option<usize>,
}

impl Walk<'_> {
    /// A walk that changes nothing (no `routing_input`).
    pub fn none() -> Walk<'static> {
        Walk {
            selector: None,
            turns: Vec::new(),
            keep: None,
        }
    }

    /// Record one user message; returns its routing text and whether
    /// routing skips it.
    pub fn user_message(&mut self, index: usize, text: &str, text_only: bool) -> (String, bool) {
        let Some(s) = self.selector.filter(|_| !text.is_empty()) else {
            return (text.to_string(), false);
        };
        let mut t = Turn {
            index,
            text: text.to_string(),
            routed: String::new(),
            skipped: false,
            stripped: Vec::new(),
        };
        if Some(index) == self.keep {
            (t.routed, t.stripped) = s.strip(text);
            if t.routed.is_empty() {
                (t.routed, t.stripped) = (text.to_string(), Vec::new());
            }
        } else if text_only && s.skips_message(text) {
            t.skipped = true;
        } else {
            (t.routed, t.stripped) = s.strip(text);
        }
        let out = (t.routed.clone(), t.skipped);
        self.turns.push(t);
        out
    }

    pub fn outcome(&self) -> Outcome {
        let mut o = Outcome::default();
        let mut routing = None;
        for (pos, t) in self.turns.iter().enumerate() {
            if t.skipped {
                o.skipped_messages += 1;
                continue;
            }
            o.stripped_blocks += t.stripped.len();
            if !t.routed.is_empty() {
                routing = Some(pos);
            }
        }
        if let Some(r) = routing {
            o.message_index = Some(self.turns[r].index);
            o.stripped = self.turns[r].stripped.clone();
            o.fallback = o.message_index == self.keep;
        }
        if !o.changed() {
            return o;
        }
        for (pos, t) in self.turns.iter().enumerate() {
            match routing {
                Some(r) if pos < r => o.excluded_prior.push(t.text.clone()),
                Some(r) if pos == r => o.excluded_current.extend(t.stripped.iter().cloned()),
                _ => o.excluded_current.push(t.text.clone()),
            }
        }
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNTIME_CONTEXT: &str =
        r"(?s)^\s*OpenClaw runtime context:.*End OpenClaw runtime context\.\s*$";

    /// Upstream `TestNilSelectorSelectsEverything` (42578dd5b).
    #[test]
    fn empty_configuration_selects_everything() {
        assert!(Selector::from_config(&json!({})).unwrap().is_none());
        assert!(Selector::from_config(&Value::Null).unwrap().is_none());
        let mut w = Walk::none();
        assert_eq!(
            w.user_message(0, "Client context: a", true),
            ("Client context: a".into(), false)
        );
        assert!(!w.outcome().changed());
        assert_eq!(w.outcome().message_index, None);
    }

    #[test]
    fn invalid_settings_are_refused() {
        for bad in [
            json!({"skip_user_messages_matching": ["(unclosed"]}),
            json!({"skip_user_messages_matching": [".*"]}),
            json!({"skip_user_messages_matching": [" "]}),
            json!({"strip_blocks": [{"start": "<m>"}]}),
            json!({"other": 1}),
        ] {
            assert!(Selector::from_config(&bad).is_err(), "{bad}");
        }
    }

    /// Upstream `TestSkipsMessageMatchesRuntimeContextTurns` (42578dd5b).
    #[test]
    fn skips_message_matches_runtime_context_turns() {
        let s = Selector::new(&[RUNTIME_CONTEXT], &[]).unwrap();
        for (text, want) in [
            (
                "OpenClaw runtime context:\nConversation info: {\"chat_id\": \"chat-example\"}\nEnd OpenClaw runtime context.",
                true,
            ),
            (
                "  OpenClaw runtime context:\nEnd OpenClaw runtime context.\n",
                true,
            ),
            ("What does \"OpenClaw runtime context:\" mean?", false),
            (
                "OpenClaw runtime context:\nEnd OpenClaw runtime context.\nAnd now my question: what is on my calendar tomorrow?",
                false,
            ),
            ("", false),
        ] {
            assert_eq!(s.skips_message(text), want, "{text:?}");
        }
    }

    fn sel() -> Selector {
        Selector::new(&["^Client context:"], &[("<m>", "</m>")]).unwrap()
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// Upstream `TestWalkAssignsRemovedText` (42578dd5b).
    #[test]
    fn walk_assigns_removed_text() {
        let s = sel();
        // (index, text, text_only, routed, skipped)
        type M = (usize, &'static str, bool, &'static str, bool);
        let cases: Vec<(&str, Vec<M>, Outcome)> = vec![
            (
                "routing message between skipped turns",
                vec![
                    (0, "first question", true, "first question", false),
                    (1, "Client context: a", true, "", true),
                    (
                        3,
                        "<m>memory</m>\n\nsecond question",
                        true,
                        "second question",
                        false,
                    ),
                    (4, "Client context: b", true, "", true),
                ],
                Outcome {
                    skipped_messages: 2,
                    stripped_blocks: 1,
                    message_index: Some(3),
                    stripped: strs(&["<m>memory</m>"]),
                    excluded_current: strs(&["<m>memory</m>", "Client context: b"]),
                    excluded_prior: strs(&["first question", "Client context: a"]),
                    ..Default::default()
                },
            ),
            (
                "every user message skipped",
                vec![(0, "Client context: a", true, "", true)],
                Outcome {
                    skipped_messages: 1,
                    excluded_current: strs(&["Client context: a"]),
                    ..Default::default()
                },
            ),
            (
                "a trailing message that is only a block is current text",
                vec![
                    (0, "question", true, "question", false),
                    (1, "<m>memory</m>", true, "", false),
                ],
                Outcome {
                    stripped_blocks: 1,
                    message_index: Some(0),
                    excluded_current: strs(&["<m>memory</m>"]),
                    ..Default::default()
                },
            ),
            (
                "a message with media is never skipped",
                vec![(0, "Client context: a", false, "Client context: a", false)],
                Outcome {
                    message_index: Some(0),
                    ..Default::default()
                },
            ),
            (
                "nothing removed",
                vec![
                    (0, "question", true, "question", false),
                    (2, "follow-up", true, "follow-up", false),
                ],
                Outcome {
                    message_index: Some(2),
                    ..Default::default()
                },
            ),
        ];
        for (name, messages, want) in cases {
            // Upstream walks without telling the messages here: no fallback.
            let mut w = s.walk(&[]);
            for (i, text, only, routed, skipped) in messages {
                assert_eq!(
                    w.user_message(i, text, only),
                    (routed.to_string(), skipped),
                    "{name}: {text}"
                );
            }
            assert_eq!(w.outcome(), want, "{name}");
        }
    }

    /// Upstream `TestAWalkRoutesOnTheLastUserMessageWhenRoutingInputLeavesNone` (42578dd5b).
    #[test]
    fn a_walk_routes_on_the_last_user_message_when_routing_input_leaves_none() {
        let s = sel();
        let u = |index, text: &str| UserText {
            index,
            text: text.into(),
            text_only: true,
        };
        let cases = vec![
            (
                vec![u(0, "Client context: a"), u(2, "Client context: b")],
                vec!["", "Client context: b"],
                Outcome {
                    skipped_messages: 1,
                    fallback: true,
                    message_index: Some(2),
                    excluded_prior: strs(&["Client context: a"]),
                    ..Default::default()
                },
            ),
            (
                vec![u(0, "Client context: a"), u(1, "<m>memory</m>")],
                vec!["", "<m>memory</m>"],
                Outcome {
                    skipped_messages: 1,
                    fallback: true,
                    message_index: Some(1),
                    excluded_prior: strs(&["Client context: a"]),
                    ..Default::default()
                },
            ),
            (
                vec![u(0, "question"), u(1, "Client context: b")],
                vec!["question", ""],
                Outcome {
                    skipped_messages: 1,
                    message_index: Some(0),
                    excluded_current: strs(&["Client context: b"]),
                    ..Default::default()
                },
            ),
        ];
        for (messages, routed, want) in cases {
            let mut w = s.walk(&messages);
            for (m, r) in messages.iter().zip(routed) {
                assert_eq!(
                    w.user_message(m.index, &m.text, m.text_only).0,
                    r,
                    "{}",
                    m.text
                );
            }
            assert_eq!(w.outcome(), want);
        }
    }

    /// Upstream `TestStrip` (42578dd5b).
    #[test]
    #[allow(clippy::type_complexity)]
    fn strip() {
        let mem = ("<relevant-memories>", "</relevant-memories>");
        let rec = ("<recalled-memories>", "</recalled-memories>");
        let cases: Vec<(Vec<(&str, &str)>, &str, &str, Vec<&str>)> = vec![
            (
                vec![mem],
                "<relevant-memories>\n- prefers short answers\n</relevant-memories>\n\nWhat is on my calendar tomorrow?",
                "What is on my calendar tomorrow?",
                vec!["<relevant-memories>\n- prefers short answers\n</relevant-memories>"],
            ),
            (
                vec![mem, rec],
                "<recalled-memories>a</recalled-memories> one <relevant-memories>b</relevant-memories> two",
                "one  two",
                vec![
                    "<recalled-memories>a</recalled-memories>",
                    "<relevant-memories>b</relevant-memories>",
                ],
            ),
            (
                vec![("<m>", "</m>")],
                "<m>outer <m>inner</m> tail</m> question",
                "tail</m> question",
                vec!["<m>outer <m>inner</m>"],
            ),
            (
                vec![mem],
                "<relevant-memories>\n- cut off by the client\n\nWhat is on my calendar tomorrow?",
                "<relevant-memories>\n- cut off by the client\n\nWhat is on my calendar tomorrow?",
                vec![],
            ),
            (
                vec![mem, rec],
                "<relevant-memories> open <recalled-memories>x</recalled-memories> question",
                "<relevant-memories> open  question",
                vec!["<recalled-memories>x</recalled-memories>"],
            ),
            (
                vec![("<mem", "</never>"), ("<memory>", "</memory>")],
                "<memory>x</memory> question",
                "question",
                vec!["<memory>x</memory>"],
            ),
            (
                vec![("---", "---")],
                "---\nclient: example\n---\nquestion",
                "question",
                vec!["---\nclient: example\n---"],
            ),
            (
                vec![mem],
                "</relevant-memories> question <relevant-memories>",
                "</relevant-memories> question <relevant-memories>",
                vec![],
            ),
            (
                vec![mem],
                "<relevant-memories>x</relevant-memories>\n",
                "",
                vec!["<relevant-memories>x</relevant-memories>"],
            ),
            (
                vec![mem],
                "  question with surrounding space  ",
                "  question with surrounding space  ",
                vec![],
            ),
        ];
        for (blocks, text, want, removed) in cases {
            let s = Selector::new(&[], &blocks).unwrap();
            assert_eq!(
                s.strip(text),
                (want.to_string(), strs(&removed)),
                "{text:?}"
            );
        }
    }
}
