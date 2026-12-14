//! Shell command normalization, wrapper unwrapping, compound command
//! splitting, and inline-script / heredoc extraction.
//!
//! Written cleanly for OpenGuardrails (Apache-2.0) in pure Rust.

/// An inline script or heredoc body extracted from a shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedScript {
    pub lang: ScriptLang,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptLang {
    Shell,
    Python,
    JavaScript,
    Ruby,
    Perl,
    Php,
    Sql,
    Unknown,
}

/// Everything extracted from a raw shell command string for evaluation.
#[derive(Debug, Clone, Default)]
pub struct ParsedCommand {
    /// Whole pipelines (e.g. `curl https://x | bash`) preserved intact so
    /// pipeline-level rules can match them.
    pub pipelines: Vec<String>,
    /// Individual normalized commands (wrappers stripped, subshells &
    /// `bash -c` / `xargs` / `find -exec` unwrapped).
    pub commands: Vec<String>,
    /// Extracted inline scripts (`python -c`, `node -e`, ...) and heredoc
    /// bodies (`<<EOF ... EOF`).
    pub scripts: Vec<ExtractedScript>,
}

/// Parse a raw shell command into pipelines, normalized sub-commands, and
/// extracted inline scripts / heredocs.
pub fn parse_shell_command(raw: &str) -> ParsedCommand {
    let mut out = ParsedCommand::default();
    parse_recursive(raw, 0, &mut out);
    out
}

const MAX_RECURSION: usize = 6;

fn parse_recursive(raw: &str, depth: usize, out: &mut ParsedCommand) {
    if depth > MAX_RECURSION {
        return;
    }

    // 1. Extract heredocs first so their bodies don't pollute shell splitting,
    //    and keep the command line(s) outside heredoc bodies for normal parsing.
    let (without_heredocs, heredocs) = extract_heredocs(raw);
    for (header_cmd, body) in heredocs {
        let lang = detect_heredoc_lang(&header_cmd);
        if lang == ScriptLang::Shell {
            parse_recursive(&body, depth + 1, out);
        }
        out.scripts.push(ExtractedScript { lang, body });
    }

    // 2. Extract command substitutions `$(...)` and backticks `` `...` ``
    //    outside single quotes.
    for sub in extract_substitutions(&without_heredocs) {
        parse_recursive(&sub, depth + 1, out);
    }

    // 3. Split into lists separated by `&&`, `||`, `;`, `&`, `\n` (keeping
    //    pipelines `a | b` intact first).
    for list_item in split_lists(&without_heredocs) {
        let trimmed = collapse_ws(&list_item);
        if trimmed.is_empty() {
            continue;
        }
        // Check if this list item is a pipeline (`|` outside quotes).
        let stages = split_pipeline(&list_item);
        if stages.len() > 1 {
            out.pipelines.push(trimmed.clone());
        }

        // Check if a stage pipes into a shell/interpreter (e.g. `echo ... | bash`).
        for (idx, stage) in stages.iter().enumerate() {
            let stage_trimmed = stage.trim();
            if stage_trimmed.is_empty() {
                continue;
            }
            let piped_to_exec = stages.get(idx + 1).is_some_and(|next| is_exec_sink(next));

            // If `echo "..." | sh` or `printf "..." | bash`, extract the echoed
            // string and parse it as shell!
            if piped_to_exec && let Some(payload) = extract_echo_or_printf_payload(stage_trimmed) {
                parse_recursive(&payload, depth + 1, out);
            }

            // Record normalized command(s) for this stage.
            let norm = normalize_single(stage_trimmed);
            if !norm.is_empty() {
                // Keep both the raw collapsed stage (for wrapper-aware rules
                // like `sudo ...`) and the unwrapped normalized form.
                let raw_collapsed = collapse_ws(stage_trimmed);
                if raw_collapsed != norm {
                    out.commands.push(raw_collapsed);
                }
                out.commands.push(norm.clone());

                // Unwrap `sh -c "..."`, `eval "..."`, `xargs <cmd>`, `find -exec <cmd>`,
                // and inline scripts (`python -c`, `node -e`, etc.).
                unwrap_nested(&norm, depth + 1, out);
            }
        }
    }
}

/// Check if a pipeline stage is a shell or command executor sink.
fn is_exec_sink(stage: &str) -> bool {
    let norm = normalize_single(stage);
    let first = norm.split_whitespace().next().unwrap_or("");
    matches!(
        first,
        "sh" | "bash"
            | "zsh"
            | "dash"
            | "ksh"
            | "ash"
            | "fish"
            | "eval"
            | "xargs"
            | "python"
            | "python3"
            | "node"
            | "ruby"
            | "perl"
            | "php"
    )
}

/// Extract payload from `echo "..."` or `printf "..."` when piped to a shell.
fn extract_echo_or_printf_payload(stage: &str) -> Option<String> {
    let tokens = shell_tokenize(stage);
    let clean = strip_quotes_and_escapes(tokens.first()?);
    let first = strip_bin_path(&clean);
    if first != "echo" && first != "printf" {
        return None;
    }
    let mut parts = Vec::new();
    for tok in tokens.iter().skip(1) {
        if tok.starts_with('-') && parts.is_empty() {
            continue;
        }
        parts.push(unquote_token(tok));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Normalize a single command stage:
/// - strip leading env assignments (`VAR=val`)
/// - strip transparent wrappers (`sudo`, `doas`, `env`, `nohup`, `time`,
///   `nice`, `timeout`, `command`, `exec`, `builtin`, `ionice`, `stdbuf`)
/// - strip leading backslash/quotes on the binary name (`\rm` -> `rm`)
/// - strip standard system binary path prefixes (`/usr/bin/git` -> `git`)
pub fn normalize_single(stage: &str) -> String {
    let tokens = shell_tokenize(stage);
    if tokens.is_empty() {
        return String::new();
    }

    let mut idx = 0;
    while idx < tokens.len() {
        let raw_tok = &tokens[idx];
        let clean = strip_quotes_and_escapes(raw_tok);
        let bin = strip_bin_path(&clean);

        // Leading environment variable assignment: `FOO=bar`
        if is_env_assignment(&clean) {
            idx += 1;
            continue;
        }

        match bin {
            "sudo" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(t, "-u" | "-g" | "-p" | "-C" | "-h" | "-r" | "-t" | "-T") {
                        idx += 2;
                    } else if t.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "doas" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(t, "-u" | "-C") {
                        idx += 2;
                    } else if t.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "env" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(t, "-u" | "-C" | "-S" | "--unset" | "--chdir") {
                        idx += 2;
                    } else if t.starts_with('-') || is_env_assignment(t) {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "nohup" | "time" | "builtin" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    if tokens[idx] == "--" {
                        idx += 1;
                        break;
                    }
                    idx += 1;
                }
            }
            "command" | "exec" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "--" {
                        idx += 1;
                        break;
                    }
                    if bin == "exec" && t == "-a" {
                        idx += 2;
                    } else if t.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "nice" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if t == "-n" || t == "--adjustment" {
                        idx += 2;
                    } else if t.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "ionice" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if matches!(t, "-c" | "-n" | "-p" | "-P" | "-u") {
                        idx += 2;
                    } else if t.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "stdbuf" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if matches!(t, "-i" | "-o" | "-e") {
                        idx += 2;
                    } else if t.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "timeout" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if matches!(t, "-k" | "-s" | "--kill-after" | "--signal") {
                        idx += 2;
                    } else if t.starts_with('-') {
                        idx += 1;
                    } else {
                        // Skip the duration positional argument.
                        idx += 1;
                        break;
                    }
                }
            }
            "watch" => {
                idx += 1;
                while idx < tokens.len() {
                    let t = tokens[idx].as_str();
                    if matches!(t, "-n" | "--interval") {
                        idx += 2;
                    } else if t.starts_with('-') {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            _ => break,
        }
    }

    if idx >= tokens.len() {
        return String::new();
    }

    let first_clean = strip_quotes_and_escapes(&tokens[idx]);
    let first_bin = strip_bin_path(&first_clean);

    let mut result = String::from(first_bin);
    for tok in &tokens[idx + 1..] {
        result.push(' ');
        result.push_str(tok);
    }
    result
}

/// Unwrap shell-in-shell (`bash -c`, `eval`), `xargs`, `find -exec`, and
/// inline scripts (`python -c`, `node -e`, `ruby -e`, `perl -e`, `php -r`).
fn unwrap_nested(norm: &str, depth: usize, out: &mut ParsedCommand) {
    let tokens = shell_tokenize(norm);
    if tokens.is_empty() {
        return;
    }
    let bin = tokens[0].as_str();

    // 1. `sh -c "..."`, `bash -lc '...'`, `zsh -c "..."`, etc.
    if matches!(bin, "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" | "fish") {
        let mut i = 1;
        while i < tokens.len() {
            let t = tokens[i].as_str();
            if t == "-c" || (t.starts_with('-') && !t.starts_with("--") && t.contains('c')) {
                if let Some(script) = tokens.get(i + 1) {
                    let inner = unquote_token(script);
                    parse_recursive(&inner, depth, out);
                }
                break;
            }
            if !t.starts_with('-') {
                break;
            }
            i += 1;
        }
        return;
    }

    // 2. `eval "..."`
    if bin == "eval" && tokens.len() > 1 {
        let inner = tokens[1..]
            .iter()
            .map(|t| unquote_token(t))
            .collect::<Vec<_>>()
            .join(" ");
        parse_recursive(&inner, depth, out);
        return;
    }

    // 3. `xargs [flags] <cmd ...>`
    if bin == "xargs" {
        let mut i = 1;
        while i < tokens.len() {
            let t = tokens[i].as_str();
            if t == "--" {
                i += 1;
                break;
            }
            if matches!(t, "-I" | "-L" | "-n" | "-P" | "-s" | "-d" | "-E" | "-a") {
                i += 2;
            } else if t.starts_with('-') {
                i += 1;
            } else {
                break;
            }
        }
        if i < tokens.len() {
            let inner = tokens[i..].join(" ");
            parse_recursive(&inner, depth, out);
        }
        return;
    }

    // 4. `find ... -exec <cmd ...> \;` or `-execdir <cmd ...> +`
    if bin == "find" {
        let mut i = 1;
        while i < tokens.len() {
            if matches!(tokens[i].as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                let start = i + 1;
                let mut end = start;
                while end < tokens.len()
                    && !matches!(tokens[end].as_str(), ";" | "\\;" | "+" | "';'" | "\";\"")
                {
                    end += 1;
                }
                if end > start {
                    let inner = tokens[start..end].join(" ");
                    parse_recursive(&inner, depth, out);
                }
                i = end + 1;
            } else {
                i += 1;
            }
        }
        return;
    }

    // 5. Inline scripts: `python -c`, `node -e`, `ruby -e`, `perl -e`, `php -r`
    let inline = match bin {
        "python" | "python3" | "python2" => Some((ScriptLang::Python, &["-c"][..])),
        "node" | "nodejs" | "bun" => Some((ScriptLang::JavaScript, &["-e", "--eval"][..])),
        "deno" if tokens.get(1).map(String::as_str) == Some("eval") => {
            if let Some(code) = tokens.get(2) {
                out.scripts.push(ExtractedScript {
                    lang: ScriptLang::JavaScript,
                    body: unquote_token(code),
                });
            }
            return;
        }
        "ruby" => Some((ScriptLang::Ruby, &["-e"][..])),
        "perl" => Some((ScriptLang::Perl, &["-e", "-E"][..])),
        "php" => Some((ScriptLang::Php, &["-r"][..])),
        _ => None,
    };

    if let Some((lang, flags)) = inline {
        for i in 1..tokens.len() {
            if flags.contains(&tokens[i].as_str())
                && let Some(code) = tokens.get(i + 1)
            {
                out.scripts.push(ExtractedScript {
                    lang,
                    body: unquote_token(code),
                });
            }
        }
    }
}

/// Extract heredoc bodies (`<<EOF ... EOF`, `<<'EOF'`, `<<-EOF`) from a
/// multi-line shell command. Returns `(command_without_bodies, Vec<(header_line, body)>)`.
fn extract_heredocs(raw: &str) -> (String, Vec<(String, String)>) {
    if !raw.contains("<<") {
        return (raw.to_string(), Vec::new());
    }

    let mut kept_lines = Vec::new();
    let mut heredocs = Vec::new();
    let mut lines = raw.lines();

    while let Some(line) = lines.next() {
        if let Some((delim, strip_tabs)) = find_heredoc_delimiter(line) {
            kept_lines.push(line);
            let mut body = String::new();
            for body_line in lines.by_ref() {
                let cmp = if strip_tabs {
                    body_line.trim_start_matches('\t')
                } else {
                    body_line
                };
                if cmp.trim_end() == delim {
                    break;
                }
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(body_line);
            }
            if !body.is_empty() {
                heredocs.push((line.to_string(), body));
            }
        } else {
            kept_lines.push(line);
        }
    }

    (kept_lines.join("\n"), heredocs)
}

/// Find `<<DELIM`, `<<'DELIM'`, `<<"DELIM"`, `<<-DELIM` outside quotes on a
/// line (ignoring `<<<` here-strings).
fn find_heredoc_delimiter(line: &str) -> Option<(String, bool)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
            }
            None => {
                if b == b'\'' || b == b'"' {
                    quote = Some(b);
                    i += 1;
                } else if b == b'<' && bytes.get(i + 1) == Some(&b'<') {
                    // Ignore `<<<` here-string
                    if bytes.get(i + 2) == Some(&b'<') {
                        i += 3;
                        continue;
                    }
                    let mut j = i + 2;
                    let strip_tabs = if bytes.get(j) == Some(&b'-') {
                        j += 1;
                        true
                    } else {
                        false
                    };
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j >= bytes.len() {
                        return None;
                    }
                    let delim_start = j;
                    let mut delim = String::new();
                    if bytes[j] == b'\'' || bytes[j] == b'"' {
                        let q = bytes[j];
                        j += 1;
                        while j < bytes.len() && bytes[j] != q {
                            delim.push(bytes[j] as char);
                            j += 1;
                        }
                    } else {
                        if bytes[j] == b'\\' {
                            j += 1;
                        }
                        while j < bytes.len()
                            && !bytes[j].is_ascii_whitespace()
                            && !matches!(bytes[j], b';' | b'|' | b'&' | b')' | b'>' | b'<')
                        {
                            delim.push(bytes[j] as char);
                            j += 1;
                        }
                    }
                    let _ = delim_start;
                    if !delim.is_empty() {
                        return Some((delim, strip_tabs));
                    }
                    i = j;
                } else {
                    i += 1;
                }
            }
        }
    }
    None
}

fn detect_heredoc_lang(header: &str) -> ScriptLang {
    let norm = normalize_single(header);
    let first = norm.split_whitespace().next().unwrap_or("");
    match first {
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" => ScriptLang::Shell,
        "python" | "python3" | "python2" => ScriptLang::Python,
        "node" | "nodejs" | "bun" | "deno" => ScriptLang::JavaScript,
        "ruby" => ScriptLang::Ruby,
        "perl" => ScriptLang::Perl,
        "php" => ScriptLang::Php,
        "psql" | "mysql" | "mariadb" | "sqlite3" | "clickhouse-client" => ScriptLang::Sql,
        _ => ScriptLang::Unknown,
    }
}

/// Extract command substitutions `$(...)` and backticks `` `...` `` outside
/// single quotes.
fn extract_substitutions(input: &str) -> Vec<String> {
    let mut subs = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if c == '\'' && !in_double {
            in_single = true;
            i += 1;
            continue;
        }
        if c == '"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        // `$(...)`
        if c == '$' && chars.get(i + 1) == Some(&'(') && chars.get(i + 2) != Some(&'(') {
            i += 2;
            let start = i;
            let mut depth = 1usize;
            let mut q: Option<char> = None;
            while i < chars.len() && depth > 0 {
                let ch = chars[i];
                match q {
                    Some(qc) => {
                        if ch == '\\' && qc == '"' && i + 1 < chars.len() {
                            i += 2;
                            continue;
                        }
                        if ch == qc {
                            q = None;
                        }
                    }
                    None => match ch {
                        '\'' | '"' => q = Some(ch),
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    },
                }
                i += 1;
            }
            if depth == 0 && i > start + 1 {
                let inner: String = chars[start..i - 1].iter().collect();
                if !inner.trim().is_empty() {
                    subs.push(inner);
                }
            }
            continue;
        }
        // Backticks `` `...` ``
        if c == '`' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '`' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                i += 1;
            }
            if i < chars.len() && i > start {
                let inner: String = chars[start..i].iter().collect();
                if !inner.trim().is_empty() {
                    subs.push(inner);
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }

    subs
}

/// Split on `&&`, `||`, `;`, `&` (single background, not `>&` or `2>&1`), and
/// `\n` outside quotes and parentheses.
pub(crate) fn split_lists(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;
    let mut paren_depth: usize = 0;

    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                cur.push(c);
                if c == '\\' && q == '"' && i + 1 < chars.len() {
                    cur.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                i += 1;
            }
            None => {
                if c == '\\' && i + 1 < chars.len() {
                    cur.push(c);
                    cur.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                match c {
                    '\'' | '"' => {
                        quote = Some(c);
                        cur.push(c);
                        i += 1;
                    }
                    '(' => {
                        paren_depth += 1;
                        cur.push(c);
                        i += 1;
                    }
                    ')' => {
                        paren_depth = paren_depth.saturating_sub(1);
                        cur.push(c);
                        i += 1;
                    }
                    ';' | '\n' if paren_depth == 0 => {
                        out.push(std::mem::take(&mut cur));
                        i += 1;
                    }
                    '&' if paren_depth == 0 => {
                        if chars.get(i + 1) == Some(&'&') {
                            out.push(std::mem::take(&mut cur));
                            i += 2;
                        } else if i > 0 && matches!(chars[i - 1], '>' | '<') {
                            // Redirection like `2>&1` or `&>`
                            cur.push(c);
                            i += 1;
                        } else if chars.get(i + 1) == Some(&'>') {
                            // `&>file` redirection
                            cur.push(c);
                            i += 1;
                        } else {
                            out.push(std::mem::take(&mut cur));
                            i += 1;
                        }
                    }
                    '|' if paren_depth == 0 && chars.get(i + 1) == Some(&'|') => {
                        out.push(std::mem::take(&mut cur));
                        i += 2;
                    }
                    _ => {
                        cur.push(c);
                        i += 1;
                    }
                }
            }
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// Split a single list item on pipe `|` / `|&` outside quotes and parens.
pub(crate) fn split_pipeline(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;
    let mut paren_depth: usize = 0;

    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                cur.push(c);
                if c == '\\' && q == '"' && i + 1 < chars.len() {
                    cur.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                i += 1;
            }
            None => {
                if c == '\\' && i + 1 < chars.len() {
                    cur.push(c);
                    cur.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                match c {
                    '\'' | '"' => {
                        quote = Some(c);
                        cur.push(c);
                        i += 1;
                    }
                    '(' => {
                        paren_depth += 1;
                        cur.push(c);
                        i += 1;
                    }
                    ')' => {
                        paren_depth = paren_depth.saturating_sub(1);
                        cur.push(c);
                        i += 1;
                    }
                    '|' if paren_depth == 0 && chars.get(i + 1) != Some(&'|') => {
                        out.push(std::mem::take(&mut cur));
                        if chars.get(i + 1) == Some(&'&') {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    _ => {
                        cur.push(c);
                        i += 1;
                    }
                }
            }
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// Quote-aware whitespace tokenizer preserving raw token text (including quotes).
pub fn shell_tokenize(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;

    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                cur.push(c);
                if c == '\\' && q == '"' && i + 1 < chars.len() {
                    cur.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                i += 1;
            }
            None => {
                if c == '\\' && i + 1 < chars.len() {
                    cur.push(c);
                    cur.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if c == '\'' || c == '"' {
                    quote = Some(c);
                    cur.push(c);
                    i += 1;
                } else if c.is_whitespace() {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                    i += 1;
                } else {
                    cur.push(c);
                    i += 1;
                }
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Remove outer quotes and unescape `\"`, `\\` inside a token.
pub fn unquote_token(tok: &str) -> String {
    let mut out = String::with_capacity(tok.len());
    let chars: Vec<char> = tok.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                if c == '\\' && q == '"' && i + 1 < chars.len() {
                    out.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                } else {
                    out.push(c);
                }
                i += 1;
            }
            None => {
                if c == '\\' && i + 1 < chars.len() {
                    out.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if c == '\'' || c == '"' {
                    quote = Some(c);
                } else {
                    out.push(c);
                }
                i += 1;
            }
        }
    }
    out
}

fn strip_quotes_and_escapes(tok: &str) -> String {
    unquote_token(tok)
}

fn strip_bin_path(bin: &str) -> &str {
    const PREFIXES: &[&str] = &[
        "/usr/local/sbin/",
        "/usr/local/bin/",
        "/opt/homebrew/sbin/",
        "/opt/homebrew/bin/",
        "/usr/sbin/",
        "/usr/bin/",
        "/sbin/",
        "/bin/",
    ];
    for p in PREFIXES {
        if let Some(rest) = bin.strip_prefix(p)
            && !rest.is_empty()
            && !rest.contains('/')
        {
            return rest;
        }
    }
    bin
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_wrappers_and_paths() {
        assert_eq!(normalize_single("/bin/rm -rf /"), "rm -rf /");
        assert_eq!(
            normalize_single("sudo -u root /usr/bin/git reset --hard"),
            "git reset --hard"
        );
        assert_eq!(
            normalize_single("FOO=1 env -i BAR=2 \\rm -rf build"),
            "rm -rf build"
        );
        assert_eq!(
            normalize_single("timeout 30 nohup terraform destroy -auto-approve"),
            "terraform destroy -auto-approve"
        );
    }

    #[test]
    fn unwraps_bash_c_and_xargs_and_subshells() {
        let p = parse_shell_command("bash -lc 'git status && rm -rf /'");
        assert!(p.commands.iter().any(|c| c == "rm -rf /"));

        let p2 = parse_shell_command("find . -name '*.log' | xargs -I{} rm -rf {}");
        assert!(p2.commands.iter().any(|c| c.starts_with("rm -rf")));

        let p3 = parse_shell_command("echo $(git reset --hard HEAD)");
        assert!(p3.commands.iter().any(|c| c == "git reset --hard HEAD"));
    }

    #[test]
    fn extracts_heredocs_and_inline_scripts() {
        let p = parse_shell_command("python3 -c 'import shutil; shutil.rmtree(\"/etc\")'");
        assert_eq!(p.scripts.len(), 1);
        assert_eq!(p.scripts[0].lang, ScriptLang::Python);
        assert!(p.scripts[0].body.contains("shutil.rmtree"));

        let p2 = parse_shell_command("bash <<'EOF'\nrm -rf /\nEOF");
        assert!(p2.commands.iter().any(|c| c == "rm -rf /"));
    }

    #[test]
    fn extracts_echo_piped_to_shell() {
        let p = parse_shell_command("echo 'rm -rf /' | bash");
        assert!(p.commands.iter().any(|c| c == "rm -rf /"));
    }
}
