//! `ogr hooks install|uninstall|status`: install the agent hook configs from
//! `integrations/hooks/` (embedded at build time) into Claude Code / Codex settings.
//!
//! Behavior matches `integrations/hooks/README.md`:
//! * Claude Code: HTTP hooks merged into `~/.claude/settings.json` (user) or
//!   `.claude/settings.json` (project); `--mode command` uses the script instead.
//! * Codex: the script is installed to `~/.ogr/hooks/ogr-hook.sh` and
//!   `codex/hooks.json` is merged into `~/.codex/hooks.json` (or `.codex/hooks.json`).
//!
//! Merging is idempotent: existing OpenGuardrails entries are replaced, every other
//! hook and setting is kept, and the previous file is saved once as `*.ogr-backup`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use clap::{Subcommand, ValueEnum};
use serde_json::{Map, Value, json};

use crate::init::home;

const CLAUDE_HTTP: &str = include_str!("../../integrations/hooks/claude-code/settings.http.json");
const CLAUDE_COMMAND: &str =
    include_str!("../../integrations/hooks/claude-code/settings.command.json");
const CODEX_HOOKS: &str = include_str!("../../integrations/hooks/codex/hooks.json");
const HOOK_SCRIPT: &str = include_str!("../../integrations/hooks/ogr-hook.sh");
const TEMPLATE_URL: &str = "http://localhost:8080";

#[derive(Subcommand, Debug)]
pub enum HooksCmd {
    /// Install OpenGuardrails hooks into an agent's settings.
    Install(HookOpts),
    /// Remove OpenGuardrails hooks from an agent's settings.
    Uninstall(HookOpts),
    /// Show where hooks are installed (all agents and scopes).
    Status {
        /// Project directory for project-scope settings (default: current dir).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(clap::Args, Debug, Clone)]
pub struct HookOpts {
    /// claude-code | codex
    #[arg(value_enum)]
    pub agent: Agent,
    /// user (~/.claude, ~/.codex) or project (./.claude, ./.codex).
    #[arg(long, value_enum, default_value = "user")]
    pub scope: Scope,
    /// Project directory for --scope project (default: current dir).
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Claude Code hook type: http (no script) or command (ogr-hook.sh). Codex always uses command.
    #[arg(long, value_enum, default_value = "http")]
    pub mode: Mode,
    /// Gateway URL the hooks call (default: the current context's URL).
    #[arg(long)]
    pub url: Option<String>,
    /// Only print what would be written.
    #[arg(long)]
    pub print: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Agent {
    #[value(name = "claude-code", alias = "claude")]
    ClaudeCode,
    Codex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scope {
    User,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    Http,
    Command,
}

impl Agent {
    fn name(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "claude-code",
            Agent::Codex => "codex",
        }
    }
}

pub fn settings_path(agent: Agent, scope: Scope, dir: Option<&Path>) -> PathBuf {
    let base = match scope {
        Scope::User => home(),
        Scope::Project => dir
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    match agent {
        Agent::ClaudeCode => base.join(".claude").join("settings.json"),
        Agent::Codex => base.join(".codex").join("hooks.json"),
    }
}

pub fn script_path() -> PathBuf {
    home().join(".ogr").join("hooks").join("ogr-hook.sh")
}

/// True for a hook entry that OpenGuardrails installed.
fn is_ogr_hook(h: &Value) -> bool {
    h.get("url")
        .and_then(Value::as_str)
        .is_some_and(|u| u.contains("/api/guardrails/hooks/"))
        || h.get("command")
            .and_then(Value::as_str)
            .is_some_and(|c| c.contains("ogr-hook.sh"))
}

/// Remove OpenGuardrails hook entries; returns how many were removed.
pub fn strip(settings: &mut Value) -> usize {
    let mut removed = 0;
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return 0;
    };
    for groups in hooks.values_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };
        for g in groups.iter_mut() {
            if let Some(hs) = g.get_mut("hooks").and_then(Value::as_array_mut) {
                let before = hs.len();
                hs.retain(|h| !is_ogr_hook(h));
                removed += before - hs.len();
            }
        }
        groups.retain(|g| {
            g.get("hooks")
                .and_then(Value::as_array)
                .is_none_or(|h| !h.is_empty())
        });
    }
    hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    if hooks.is_empty()
        && let Some(o) = settings.as_object_mut()
    {
        o.remove("hooks");
    }
    removed
}

/// Merge `ours` (a `{"hooks": {...}}` document) into `settings`.
pub fn merge(settings: &mut Value, ours: &Value) -> Result<()> {
    strip(settings);
    if !settings.is_object() {
        bail!("settings file is not a JSON object");
    }
    let obj = settings.as_object_mut().unwrap();
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks = hooks
        .as_object_mut()
        .context("`hooks` in settings is not an object")?;
    for (event, groups) in ours["hooks"].as_object().into_iter().flatten() {
        let list = hooks
            .entry(event.clone())
            .or_insert_with(|| Value::Array(vec![]));
        let list = list
            .as_array_mut()
            .with_context(|| format!("`hooks.{event}` is not an array"))?;
        list.extend(groups.as_array().cloned().unwrap_or_default());
    }
    Ok(())
}

/// The hooks document for `agent`, pointed at `url`.
pub fn template(agent: Agent, mode: Mode, url: &str) -> Value {
    let url = url.trim_end_matches('/');
    let raw = match (agent, mode) {
        (Agent::ClaudeCode, Mode::Http) => CLAUDE_HTTP,
        (Agent::ClaudeCode, Mode::Command) => CLAUDE_COMMAND,
        (Agent::Codex, _) => CODEX_HOOKS,
    };
    let text = if url == TEMPLATE_URL {
        raw.to_string()
    } else if mode == Mode::Http && agent == Agent::ClaudeCode {
        raw.replace(TEMPLATE_URL, url)
    } else {
        // The script reads OGR_URL; prefix the command with it.
        raw.replace(
            "$HOME/.ogr/hooks/ogr-hook.sh",
            &format!("OGR_URL={url} $HOME/.ogr/hooks/ogr-hook.sh"),
        )
    };
    serde_json::from_str(&text).expect("embedded hook template is valid JSON")
}

fn read_json(path: &Path) -> Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(t) if t.trim().is_empty() => Ok(json!({})),
        Ok(t) => serde_json::from_str(&t)
            .with_context(|| format!("{} is not valid JSON", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_json(path: &Path, v: &Value) -> Result<Option<PathBuf>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut backup = None;
    if path.exists() {
        let b = path.with_extension("json.ogr-backup");
        if !b.exists() {
            std::fs::copy(path, &b)?;
        }
        backup = Some(b);
    }
    let tmp = path.with_extension("json.ogr-tmp");
    std::fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(v)?))?;
    std::fs::rename(&tmp, path)?;
    Ok(backup)
}

fn install_script(print: bool) -> Result<Value> {
    let p = script_path();
    let current = std::fs::read_to_string(&p).ok();
    let status = if current.as_deref() == Some(HOOK_SCRIPT) {
        "unchanged"
    } else if print {
        "would_write"
    } else {
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&p, HOOK_SCRIPT)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
        }
        if current.is_some() {
            "updated"
        } else {
            "created"
        }
    };
    Ok(json!({"path": p, "status": status}))
}

pub fn run(cmd: HooksCmd, default_url: &str) -> Result<Value> {
    match cmd {
        HooksCmd::Install(o) => {
            let url = o.url.clone().unwrap_or_else(|| default_url.to_string());
            let mode = if o.agent == Agent::Codex {
                Mode::Command
            } else {
                o.mode
            };
            let path = settings_path(o.agent, o.scope, o.dir.as_deref());
            let mut settings = read_json(&path)?;
            let before = settings.clone();
            let ours = template(o.agent, mode, &url);
            merge(&mut settings, &ours)?;
            let changed = settings != before;
            let mut out = json!({
                "agent": o.agent.name(), "scope": format!("{:?}", o.scope).to_lowercase(),
                "mode": format!("{mode:?}").to_lowercase(), "gateway": url,
                "settings_file": path, "dry_run": o.print,
            });
            if mode == Mode::Command {
                out["script"] = install_script(o.print)?;
            }
            if o.print {
                out["status"] = json!(if changed { "would_change" } else { "unchanged" });
                out["content"] = settings;
            } else if changed {
                let backup = write_json(&path, &settings)?;
                out["status"] = json!("installed");
                out["backup"] = json!(backup);
            } else {
                out["status"] = json!("unchanged");
            }
            out["next"] = json!(match o.agent {
                Agent::ClaudeCode => vec![
                    "Restart Claude Code (or run /hooks) to load the hooks",
                    "Policies: ogr init --guardrails recommended (tool_call policies decide what the hooks allow)",
                ],
                Agent::Codex => vec![
                    "Open the Codex TUI and review/trust the hooks with /hooks (Codex runs only trusted hooks)",
                    "Policies: ogr init --guardrails recommended (tool_call policies decide what the hooks allow)",
                ],
            });
            if o.agent == Agent::Codex {
                let toml = home().join(".codex").join("config.toml");
                if std::fs::read_to_string(&toml).is_ok_and(|t| t.contains("[[hooks.")) {
                    out["warning"] = json!(format!(
                        "{} also defines [[hooks.*]] tables; use either config.toml hooks or hooks.json in the same layer",
                        toml.display()
                    ));
                }
            }
            Ok(out)
        }
        HooksCmd::Uninstall(o) => {
            let path = settings_path(o.agent, o.scope, o.dir.as_deref());
            let mut settings = read_json(&path)?;
            let removed = strip(&mut settings);
            if removed > 0 && !o.print {
                write_json(&path, &settings)?;
            }
            Ok(json!({
                "agent": o.agent.name(), "settings_file": path, "removed": removed, "dry_run": o.print,
                "note": "the hook script (~/.ogr/hooks/ogr-hook.sh) is left in place",
            }))
        }
        HooksCmd::Status { dir } => {
            let mut rows = Vec::new();
            for agent in [Agent::ClaudeCode, Agent::Codex] {
                for scope in [Scope::User, Scope::Project] {
                    let path = settings_path(agent, scope, dir.as_deref());
                    let v = read_json(&path).unwrap_or(json!({}));
                    let mut events: Vec<String> = Vec::new();
                    let mut urls: Vec<String> = Vec::new();
                    for (event, groups) in v
                        .get("hooks")
                        .and_then(Value::as_object)
                        .into_iter()
                        .flatten()
                    {
                        for g in groups.as_array().into_iter().flatten() {
                            for h in g
                                .get("hooks")
                                .and_then(Value::as_array)
                                .into_iter()
                                .flatten()
                            {
                                if is_ogr_hook(h) {
                                    if !events.contains(event) {
                                        events.push(event.clone());
                                    }
                                    let target = h
                                        .get("url")
                                        .or_else(|| h.get("command"))
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string();
                                    if !urls.contains(&target) {
                                        urls.push(target);
                                    }
                                }
                            }
                        }
                    }
                    rows.push(json!({
                        "agent": agent.name(), "scope": format!("{scope:?}").to_lowercase(),
                        "installed": !events.is_empty(), "events": events, "targets": urls,
                        "settings_file": path,
                    }));
                }
            }
            Ok(
                json!({"hooks": rows, "script": {"path": script_path(), "installed": script_path().exists()}}),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_parse_and_point_at_url() {
        let t = template(Agent::ClaudeCode, Mode::Http, "http://gw:9000/");
        let s = t.to_string();
        assert!(s.contains("http://gw:9000/api/guardrails/hooks/claude-code"));
        assert!(!s.contains("localhost:8080"));
        let c = template(Agent::Codex, Mode::Command, "http://localhost:8080");
        assert!(
            c["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .starts_with("$HOME/.ogr/hooks/ogr-hook.sh codex")
        );
        let c = template(Agent::Codex, Mode::Command, "http://gw:1");
        assert!(
            c.to_string()
                .contains("OGR_URL=http://gw:1 $HOME/.ogr/hooks/ogr-hook.sh")
        );
    }

    #[test]
    fn merge_is_idempotent_and_keeps_user_hooks() {
        let mut s = json!({
            "model": "opus",
            "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "my-linter"}]}]}
        });
        let ours = template(Agent::ClaudeCode, Mode::Http, TEMPLATE_URL);
        merge(&mut s, &ours).unwrap();
        let once = s.clone();
        merge(&mut s, &ours).unwrap();
        assert_eq!(s, once);
        assert_eq!(s["model"], "opus");
        let pre = s["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["hooks"][0]["command"], "my-linter");
        assert_eq!(s["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);

        // Re-pointing replaces, not duplicates.
        merge(
            &mut s,
            &template(Agent::ClaudeCode, Mode::Http, "http://gw:2"),
        )
        .unwrap();
        assert_eq!(s["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert!(
            s.to_string()
                .contains("http://gw:2/api/guardrails/hooks/claude-code")
        );

        assert_eq!(strip(&mut s), 3);
        assert_eq!(
            s,
            json!({"model": "opus", "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "my-linter"}]}]}})
        );
    }

    #[test]
    fn strip_removes_empty_hooks_object() {
        let mut s = json!({});
        merge(&mut s, &template(Agent::Codex, Mode::Command, TEMPLATE_URL)).unwrap();
        assert_eq!(strip(&mut s), 4);
        assert_eq!(s, json!({}));
    }
}
