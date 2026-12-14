//! The managed `config.json` an MDM (or an admin) puts on the device: which
//! gateway to use, and optionally a token to enroll with, so a fleet needs
//! no per-device setup. Bifrost Edge reads `base_url` from the same kind of
//! file; the token stands in for its per-user SSO sign-in.

use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Managed {
    pub base_url: String,
    #[serde(default)]
    pub enrollment_token: Option<String>,
}

pub fn path() -> PathBuf {
    if let Ok(p) = std::env::var("OGR_EDGE_MANAGED_CONFIG") {
        return p.into();
    }
    #[cfg(target_os = "macos")]
    return "/Library/Application Support/OpenGuardrails Edge/config.json".into();
    #[cfg(windows)]
    return PathBuf::from(
        std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into()),
    )
    .join("OpenGuardrailsEdge")
    .join("config.json");
    #[cfg(not(any(target_os = "macos", windows)))]
    "/etc/openguardrails-edge/config.json".into()
}

/// The file, if present and usable. A broken file is reported, not fatal.
pub fn read() -> Result<Option<Managed>, String> {
    let p = path();
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", p.display())),
    };
    let mut m: Managed =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
    m.base_url = normalize(&m.base_url).map_err(|e| format!("{}: {e:#}", p.display()))?;
    m.enrollment_token = m.enrollment_token.filter(|t| !t.trim().is_empty());
    Ok(Some(m))
}

/// As Bifrost Edge does, a plain-http URL to anything but this machine is
/// taken as its https form.
pub fn normalize(url: &str) -> anyhow::Result<String> {
    let url = url.trim();
    let upgraded = match url.strip_prefix("http://") {
        Some(rest) => {
            let host = rest.split(['/', ':']).next().unwrap_or("");
            if crate::control::is_loopback(host.trim_matches(['[', ']'])) {
                url.to_string()
            } else {
                format!("https://{rest}")
            }
        }
        None => url.to_string(),
    };
    crate::control::gateway_url(&upgraded, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            normalize("http://gw.example.com/").unwrap(),
            "https://gw.example.com"
        );
        assert_eq!(
            normalize(" https://gw.example.com:8443 ").unwrap(),
            "https://gw.example.com:8443"
        );
        assert_eq!(
            normalize("http://127.0.0.1:28080").unwrap(),
            "http://127.0.0.1:28080"
        );
        assert!(normalize("ftp://x").is_err());
        assert!(normalize("").is_err());
    }

    #[test]
    fn file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.json");
        // SAFETY: tests in this module run one at a time on this variable.
        unsafe { std::env::set_var("OGR_EDGE_MANAGED_CONFIG", &p) };
        assert_eq!(read(), Ok(None));
        std::fs::write(
            &p,
            r#"{"base_url": "http://gw.example.com", "enrollment_token": " "}"#,
        )
        .unwrap();
        assert_eq!(
            read(),
            Ok(Some(Managed {
                base_url: "https://gw.example.com".into(),
                enrollment_token: None
            }))
        );
        std::fs::write(&p, "{").unwrap();
        assert!(read().is_err());
        unsafe { std::env::remove_var("OGR_EDGE_MANAGED_CONFIG") };
    }
}
