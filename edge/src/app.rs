//! Which application owns a captured connection, as a policy key. Keys follow
//! Bifrost's `AppKeyFromName`. Best effort: a process can disguise itself, so
//! per-app policy is a convenience for managed machines, not a boundary.

use std::net::SocketAddr;

/// Policy key for a process, from its executable path, argv and comm.
pub fn app_key(exe: &str, argv: &[String], comm: &str) -> String {
    // Linux marks a replaced executable: a process keeps running across upgrades.
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    let base = |p: &str| {
        p.rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .trim_end_matches(".exe")
            .to_ascii_lowercase()
    };
    let known = |n: &str| -> Option<&'static str> {
        Some(match n {
            "claude" => "claude-code",
            "codex" => "codex-cli",
            "opencode" => "opencode",
            "cursor" | "cursor-agent" => "cursor",
            "gemini" => "gemini-cli",
            "agy" => "antigravity-cli",
            "antigravity" => "antigravity-desktop",
            "claude-desktop" => "claude-desktop",
            "chatgpt" => "chatgpt-desktop",
            "qwen" => "qwen-code",
            "windsurf" => "windsurf",
            "hermes" | "hermes-agent" => "hermes",
            "openclaw" => "openclaw",
            "dsh" => "dsh",
            _ => return None,
        })
    };
    let exe_base = base(exe);
    // The native Claude Code binary is named after its version.
    if exe.contains("/claude/versions/") {
        return "claude-code".into();
    }
    // Claude Desktop runs its own copy of Claude Code (the Code tab, Cowork).
    if exe.contains("/Application Support/Claude/claude-code") {
        return "claude-desktop".into();
    }
    // A macOS app's helpers live inside its bundle: the outermost one names it.
    if let Some(k) = bundle(exe) {
        return k.into();
    }
    let interpreter =
        matches!(exe_base.as_str(), "node" | "bun" | "deno") || exe_base.starts_with("python");
    if interpreter {
        for a in argv.iter().skip(1).take(4) {
            for (frag, key) in [
                ("@anthropic-ai/claude-code", "claude-code"),
                ("@openai/codex", "codex-cli"),
                ("@google/gemini-cli", "gemini-cli"),
                ("opencode-ai", "opencode"),
                ("@qwen-code/", "qwen-code"),
                ("@deepseek-ai/dsh", "dsh"),
                ("/node_modules/openclaw/", "openclaw"),
                ("/hermes-agent/", "hermes"),
            ] {
                if a.contains(frag) {
                    return key.into();
                }
            }
            if let Some(k) = known(&base(a)) {
                return k.into();
            }
        }
    }
    let arg0 = argv.first().map(|a| base(a)).unwrap_or_default();
    for n in [&exe_base, &arg0, &comm.to_ascii_lowercase()] {
        if let Some(k) = known(n) {
            return k.into();
        }
    }
    let clean: String = exe_base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
        .take(64)
        .collect();
    if clean.is_empty() {
        "unknown".into()
    } else {
        clean
    }
}

/// Desktop apps and browsers by their macOS bundle: its identifier when it can
/// be read (ChatGPT.app is Codex Desktop now, `com.openai.codex`), else its
/// name.
fn bundle(exe: &str) -> Option<&'static str> {
    let end = exe
        .find(".app/")
        .map(|i| i + 4)
        .or_else(|| exe.ends_with(".app").then_some(exe.len()))?;
    let dir = &exe[..end];
    if let Some(k) = bundle_id(dir).as_deref().and_then(by_bundle_id) {
        return Some(k);
    }
    by_bundle_name(dir.rsplit('/').next()?.strip_suffix(".app")?)
}

pub fn by_bundle_id(id: &str) -> Option<&'static str> {
    Some(match id {
        "com.anthropic.claudefordesktop" => "claude-desktop",
        "com.openai.chat" => "chatgpt-desktop",
        // With the Codex CLI it carries (`com.openai.codex.cli`, nested).
        "com.openai.codex" => "codex-desktop",
        "com.todesktop.230313mzl4w4u92" => "cursor",
        "com.google.antigravity" => "antigravity-desktop",
        "com.exafunction.windsurf" => "windsurf",
        "com.google.Chrome" | "com.google.Chrome.beta" | "com.google.Chrome.canary" => "chrome",
        "org.chromium.Chromium" => "chromium",
        "com.apple.Safari" | "com.apple.SafariTechnologyPreview" => "safari",
        "org.mozilla.firefox" | "org.mozilla.firefoxdeveloperedition" | "org.mozilla.nightly" => {
            "firefox"
        }
        "com.microsoft.edgemac" => "msedge",
        "com.brave.Browser" => "brave",
        "company.thebrowser.Browser" => "arc",
        "com.operasoftware.Opera" => "opera",
        "com.vivaldi.Vivaldi" => "vivaldi",
        "app.zen-browser.zen" => "zen",
        _ => return None,
    })
}

/// `CFBundleIdentifier` of a bundle, read once per bundle.
#[cfg(target_os = "macos")]
fn bundle_id(dir: &str) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    if let Some(id) = seen.lock().unwrap().get(dir) {
        return id.clone();
    }
    // plutil reads both the XML and the binary format.
    let id = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(format!("{dir}/Contents/Info.plist"))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let mut seen = seen.lock().unwrap();
    if seen.len() > 512 {
        seen.clear();
    }
    seen.insert(dir.into(), id.clone());
    id
}

#[cfg(not(target_os = "macos"))]
fn bundle_id(_: &str) -> Option<String> {
    None
}

fn by_bundle_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "Claude" => "claude-desktop",
        "ChatGPT" => "chatgpt-desktop",
        "Codex" => "codex-desktop",
        "Cursor" => "cursor",
        "Antigravity" => "antigravity-desktop",
        "Windsurf" => "windsurf",
        "Google Chrome" | "Google Chrome Beta" | "Google Chrome Canary" => "chrome",
        "Chromium" => "chromium",
        "Safari" | "Safari Technology Preview" => "safari",
        "Firefox" | "Firefox Developer Edition" | "Firefox Nightly" => "firefox",
        "Microsoft Edge" => "msedge",
        "Brave Browser" => "brave",
        "Arc" => "arc",
        "Opera" => "opera",
        "Vivaldi" => "vivaldi",
        "Zen" | "Zen Browser" => "zen",
        _ => return None,
    })
}

/// Browsers, as `app_key` names them. Safari loads pages through WebKit's
/// networking process, which lives outside its bundle.
const BROWSERS: &[&str] = &[
    "chrome",
    "google-chrome",
    "chromium",
    "chromium-browser",
    "safari",
    "com.apple.webkit.networking",
    "firefox",
    "firefox-bin",
    "msedge",
    "microsoft-edge",
    "brave",
    "brave-browser",
    "arc",
    "opera",
    "vivaldi",
    "vivaldi-bin",
    "zen",
];

/// A browser on a chat web app is that app (`chatgpt-web`), so it can be
/// approved or denied apart from the browser.
pub fn surface(app: &str, host: &str) -> String {
    if !BROWSERS.contains(&app) {
        return app.into();
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let under = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    if under("chatgpt.com") || under("chat.openai.com") {
        "chatgpt-web".into()
    } else if under("claude.ai") {
        "claude-web".into()
    } else {
        app.into()
    }
}

#[cfg(target_os = "linux")]
pub fn lookup(src: SocketAddr, dst: SocketAddr) -> Option<String> {
    let inode = socket_inode(src, dst)?;
    let want = format!("socket:[{inode}]");
    for p in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = p.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = p.path();
        let Ok(fds) = std::fs::read_dir(dir.join("fd")) else {
            continue;
        };
        if fds
            .flatten()
            .any(|f| std::fs::read_link(f.path()).is_ok_and(|l| l.as_os_str() == want.as_str()))
        {
            let exe = std::fs::read_link(dir.join("exe")).unwrap_or_default();
            let argv: Vec<String> = std::fs::read(dir.join("cmdline"))
                .unwrap_or_default()
                .split(|b| *b == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect();
            let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
            return Some(app_key(&exe.to_string_lossy(), &argv, comm.trim()));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn socket_inode(src: SocketAddr, dst: SocketAddr) -> Option<u64> {
    let table = std::fs::read_to_string(if src.is_ipv4() {
        "/proc/net/tcp"
    } else {
        "/proc/net/tcp6"
    })
    .ok()?;
    let (s, d) = (proc_addr(src), proc_addr(dst));
    // A dual-stack client's IPv4 connection is listed in tcp6 as ::ffff:a.b.c.d.
    let find = |table: &str, s: &str, d: &str| {
        table.lines().skip(1).find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() > 9 && f[1] == s && f[2] == d)
                .then(|| f[9].parse().ok())
                .flatten()
        })
    };
    find(&table, &s, &d).or_else(|| {
        let mapped = |a: SocketAddr| match a {
            SocketAddr::V4(v) => proc_addr((v.ip().to_ipv6_mapped(), v.port()).into()),
            v6 => proc_addr(v6),
        };
        let t6 = std::fs::read_to_string("/proc/net/tcp6").ok()?;
        find(&t6, &mapped(src), &mapped(dst))
    })
}

/// `/proc/net/tcp` notation: 32-bit words in host byte order.
#[cfg(any(target_os = "linux", test))]
fn proc_addr(a: SocketAddr) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let octets: Vec<u8> = match a {
        SocketAddr::V4(v) => v.ip().octets().to_vec(),
        SocketAddr::V6(v) => v.ip().octets().to_vec(),
    };
    for w in octets.chunks(4) {
        let w = u32::from_ne_bytes([w[0], w[1], w[2], w[3]]);
        let _ = write!(out, "{w:08X}");
    }
    let _ = write!(out, ":{:04X}", a.port());
    out
}

/// The pid in `lsof -Fpn` output that owns exactly this connection. The port
/// alone is not enough: other programs use the same local port towards other
/// addresses, and the wrong owner would get the wrong policy.
#[cfg(any(target_os = "macos", test))]
fn pid_in(lsof: &str, src: SocketAddr, dst: SocketAddr) -> Option<String> {
    let want = format!("{src}->{dst}");
    let mut pid = None;
    lsof.lines().find_map(|l| match l.split_at_checked(1)? {
        ("p", p) => {
            pid = Some(p.to_string());
            None
        }
        ("n", n) if n == want => pid.clone(),
        _ => None,
    })
}

/// The process that owns this connection, through lsof (root sees all).
#[cfg(target_os = "macos")]
pub fn lookup(src: SocketAddr, dst: SocketAddr) -> Option<String> {
    let run = |cmd: &str, args: &[&str]| -> Option<String> {
        let o = std::process::Command::new(cmd).args(args).output().ok()?;
        Some(String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let sel = format!("-iTCP:{}", src.port());
    let pid = run("/usr/sbin/lsof", &["-nP", &sel, "-Fpn"]).and_then(|o| pid_in(&o, src, dst))?;
    let exe = run("/bin/ps", &["-o", "comm=", "-p", &pid])?;
    let args = run("/bin/ps", &["-ww", "-o", "args=", "-p", &pid])?;
    let argv: Vec<String> = args.split_whitespace().map(String::from).collect();
    Some(app_key(exe.trim(), &argv, ""))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn lookup(_: SocketAddr, _: SocketAddr) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_ids_win_over_names() {
        assert_eq!(by_bundle_id("com.openai.codex"), Some("codex-desktop"));
        assert_eq!(by_bundle_id("com.openai.chat"), Some("chatgpt-desktop"));
        assert_eq!(by_bundle_id("com.example.other"), None);
        #[cfg(target_os = "macos")]
        {
            // Codex Desktop ships as ChatGPT.app, with its CLI inside.
            let d = tempfile::tempdir().unwrap();
            let app = d.path().join("ChatGPT.app");
            std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            std::fs::write(
                app.join("Contents/Info.plist"),
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.openai.codex</string></dict></plist>"#,
            )
            .unwrap();
            let app = app.to_str().unwrap();
            let k = |rest: &str| app_key(&format!("{app}{rest}"), &[], "");
            assert_eq!(k("/Contents/MacOS/ChatGPT"), "codex-desktop");
            assert_eq!(
                k("/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex"),
                "codex-desktop"
            );
        }
    }

    #[test]
    fn desktop_apps_and_browsers() {
        // By name: these bundles do not exist here.
        let k = |exe: &str| app_key(exe, &[], "");
        assert_eq!(
            k(
                "/nonexistent/Applications/Claude.app/Contents/Frameworks/Claude Helper.app/Contents/MacOS/Claude Helper"
            ),
            "claude-desktop"
        );
        assert_eq!(
            k("/Users/u/Library/Application Support/Claude/claude-code/2.1.9/claude"),
            "claude-desktop"
        );
        assert_eq!(
            k("/nonexistent/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"),
            "chatgpt-desktop"
        );
        assert_eq!(
            k("/nonexistent/Applications/Codex.app/Contents/MacOS/Codex"),
            "codex-desktop"
        );
        assert_eq!(
            k(
                "/nonexistent/Applications/Cursor.app/Contents/Frameworks/Cursor Helper.app/Contents/MacOS/Cursor Helper"
            ),
            "cursor"
        );
        assert_eq!(
            k("/usr/share/antigravity/antigravity"),
            "antigravity-desktop"
        );
        assert_eq!(
            k(
                "/nonexistent/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/1/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"
            ),
            "chrome"
        );
        assert_eq!(k("/opt/google/chrome/chrome"), "chrome");
        assert_eq!(k("/usr/lib/firefox/firefox"), "firefox");
        // Claude Code installed by the user stays Claude Code.
        assert_eq!(
            k("/Users/u/.local/share/claude/versions/2.1.9"),
            "claude-code"
        );
    }

    #[test]
    fn browsers_on_chat_apps_are_those_apps() {
        assert_eq!(surface("chrome", "chatgpt.com"), "chatgpt-web");
        assert_eq!(
            surface("com.apple.webkit.networking", "claude.ai"),
            "claude-web"
        );
        assert_eq!(surface("firefox", "CLAUDE.AI."), "claude-web");
        assert_eq!(surface("chrome", "api.openai.com"), "chrome");
        // The desktop apps keep their own key on the same hosts.
        assert_eq!(surface("chatgpt-desktop", "chatgpt.com"), "chatgpt-desktop");
        assert_eq!(surface("claude-desktop", "claude.ai"), "claude-desktop");
        assert_eq!(surface("chrome", "notclaude.ai"), "chrome");
    }

    #[test]
    fn keys() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let k = app_key;
        assert_eq!(
            k(
                "/home/u/.local/share/claude/versions/2.1.9",
                &v(&["claude"]),
                "claude"
            ),
            "claude-code"
        );
        assert_eq!(
            k(
                "/usr/bin/node",
                &v(&["node", "/x/@anthropic-ai/claude-code/cli.js"]),
                "node"
            ),
            "claude-code"
        );
        assert_eq!(
            k("/usr/bin/node", &v(&["node", "/usr/bin/codex"]), "node"),
            "codex-cli"
        );
        assert_eq!(
            k(
                "/usr/bin/python3.12",
                &v(&["python", "/home/u/.local/bin/hermes", "-z"]),
                "hermes"
            ),
            "hermes"
        );
        assert_eq!(
            k(
                "/n/bin/node",
                &v(&["node", "/n/bin/openclaw", "agent"]),
                "node"
            ),
            "openclaw"
        );
        assert_eq!(k("/usr/bin/curl", &v(&["curl", "claude"]), "curl"), "curl");
        assert_eq!(k("/o/bin/ogr-http (deleted)", &[], "ogr-http"), "ogr-http");
        assert_eq!(k("", &[], ""), "unknown");
    }

    #[test]
    fn pid_needs_the_whole_connection() {
        let src = "198.18.79.71:62727".parse().unwrap();
        let dst = "162.159.140.245:443".parse().unwrap();
        // Another program on the same local port, listed first.
        let out = "p900\nf5\nn192.168.0.5:62727->1.2.3.4:443\n\
                   p75\nf3\nn198.18.79.71:62727->162.159.140.245:443\n";
        assert_eq!(pid_in(out, src, dst).as_deref(), Some("75"));
        let only_other = "p900\nf5\nn192.168.0.5:62727->1.2.3.4:443\n";
        assert_eq!(pid_in(only_other, src, dst), None);
        let (s6, d6) = (
            "[fd6f::1]:5000".parse().unwrap(),
            "[2606:4700::1]:443".parse().unwrap(),
        );
        let v6 = "p7\nf3\nn[fd6f::1]:5000->[2606:4700::1]:443\n";
        assert_eq!(pid_in(v6, s6, d6).as_deref(), Some("7"));
    }

    #[test]
    fn proc_notation() {
        if cfg!(target_endian = "little") {
            assert_eq!(proc_addr("127.0.0.1:443".parse().unwrap()), "0100007F:01BB");
        }
    }
}
