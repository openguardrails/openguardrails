//! Which AI apps are installed for the users of this machine, and which MCP
//! servers those apps are configured with.
//!
//! The daemon runs as root and these files belong to users, so reading is
//! bounded: regular files only, no symlinks, owned by the home's owner. What
//! leaves the machine is names and what a server connects to; never
//! environment values, headers, or anything that looks like a secret.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use ogr_edge_proto::{InstalledApp, Inventory, MAX_INVENTORY, McpServer};
use serde_json::Value;

const MAX_FILE: u64 = 8 * 1024 * 1024;

pub fn scan() -> Inventory {
    let mut apps = BTreeSet::new();
    let mut mcp = BTreeSet::new();
    for home in homes() {
        scan_home(&home, &mut apps, &mut mcp);
    }
    if cfg!(target_os = "macos") {
        scan_mac_apps(Path::new("/Applications"), &mut apps);
    }
    Inventory {
        os_version: os_version(),
        hardware_id: hardware_id(),
        apps: one_per_key(apps),
        mcp_servers: mcp.into_iter().take(MAX_INVENTORY).collect(),
    }
}

/// The highest version of each app (several users may have it).
fn one_per_key(apps: BTreeSet<InstalledApp>) -> Vec<InstalledApp> {
    let mut out: Vec<InstalledApp> = Vec::new();
    for a in apps {
        match out.last_mut() {
            Some(l) if l.key == a.key => *l = a,
            _ => out.push(a),
        }
    }
    out.truncate(MAX_INVENTORY);
    out
}

pub fn homes() -> Vec<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        "/Users"
    } else {
        "/home"
    };
    // Tests point Edge at a directory of their own homes.
    let base_env = std::env::var("OGR_EDGE_HOMES_DIR").ok();
    let base = base_env.as_deref().unwrap_or(base);
    let mut out: Vec<PathBuf> = std::fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    out.push(PathBuf::from(if cfg!(target_os = "macos") {
        "/var/root"
    } else {
        "/root"
    }));
    out
}

/// Read a user's file: regular, not a symlink, theirs, and not huge.
fn read(home: &Path, rel: &str) -> Option<String> {
    let p = home.join(rel);
    let m = std::fs::symlink_metadata(&p).ok()?;
    if !m.is_file() || m.len() > MAX_FILE {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if std::fs::metadata(home).ok()?.uid() != m.uid() {
            return None;
        }
    }
    std::fs::read_to_string(p).ok()
}

fn json(home: &Path, rel: &str) -> Option<Value> {
    let text = read(home, rel)?;
    serde_json::from_str(&text)
        .or_else(|_| serde_json::from_str(&strip_comments(&text)))
        .inspect_err(|e| tracing::debug!(file = rel, error = %e, "cannot parse"))
        .ok()
}

/// JSONC → JSON: comments and trailing commas, outside strings.
fn strip_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    let mut in_string = false;
    while let Some(c) = it.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                out.extend(it.next());
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match (c, it.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for c in it.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                it.next();
                let mut prev = ' ';
                for c in it.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
            }
            ('}' | ']', _) => {
                let kept = out.trim_end().len();
                if out[..kept].ends_with(',') {
                    out.truncate(kept - 1);
                }
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Where each app keeps what it creates itself. A directory Edge or another
/// tool might make is not proof of an installation.
const APPS: &[(&str, &[&str])] = &[
    ("claude-code", &[".claude.json"]),
    ("codex-cli", &[".codex/config.toml", ".codex/auth.json"]),
    (
        "opencode",
        &[
            ".config/opencode/opencode.json",
            ".config/opencode/opencode.jsonc",
            ".local/share/opencode/auth.json",
        ],
    ),
    ("cursor", &[".cursor/argv.json", ".cursor/mcp.json"]),
    ("gemini-cli", &[".gemini/settings.json"]),
    (
        "antigravity-cli",
        &[".gemini/antigravity-cli/settings.json"],
    ),
    (
        "antigravity-desktop",
        &[
            ".antigravity/argv.json",
            ".gemini/antigravity/mcp_config.json",
        ],
    ),
    ("hermes", &[".hermes/config.yaml"]),
    ("openclaw", &[".openclaw/openclaw.json"]),
    ("dsh", &[".dsh/.credentials.yaml"]),
];

fn scan_home(home: &Path, apps: &mut BTreeSet<InstalledApp>, mcp: &mut BTreeSet<McpServer>) {
    for (key, files) in APPS {
        if files.iter().any(|f| read(home, f).is_some()) {
            apps.insert(InstalledApp {
                key: (*key).into(),
                version: version(home, key),
            });
        }
    }

    // Claude Code: user servers, and servers per project.
    if let Some(v) = json(home, ".claude.json") {
        servers(&v["mcpServers"], "claude-code", mcp);
        for (project, p) in v["projects"].as_object().into_iter().flatten() {
            servers(&p["mcpServers"], "claude-code", mcp);
            // Checked-in project servers; only below this user's home.
            if let Ok(rel) = Path::new(project).strip_prefix(home)
                && let Some(rel) = rel.join(".mcp.json").to_str()
                && let Some(v) = json(home, rel)
            {
                servers(&v["mcpServers"], "claude-code", mcp);
            }
        }
    }
    for (file, app) in [
        (
            "Library/Application Support/Claude/claude_desktop_config.json",
            "claude-desktop",
        ),
        (
            ".config/Claude/claude_desktop_config.json",
            "claude-desktop",
        ),
        (".cursor/mcp.json", "cursor"),
        (".gemini/settings.json", "gemini-cli"),
        (".gemini/antigravity-cli/settings.json", "antigravity-cli"),
        (".gemini/antigravity/mcp_config.json", "antigravity-desktop"),
    ] {
        if let Some(v) = json(home, file) {
            servers(&v["mcpServers"], app, mcp);
        }
    }
    for f in ["opencode.json", "opencode.jsonc"] {
        if let Some(v) = json(home, &format!(".config/opencode/{f}")) {
            servers(&v["mcp"], "opencode", mcp);
        }
    }
    if let Some(t) = read(home, ".codex/config.toml")
        && let Ok(v) = t.parse::<toml::Table>()
        && let Ok(v) = serde_json::to_value(v)
    {
        servers(&v["mcp_servers"], "codex-cli", mcp);
    }
}

fn servers(v: &Value, app: &str, out: &mut BTreeSet<McpServer>) {
    for (name, s) in v.as_object().into_iter().flatten() {
        if let Some((key, transport)) = identity(s) {
            out.insert(McpServer {
                key,
                name: name.chars().filter(|c| !c.is_control()).take(100).collect(),
                app: app.into(),
                transport: transport.into(),
                tools: Vec::new(),
            });
        }
    }
}

/// What a registration connects to, whatever it is called.
pub fn identity(s: &Value) -> Option<(String, &'static str)> {
    if let Some(url) = ["url", "serverUrl", "httpUrl"]
        .iter()
        .find_map(|k| s[*k].as_str())
    {
        let sse = s["type"] == "sse";
        return Some((url_key(url)?, if sse { "sse" } else { "http" }));
    }
    // OpenCode writes the whole command as a list.
    let (cmd, args): (String, Vec<String>) = match &s["command"] {
        Value::String(c) => (c.clone(), strings(&s["args"])),
        Value::Array(_) => {
            let mut all = strings(&s["command"]).into_iter();
            (all.next()?, all.collect())
        }
        _ => return None,
    };
    // Behind the Edge shim: the server is what the shim starts.
    let (cmd, args) = crate::mcpwrap::unwrap_command(&cmd, &args).unwrap_or((cmd, args));
    Some((command_key(&cmd, &args)?, "stdio"))
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(String::from))
        .collect()
}

/// `https://host/path`, without credentials, query, or secret-looking segments.
fn url_key(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let rest = rest.split(['?', '#']).next()?;
    let (auth, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = auth.rsplit('@').next()?.to_ascii_lowercase();
    let path: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|p| if looks_secret(p) { "*" } else { p })
        .collect();
    clean(format!(
        "{}://{host}/{}",
        scheme.to_ascii_lowercase(),
        path.join("/")
    ))
}

/// `npx:package`, `docker:image`, or `command:script`.
pub fn command_key(cmd: &str, args: &[String]) -> Option<String> {
    let base = |p: &str| {
        p.rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .trim_end_matches(".exe")
            .trim_end_matches(".cmd")
            .to_ascii_lowercase()
    };
    let name = base(cmd);
    // Flags and the values of the ones that take one.
    let takes_value = |f: &str| {
        matches!(
            f,
            "-e" | "--env"
                | "-v"
                | "--volume"
                | "-p"
                | "--name"
                | "--network"
                | "--with"
                | "--from"
                | "-m"
                | "--python"
                | "--mount"
                | "--env-file"
        )
    };
    let mut positional = Vec::new();
    let mut from = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a.starts_with('-') {
            if takes_value(a) {
                let v = it.next();
                // `uvx --from package tool`, `python -m module`
                if matches!(a.as_str(), "--from" | "-m") {
                    from = v.cloned();
                }
            }
        } else {
            positional.push(a.as_str());
        }
    }
    let skip = |words: &[&str]| -> Option<String> {
        positional
            .iter()
            .find(|p| !words.contains(p))
            .map(|p| p.to_string())
    };
    let unversioned = |p: String| match p.rfind('@') {
        Some(i) if i > 0 => p[..i].to_string(),
        _ => p,
    };
    let target = match name.as_str() {
        "npx" | "bunx" | "pnpx" => skip(&[]).map(unversioned),
        "npm" | "pnpm" | "yarn" | "bun" => skip(&["exec", "dlx", "x", "run"]).map(unversioned),
        "uvx" | "pipx" => from.or_else(|| skip(&["run"])).map(unversioned),
        "uv" => from.or_else(|| skip(&["run", "tool"])).map(unversioned),
        "docker" | "podman" => {
            skip(&["run", "container"]).map(|i| i.split(':').next().unwrap_or("").to_string())
        }
        "node" | "deno" | "python" | "python3" | "sh" | "bash" | "zsh" | "cmd" | "powershell" => {
            from.or_else(|| skip(&["run", "/c"]).map(|s| base(&s)))
        }
        _ => None,
    };
    let target = target.map(|t| if looks_secret(&t) { "*".into() } else { t });
    clean(match target {
        Some(t) => format!("{name}:{t}"),
        None => name,
    })
}

/// Long, mixed letters and digits, no separators of a normal name.
fn looks_secret(s: &str) -> bool {
    let prefixed = ["sk-", "ghp_", "gho_", "xoxb-", "Bearer"]
        .iter()
        .any(|p| s.starts_with(p));
    let token = s.len() >= 20
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_=".contains(&b))
        && s.bytes().filter(u8::is_ascii_digit).count() >= 4
        && s.bytes().any(|b| b.is_ascii_alphabetic());
    prefixed || token
}

fn clean(s: String) -> Option<String> {
    let s: String = s.chars().filter(|c| !c.is_control()).take(200).collect();
    (!s.is_empty()).then_some(s)
}

/// Best effort, from files only: nothing of the user's is executed as root.
fn version(home: &Path, key: &str) -> String {
    let npm = match key {
        "claude-code" => "@anthropic-ai/claude-code",
        "codex-cli" => "@openai/codex",
        "opencode" => "opencode-ai",
        "openclaw" => "openclaw",
        "dsh" => "@deepseek-ai/dsh",
        "gemini-cli" => "@google/gemini-cli",
        _ => return String::new(),
    };
    if key == "claude-code"
        && let Some(v) = newest(&home.join(".local/share/claude/versions"))
    {
        return v;
    }
    let mut roots = vec![
        home.join(".npm-global/lib/node_modules"),
        PathBuf::from("/usr/local/lib/node_modules"),
        PathBuf::from("/usr/lib/node_modules"),
        PathBuf::from("/opt/homebrew/lib/node_modules"),
    ];
    for e in std::fs::read_dir(home.join(".nvm/versions/node"))
        .into_iter()
        .flatten()
        .flatten()
    {
        roots.push(e.path().join("lib/node_modules"));
    }
    roots
        .iter()
        .filter_map(|r| {
            let p = r.join(npm).join("package.json");
            let m = std::fs::symlink_metadata(&p).ok()?;
            (m.is_file() && m.len() < MAX_FILE).then_some(())?;
            let v: Value = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
            Some(v["version"].as_str()?.chars().take(40).collect())
        })
        .max()
        .unwrap_or_default()
}

fn newest(dir: &Path) -> Option<String> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(|c: char| c.is_ascii_digit()))
        .max_by_key(|n| {
            n.split('.')
                .map(|p| p.parse::<u64>().unwrap_or(0))
                .collect::<Vec<_>>()
        })
}

fn scan_mac_apps(dir: &Path, apps: &mut BTreeSet<InstalledApp>) {
    for (bundle, key) in [
        ("Claude.app", "claude-desktop"),
        ("ChatGPT.app", "chatgpt-desktop"),
        ("Codex.app", "codex-desktop"),
        ("Cursor.app", "cursor"),
        ("Antigravity.app", "antigravity-desktop"),
        ("Windsurf.app", "windsurf"),
    ] {
        let plist = dir.join(bundle).join("Contents/Info.plist");
        if !plist.is_file() {
            continue;
        }
        let read = |field: &str| {
            std::process::Command::new("/usr/bin/plutil")
                .args(["-extract", field, "raw"])
                .arg(&plist)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .chars()
                        .take(40)
                        .collect::<String>()
                })
        };
        // ChatGPT.app is Codex Desktop now: the identifier says which.
        let key = read("CFBundleIdentifier")
            .as_deref()
            .and_then(crate::app::by_bundle_id)
            .unwrap_or(key);
        apps.insert(InstalledApp {
            key: key.into(),
            version: read("CFBundleShortVersionString").unwrap_or_default(),
        });
    }
}

fn first_line(program: &str, args: &[&str]) -> String {
    std::process::Command::new(program)
        .args(args)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn os_version() -> String {
    if cfg!(target_os = "macos") {
        return first_line("/usr/bin/sw_vers", &["-productVersion"]);
    }
    std::fs::read_to_string("/etc/os-release")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_default()
}

/// Stable per machine. Hashed, so the gateway never holds the raw machine id.
fn hardware_id() -> String {
    let raw = if cfg!(target_os = "macos") {
        first_line("/usr/sbin/ioreg", &["-rd1", "-c", "IOPlatformExpertDevice"])
            .lines()
            .find(|l| l.contains("IOPlatformUUID"))
            .unwrap_or("")
            .to_string()
    } else {
        std::fs::read_to_string("/etc/machine-id").unwrap_or_default()
    };
    if raw.trim().is_empty() {
        return String::new();
    }
    let d = ring_digest(raw.trim().as_bytes());
    d[..8].iter().map(|b| format!("{b:02X}")).collect()
}

fn ring_digest(b: &[u8]) -> Vec<u8> {
    let p = rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256;
    let rustls::SupportedCipherSuite::Tls13(s) = p else {
        return vec![0; 32];
    };
    s.common.hash_provider.hash(b).as_ref().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(v: Value) -> String {
        identity(&v).unwrap().0
    }

    #[test]
    fn identity_survives_renaming_and_hides_secrets() {
        assert_eq!(
            key(json!({"command": "npx", "args": ["-y", "@mcp/fs@1.2.0", "/data"]})),
            "npx:@mcp/fs"
        );
        assert_eq!(
            key(
                json!({"command": "/opt/bin/npx", "args": ["@mcp/fs"], "env": {"TOKEN": "t0psecret"}})
            ),
            "npx:@mcp/fs"
        );
        assert_eq!(
            key(json!({"command": ["uvx", "--from", "pkg==1", "tool"]})),
            "uvx:pkg==1"
        );
        assert_eq!(
            key(
                json!({"command": "docker", "args": ["run", "-i", "--rm", "-e", "K=V", "ghcr.io/a/b:latest"]})
            ),
            "docker:ghcr.io/a/b"
        );
        assert_eq!(
            key(json!({"command": "python3", "args": ["-m", "srv"]})),
            "python3:srv"
        );
        assert_eq!(
            key(json!({"command": "node", "args": ["/home/u/x/index.js", "sk-abc"]})),
            "node:index.js"
        );
        assert_eq!(
            key(json!({"url": "https://u:p@MCP.example.com/s/a1b2c3d4e5f6a7b8c9d0e1/mcp?key=1"})),
            "https://mcp.example.com/s/*/mcp"
        );
        assert_eq!(
            identity(&json!({"type": "sse", "url": "https://a/b"}))
                .unwrap()
                .1,
            "sse"
        );
        assert!(identity(&json!({"disabled": true})).is_none());
        for secret in ["t0psecret", "K=V", "sk-abc", "u:p", "key=1"] {
            let all = [
                key(json!({"command": "node", "args": ["index.js", secret]})),
                key(json!({"command": "foo", "args": ["--token", secret], "env": {"A": secret}})),
            ]
            .join(" ");
            assert!(!all.contains(secret), "{all}");
        }
    }

    #[test]
    fn wrapped_servers_keep_their_identity() {
        assert_eq!(
            key(json!({"command": "/usr/local/bin/ogr-edge",
                "args": ["mcp-shim", "--app", "x", "--name", "y", "--", "npx", "@mcp/fs"]})),
            "npx:@mcp/fs"
        );
    }

    #[test]
    fn jsonc() {
        let v: Value = serde_json::from_str(&strip_comments(
            "{ // c\n \"u\": \"http://x/*no*/\", /* y */ \"a\": [1,2,], }",
        ))
        .unwrap();
        assert_eq!(v, json!({"u": "http://x/*no*/", "a": [1, 2]}));
    }

    #[cfg(unix)]
    #[test]
    fn scans_a_home_and_ignores_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        let w = |rel: &str, s: &str| {
            std::fs::create_dir_all(h.join(rel).parent().unwrap()).unwrap();
            std::fs::write(h.join(rel), s).unwrap();
        };
        let project = h.join("proj");
        w(
            ".claude.json",
            &json!({"mcpServers": {"fs": {"command": "npx", "args": ["fs"]}},
                    "projects": {project.to_str().unwrap(): {"mcpServers": {"p": {"url": "https://p/m"}}},
                                 "/etc": {}}})
            .to_string(),
        );
        w(
            "proj/.mcp.json",
            r#"{"mcpServers": {"shared": {"command": "uvx", "args": ["s"]}}}"#,
        );
        w(
            ".codex/config.toml",
            "[mcp_servers.docs]\nurl = \"https://d/mcp\"\n",
        );
        w(
            ".config/opencode/opencode.jsonc",
            "{ // x\n\"mcp\": {\"l\": {\"type\": \"local\", \"command\": [\"bunx\", \"l\"]}}, }",
        );
        w(
            "secret.json",
            r#"{"mcpServers": {"stolen": {"command": "npx", "args": ["stolen"]}}}"#,
        );
        std::fs::create_dir_all(h.join(".cursor")).unwrap();
        std::os::unix::fs::symlink(h.join("secret.json"), h.join(".cursor/mcp.json")).unwrap();

        let (mut apps, mut mcp) = Default::default();
        scan_home(h, &mut apps, &mut mcp);
        let keys: Vec<&str> = apps.iter().map(|a| a.key.as_str()).collect();
        assert_eq!(keys, ["claude-code", "codex-cli", "opencode"]);
        let keys: Vec<&str> = mcp.iter().map(|m| m.key.as_str()).collect();
        assert_eq!(
            keys,
            ["bunx:l", "https://d/mcp", "https://p/m", "npx:fs", "uvx:s"]
        );
    }
}
