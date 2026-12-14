//! Wrap or unwrap the MCP servers in every home, each as its owner, and
//! answer the shims.

use std::path::{Path, PathBuf};

use ogr_edge_proto::{Approvals, McpVerdict};

use crate::engine::{Engine, denied_message};
use crate::mcpipc::{Handler, Request};

/// What wrapped configurations start: the installed binary, or this one.
pub fn shim_exe() -> String {
    for installed in [crate::service::PACKAGED, "/usr/local/bin/ogr-edge"] {
        if (cfg!(target_os = "linux") || installed != crate::service::PACKAGED)
            && Path::new(installed).exists()
        {
            return installed.into();
        }
    }
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into())
        .unwrap_or_else(|_| "ogr-edge".into())
}

pub fn all_homes(wrap: bool) {
    let exe = shim_exe();
    for home in crate::inventory::homes() {
        for line in as_owner(&home, &exe, wrap) {
            tracing::info!(home = %home.display(), "{line}");
        }
    }
}

/// Run `ogr-edge mcp-apply` as the home's owner: a root process never writes
/// into a directory a user controls.
fn as_owner(home: &Path, exe: &str, wrap: bool) -> Vec<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        use std::os::unix::process::CommandExt as _;
        let Ok(meta) = std::fs::metadata(home) else {
            return Vec::new();
        };
        if meta.uid() == 0 {
            return crate::mcpwrap::apply_home(home, exe, wrap);
        }
        let me = std::env::current_exe().unwrap_or_else(|_| PathBuf::from(exe));
        let mut cmd = std::process::Command::new(me);
        cmd.arg("mcp-apply")
            .arg("--home")
            .arg(home)
            .arg("--exe")
            .arg(exe)
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .uid(meta.uid())
            .gid(meta.gid());
        if !wrap {
            cmd.arg("--unwrap");
        }
        match cmd.output() {
            Ok(o) => String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(String::from)
                .collect(),
            Err(e) => vec![format!("cannot run as the owner: {e}")],
        }
    }
    #[cfg(not(unix))]
    {
        crate::mcpwrap::apply_home(home, exe, wrap)
    }
}

fn allow() -> McpVerdict {
    McpVerdict {
        allow: true,
        ..Default::default()
    }
}

fn deny(reason: String) -> McpVerdict {
    McpVerdict {
        allow: false,
        reason,
        replace: None,
    }
}

/// The key a server is decided under, from what the shim would run.
fn key(command: &[String]) -> Option<String> {
    let (cmd, args) = command.split_first()?;
    crate::inventory::command_key(cmd, args)
}

impl Handler for Engine {
    async fn handle(&self, req: Request) -> serde_json::Value {
        match req {
            Request::Status => return crate::health::report(self),
            Request::Summary => return crate::health::summary(self),
            Request::Logs => return serde_json::json!({ "lines": crate::health::logs() }),
            Request::Enroll { .. } => {
                return serde_json::json!({"ok": false, "error": "this device is already enrolled"});
            }
            Request::RefreshModels => {
                return match self.models.refresh(&self.control).await {
                    Ok(n) => serde_json::json!({"ok": true, "models": n}),
                    Err(e) => {
                        let msg = format!("{e:#}");
                        crate::health::update(|h| h.models_error = Some(msg.clone()));
                        serde_json::json!({"ok": false, "error": msg})
                    }
                };
            }
            Request::SelectKey { ref id } => {
                return match self.control.select_key(id).await {
                    Ok(_) => {
                        // The new key's policy, models and budget, now.
                        self.resync.notify_one();
                        let _ = self.models.refresh(&self.control).await;
                        if let Ok(u) = self.control.usage().await {
                            crate::health::update(|h| h.usage = Some(u));
                        }
                        serde_json::json!({"ok": true})
                    }
                    Err(e) => serde_json::json!({"ok": false, "error": format!("{e:#}")}),
                };
            }
            Request::RefreshTrust => {
                self.recheck_trust();
                return serde_json::json!({ "trusted": self.policy().trusted });
            }
            Request::Start { .. } => crate::health::update(|h| h.mcp_starts += 1),
            Request::Inspect { ref call, .. } if call.result.is_none() => {
                crate::health::update(|h| h.mcp_calls += 1)
            }
            _ => {}
        }
        serde_json::to_value(self.decide_mcp(req).await).unwrap_or_default()
    }
}

impl Engine {
    async fn decide_mcp(&self, req: Request) -> McpVerdict {
        let p = self.policy();
        let s = &p.config.settings;
        let active = s.mcp_enforcement && s.interception;
        let permitted =
            |k: &str| Approvals::permits(p.config.approvals.mcp.get(k), s.allow_pending);
        match req {
            Request::Tools { command, tools } => {
                if let Some(k) = key(&command) {
                    self.record_tools(k, tools);
                }
                allow()
            }
            _ if !active => allow(),
            Request::Status
            | Request::Summary
            | Request::Logs
            | Request::RefreshTrust
            | Request::RefreshModels
            | Request::SelectKey { .. }
            | Request::Enroll { .. } => allow(),
            Request::Start { name, command, .. } => match key(&command) {
                Some(k) if permitted(&k) => allow(),
                _ => deny(denied_message(&name)),
            },
            Request::Inspect { command, mut call } => {
                let Some(k) = key(&command).filter(|k| permitted(k)) else {
                    return deny(denied_message(&call.server));
                };
                call.server_key = k;
                match self.control.inspect(&call).await {
                    Ok(v) => v,
                    Err(e) if s.fail_mode == ogr_edge_proto::FailMode::Open => {
                        tracing::warn!(error = %format!("{e:#}"), "MCP call not inspected");
                        allow()
                    }
                    Err(e) => deny(format!("the gateway could not inspect this call: {e:#}")),
                }
            }
        }
    }
}
