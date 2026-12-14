//! Codex's model picker lists the gateway's models.
//!
//! With an API key, Codex never fetches a model list: it uses the catalog
//! built into the binary. A `model_catalog_json` file replaces that catalog.
//! Edge writes one with the device's allowed models and points Codex at it
//! from the managed config layer (`/etc/codex/managed_config.toml`), which
//! Codex reads but never writes. Only that one key is Edge's. Anything else
//! an administrator put in the file stays.
//!
//! Each entry needs Codex's own metadata: reasoning levels, tool layout, and
//! the instructions the model is given. Those come from the catalog Codex
//! itself fetched into a user's `~/.codex/models_cache.json`. An OpenAI model
//! keeps its own entry. Another provider's model gets an entry built from one
//! that does not use OpenAI-only features (Code Mode, tool search, the async
//! experimental tools). Without such a template no catalog is written, and
//! Codex keeps its built-in list.

use std::path::{Path, PathBuf};

use ogr_edge_proto::{AllowedModel, AllowedModels};
use serde_json::{Value, json};

/// Codex's system config directory (`OGR_EDGE_CODEX_DIR` in tests).
const DIR: &str = "/etc/codex";
const MANAGED: &str = "managed_config.toml";
const CATALOG: &str = "openguardrails-models.json";
const KEY: &str = "model_catalog_json";

fn dir() -> PathBuf {
    std::env::var_os("OGR_EDGE_CODEX_DIR").map_or_else(|| PathBuf::from(DIR), PathBuf::from)
}
/// Codex's own catalogs, newest first: the CLI's and the desktop app's.
const CACHES: &[&str] = &[
    ".codex/models_cache.json",
    ".codex/models_cache.codex_work_desktop.json",
];
const MAX_CACHE: u64 = 8 << 20;
/// What a model's context is assumed to be; the gateway does not say.
const CONTEXT_WINDOW: u64 = 200_000;
/// Reasoning levels every provider the gateway maps them to understands.
const LEVELS: &[&str] = &["low", "medium", "high"];

/// Whether Edge sends Codex's traffic to the gateway, so its picker should
/// list the gateway's models.
pub fn managing(s: &ogr_edge_proto::EdgeSettings) -> bool {
    use ogr_edge_proto::Mode;
    s.interception
        && !matches!(
            s.apps.get("codex-cli"),
            Some(Mode::Passthrough | Mode::Block)
        )
        && s.domain("api.openai.com")
            .is_some_and(|d| d.mode == Mode::Gateway)
}

fn label(m: &AllowedModel) -> &str {
    m.display_name.as_deref().unwrap_or(m.name())
}

/// The entries of one of Codex's catalog files.
pub fn entries(text: &str) -> Vec<Value> {
    let v: Value = serde_json::from_str(text).unwrap_or_default();
    let list = v.get("models").unwrap_or(&v);
    list.as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["slug"].is_string() && usable(m))
        .cloned()
        .collect()
}

/// Codex refuses an entry without instructions.
fn usable(m: &Value) -> bool {
    m["base_instructions"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
        || m["model_messages"]["instructions_template"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
}

/// The entry for another provider's model: no OpenAI-only features.
fn neutral(template: &Value, m: &AllowedModel) -> Value {
    let mut e = template.clone();
    let o = e.as_object_mut().expect("catalog entries are objects");
    for k in [
        "tool_mode",
        "available_access_programs",
        "service_tiers",
        "additional_speed_tiers",
        "comp_hash",
    ] {
        o.remove(k);
    }
    o.insert("experimental_supported_tools".into(), json!([]));
    o.insert("supports_search_tool".into(), json!(false));
    o.insert("use_responses_lite".into(), json!(false));
    o.insert("support_verbosity".into(), json!(false));
    o.insert("supports_reasoning_effort_updates".into(), json!(false));
    o.insert("context_window".into(), json!(CONTEXT_WINDOW));
    o.insert("max_context_window".into(), json!(CONTEXT_WINDOW));
    let levels: Vec<Value> = template["supported_reasoning_levels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| LEVELS.contains(&l["effort"].as_str().unwrap_or("")))
        .cloned()
        .collect();
    o.insert("supported_reasoning_levels".into(), Value::Array(levels));
    o.insert("default_reasoning_level".into(), json!("medium"));
    o.insert(
        "description".into(),
        json!(format!("{} through OpenGuardrails", m.provider)),
    );
    e
}

/// Codex's catalog for the allowed models, in the admin's order, from the
/// entries Codex fetched itself. None without a usable template.
pub fn build(templates: &[Value], list: &AllowedModels) -> Option<Value> {
    // The template for other providers: an entry without Code Mode.
    let base = templates
        .iter()
        .find(|t| t["tool_mode"].is_null() && t["visibility"] == "list")
        .or_else(|| templates.iter().find(|t| t["visibility"] == "list"))
        .or_else(|| templates.first())?;
    let models: Vec<Value> = list
        .models
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let own = (m.provider == "openai")
                .then(|| templates.iter().find(|t| t["slug"] == m.name()))
                .flatten();
            let mut e = match own {
                Some(t) => t.clone(),
                None => neutral(base, m),
            };
            let o = e.as_object_mut().expect("catalog entries are objects");
            // The gateway routes on the provider-qualified id.
            o.insert("slug".into(), json!(m.id));
            // Codex's own name for its own model, unless the admin named it.
            if own.is_none() || m.display_name.is_some() {
                o.insert("display_name".into(), json!(label(m)));
            }
            o.insert("priority".into(), json!(i + 1));
            o.insert("visibility".into(), json!("list"));
            o.insert("upgrade".into(), Value::Null);
            o.insert("availability_nux".into(), Value::Null);
            e
        })
        .collect();
    (!models.is_empty()).then(|| json!({ "models": models }))
}

/// The managed config with Edge's key set to `ours`, or taken out (only if
/// it is still Edge's). None when nothing changes.
pub fn with_key(text: &str, ours: &str, set: bool) -> Option<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().ok()?;
    let current = doc.get(KEY).and_then(|v| v.as_str());
    if set {
        if current == Some(ours) {
            return None;
        }
        doc[KEY] = toml_edit::value(ours);
    } else {
        if current != Some(ours) {
            return None;
        }
        doc.remove(KEY);
    }
    Some(doc.to_string())
}

/// A file in a user's home, read only if it is that user's own regular file
/// (never through a link: root must not copy what a link points at).
fn read_owned(home: &Path, rel: &str) -> Option<String> {
    use std::io::Read as _;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let p = home.join(rel);
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    o.custom_flags(libc::O_NOFOLLOW);
    let f = o.open(&p).ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > MAX_CACHE {
        return None;
    }
    #[cfg(unix)]
    if std::fs::metadata(home).ok()?.uid() != m.uid() {
        return None;
    }
    let mut s = String::new();
    f.take(MAX_CACHE).read_to_string(&mut s).ok()?;
    Some(s)
}

/// Codex's catalog entries from any user's cache on this machine, else the
/// catalog built into an installed Codex.
fn templates(homes: &[PathBuf], codex: &[PathBuf]) -> Vec<Value> {
    for home in homes {
        for rel in CACHES {
            if let Some(t) = read_owned(home, rel) {
                let e = entries(&t);
                if !e.is_empty() {
                    return e;
                }
            }
        }
    }
    #[cfg(unix)]
    return bundled::entries(codex);
    #[cfg(not(unix))]
    {
        let _ = codex;
        Vec::new()
    }
}

/// The catalog built into Codex (`codex debug models --bundled`), for a
/// machine where no user's Codex has fetched one (API-key users). Codex is
/// run as `nobody`, with an empty environment, so Edge never runs a program
/// a user could change with its own rights. What it prints is trusted as
/// much as a user's cache is.
#[cfg(unix)]
mod bundled {
    use std::io::Read as _;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{Duration, Instant, SystemTime};

    use serde_json::Value;

    const BINARIES: &[&str] = &[
        "/usr/local/bin/codex",
        "/usr/bin/codex",
        // Codex Desktop (ChatGPT.app) carries the CLI.
        "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
    ];
    const TIMEOUT: Duration = Duration::from_secs(20);

    /// The last list, kept while the binary is unchanged.
    static LAST: Mutex<Option<(PathBuf, SystemTime, Vec<Value>)>> = Mutex::new(None);

    /// Where Codex may be installed (`OGR_EDGE_CODEX_BIN` in tests).
    pub fn binaries() -> Vec<PathBuf> {
        match std::env::var_os("OGR_EDGE_CODEX_BIN") {
            Some(b) => vec![b.into()],
            None => BINARIES.iter().map(PathBuf::from).collect(),
        }
    }

    pub fn entries(bins: &[PathBuf]) -> Vec<Value> {
        for bin in bins {
            let Some((path, mtime)) = usable(bin) else {
                continue;
            };
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((p, t, e)) = &*last
                && *p == path
                && *t == mtime
            {
                return e.clone();
            }
            let e = run(&path).map(|t| super::entries(&t)).unwrap_or_default();
            if !e.is_empty() {
                tracing::info!(codex = %path.display(), models = e.len(), "Codex catalog read from Codex itself");
                *last = Some((path, mtime, e.clone()));
                return e;
            }
        }
        Vec::new()
    }

    /// The real path of an executable file that not everyone can change.
    fn usable(p: &Path) -> Option<(PathBuf, SystemTime)> {
        use std::os::unix::fs::PermissionsExt as _;
        let real = std::fs::canonicalize(p).ok()?;
        let m = std::fs::metadata(&real).ok()?;
        let mode = m.permissions().mode();
        (m.is_file() && mode & 0o111 != 0 && mode & 0o002 == 0)
            .then_some((real, m.modified().ok()?))
    }

    fn nobody() -> Option<(u32, u32)> {
        // SAFETY: getpwnam returns null or a pointer to static storage whose
        // fields are copied out at once.
        let pw = unsafe { libc::getpwnam(c"nobody".as_ptr()) };
        if pw.is_null() {
            return None;
        }
        Some(unsafe { ((*pw).pw_uid, (*pw).pw_gid) })
    }

    fn run(bin: &Path) -> Option<String> {
        use std::os::unix::process::CommandExt as _;
        let mut cmd = std::process::Command::new(bin);
        cmd.args(["debug", "models", "--bundled"])
            .env_clear()
            .env("HOME", "/nonexistent")
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        // As root, drop to nobody; tests run unprivileged as themselves.
        if unsafe { libc::geteuid() } == 0 {
            let (uid, gid) = nobody()?;
            // std also clears root's supplementary groups.
            cmd.uid(uid).gid(gid);
        }
        let mut child = cmd.spawn().ok()?;
        let out = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = out.take(super::MAX_CACHE).read_to_string(&mut s);
            s
        });
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) | Err(_) => return None,
                Ok(None) if start.elapsed() > TIMEOUT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        reader.join().ok()
    }
}

/// Write `text` to `path` (mode 0644) unless it is there already.
pub(crate) fn put(path: &Path, text: &str) -> std::io::Result<bool> {
    if std::fs::read_to_string(path).is_ok_and(|t| t == text) {
        return Ok(false);
    }
    let tmp = path.with_extension("ogr-edge.tmp");
    std::fs::write(&tmp, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(true)
}

/// Bring Codex's managed catalog in line: the allowed models while Edge
/// manages Codex (`on`), nothing otherwise. Needs root; elsewhere it does
/// nothing.
pub fn apply(list: Option<&AllowedModels>, on: bool) {
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    #[cfg(not(unix))]
    {
        let _ = (list, on);
        return;
    }
    #[cfg(unix)]
    {
        let catalog = on
            .then(|| list.filter(|l| !l.models.is_empty()))
            .flatten()
            .and_then(|l| {
                build(
                    &templates(&crate::inventory::homes(), &bundled::binaries()),
                    l,
                )
            });
        if let Err(e) = sync(catalog.as_ref()) {
            tracing::warn!(error = %e, "cannot update Codex's model catalog");
        }
    }
}

#[cfg(unix)]
fn sync(catalog: Option<&Value>) -> std::io::Result<()> {
    let dir = dir();
    let (managed_path, catalog_path) = (dir.join(MANAGED), dir.join(CATALOG));
    let ours = catalog_path.to_string_lossy().into_owned();
    let managed = std::fs::read_to_string(&managed_path).unwrap_or_default();
    match catalog {
        Some(c) => {
            std::fs::create_dir_all(&dir)?;
            let text = serde_json::to_string_pretty(c).unwrap_or_default();
            if put(&catalog_path, &text)? {
                tracing::info!(
                    models = c["models"].as_array().map_or(0, Vec::len),
                    "Codex model catalog updated"
                );
            }
            if let Some(t) = with_key(&managed, &ours, true) {
                put(&managed_path, &t)?;
            }
        }
        None => {
            if let Some(t) = with_key(&managed, &ours, false) {
                if t.trim().is_empty() {
                    let _ = std::fs::remove_file(&managed_path);
                } else {
                    put(&managed_path, &t)?;
                }
                tracing::info!("Codex model catalog removed");
            }
            match std::fs::remove_file(&catalog_path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, provider: &str) -> AllowedModel {
        AllowedModel {
            id: id.into(),
            provider: provider.into(),
            ..Default::default()
        }
    }

    fn cache() -> String {
        let levels = json!([{"effort": "low"}, {"effort": "medium"}, {"effort": "high"}, {"effort": "ultra"}]);
        json!({"fetched_at": "x", "models": [
            {"slug": "gpt-6.2-sol", "display_name": "GPT-6.2-Sol", "visibility": "list", "tool_mode": "code_mode_only",
             "supports_search_tool": true, "experimental_supported_tools": ["clock"],
             "supported_reasoning_levels": levels, "service_tiers": [{"id": "priority"}],
             "model_messages": {"instructions_template": "You are Codex (6.2)."}},
            {"slug": "gpt-5.5", "visibility": "list", "supports_search_tool": true,
             "supported_reasoning_levels": levels, "base_instructions": "You are Codex (5.5)."},
            {"slug": "no-instructions", "visibility": "list"},
        ]})
        .to_string()
    }

    #[test]
    fn the_catalog_has_only_allowed_models_in_order() {
        let t = entries(&cache());
        assert_eq!(t.len(), 2, "entries without instructions are not templates");
        let list = AllowedModels {
            models: vec![
                AllowedModel {
                    display_name: Some("Claude X".into()),
                    ..model("anthropic/claude-x", "anthropic")
                },
                model("openai/gpt-6.2-sol", "openai"),
            ],
        };
        let c = build(&t, &list).unwrap();
        let ms = c["models"].as_array().unwrap();
        let slugs: Vec<&str> = ms.iter().map(|m| m["slug"].as_str().unwrap()).collect();
        assert_eq!(slugs, ["anthropic/claude-x", "openai/gpt-6.2-sol"]);
        assert_eq!(ms[0]["priority"], 1);
        assert_eq!(ms[0]["display_name"], "Claude X");
        // Another provider: built on the entry without Code Mode, with the
        // OpenAI-only features off.
        assert_eq!(ms[0]["base_instructions"], "You are Codex (5.5).");
        assert!(ms[0].get("tool_mode").is_none());
        assert_eq!(ms[0]["supports_search_tool"], false);
        assert_eq!(ms[0]["experimental_supported_tools"], json!([]));
        assert!(ms[0].get("service_tiers").is_none());
        let levels: Vec<&str> = ms[0]["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["effort"].as_str().unwrap())
            .collect();
        assert_eq!(levels, ["low", "medium", "high"]);
        // An OpenAI model keeps its own entry, and Codex's name for it.
        assert_eq!(ms[1]["tool_mode"], "code_mode_only");
        assert_eq!(ms[1]["display_name"], "GPT-6.2-Sol");
        assert_eq!(
            ms[1]["model_messages"]["instructions_template"],
            "You are Codex (6.2)."
        );
        assert!(build(&[], &list).is_none());
        assert!(build(&t, &AllowedModels::default()).is_none());
    }

    #[test]
    fn managed_while_codex_goes_to_the_gateway() {
        use ogr_edge_proto::{EdgeSettings, Mode};
        let mut s = EdgeSettings::default();
        assert!(managing(&s));
        s.apps.insert("codex-cli".into(), Mode::Passthrough);
        assert!(!managing(&s));
        s.apps.clear();
        s.interception = false;
        assert!(!managing(&s));
    }

    #[test]
    fn only_edges_key_in_the_managed_config() {
        let ours = "/etc/codex/openguardrails-models.json";
        let admin = "# set by IT\napproval_policy = \"on-request\"\n";
        let set = with_key(admin, ours, true).unwrap();
        assert!(set.contains("# set by IT"));
        assert!(set.contains("approval_policy = \"on-request\""));
        assert!(set.contains(&format!("model_catalog_json = \"{ours}\"")));
        assert_eq!(with_key(&set, ours, true), None, "unchanged");
        let back = with_key(&set, ours, false).unwrap();
        assert_eq!(back.trim(), admin.trim());
        // An administrator's own catalog is theirs.
        let theirs = "model_catalog_json = \"/opt/acme/models.json\"\n";
        assert_eq!(with_key(theirs, ours, false), None);
        assert_eq!(with_key("", ours, false), None);
    }

    #[cfg(unix)]
    #[test]
    fn without_a_cache_the_catalog_comes_from_codex_itself() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let json = d.path().join("models.json");
        std::fs::write(&json, cache()).unwrap();
        let bin = d.path().join("codex");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n[ \"$*\" = \"debug models --bundled\" ] && [ -z \"$OPENAI_API_KEY\" ] && cat '{}'\n",
                json.display()
            ),
        )
        .unwrap();
        let mode = |m| std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o757);
        assert!(
            bundled::entries(std::slice::from_ref(&bin)).is_empty(),
            "anyone could change it"
        );
        mode(0o755);
        let e = bundled::entries(&[d.path().join("missing"), bin.clone()]);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0]["slug"], "gpt-6.2-sol");
    }

    #[cfg(unix)]
    #[test]
    fn caches_are_read_only_from_their_owner_and_never_through_links() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join("secret"), cache()).unwrap();
        std::os::unix::fs::symlink(home.join("secret"), home.join(".codex/models_cache.json"))
            .unwrap();
        assert!(templates(&[home.to_path_buf()], &[]).is_empty());
        std::fs::remove_file(home.join(".codex/models_cache.json")).unwrap();
        std::fs::write(home.join(".codex/models_cache.json"), cache()).unwrap();
        assert_eq!(templates(&[home.to_path_buf()], &[]).len(), 2);
    }
}
