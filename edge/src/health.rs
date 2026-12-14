//! What the daemon knows about its own state, for Diagnostics and the tray,
//! and the recent log lines for support. Never tokens, keys or payloads.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use serde_json::{Value, json};

use crate::engine::Engine;

const LOG_LINES: usize = 2000;

#[derive(Debug, Clone, Default, Serialize)]
pub struct State {
    pub started_at: i64,
    pub config_ok_at: Option<i64>,
    pub config_error: Option<String>,
    pub capture_running: bool,
    pub capture_error: Option<String>,
    pub domains_total: usize,
    pub domains_resolved: usize,
    pub routes: usize,
    pub sign_ok_at: Option<i64>,
    pub sign_error: Option<String>,
    pub mcp_socket: bool,
    pub mcp_starts: u64,
    pub mcp_calls: u64,
    pub usage: Option<Value>,
    pub usage_at: Option<i64>,
    pub enroll_error: Option<String>,
    /// The managed file disagrees with this enrollment, or cannot be read.
    pub managed_error: Option<String>,
    /// Models in the last list fetched, and when.
    pub models: Option<usize>,
    pub models_at: Option<i64>,
    pub models_error: Option<String>,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(State {
            started_at: now(),
            ..Default::default()
        })
    })
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn update(f: impl FnOnce(&mut State)) {
    f(&mut state().lock().unwrap());
}

pub fn snapshot() -> State {
    state().lock().unwrap().clone()
}

fn ring() -> &'static Arc<Mutex<VecDeque<String>>> {
    static R: OnceLock<Arc<Mutex<VecDeque<String>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Recent log lines, oldest first.
pub fn logs() -> Vec<String> {
    ring().lock().unwrap().iter().cloned().collect()
}

/// A `tracing` writer that keeps the last lines in memory as well.
#[derive(Clone, Copy)]
pub struct Tee;

pub struct TeeWriter(Vec<u8>);

impl Write for TeeWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(b);
        std::io::stderr().write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

impl Drop for TeeWriter {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.0);
        let mut r = ring().lock().unwrap();
        for line in text.lines().filter(|l| !l.is_empty()) {
            if r.len() == LOG_LINES {
                r.pop_front();
            }
            r.push_back(line.to_string());
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Tee {
    type Writer = TeeWriter;
    fn make_writer(&'a self) -> TeeWriter {
        TeeWriter(Vec::new())
    }
}

#[derive(Serialize)]
struct Check {
    id: &'static str,
    section: &'static str,
    /// `ok`, `warn` or `fail`.
    status: &'static str,
    title: String,
    detail: String,
    /// What to do about it, when not ok.
    #[serde(skip_serializing_if = "String::is_empty")]
    remedy: String,
}

fn check(id: &'static str, section: &'static str, ok: bool, title: &str, detail: String) -> Check {
    Check {
        id,
        section,
        status: if ok { "ok" } else { "fail" },
        title: title.into(),
        detail,
        remedy: String::new(),
    }
}

fn ago(t: i64) -> String {
    let s = (now() - t).max(0);
    match s {
        0..60 => format!("{s} seconds ago"),
        60..3600 => format!("{} minutes ago", s / 60),
        _ => format!("{} hours ago", s / 3600),
    }
}

/// The Diagnostics report: every check, with what to do about failures.
pub fn report(engine: &Engine) -> Value {
    let h = snapshot();
    let p = engine.policy();
    let s = &p.config.settings;
    let mut checks = Vec::new();

    checks.push(check(
        "service",
        "service",
        true,
        "Background service is running",
        "The OpenGuardrails Edge background service answered.".into(),
    ));
    let root = is_root();
    let mut c = check(
        "privileges",
        "service",
        root,
        "Running with system privileges",
        if root {
            "The background service runs as root.".into()
        } else {
            "The background service does not run as root.".into()
        },
    );
    if !root {
        c.remedy = "Reinstall the service: sudo ogr-edge service install".into();
    }
    checks.push(c);

    let owner = h
        .usage
        .as_ref()
        .and_then(|u| u["account"].as_str())
        .map(String::from);
    checks.push(check(
        "account",
        "account",
        true,
        "Enrolled",
        match &owner {
            Some(o) => format!("Device {} is attributed to {o}.", engine.device_id),
            None => format!("Device {} is enrolled.", engine.device_id),
        },
    ));

    let poll = s.poll_interval_seconds.max(5) as i64;
    let fresh = h.config_ok_at.is_some_and(|t| now() - t <= poll * 3 + 30);
    let mut c = check(
        "config",
        "configuration",
        fresh,
        "Configuration is up to date",
        match h.config_ok_at {
            Some(t) => format!("Fetched {}, covering {} domains.", ago(t), s.domains.len()),
            None => {
                "No configuration has been fetched since the service started; using the saved one."
                    .into()
            }
        },
    );
    if !fresh {
        c.remedy = format!(
            "Check that this device can reach {}. Edge keeps using the last configuration meanwhile.{}",
            engine.control.gateway,
            h.config_error
                .as_deref()
                .map(|e| format!(" Last error: {e}"))
                .unwrap_or_default()
        );
    }
    checks.push(c);

    let usable = engine.models.get();
    let mut c = check(
        "models",
        "configuration",
        usable.is_some(),
        "Model list is available",
        match (&usable, h.models_at) {
            (Some(l), Some(t)) => format!(
                "{} models allowed for this device, fetched {}. Apps' model pickers show these.",
                l.models.len(),
                ago(t)
            ),
            _ => "The allowed models have not been fetched yet; apps show their own lists.".into(),
        },
    );
    if usable.is_none() || h.models_error.is_some() {
        if usable.is_some() {
            c.status = "warn";
        }
        c.remedy = format!(
            "Select Refresh model list in the tray. Edge keeps the last list for an hour.{}",
            h.models_error
                .as_deref()
                .map(|e| format!(" Last error: {e}"))
                .unwrap_or_default()
        );
    }
    checks.push(c);

    if let Some(e) = &h.managed_error {
        let mut c = check(
            "managed",
            "configuration",
            false,
            "Managed configuration is not applied",
            e.clone(),
        );
        c.status = "warn";
        c.remedy = format!("Correct {}.", crate::managed::path().display());
        checks.push(c);
    }

    let (ok, detail, remedy) = match (&p.config.ca_pem, p.trusted, &h.sign_error) {
        (None, _, _) => (
            false,
            "The gateway has no Edge certificate yet.".to_string(),
            "Generate or import one in Edge Control → Edge Settings.".to_string(),
        ),
        (Some(_), false, _) => (
            false,
            "The active certificate is not trusted on this device; traffic passes uninspected."
                .into(),
            "Run: sudo ogr-edge trust install, then restart the computer.".into(),
        ),
        (Some(pem), true, Some(e)) => (
            false,
            format!(
                "The certificate is trusted ({}), but remote signing failed: {e}",
                fingerprint(pem)
            ),
            "Check that the gateway is reachable, then refresh.".into(),
        ),
        (Some(pem), true, None) => (
            true,
            format!(
                "The active certificate is installed, trusted, and ready for remote signing ({}).",
                fingerprint(pem)
            ),
            String::new(),
        ),
    };
    let mut c = check(
        "certificate",
        "certificate",
        ok,
        "Interception certificate",
        detail,
    );
    c.remedy = remedy;
    checks.push(c);

    let pinned = engine.pinned_apps();
    let mut c = check(
        "accepted",
        "certificate",
        pinned.is_empty(),
        "Applications accept the certificate",
        if pinned.is_empty() {
            "No application has refused the certificate recently.".into()
        } else {
            format!(
                "Refused recently by: {}. Their traffic is relayed uninspected.",
                pinned.join(", ")
            )
        },
    );
    if !pinned.is_empty() {
        c.status = "warn";
        c.remedy = "These apps pin certificates or use their own trust store; restart them after the certificate is trusted.".into();
    }
    checks.push(c);

    let mut c = check(
        "interception",
        "capture",
        s.interception,
        "Interception is switched on",
        if s.interception {
            "Interception is on."
        } else {
            "Interception is off in Edge Settings."
        }
        .into(),
    );
    if !s.interception {
        c.remedy = "Turn interception on in Edge Control → Edge Settings.".into();
    }
    checks.push(c);

    let capturing = h.capture_running && h.domains_resolved > 0;
    let mut c = check(
        "capture",
        "capture",
        capturing || !s.interception,
        "Traffic is being captured",
        if let Some(e) = &h.capture_error {
            format!("Capture is not running: {e}")
        } else {
            format!(
                "{} of {} domains resolve, across {} routes.",
                h.domains_resolved, h.domains_total, h.routes
            )
        },
    );
    if c.status != "ok" {
        c.remedy = "Restore name resolution or restart the service; if it persists, download the logs for support.".into();
    }
    checks.push(c);

    let mcp_on = s.mcp_enforcement && s.interception;
    let mut c = check(
        "mcp",
        "mcp",
        !mcp_on || h.mcp_socket,
        if mcp_on {
            "MCP tool calls are captured"
        } else {
            "MCP enforcement is off"
        },
        match (mcp_on, h.mcp_socket) {
            (false, _) => {
                "MCP servers run as configured; decisions are not enforced on this device.".into()
            }
            (true, false) => "The MCP shim socket is not listening.".into(),
            (true, true) if h.mcp_starts == 0 => {
                "The MCP shim is running, but no MCP server has started through it yet.".into()
            }
            (true, true) => format!(
                "{} server starts and {} tool calls went through the shim since the service started.",
                h.mcp_starts, h.mcp_calls
            ),
        },
    );
    if c.status != "ok" {
        c.remedy = "Restart the service.".into();
    }
    checks.push(c);

    let reachable = h.config_ok_at.is_some() && h.config_error.is_none();
    let mut c = check(
        "gateway",
        "gateway",
        reachable,
        "OpenGuardrails gateway is reachable",
        if reachable {
            format!("{} answered.", engine.control.gateway)
        } else {
            format!(
                "{} did not answer{}",
                engine.control.gateway,
                h.config_error
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            )
        },
    );
    if !reachable {
        c.remedy =
            "Check the network, proxy or firewall between this device and the gateway.".into();
    }
    checks.push(c);

    let healthy = checks.iter().all(|c| c.status != "fail");
    json!({
        "collected_at": now(),
        "healthy": healthy,
        "version": env!("CARGO_PKG_VERSION"),
        "checks": checks,
        "machine": {
            "hostname": crate::control::hostname(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "os_version": crate::inventory::os_version(),
        },
        "service": {"started_at": h.started_at, "pid": std::process::id(), "root": root},
        "account": {"device_id": engine.device_id, "owner": owner},
        "gateway": {"url": engine.control.gateway},
        "configuration": {
            "managed_file": crate::managed::path(),
            "managed_error": h.managed_error,
            "fetched_at": h.config_ok_at,
            "error": h.config_error,
            "poll_interval_seconds": s.poll_interval_seconds,
            "fail_mode": s.fail_mode,
            "allow_pending": s.allow_pending,
            "domains": s.domains.iter().map(|d| format!("{}:{}", d.host, d.port)).collect::<Vec<_>>(),
        },
        "certificate": {
            "present": p.config.ca_pem.is_some(),
            "trusted": p.trusted,
            "fingerprint": p.config.ca_pem.as_deref().map(fingerprint),
            "signed_at": h.sign_ok_at,
            "sign_error": h.sign_error,
            "refused_by": pinned,
        },
        "capture": {
            "interception": s.interception,
            "running": h.capture_running,
            "error": h.capture_error,
            "domains_total": h.domains_total,
            "domains_resolved": h.domains_resolved,
            "routes": h.routes,
        },
        "mcp": {
            "enforcement": s.mcp_enforcement,
            "socket": h.mcp_socket,
            "starts": h.mcp_starts,
            "calls": h.mcp_calls,
        },
    })
}

fn fingerprint(pem: &str) -> String {
    use rustls::pki_types::pem::PemObject as _;
    use sha2::Digest as _;
    let der = rustls::pki_types::CertificateDer::from_pem_slice(pem.as_bytes());
    match der {
        Ok(d) => {
            let h = sha2::Sha256::digest(d.as_ref());
            let hex: String = h.iter().map(|b| format!("{b:02X}")).collect();
            format!("SHA-256 {}…{}", &hex[..8], &hex[hex.len() - 8..])
        }
        Err(_) => "unreadable".into(),
    }
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// What the tray menu shows.
pub fn summary(engine: &Engine) -> Value {
    let h = snapshot();
    let connected = h.config_ok_at.is_some() && h.config_error.is_none();
    let p = engine.policy();
    let usage = h.usage.clone().unwrap_or(Value::Null);
    json!({
        "status": if connected { "connected" } else { "disconnected" },
        "intercepting": p.config.settings.interception && p.trusted,
        "ca_present": p.config.ca_pem.is_some(),
        "ca_trusted": p.trusted,
        "gateway": engine.control.gateway,
        "device_id": engine.device_id,
        "account": usage["account"],
        "budget": usage["budget"],
        "top_models": usage["top_models"],
        "top_apps": usage["top_apps"],
        "keys": usage["keys"],
        "version": env!("CARGO_PKG_VERSION"),
        "healthy": report(engine)["healthy"],
    })
}
