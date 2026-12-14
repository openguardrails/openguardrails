//! What a CEL expression reads: the content facts and the fields of a map
//! variable (`signals.<name>`), found without evaluating it. Routing rules,
//! model routers and guardrail conditions use it to compute only what an
//! expression mentions.

use std::collections::BTreeSet;

/// Every fact variable.
pub const NAMES: [&str; 17] = [
    "input_tokens",
    "turns",
    "has_image",
    "has_audio",
    "has_tools",
    "in_tool_loop",
    "language",
    "last_user_text",
    "tool_definitions",
    "tool_calls",
    "tool_results",
    "failed_tool_results",
    "invalid_tool_calls",
    "active_tool_loop",
    "assistant_turns",
    "tool_choice",
    "flow_tool_result",
];

/// `expr` with string literals blanked out (same length in chars).
pub fn code_only(expr: &str) -> String {
    let mut code = String::with_capacity(expr.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in expr.chars() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
                code.push(' ');
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                    code.push(' ');
                } else {
                    code.push(c);
                }
            }
        }
    }
    code
}

/// Whether `ident` appears in `expr` as a top-level identifier (outside
/// string literals, not a field of something else).
pub fn references_identifier(expr: &str, ident: &str) -> bool {
    let code = code_only(expr);
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    code.match_indices(ident).any(|(i, _)| {
        let before = code[..i].chars().next_back();
        let after = code[i + ident.len()..].chars().next();
        before.is_none_or(|c| !is_ident(c) && c != '.') && after.is_none_or(|c| !is_ident(c))
    })
}

/// Names of the signals a CEL expression reads (`signals.<name>`,
/// `signals["<name>"]`, `has(signals.<name>)`); a `<name>_p` read counts as
/// `<name>`.
pub fn signals_referenced(expr: &str) -> Vec<String> {
    fields_referenced(expr, "signals")
}

/// Names a CEL expression reads from the map variable `var` (`var.<name>`,
/// `var["<name>"]`, `has(var.<name>)`); a `<name>_p` read counts as `<name>`.
pub fn fields_referenced(expr: &str, var: &str) -> Vec<String> {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = BTreeSet::new();
    let mut add = |n: &str| {
        if n.is_empty() {
            return;
        }
        out.insert(n.strip_suffix("_p").unwrap_or(n).to_string());
    };
    let index = format!("{var}[");
    // Index form, read from the raw expression.
    for (i, _) in expr.match_indices(&index) {
        let before = expr[..i].chars().next_back();
        if before.is_some_and(|c| is_ident(c) || c == '.') {
            continue;
        }
        let rest = &expr[i + index.len()..];
        let rest = rest.trim_start();
        let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            continue;
        };
        if let Some(end) = rest[1..].find(q) {
            add(&rest[1..1 + end]);
        }
    }
    let code = code_only(expr);
    let dot = format!("{var}.");
    for (i, _) in code.match_indices(&dot) {
        let before = code[..i].chars().next_back();
        if before.is_some_and(|c| is_ident(c) || c == '.') {
            continue;
        }
        let name: String = code[i + dot.len()..]
            .chars()
            .take_while(|c| is_ident(*c))
            .collect();
        add(&name);
    }
    out.into_iter().collect()
}

/// The facts an expression reads.
pub fn referenced(expr: &str) -> Vec<&'static str> {
    NAMES
        .iter()
        .copied()
        .filter(|n| references_identifier(expr, n))
        .collect()
}
