//! Install the agent as a system service, and the fleet CA as trusted.
//!
//! Both are explicit commands: the agent itself never edits the trust store.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, bail};

const BIN: &str = "/usr/local/bin/ogr-edge";
/// Where a Linux package puts it; the package manager owns that file.
pub const PACKAGED: &str = "/usr/bin/ogr-edge";

/// The binary the service runs: the packaged one when this is it, else the
/// copy at [`BIN`].
pub fn bin() -> &'static str {
    let me = std::env::current_exe().ok();
    if cfg!(target_os = "linux") && me.as_deref() == Some(Path::new(PACKAGED)) {
        PACKAGED
    } else {
        BIN
    }
}
#[cfg(any(target_os = "linux", test))]
const UNIT: &str = "/etc/systemd/system/ogr-edge.service";
#[cfg(any(target_os = "macos", test))]
const LABEL: &str = "com.openguardrails.edge";

fn run(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        bail!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

pub fn require_root() -> anyhow::Result<()> {
    let out = Command::new("id").arg("-u").output()?;
    if String::from_utf8_lossy(&out.stdout).trim() != "0" {
        bail!("this command needs root");
    }
    Ok(())
}

/// systemd unit. The daemon removes its routes on SIGTERM, hence the stop
/// timeout; the kernel removes them anyway if it is killed.
#[cfg(any(target_os = "linux", test))]
fn unit(state_dir: &Path) -> String {
    let bin = bin();
    format!(
        "[Unit]
Description=OpenGuardrails Edge
After=network-online.target
Wants=network-online.target

[Service]
ExecStart={bin} --state-dir {} run
Restart=always
RestartSec=5
TimeoutStopSec=30
# Writes users' app files as those users (MCP servers behind the shim).
NoNewPrivileges=yes
ProtectSystem=full
# Trusts the fleet CA itself, as on Linux Bifrost Edge does.
ReadWritePaths=-/usr/local/share/ca-certificates -/etc/ssl/certs -/etc/ca-certificates -/etc/pki/ca-trust
PrivateTmp=yes
RuntimeDirectory=ogr-edge
RuntimeDirectoryMode=0755

[Install]
WantedBy=multi-user.target
",
        systemd_quote(&state_dir.to_string_lossy())
    )
}

#[cfg(any(target_os = "linux", test))]
fn systemd_quote(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$")
    )
}

#[cfg(any(target_os = "macos", test))]
fn plist(state_dir: &Path) -> String {
    let bin = bin();
    let dir = state_dir
        .to_string_lossy()
        .replace('&', "&amp;")
        .replace('<', "&lt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array>
<string>{bin}</string><string>--state-dir</string><string>{dir}</string><string>run</string>
</array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
<key>ThrottleInterval</key><integer>5</integer>
<key>ExitTimeOut</key><integer>30</integer>
<key>StandardErrorPath</key><string>/var/log/ogr-edge.log</string>
</dict></plist>
"#
    )
}

/// The copy `install` made; a packaged binary is the package's to remove.
fn remove_copy() -> anyhow::Result<()> {
    if bin() == BIN {
        remove(Path::new(BIN))
    } else {
        Ok(())
    }
}

/// Copy this executable to its fixed place. Written beside and renamed, so a
/// running service keeps its old file.
fn install_binary() -> anyhow::Result<()> {
    let me = std::env::current_exe()?;
    if me == Path::new(bin()) {
        return Ok(());
    }
    let tmp = PathBuf::from(format!("{BIN}.new"));
    std::fs::create_dir_all("/usr/local/bin")?;
    std::fs::copy(&me, &tmp).with_context(|| format!("copying to {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, BIN)?;
    Ok(())
}

/// Starts the tray for everyone who signs in to a desktop session. Only
/// written by a build that has the tray.
#[cfg(target_os = "linux")]
const AUTOSTART: &str = "/etc/xdg/autostart/ogr-edge-tray.desktop";

#[cfg(target_os = "linux")]
fn autostart() -> String {
    let bin = bin();
    format!(
        "[Desktop Entry]\nType=Application\nName=OpenGuardrails Edge\nExec={bin} tray\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(target_os = "macos")]
const AGENT: &str = "/Library/LaunchAgents/com.openguardrails.edge.tray.plist";

#[cfg(target_os = "macos")]
fn agent() -> String {
    let bin = bin();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.openguardrails.edge.tray</string>
<key>ProgramArguments</key><array><string>{bin}</string><string>tray</string></array>
<key>LimitLoadToSessionType</key><string>Aqua</string>
<key>RunAtLoad</key><true/>
<key>ProcessType</key><string>Interactive</string>
</dict></plist>
"#
    )
}

/// Install the tray's login item when this build has the tray, remove it
/// otherwise (a headless build replacing a desktop one).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn tray_login_item(install: bool) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    let (path, body) = (AUTOSTART, autostart());
    #[cfg(target_os = "macos")]
    let (path, body) = (AGENT, agent());
    if install && cfg!(feature = "desktop") {
        if let Some(d) = Path::new(path).parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(path, body).with_context(|| format!("writing {path}"))?;
        Ok(())
    } else {
        remove(Path::new(path))
    }
}

#[cfg(target_os = "linux")]
pub fn install(state_dir: &Path) -> anyhow::Result<()> {
    install_binary()?;
    tray_login_item(true)?;
    std::fs::write(UNIT, unit(state_dir)).with_context(|| format!("writing {UNIT}"))?;
    run("systemctl", &["daemon-reload"])?;
    run("systemctl", &["enable", "ogr-edge.service"])?;
    run("systemctl", &["restart", "ogr-edge.service"])
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> anyhow::Result<()> {
    crate::mcpapply::all_homes(false);
    crate::models::remove_pickers();
    tray_login_item(false)?;
    if Path::new(UNIT).exists() {
        run("systemctl", &["disable", "--now", "ogr-edge.service"])?;
        std::fs::remove_file(UNIT)?;
        run("systemctl", &["daemon-reload"])?;
    }
    remove_copy()
}

#[cfg(target_os = "macos")]
fn plist_path() -> PathBuf {
    PathBuf::from(format!("/Library/LaunchDaemons/{LABEL}.plist"))
}

#[cfg(target_os = "macos")]
pub fn install(state_dir: &Path) -> anyhow::Result<()> {
    install_binary()?;
    tray_login_item(true)?;
    let p = plist_path();
    // A loaded job keeps its old definition; booting it out first is the update.
    let _ = run("launchctl", &["bootout", &format!("system/{LABEL}")]);
    std::fs::write(&p, plist(state_dir)).with_context(|| format!("writing {}", p.display()))?;
    run("launchctl", &["bootstrap", "system", &p.to_string_lossy()])
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> anyhow::Result<()> {
    crate::mcpapply::all_homes(false);
    crate::models::remove_pickers();
    tray_login_item(false)?;
    let p = plist_path();
    if p.exists() {
        let _ = run("launchctl", &["bootout", &format!("system/{LABEL}")]);
        remove(&p)?;
    }
    // What the installer package left; a managed config.json beside it stays.
    remove(Path::new(
        "/Library/Application Support/OpenGuardrails Edge/ogr-edge",
    ))?;
    let _ = Command::new("pkgutil")
        .args(["--forget", "com.openguardrails.edge"])
        .output();
    remove_copy()
}

fn remove(p: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", p.display()))
        }
        _ => Ok(()),
    }
}

/// Where the installed CA is remembered, so exactly that one is removed later.
fn installed_ca(state_dir: &Path) -> PathBuf {
    state_dir.join("trusted-ca.pem")
}

/// Trust `pem` machine-wide; a previously installed fleet CA is removed first.
pub fn trust(state_dir: &Path, pem: &str) -> anyhow::Result<()> {
    untrust(state_dir)?;
    let copy = installed_ca(state_dir);
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(&copy, pem)?;
    os_trust(&copy)
}

pub fn untrust(state_dir: &Path) -> anyhow::Result<()> {
    let copy = installed_ca(state_dir);
    if copy.exists() {
        os_untrust(&copy)?;
        remove(&copy)?;
    }
    Ok(())
}

/// (anchor directory, command that rebuilds the bundle), per distribution family.
#[cfg(target_os = "linux")]
fn anchors() -> anyhow::Result<(&'static Path, &'static str)> {
    for (dir, cmd) in [
        ("/usr/local/share/ca-certificates", "update-ca-certificates"),
        ("/etc/pki/ca-trust/source/anchors", "update-ca-trust"),
    ] {
        if Path::new(dir).is_dir() {
            return Ok((Path::new(dir), cmd));
        }
    }
    bail!("no known trust store; install the `ca-certificates` package")
}

#[cfg(target_os = "linux")]
fn os_trust(pem: &Path) -> anyhow::Result<()> {
    let (dir, cmd) = anchors()?;
    std::fs::copy(pem, dir.join("ogr-edge-ca.crt"))?;
    run(cmd, &[])?;
    nss(Some(pem));
    Ok(())
}

#[cfg(target_os = "linux")]
fn os_untrust(_: &Path) -> anyhow::Result<()> {
    let (dir, cmd) = anchors()?;
    remove(&dir.join("ogr-edge-ca.crt"))?;
    run(cmd, &[])?;
    nss(None);
    Ok(())
}

/// Browsers on Linux (Chrome, Firefox) keep their own NSS databases. Best
/// effort, as each database's owner, and only where `certutil` is installed
/// (`libnss3-tools` / `nss-tools`).
#[cfg(target_os = "linux")]
fn nss(pem: Option<&Path>) {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::process::CommandExt as _;
    let Some(certutil) = ["/usr/bin/certutil", "/bin/certutil"]
        .into_iter()
        .find(|p| Path::new(p).exists())
    else {
        return;
    };
    for home in crate::inventory::homes() {
        let mut dbs = vec![home.join(".pki/nssdb")];
        for profiles in [".mozilla/firefox", "snap/firefox/common/.mozilla/firefox"] {
            if let Ok(rd) = std::fs::read_dir(home.join(profiles)) {
                dbs.extend(
                    rd.flatten()
                        .map(|e| e.path())
                        .filter(|p| p.join("cert9.db").exists()),
                );
            }
        }
        for db in dbs.into_iter().filter(|d| d.join("cert9.db").exists()) {
            let Ok(meta) = std::fs::symlink_metadata(&db) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let dir = format!("sql:{}", db.display());
            let mut c = Command::new(certutil);
            c.env_clear().uid(meta.uid()).gid(meta.gid());
            match pem {
                Some(p) => c
                    .args([
                        "-A",
                        "-d",
                        &dir,
                        "-t",
                        "C,,",
                        "-n",
                        "OpenGuardrails Edge CA",
                        "-i",
                    ])
                    .arg(p),
                None => c.args(["-D", "-d", &dir, "-n", "OpenGuardrails Edge CA"]),
            };
            if let Err(e) = c.output() {
                tracing::debug!(db = %db.display(), error = %e, "certutil failed");
            }
        }
    }
}

/// On Linux (and Windows) the agent trusts the fleet CA itself, as Bifrost
/// Edge does; macOS needs an administrator's approval or an MDM profile.
pub fn auto_trust(state_dir: &Path, pem: &str) {
    if !cfg!(target_os = "linux") || crate::control::is_trusted(pem) {
        return;
    }
    match trust(state_dir, pem) {
        Ok(()) => tracing::info!(
            "trusted the Edge CA on this device; restart apps (or the computer) to use it"
        ),
        Err(e) => tracing::warn!(error = %format!("{e:#}"), "cannot trust the Edge CA"),
    }
}

#[cfg(target_os = "macos")]
const KEYCHAIN: &str = "/Library/Keychains/System.keychain";

#[cfg(target_os = "macos")]
fn os_trust(pem: &Path) -> anyhow::Result<()> {
    let p = pem.to_string_lossy();
    run(
        "security",
        &[
            "add-trusted-cert",
            "-d",
            "-r",
            "trustRoot",
            "-k",
            KEYCHAIN,
            &p,
        ],
    )
}

#[cfg(target_os = "macos")]
fn os_untrust(pem: &Path) -> anyhow::Result<()> {
    let p = pem.to_string_lossy();
    run("security", &["remove-trusted-cert", "-d", &p])?;
    let out = Command::new("openssl")
        .args(["x509", "-noout", "-fingerprint", "-sha1", "-in", &p])
        .output()?;
    let sha1: String = String::from_utf8_lossy(&out.stdout)
        .rsplit('=')
        .next()
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect();
    run("security", &["delete-certificate", "-Z", &sha1, KEYCHAIN])
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod unsupported {
    use super::*;
    pub fn install(_: &Path) -> anyhow::Result<()> {
        bail!("not supported on this system yet")
    }
    pub fn uninstall() -> anyhow::Result<()> {
        bail!("not supported on this system yet")
    }
    pub fn os_trust(_: &Path) -> anyhow::Result<()> {
        bail!("not supported on this system yet")
    }
    pub fn os_untrust(_: &Path) -> anyhow::Result<()> {
        bail!("not supported on this system yet")
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub use unsupported::{install, uninstall};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use unsupported::{os_trust, os_untrust};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_quote_the_state_dir() {
        let u = unit(Path::new("/var/lib/a \"b\" 50%$X"));
        assert!(
            u.contains(r#"--state-dir "/var/lib/a \"b\" 50%%$$X" run"#),
            "{u}"
        );
        assert!(UNIT.ends_with("ogr-edge.service"));
        let p = plist(Path::new("/Library/Application Support/A & B<"));
        assert!(p.contains("<string>/Library/Application Support/A &amp; B&lt;</string>"));
        assert!(p.contains(LABEL));
    }
}
