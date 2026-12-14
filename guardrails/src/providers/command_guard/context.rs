//! Context-aware argument sanitization for shell commands.
//!
//! Replaces non-executable data arguments (commit messages, grep search
//! patterns, echo/printf output, PR/issue bodies, jq filters) with safe
//! placeholders before destructive-pattern matching, preventing false
//! positives such as `git commit -m "block rm -rf /"` or
//! `rg "DROP TABLE" src/`.
//!
//! Command substitutions (`$(...)`, backticks) and shell pipes (`echo ... | sh`)
//! are extracted separately by [`super::normalize`] before sanitization, so
//! executable payloads hidden inside data arguments are still caught.
//!
//! Written cleanly for OpenGuardrails (Apache-2.0).

use super::normalize::shell_tokenize;

const PLACEHOLDER: &str = "__DATA__";

/// Sanitize data-only argument positions in a single normalized command so
/// pattern matching only inspects executable syntax and meaningful arguments.
pub fn sanitize_command(cmd: &str) -> String {
    let tokens = shell_tokenize(cmd);
    if tokens.len() <= 1 {
        return cmd.to_string();
    }

    let bin = tokens[0].as_str();
    match bin {
        // Output-only commands (if piped to sh/bash, normalize.rs already
        // extracted their payload as a separate command).
        "echo" | "printf" => {
            let mut out = vec![tokens[0].clone()];
            for tok in &tokens[1..] {
                if tok.starts_with('-') {
                    out.push(tok.clone());
                } else if is_redirection_token(tok) {
                    // Keep redirections (e.g., `echo x > /etc/passwd`)!
                    out.push(tok.clone());
                } else {
                    out.push(PLACEHOLDER.to_string());
                }
            }
            // If there is a redirection target like `> /etc/passwd`, preserve
            // the token right after `>` / `>>`.
            preserve_redirection_targets(&tokens, &mut out);
            out.join(" ")
        }

        // Search tools: the search pattern is data, not a command.
        "grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack" => sanitize_search_tool(&tokens),

        // `git commit -m "..."`, `git tag -m "..."`, `git notes add -m "..."`,
        // `git log --grep="..."`, `git stash push -m "..."`
        "git" => sanitize_git(&tokens),

        // `gh pr create --title ... --body ...`, `gh issue create ...`,
        // `gh issue comment ...`, `gh pr comment ...`
        "gh" => sanitize_gh(&tokens),

        // `jq '<filter>' ...`
        "jq" => sanitize_first_positional(&tokens, &["-f", "--from-file", "--arg", "--argjson"]),

        _ => cmd.to_string(),
    }
}

fn is_redirection_token(tok: &str) -> bool {
    tok.starts_with('>')
        || tok.starts_with('<')
        || tok.starts_with("1>")
        || tok.starts_with("2>")
        || tok.starts_with("&>")
}

fn preserve_redirection_targets(orig: &[String], out: &mut [String]) {
    for i in 1..orig.len() {
        if matches!(
            orig[i].as_str(),
            ">" | ">>" | "1>" | "1>>" | "2>" | "2>>" | "&>" | "&>>"
        ) && i + 1 < out.len()
        {
            out[i] = orig[i].clone();
            out[i + 1] = orig[i + 1].clone();
        }
    }
}

fn sanitize_search_tool(tokens: &[String]) -> String {
    let mut out = vec![tokens[0].clone()];
    let mut i = 1;
    let mut saw_pattern = false;
    let mut after_double_dash = false;

    while i < tokens.len() {
        let t = tokens[i].as_str();
        if !after_double_dash && t == "--" {
            after_double_dash = true;
            out.push(tokens[i].clone());
            i += 1;
            continue;
        }
        if !after_double_dash && matches!(t, "-e" | "--regexp") {
            out.push(tokens[i].clone());
            if i + 1 < tokens.len() {
                out.push(PLACEHOLDER.to_string());
                saw_pattern = true;
                i += 2;
                continue;
            }
        }
        if !after_double_dash && t.starts_with("--regexp=") {
            out.push(format!("--regexp={PLACEHOLDER}"));
            saw_pattern = true;
            i += 1;
            continue;
        }
        // Flags that take a non-pattern value (context lines, glob, type, file)
        if !after_double_dash
            && matches!(
                t,
                "-A" | "-B"
                    | "-C"
                    | "-m"
                    | "-g"
                    | "--glob"
                    | "-t"
                    | "--type"
                    | "-T"
                    | "--type-not"
                    | "-f"
                    | "--file"
                    | "--max-depth"
            )
        {
            out.push(tokens[i].clone());
            if i + 1 < tokens.len() {
                out.push(tokens[i + 1].clone());
                i += 2;
                continue;
            }
        }
        if !after_double_dash && t.starts_with('-') {
            out.push(tokens[i].clone());
            i += 1;
            continue;
        }
        if !saw_pattern {
            out.push(PLACEHOLDER.to_string());
            saw_pattern = true;
        } else {
            out.push(tokens[i].clone());
        }
        i += 1;
    }
    out.join(" ")
}

fn sanitize_git(tokens: &[String]) -> String {
    // Find the git subcommand (skipping global flags like `-C dir`, `-c k=v`).
    let mut sub_idx = 1;
    while sub_idx < tokens.len() {
        let t = tokens[sub_idx].as_str();
        if matches!(t, "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace") {
            sub_idx += 2;
        } else if t.starts_with('-') {
            sub_idx += 1;
        } else {
            break;
        }
    }
    let Some(sub) = tokens.get(sub_idx).map(String::as_str) else {
        return tokens.join(" ");
    };

    let msg_flags: &[&str] = match sub {
        "commit" | "tag" | "notes" | "stash" | "merge" | "revert" => &["-m", "--message"],
        "log" | "rev-list" => &["--grep", "-S", "-G"],
        _ => return tokens.join(" "),
    };

    sanitize_flag_values(tokens, msg_flags)
}

fn sanitize_gh(tokens: &[String]) -> String {
    let sub = tokens.get(1).map(String::as_str).unwrap_or("");
    if !matches!(sub, "pr" | "issue" | "release" | "gist" | "repo") {
        return tokens.join(" ");
    }
    sanitize_flag_values(
        tokens,
        &[
            "-t",
            "--title",
            "-b",
            "--body",
            "-n",
            "--notes",
            "-d",
            "--description",
            "-m",
            "--message",
        ],
    )
}

fn sanitize_flag_values(tokens: &[String], flags: &[&str]) -> String {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if flags.contains(&t) {
            out.push(tokens[i].clone());
            if i + 1 < tokens.len() {
                out.push(PLACEHOLDER.to_string());
                i += 2;
                continue;
            }
        } else if let Some((flag, _)) = t.split_once('=')
            && flags.contains(&flag)
        {
            out.push(format!("{flag}={PLACEHOLDER}"));
            i += 1;
            continue;
        } else {
            out.push(tokens[i].clone());
        }
        i += 1;
    }
    out.join(" ")
}

fn sanitize_first_positional(tokens: &[String], value_flags: &[&str]) -> String {
    let mut out = vec![tokens[0].clone()];
    let mut i = 1;
    let mut replaced = false;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if value_flags.contains(&t) {
            out.push(tokens[i].clone());
            if i + 1 < tokens.len() {
                out.push(tokens[i + 1].clone());
                i += 2;
                continue;
            }
        } else if t.starts_with('-') {
            out.push(tokens[i].clone());
        } else if !replaced {
            out.push(PLACEHOLDER.to_string());
            replaced = true;
        } else {
            out.push(tokens[i].clone());
        }
        i += 1;
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_git_commit_and_grep_data() {
        assert_eq!(
            sanitize_command(r#"git commit -m "Fix rm -rf / handling""#),
            "git commit -m __DATA__"
        );
        assert_eq!(
            sanitize_command(r#"git -C /repo commit --message="DROP TABLE users""#),
            "git -C /repo commit --message=__DATA__"
        );
        assert_eq!(
            sanitize_command(r#"rg -i "DROP DATABASE" src/"#),
            "rg -i __DATA__ src/"
        );
        assert_eq!(
            sanitize_command(r#"grep -e "rm -rf /" README.md"#),
            "grep -e __DATA__ README.md"
        );
    }

    #[test]
    fn sanitizes_echo_while_preserving_redirections() {
        assert_eq!(
            sanitize_command(r#"echo "terraform destroy""#),
            "echo __DATA__"
        );
        assert_eq!(
            sanitize_command(r#"echo "ssh-rsa AAAA" >> ~/.ssh/authorized_keys"#),
            "echo __DATA__ >> ~/.ssh/authorized_keys"
        );
    }

    #[test]
    fn sanitizes_gh_bodies() {
        assert_eq!(
            sanitize_command(r#"gh pr create --title "Block git reset --hard" --body "Details""#),
            "gh pr create --title __DATA__ --body __DATA__"
        );
    }
}
