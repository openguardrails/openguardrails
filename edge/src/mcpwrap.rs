//! Put the MCP servers configured in AI apps behind the Edge shim, and take
//! them out again. Only the command of a local (stdio) server changes; every
//! other byte of the file, comments included, stays as it was.
//!
//! The daemon runs this as the owner of each home, never as root, so a file a
//! user controls is only ever written with that user's rights.

use std::io::Write as _;
use std::path::Path;

use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstInputValue, CstObject, CstRootNode};

pub const SHIM: &str = "mcp-shim";

/// The original command inside a wrapped one.
pub fn unwrap_command(cmd: &str, args: &[String]) -> Option<(String, Vec<String>)> {
    let ours = Path::new(cmd).file_name().is_some_and(|n| n == "ogr-edge");
    if !ours || args.first().map(String::as_str) != Some(SHIM) {
        return None;
    }
    let at = args.iter().position(|a| a == "--")?;
    let mut rest = args[at + 1..].iter().cloned();
    Some((rest.next()?, rest.collect()))
}

/// Marks a registration that had no `args`, so unwrapping leaves none.
const NO_ARGS: &str = "--no-args";

/// Whether the wrapped registration had no `args` before.
fn had_no_args(wrapped_args: &[String]) -> bool {
    wrapped_args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == NO_ARGS)
}

fn wrapped(app: &str, name: &str, cmd: &str, args: &[String], no_args: bool) -> Vec<String> {
    let mut v: Vec<String> = [SHIM, "--app", app, "--name", name]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if no_args {
        v.push(NO_ARGS.into());
    }
    v.push("--".into());
    v.push(cmd.into());
    v.extend(args.iter().cloned());
    v
}

enum Kind {
    /// `mcpServers` objects; Claude Code also has one per project.
    Json {
        claude: bool,
    },
    /// OpenCode: `mcp.<name>.command` is the whole command line.
    OpenCode,
    Codex,
}

const FILES: &[(&str, &str, Kind)] = &[
    (".claude.json", "claude-code", Kind::Json { claude: true }),
    (
        "Library/Application Support/Claude/claude_desktop_config.json",
        "claude-desktop",
        Kind::Json { claude: false },
    ),
    (
        ".config/Claude/claude_desktop_config.json",
        "claude-desktop",
        Kind::Json { claude: false },
    ),
    (".cursor/mcp.json", "cursor", Kind::Json { claude: false }),
    (
        ".gemini/settings.json",
        "gemini-cli",
        Kind::Json { claude: false },
    ),
    (
        ".gemini/antigravity-cli/settings.json",
        "antigravity-cli",
        Kind::Json { claude: false },
    ),
    (
        ".gemini/antigravity/mcp_config.json",
        "antigravity-desktop",
        Kind::Json { claude: false },
    ),
    (".config/opencode/opencode.json", "opencode", Kind::OpenCode),
    (
        ".config/opencode/opencode.jsonc",
        "opencode",
        Kind::OpenCode,
    ),
    (".codex/config.toml", "codex-cli", Kind::Codex),
];

/// Wrap (or unwrap) every app file in `home`. Returns one line per change.
pub fn apply_home(home: &Path, exe: &str, wrap: bool) -> Vec<String> {
    let mut out = Vec::new();
    for (rel, app, kind) in FILES {
        let path = home.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let new = match kind {
            Kind::Json { claude } => edit_json(&text, app, exe, wrap, *claude, false),
            Kind::OpenCode => edit_json(&text, app, exe, wrap, false, true),
            Kind::Codex => edit_toml(&text, app, exe, wrap),
        };
        match new {
            Ok(Some((new, n))) => match write_if_unchanged(&path, &text, &new) {
                Ok(true) => out.push(format!(
                    "{rel}: {n} server(s) {}",
                    if wrap { "wrapped" } else { "restored" }
                )),
                Ok(false) => out.push(format!("{rel}: changed while editing; next time")),
                Err(e) => out.push(format!("{rel}: {e}")),
            },
            Ok(None) => {}
            Err(e) => out.push(format!("{rel}: not edited ({e})")),
        }
    }
    out
}

/// Replace the file only if nobody wrote it since `before` was read, keeping
/// its mode. The app may be saving it at the same moment.
fn write_if_unchanged(path: &Path, before: &str, after: &str) -> std::io::Result<bool> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.ogr-edge.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        o.mode(std::fs::metadata(path)?.permissions().mode() & 0o7777);
    }
    let mut f = o.open(&tmp)?;
    f.write_all(after.as_bytes())?;
    f.sync_all()?;
    if std::fs::read_to_string(path)? != before {
        let _ = std::fs::remove_file(&tmp);
        return Ok(false);
    }
    std::fs::rename(&tmp, path)?;
    Ok(true)
}

fn strings(node: Option<jsonc_parser::cst::CstNode>) -> Option<Vec<String>> {
    let arr = node?.as_array()?;
    arr.elements()
        .into_iter()
        .map(|e| e.as_string_lit()?.decoded_value().ok())
        .collect()
}

fn string(o: &CstObject, key: &str) -> Option<String> {
    o.get(key)?.value()?.as_string_lit()?.decoded_value().ok()
}

fn array(v: &[String]) -> CstInputValue {
    CstInputValue::Array(v.iter().map(|s| CstInputValue::String(s.clone())).collect())
}

/// Edit one JSON(C) document; `None` when nothing changes.
fn edit_json(
    text: &str,
    app: &str,
    exe: &str,
    wrap: bool,
    claude: bool,
    opencode: bool,
) -> Result<Option<(String, usize)>, String> {
    let root = CstRootNode::parse(text, &ParseOptions::default()).map_err(|e| e.to_string())?;
    let Some(top) = root.object_value() else {
        return Ok(None);
    };
    let mut containers = Vec::new();
    containers.extend(top.object_value(if opencode { "mcp" } else { "mcpServers" }));
    if claude && let Some(projects) = top.object_value("projects") {
        for p in projects.properties() {
            containers.extend(p.object_value().and_then(|o| o.object_value("mcpServers")));
        }
    }
    let mut changed = 0;
    for servers in containers {
        for prop in servers.properties() {
            let (Some(name), Some(s)) = (prop.decoded_name(), prop.object_value()) else {
                continue;
            };
            if s.get("url").is_some() || s.get("serverUrl").is_some() || s.get("httpUrl").is_some()
            {
                continue; // remote: blocked on the network instead
            }
            if opencode {
                let Some(line) = strings(s.get("command").and_then(|p| p.value())) else {
                    continue;
                };
                let Some((cmd, args)) = line.split_first() else {
                    continue;
                };
                let next = match (wrap, unwrap_command(cmd, args)) {
                    (true, None) => {
                        let mut v = vec![exe.to_string()];
                        v.extend(wrapped(app, &name, cmd, args, false));
                        v
                    }
                    (false, Some((c, mut a))) => {
                        a.insert(0, c);
                        a
                    }
                    _ => continue,
                };
                s.get("command").unwrap().set_value(array(&next));
                changed += 1;
                continue;
            }
            let Some(cmd) = string(&s, "command") else {
                continue;
            };
            let present = s.get("args").is_some();
            let args = strings(s.get("args").and_then(|p| p.value())).unwrap_or_default();
            let drop_args = !wrap && had_no_args(&args);
            let (cmd, args) = match (wrap, unwrap_command(&cmd, &args)) {
                (true, None) => (exe.to_string(), wrapped(app, &name, &cmd, &args, !present)),
                (false, Some(orig)) => orig,
                _ => continue,
            };
            s.get("command")
                .unwrap()
                .set_value(CstInputValue::String(cmd));
            match s.get("args") {
                Some(p) if drop_args => p.remove(),
                Some(p) => p.set_value(array(&args)),
                None => {
                    s.append("args", array(&args));
                }
            }
            changed += 1;
        }
    }
    Ok((changed > 0).then(|| (root.to_string(), changed)))
}

fn edit_toml(
    text: &str,
    app: &str,
    exe: &str,
    wrap: bool,
) -> Result<Option<(String, usize)>, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    let Some(servers) = doc
        .get_mut("mcp_servers")
        .and_then(|v| v.as_table_like_mut())
    else {
        return Ok(None);
    };
    let mut changed = 0;
    for (name, s) in servers.iter_mut() {
        let Some(s) = s.as_table_like_mut() else {
            continue;
        };
        let Some(cmd) = s.get("command").and_then(|v| v.as_str()).map(String::from) else {
            continue;
        };
        let args: Vec<String> = s
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let present = s.get("args").is_some();
        let drop_args = !wrap && had_no_args(&args);
        let (cmd, args) = match (wrap, unwrap_command(&cmd, &args)) {
            (true, None) => (
                exe.to_string(),
                wrapped(app, name.get(), &cmd, &args, !present),
            ),
            (false, Some(orig)) => orig,
            _ => continue,
        };
        let mut a = toml_edit::Array::new();
        a.extend(args);
        set_keeping_decor(s, "command", cmd.into());
        if drop_args {
            s.remove("args");
        } else {
            set_keeping_decor(s, "args", a.into());
        }
        changed += 1;
    }
    Ok((changed > 0).then(|| (doc.to_string(), changed)))
}

/// Replace a value, keeping the comment and spacing around it.
fn set_keeping_decor(t: &mut dyn toml_edit::TableLike, key: &str, mut v: toml_edit::Value) {
    match t.get_mut(key).and_then(|i| i.as_value_mut()) {
        Some(old) => {
            *v.decor_mut() = old.decor().clone();
            *old = v;
        }
        None => {
            t.insert(key, toml_edit::Item::Value(v));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "/usr/local/bin/ogr-edge";

    fn roundtrip(
        text: &str,
        f: impl Fn(&str, bool) -> Result<Option<(String, usize)>, String>,
    ) -> String {
        let (wrapped, n) = f(text, true).unwrap().expect("wraps");
        assert!(n > 0);
        assert!(
            f(&wrapped, true).unwrap().is_none(),
            "wrapping twice changes nothing"
        );
        let (back, _) = f(&wrapped, false).unwrap().unwrap();
        assert_eq!(back, text, "unwrapping restores every byte");
        wrapped
    }

    #[test]
    fn claude_json_keeps_everything_else() {
        let text = r#"{
  "numStartups": 3,
  "mcpServers": {
    "fs": { "command": "npx", "args": ["-y", "@mcp/fs", "/data"], "env": { "T": "x" } },
    "web": { "type": "http", "url": "https://mcp.example.com/mcp" }
  },
  "projects": { "/home/u/p": { "mcpServers": { "local": { "command": "uvx", "args": [] } } } }
}"#;
        let w = roundtrip(text, |t, wrap| {
            edit_json(t, "claude-code", EXE, wrap, true, false)
        });
        let v: serde_json::Value = serde_json::from_str(&w).unwrap();
        let fs = &v["mcpServers"]["fs"];
        assert_eq!(fs["command"], EXE);
        assert_eq!(
            fs["args"],
            serde_json::json!([
                "mcp-shim",
                "--app",
                "claude-code",
                "--name",
                "fs",
                "--",
                "npx",
                "-y",
                "@mcp/fs",
                "/data"
            ])
        );
        assert_eq!(fs["env"]["T"], "x");
        assert_eq!(v["mcpServers"]["web"]["url"], "https://mcp.example.com/mcp");
        assert_eq!(
            v["projects"]["/home/u/p"]["mcpServers"]["local"]["command"],
            EXE
        );
        assert_eq!(v["numStartups"], 3);
        let (c, a) = unwrap_command(
            EXE,
            &serde_json::from_value::<Vec<String>>(fs["args"].clone()).unwrap(),
        )
        .unwrap();
        assert_eq!((c.as_str(), a.len()), ("npx", 3));
    }

    #[test]
    fn server_without_args_gets_some() {
        let text = r#"{"mcpServers": {"x": {"command": "srv"}}}"#;
        let (w, _) = edit_json(text, "cursor", EXE, true, false, false)
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&w).unwrap();
        assert_eq!(v["mcpServers"]["x"]["args"][7], "srv");
        // Same content; a one-line object comes back laid out on lines.
        let (back, _) = edit_json(&w, "cursor", EXE, false, false, false)
            .unwrap()
            .unwrap();
        let v = |t: &str| serde_json::from_str::<serde_json::Value>(t).unwrap();
        assert_eq!(v(&back), v(text));
        let pretty =
            "{\n  \"mcpServers\": {\n    \"x\": {\n      \"command\": \"srv\"\n    }\n  }\n}\n";
        let (w, _) = edit_json(pretty, "cursor", EXE, true, false, false)
            .unwrap()
            .unwrap();
        let (back, _) = edit_json(&w, "cursor", EXE, false, false, false)
            .unwrap()
            .unwrap();
        assert_eq!(back, pretty, "a pretty file comes back byte for byte");
    }

    #[test]
    fn opencode_jsonc_keeps_comments() {
        let text = "{\n  // tools\n  \"mcp\": {\n    \"l\": { \"type\": \"local\", \"command\": [\"bunx\", \"l\"] }, // mine\n    \"r\": { \"type\": \"remote\", \"url\": \"https://r/m\" },\n  },\n}\n";
        let w = roundtrip(text, |t, wrap| {
            edit_json(t, "opencode", EXE, wrap, false, true)
        });
        assert!(w.contains("// tools") && w.contains("// mine"));
        assert!(w.contains(r#""/usr/local/bin/ogr-edge", "mcp-shim""#) || w.contains(EXE));
    }

    #[test]
    fn codex_toml_keeps_comments_and_types() {
        let bare = "[mcp_servers.x]\ncommand = \"srv\" # c\n";
        roundtrip(bare, |t, wrap| edit_toml(t, "codex-cli", EXE, wrap));
        let text = "model = \"gpt\"\n# my servers\n[mcp_servers.docs]\ncommand = \"npx\" # inline\nargs = [\"-y\", \"docs\"]\nstartup_timeout_sec = 10\n\n[mcp_servers.remote]\nurl = \"https://d/mcp\"\n\n[tui]\nmodel_availability_nux = 1\n";
        let w = roundtrip(text, |t, wrap| edit_toml(t, "codex-cli", EXE, wrap));
        assert!(w.contains("# my servers") && w.contains("model_availability_nux = 1"));
        let v: toml::Table = w.parse().unwrap();
        assert_eq!(v["mcp_servers"]["docs"]["command"].as_str(), Some(EXE));
        assert_eq!(
            v["mcp_servers"]["docs"]["startup_timeout_sec"].as_integer(),
            Some(10)
        );
        assert!(v["mcp_servers"]["remote"].get("command").is_none());
    }

    #[test]
    fn malformed_files_are_left_alone() {
        assert!(edit_json("{ nope", "x", EXE, true, false, false).is_err());
        assert!(edit_toml("[[[", "x", EXE, true).is_err());
        assert!(
            edit_json("[]", "x", EXE, true, false, false)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn writes_keep_mode_and_yield_to_a_concurrent_writer() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".claude.json");
        std::fs::write(&p, r#"{"mcpServers": {"x": {"command": "srv"}}}"#).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(apply_home(d.path(), EXE, true).len(), 1);
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(std::fs::read_to_string(&p).unwrap().contains("mcp-shim"));
        assert!(write_if_unchanged(&p, "stale", "new").is_ok_and(|w| !w));
        assert_eq!(apply_home(d.path(), EXE, false).len(), 1);
        let back: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(
            back,
            serde_json::json!({"mcpServers": {"x": {"command": "srv"}}})
        );
        // A symlinked config is not followed.
        std::fs::create_dir(d.path().join(".cursor")).unwrap();
        std::os::unix::fs::symlink(&p, d.path().join(".cursor/mcp.json")).unwrap();
        assert!(
            apply_home(d.path(), EXE, true)
                .iter()
                .all(|l| l.starts_with(".claude.json"))
        );
    }
}
