//! Before the device is enrolled the daemon still runs: it answers the tray
//! and Diagnostics, and enrolls from the managed configuration or from the
//! tray's Sign in, whichever comes first.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::control::{Control, Identity, Store};
use crate::health;
use crate::mcpipc::{self, Handler, Request};

type Ask = (String, String, oneshot::Sender<Result<(), String>>);

struct Waiting {
    asks: mpsc::Sender<Ask>,
}

/// What to tell the tray and Diagnostics about the managed file.
fn managed_state() -> (Option<String>, Option<String>) {
    match crate::managed::read() {
        Ok(Some(m)) => (Some(m.base_url), None),
        Ok(None) => (None, None),
        Err(e) => (None, Some(e)),
    }
}

impl Handler for Waiting {
    async fn handle(&self, req: Request) -> Value {
        match req {
            Request::Enroll { gateway, token } => {
                let (tx, rx) = oneshot::channel();
                if self.asks.send((gateway, token, tx)).await.is_err() {
                    return json!({"ok": false, "error": "the service is restarting"});
                }
                match rx.await {
                    Ok(Ok(())) => json!({"ok": true}),
                    Ok(Err(e)) => json!({"ok": false, "error": e}),
                    Err(_) => json!({"ok": false, "error": "the service is restarting"}),
                }
            }
            Request::Summary => {
                let (base, _) = managed_state();
                json!({
                    "status": "signed_out",
                    "gateway": base,
                    "version": env!("CARGO_PKG_VERSION"),
                    "healthy": false,
                })
            }
            Request::Status => report(),
            Request::Logs => json!({ "lines": health::logs() }),
            Request::RefreshModels | Request::SelectKey { .. } => {
                json!({"ok": false, "error": "sign in first"})
            }
            // Nothing is enforced before enrollment; apps' configs are not wrapped.
            _ => json!({"allow": true}),
        }
    }
}

fn report() -> Value {
    let (base, err) = managed_state();
    let h = health::snapshot();
    let path = crate::managed::path();
    let mut checks = vec![json!({
        "id": "service", "section": "service", "status": "ok",
        "title": "Background service is running",
        "detail": "The OpenGuardrails Edge background service answered.",
    })];
    checks.push(json!({
        "id": "account", "section": "account", "status": "fail",
        "title": "Not signed in",
        "detail": h.enroll_error.clone().unwrap_or_else(|| "This device is not enrolled with a gateway yet.".into()),
        "remedy": format!(
            "Select Sign in in the tray and enter the gateway URL and an enrollment token from Edge Control, or put base_url and enrollment_token in {}.",
            path.display()
        ),
    }));
    checks.push(match (&base, &err) {
        (_, Some(e)) => json!({
            "id": "config", "section": "configuration", "status": "fail",
            "title": "Managed configuration is unreadable", "detail": e,
            "remedy": "Fix the file; Edge reads it again within seconds.",
        }),
        (Some(b), None) => json!({
            "id": "config", "section": "configuration", "status": "ok",
            "title": "Managed configuration found", "detail": format!("Gateway {b}."),
        }),
        (None, None) => json!({
            "id": "config", "section": "configuration", "status": "warn",
            "title": "Configuration is required",
            "detail": format!("No managed configuration at {}.", path.display()),
            "remedy": "Sign in from the tray, or deploy the managed config.json.",
        }),
    });
    json!({
        "collected_at": health::now(),
        "healthy": false,
        "version": env!("CARGO_PKG_VERSION"),
        "checks": checks,
        "machine": {
            "hostname": crate::control::hostname(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "os_version": crate::inventory::os_version(),
        },
        "configuration": {"managed_file": path, "base_url": base, "error": err},
    })
}

async fn enroll(
    store: &Store,
    client: &(dyn Fn(String, String) -> Control + Sync),
    gateway: &str,
    token: &str,
) -> Result<Identity, String> {
    let gateway = crate::managed::normalize(gateway).map_err(|e| format!("{e:#}"))?;
    let r = client(gateway.clone(), String::new())
        .enroll(token.trim())
        .await
        .map_err(|e| format!("enrollment at {gateway} failed: {e:#}"))?;
    let i = Identity {
        gateway,
        device_id: r.device_id,
        device_token: r.device_token,
    };
    store.save_identity(&i).map_err(|e| format!("{e:#}"))?;
    tracing::info!(device_id = %i.device_id, gateway = %i.gateway, "enrolled");
    Ok(i)
}

/// Enroll with `gateway` from the managed file when it names a token.
pub async fn from_managed(
    store: &Store,
    client: &(dyn Fn(String, String) -> Control + Sync),
) -> Option<Result<Identity, String>> {
    let m = crate::managed::read().ok()??;
    let token = m.enrollment_token?;
    Some(enroll(store, client, &m.base_url, &token).await)
}

/// Serve the socket and wait until the device is enrolled.
pub async fn until_enrolled(
    store: &Store,
    client: &(dyn Fn(String, String) -> Control + Sync),
) -> anyhow::Result<Identity> {
    let (tx, mut rx) = mpsc::channel::<Ask>(4);
    let server = tokio::spawn(mcpipc::serve(Arc::new(Waiting { asks: tx })));
    tracing::info!(managed = %crate::managed::path().display(), "not enrolled; waiting for a managed configuration or Sign in");
    // A failing token is not retried every few seconds.
    let mut managed_failed: Option<(crate::managed::Managed, std::time::Instant)> = None;
    let done = loop {
        if let Ok(Some(m)) = crate::managed::read()
            && m.enrollment_token.is_some()
            && !managed_failed
                .as_ref()
                .is_some_and(|(f, t)| *f == m && t.elapsed() < Duration::from_secs(60))
        {
            match from_managed(store, client).await {
                Some(Ok(i)) => break i,
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "managed enrollment failed");
                    health::update(|h| h.enroll_error = Some(e));
                    managed_failed = Some((m, std::time::Instant::now()));
                }
                None => {}
            }
        }
        tokio::select! {
            Some((gateway, token, reply)) = rx.recv() => {
                match enroll(store, client, &gateway, &token).await {
                    Ok(i) => {
                        let _ = reply.send(Ok(()));
                        break i;
                    }
                    Err(e) => {
                        health::update(|h| h.enroll_error = Some(e.clone()));
                        let _ = reply.send(Err(e));
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    };
    server.abort();
    health::update(|h| h.enroll_error = None);
    Ok(done)
}
