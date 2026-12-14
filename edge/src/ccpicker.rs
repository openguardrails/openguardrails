//! Claude Code's `/model` picker lists the gateway's models.
//!
//! Claude Code reads a `modelPicker` from its managed settings: an ordered
//! list of rows (`model`, `label`, `description`) and `replaceBuiltInOptions`,
//! which hides its own lineup. Edge writes one drop-in file of its own,
//! `managed-settings.d/openguardrails-edge.json` in Claude Code's system
//! directory, so an administrator's `managed-settings.json` is never edited.
//! When an administrator's own managed settings already set `modelPicker`,
//! theirs is kept and Edge writes nothing.
//!
//! The rows only shape the picker. They never block a model, and the Default
//! row stays. Claude Code itself hides a model it knows but the signed-in
//! account cannot use.

use std::path::{Path, PathBuf};

use ogr_edge_proto::{AllowedModel, AllowedModels};
use serde_json::{Value, json};

const DROP_IN: &str = "managed-settings.d";
const FILE: &str = "openguardrails-edge.json";
const BASE: &str = "managed-settings.json";
const MAX_FILE: u64 = 1 << 20;

/// Claude Code's system settings directory (`OGR_EDGE_CLAUDE_DIR` in tests).
fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("OGR_EDGE_CLAUDE_DIR") {
        return d.into();
    }
    if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode".into()
    } else {
        "/etc/claude-code".into()
    }
}

/// Whether Edge sends Claude Code's traffic to the gateway, so its picker
/// should list the gateway's models.
pub fn managing(s: &ogr_edge_proto::EdgeSettings) -> bool {
    use ogr_edge_proto::Mode;
    s.interception
        && !matches!(
            s.apps.get("claude-code"),
            Some(Mode::Passthrough | Mode::Block)
        )
        && s.domain("api.anthropic.com")
            .is_some_and(|d| d.mode == Mode::Gateway)
}

fn row(m: &AllowedModel) -> Value {
    json!({
        // The gateway routes on the provider-qualified id.
        "model": m.id,
        "label": m.display_name.as_deref().unwrap_or(m.name()),
        "description": format!("{} through OpenGuardrails", m.provider),
    })
}

/// Edge's drop-in for the allowed models, in the admin's order.
pub fn build(list: &AllowedModels) -> Option<Value> {
    let rows: Vec<Value> = list.models.iter().map(row).collect();
    (!rows.is_empty())
        .then(|| json!({ "modelPicker": { "replaceBuiltInOptions": true, "options": rows } }))
}

/// Whether a managed settings document sets `modelPicker`.
fn sets_picker(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|v| v.get("modelPicker").is_some())
}

fn read_small(p: &Path) -> Option<String> {
    use std::io::Read as _;
    let f = std::fs::File::open(p).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut s = String::new();
    f.take(MAX_FILE).read_to_string(&mut s).ok()?;
    Some(s)
}

/// Whether an administrator's managed settings choose the picker themselves.
fn admin_picker(dir: &Path) -> bool {
    if read_small(&dir.join(BASE)).is_some_and(|t| sets_picker(&t)) {
        return true;
    }
    std::fs::read_dir(dir.join(DROP_IN))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name() != FILE)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .any(|e| read_small(&e.path()).is_some_and(|t| sets_picker(&t)))
}

/// Bring Claude Code's managed picker in line: the allowed models while Edge
/// manages Claude Code (`on`), nothing otherwise. Needs root; elsewhere it
/// does nothing.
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
        let dir = dir();
        let picker = on
            .then(|| list.and_then(build))
            .flatten()
            .filter(|_| !admin_picker(&dir));
        if let Err(e) = sync(&dir, picker.as_ref()) {
            tracing::warn!(error = %e, "cannot update Claude Code's model picker");
        }
    }
}

#[cfg(unix)]
fn sync(dir: &Path, picker: Option<&Value>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let drop_in = dir.join(DROP_IN);
    let path = drop_in.join(FILE);
    match picker {
        Some(p) => {
            // Claude Code ignores a folder that its users could fill.
            for d in [dir, drop_in.as_path()] {
                if !d.is_dir() {
                    std::fs::create_dir_all(d)?;
                    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755))?;
                }
            }
            let text = serde_json::to_string_pretty(p).unwrap_or_default();
            if crate::codexcat::put(&path, &text)? {
                tracing::info!(
                    models = p["modelPicker"]["options"].as_array().map_or(0, Vec::len),
                    "Claude Code model picker updated"
                );
            }
        }
        None => match std::fs::remove_file(&path) {
            Ok(()) => tracing::info!("Claude Code model picker removed"),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> AllowedModels {
        AllowedModels {
            models: vec![
                AllowedModel {
                    id: "anthropic/claude-x".into(),
                    provider: "anthropic".into(),
                    display_name: Some("Claude X".into()),
                    ..Default::default()
                },
                AllowedModel {
                    id: "openai/gpt-5.5".into(),
                    provider: "openai".into(),
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn rows_are_the_allowed_models_in_order() {
        let p = build(&list()).unwrap();
        assert_eq!(p["modelPicker"]["replaceBuiltInOptions"], true);
        let rows = p["modelPicker"]["options"].as_array().unwrap();
        assert_eq!(rows[0]["model"], "anthropic/claude-x");
        assert_eq!(rows[0]["label"], "Claude X");
        assert_eq!(rows[0]["description"], "anthropic through OpenGuardrails");
        assert_eq!(rows[1]["model"], "openai/gpt-5.5");
        assert_eq!(rows[1]["label"], "gpt-5.5");
        assert!(build(&AllowedModels::default()).is_none());
    }

    #[test]
    fn managed_while_claude_code_goes_to_the_gateway() {
        use ogr_edge_proto::{EdgeSettings, Mode};
        let mut s = EdgeSettings::default();
        assert!(managing(&s));
        s.apps.insert("claude-code".into(), Mode::Block);
        assert!(!managing(&s));
        s.apps.clear();
        s.domains.retain(|d| d.host != "api.anthropic.com");
        assert!(!managing(&s));
    }

    #[cfg(unix)]
    #[test]
    fn an_administrators_picker_wins_and_only_edges_file_is_touched() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let ours = dir.join(DROP_IN).join(FILE);
        let p = build(&list()).unwrap();
        sync(dir, Some(&p)).unwrap();
        assert!(sets_picker(&std::fs::read_to_string(&ours).unwrap()));
        assert!(!admin_picker(dir), "Edge's own file is not the admin's");
        // Another drop-in of the admin's stays as it is.
        let theirs = dir.join(DROP_IN).join("10-acme.json");
        std::fs::write(&theirs, r#"{"permissions": {}}"#).unwrap();
        assert!(!admin_picker(dir));
        std::fs::write(dir.join(BASE), r#"{"modelPicker": {"options": []}}"#).unwrap();
        assert!(admin_picker(dir));
        sync(dir, None).unwrap();
        assert!(!ours.exists());
        assert!(theirs.exists());
        sync(dir, None).unwrap();
    }
}
