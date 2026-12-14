//! `ogr-edge diagnostics`: the daemon's checks for a person, and a support
//! file to send. Works when the service is down too.

use std::path::Path;

use serde_json::{Value, json};

use crate::mcpipc::{self, Request};

/// The report from the daemon, or one that says it is not running.
pub async fn collect() -> Value {
    match mcpipc::ask::<Value>(&Request::Status).await {
        Ok(v) => v,
        Err(e) => json!({
            "collected_at": crate::health::now(),
            "healthy": false,
            "version": env!("CARGO_PKG_VERSION"),
            "checks": [{
                "id": "service", "section": "service", "status": "fail",
                "title": "Background service is not running",
                "detail": format!("{e:#}"),
                "remedy": "Start it: sudo ogr-edge service install",
            }],
            "machine": {
                "hostname": crate::control::hostname(),
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "os_version": crate::inventory::os_version(),
            },
        }),
    }
}

pub fn render(r: &Value) -> String {
    let mut out = format!(
        "OpenGuardrails Edge {} on {} — {}\n\n",
        r["version"].as_str().unwrap_or(""),
        r["machine"]["hostname"].as_str().unwrap_or(""),
        if r["healthy"] == true {
            "Healthy"
        } else {
            "Needs attention"
        }
    );
    for c in r["checks"].as_array().into_iter().flatten() {
        let mark = match c["status"].as_str() {
            Some("ok") => "✓",
            Some("warn") => "!",
            _ => "✗",
        };
        out += &format!(
            "{mark} {}\n    {}\n",
            c["title"].as_str().unwrap_or(""),
            c["detail"].as_str().unwrap_or("")
        );
        if let Some(r) = c["remedy"].as_str() {
            out += &format!("    → {r}\n");
        }
    }
    out
}

/// One file with the full report and the recent logs. Nothing secret is in
/// either: the daemon never logs tokens, keys or request bodies.
pub async fn bundle(path: &Path) -> anyhow::Result<()> {
    let report = collect().await;
    let logs = mcpipc::ask::<Value>(&Request::Logs)
        .await
        .map(|v| v["lines"].clone())
        .unwrap_or_else(|e| json!([format!("logs unavailable: {e:#}")]));
    let mut text = render(&report);
    text += "\n--- report ---\n";
    text += &serde_json::to_string_pretty(&report)?;
    text += "\n\n--- logs ---\n";
    for l in logs.as_array().into_iter().flatten() {
        text += l.as_str().unwrap_or("");
        text.push('\n');
    }
    std::fs::write(path, text)?;
    Ok(())
}
