//! OpenGuardrails Edge agent.

// No capture on other systems yet; there most of the crate is unused.
#![cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]

mod app;
mod ccpicker;
mod claudechat;
mod codeassist;
mod codexcat;
mod connect;
mod control;
mod creds;
mod cursor;
mod diag;
mod engine;
mod health;
mod hello;
mod inspect;
mod inventory;
mod managed;
mod mcpapply;
mod mcpipc;
mod mcpshim;
mod mcpwrap;
mod models;
mod net;
mod pb;
mod proxy;
mod reply;
mod service;
mod signin;
#[cfg(feature = "desktop")]
mod tray;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tun;
mod waiting;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use control::{Control, Identity, Store};
use engine::{Engine, Policy};

#[derive(Parser)]
#[command(name = "ogr-edge", version, about = "OpenGuardrails Edge agent")]
struct Args {
    /// Where identity and the last policy are kept.
    #[arg(long, global = true, env = "OGR_EDGE_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// Extra root CA (PEM) for reaching the gateway and vendors.
    #[arg(long, global = true, env = "OGR_EDGE_CA_FILE")]
    ca_file: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Register this device with a gateway.
    Enroll {
        #[arg(long)]
        gateway: String,
        /// One-time token from `POST /api/edge/enrollment-tokens`. Without
        /// one, sign in with single sign-on in the browser.
        #[arg(long, env = "OGR_EDGE_ENROLL_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Accept a plain-http gateway that is not on this machine.
        #[arg(long)]
        allow_http: bool,
    },
    /// Capture traffic (root).
    Run {
        /// Intercept even if the CA is not in the system trust store (testing).
        #[arg(long)]
        assume_trusted: bool,
    },
    /// Print the fleet CA certificate, to install in trust stores.
    Ca,
    /// Add the fleet CA to this machine's trust store, or remove it (root).
    Trust {
        #[command(subcommand)]
        cmd: TrustCmd,
    },
    /// Run at boot as a system service (root).
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Print the apps and MCP servers this device reports, as JSON.
    Inventory,
    /// Show the tray icon and the Diagnostics window (as the signed-in user).
    #[cfg(feature = "desktop")]
    Tray {
        /// Open the Diagnostics window right away.
        #[arg(long)]
        diagnostics: bool,
    },
    /// Check this device's Edge setup; optionally write a support file.
    Diagnostics {
        /// Print the full report as JSON.
        #[arg(long)]
        json: bool,
        /// Write the report and recent logs to this file for support.
        #[arg(long, value_name = "FILE")]
        support_file: Option<PathBuf>,
    },
    /// Run an MCP server behind Edge (what wrapped configurations start).
    #[command(hide = true)]
    McpShim {
        #[arg(long)]
        app: String,
        #[arg(long)]
        name: String,
        /// The registration had no `args` (restored as such).
        #[arg(long)]
        no_args: bool,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Print the opt-in rules that check prompts typed into ChatGPT and Claude
    /// (JSON, for Edge settings' domains). Off by default: Cloudflare in front
    /// of those sites may challenge browsers whose traffic Edge inspects.
    #[command(hide = true)]
    ChatAppRules,
    /// Wrap or unwrap the MCP servers in one home (run as its owner).
    #[command(hide = true)]
    McpApply {
        #[arg(long)]
        home: PathBuf,
        #[arg(long)]
        exe: String,
        #[arg(long)]
        unwrap: bool,
    },
    /// Print identity, policy and trust state as JSON.
    Status,
}

#[derive(Subcommand)]
enum TrustCmd {
    Install,
    Remove,
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Install or update, and start. The device must be enrolled first.
    Install,
    /// Stop and remove. Identity and trusted CA are kept.
    Uninstall,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ogr_edge=info,warn".into()),
        )
        .with_writer(health::Tee)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let args = Args::parse();
    // Started by apps for every MCP server: no state, no TLS, no root.
    match args.cmd {
        Cmd::McpShim {
            app, name, command, ..
        } => {
            std::process::exit(mcpshim::run(app, name, command).await);
        }
        #[cfg(feature = "desktop")]
        Cmd::Tray { diagnostics } => return tray::run(diagnostics),
        Cmd::Diagnostics { json, support_file } => {
            if let Some(f) = support_file {
                diag::bundle(&f).await?;
                println!("wrote {}", f.display());
                return Ok(());
            }
            let r = diag::collect().await;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", diag::render(&r));
            }
            std::process::exit(if r["healthy"] == true { 0 } else { 1 });
        }
        Cmd::ChatAppRules => {
            println!(
                "{}",
                serde_json::to_string_pretty(&ogr_edge_proto::chat_apps())?
            );
            return Ok(());
        }
        Cmd::McpApply { home, exe, unwrap } => {
            for line in mcpwrap::apply_home(&home, &exe, !unwrap) {
                println!("{line}");
            }
            return Ok(());
        }
        _ => {}
    }
    let store = Store(
        args.state_dir
            .unwrap_or_else(|| control::default_state_dir().into()),
    );
    let tls = net::client_tls(args.ca_file.as_deref())?;
    let client = |gateway: String, token: String| Control {
        gateway,
        token,
        http: net::http_client(tls.clone(), false),
    };
    match args.cmd {
        Cmd::Enroll {
            gateway,
            token,
            allow_http,
        } => {
            let gateway = control::gateway_url(&gateway, allow_http)?;
            let token = match token {
                Some(t) => t,
                None => {
                    eprintln!("Continue in your browser to sign in.");
                    let s = signin::run(&gateway).await?;
                    eprintln!("Signed in as {}.", s.user);
                    s.token
                }
            };
            let r = client(gateway.clone(), String::new())
                .enroll(&token)
                .await?;
            store.save_identity(&Identity {
                gateway,
                device_id: r.device_id.clone(),
                device_token: r.device_token,
            })?;
            println!("{}", serde_json::json!({ "device_id": r.device_id }));
            Ok(())
        }
        Cmd::Ca => {
            let i = store.identity()?;
            let c = client(i.gateway, i.device_token).config().await?;
            match c.ca_pem {
                Some(p) => print!("{p}"),
                None => anyhow::bail!("the gateway has no edge CA yet"),
            }
            Ok(())
        }
        Cmd::McpShim { .. }
        | Cmd::McpApply { .. }
        | Cmd::ChatAppRules
        | Cmd::Diagnostics { .. } => unreachable!(),
        #[cfg(feature = "desktop")]
        Cmd::Tray { .. } => unreachable!(),
        Cmd::Inventory => {
            println!("{}", serde_json::to_string_pretty(&inventory::scan())?);
            Ok(())
        }
        Cmd::Trust { cmd } => {
            service::require_root()?;
            match cmd {
                TrustCmd::Install => {
                    let i = store.identity()?;
                    let c = client(i.gateway, i.device_token).config().await?;
                    let pem = c.ca_pem.context("the gateway has no edge CA yet")?;
                    service::trust(&store.0, &pem)
                }
                TrustCmd::Remove => service::untrust(&store.0),
            }
        }
        Cmd::Service { cmd } => {
            service::require_root()?;
            match cmd {
                ServiceCmd::Install => {
                    if store.identity().is_err() {
                        eprintln!(
                            "not enrolled yet: the service waits for {} or Sign in from the tray",
                            managed::path().display()
                        );
                    }
                    service::install(&store.0)
                }
                ServiceCmd::Uninstall => service::uninstall(),
            }
        }
        Cmd::Status => {
            let i = store.identity()?;
            let live = client(i.gateway.clone(), i.device_token).config().await;
            let error = live.as_ref().err().map(|e| format!("{e:#}"));
            let cfg = live.ok().or_else(|| store.cached_config());
            let trusted = cfg
                .as_ref()
                .and_then(|c| c.ca_pem.as_deref())
                .is_some_and(control::is_trusted);
            let out = serde_json::json!({
                "gateway": i.gateway, "device_id": i.device_id,
                "gateway_error": error, "ca_trusted": trusted,
                "settings": cfg.map(|c| c.settings),
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Cmd::Run { assume_trusted } => {
            let i = match store.identity() {
                Ok(i) => i,
                Err(_) => waiting::until_enrolled(&store, &client).await?,
            };
            let control = client(i.gateway, i.device_token);
            let cfg = match control.config().await {
                Ok(c) => {
                    store.save_config(&c)?;
                    c
                }
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "gateway unavailable; using cached policy");
                    store.cached_config().ok_or(e)?
                }
            };
            // Tests assume trust and must not touch the machine's trust store.
            if !assume_trusted && let Some(pem) = &cfg.ca_pem {
                service::auto_trust(&store.0, pem);
            }
            let policy = policy(cfg, assume_trusted);
            let engine = Engine::new(control, policy, tls.clone(), i.device_id)?;
            tokio::spawn(sync(
                engine.clone(),
                store,
                assume_trusted,
                net::http_client(tls.clone(), false),
            ));
            tokio::spawn(models::keep_fresh(engine.clone()));
            let shims = engine.clone();
            tokio::spawn(async move {
                if let Err(e) = mcpipc::serve(shims).await {
                    tracing::error!(error = %e, "MCP socket stopped");
                }
            });
            let r = capture(engine).await;
            if let Err(e) = &r {
                health::update(|h| {
                    h.capture_running = false;
                    h.capture_error = Some(format!("{e:#}"));
                });
            }
            r
        }
    }
}

fn policy(config: ogr_edge_proto::AgentConfig, assume_trusted: bool) -> Policy {
    let trusted = assume_trusted || config.ca_pem.as_deref().is_some_and(control::is_trusted);
    if !trusted {
        tracing::warn!("the Edge CA is not trusted on this device; nothing is intercepted yet");
    }
    Policy { config, trusted }
}

/// Send the inventory when it differs from what was last sent.
async fn report(engine: &Engine, last: &mut Option<ogr_edge_proto::Inventory>) {
    let Ok(mut inv) = tokio::task::spawn_blocking(inventory::scan).await else {
        return;
    };
    let tools = engine.mcp_tools();
    for m in &mut inv.mcp_servers {
        if let Some(t) = tools.get(&m.key) {
            m.tools = t.clone();
        }
    }
    engine.set_remote_mcp(
        inv.mcp_servers
            .iter()
            .filter(|m| m.transport != "stdio")
            .filter_map(|m| engine::RemoteMcp::parse(&m.key, &m.name, &m.app))
            .collect(),
    );
    // Apps seen calling a managed host count, wherever they are installed.
    for key in engine.observed_apps() {
        if !inv.apps.iter().any(|a| a.key == key) {
            inv.apps.push(ogr_edge_proto::InstalledApp {
                key,
                version: String::new(),
            });
        }
    }
    inv.apps.sort();
    inv.apps.truncate(ogr_edge_proto::MAX_INVENTORY);
    if last.as_ref() == Some(&inv) {
        return;
    }
    match engine.control.report(&inv).await {
        Ok(()) => {
            tracing::info!(
                apps = inv.apps.len(),
                mcp = inv.mcp_servers.len(),
                "inventory reported"
            );
            *last = Some(inv);
        }
        Err(e) => tracing::warn!(error = %format!("{e:#}"), "inventory report failed"),
    }
}

/// Keep app configurations in line with the policy: wrapped while MCP
/// enforcement is on, restored once when it goes off.
async fn wrap(engine: &Engine, last: &mut Option<bool>) {
    let s = &engine.policy().config.settings;
    let on = s.mcp_enforcement && s.interception;
    if !on && *last == Some(false) {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || mcpapply::all_homes(on)).await;
    *last = Some(on);
}

/// Codex's picker follows the policy at once when Edge starts or stops
/// managing Codex; the model refresh keeps it current in between.
async fn app_pickers(engine: &Engine, last: &mut Option<(bool, bool)>) {
    let s = &engine.policy().config.settings;
    let on = (codexcat::managing(s), ccpicker::managing(s));
    if *last == Some(on) {
        return;
    }
    *last = Some(crate::models::write_pickers(engine).await);
}

/// For the tray: the key's budget and top spend, refreshed with the policy.
async fn fetch_usage(engine: &Engine) {
    match engine.control.usage().await {
        Ok(u) => health::update(|h| {
            h.usage = Some(u);
            h.usage_at = Some(health::now());
        }),
        Err(e) => tracing::debug!(error = %format!("{e:#}"), "usage unavailable"),
    }
}

/// A managed file that names another gateway moves the device there when it
/// carries a token; the service then restarts on the new enrollment.
async fn follow_managed(engine: &Engine, store: &Store, http: &net::HttpClient) {
    let m = match managed::read() {
        Ok(Some(m)) if m.base_url != engine.control.gateway => m,
        Ok(_) => return health::update(|h| h.managed_error = None),
        Err(e) => return health::update(|h| h.managed_error = Some(e)),
    };
    let client = |gateway: String, token: String| Control {
        gateway,
        token,
        http: http.clone(),
    };
    match waiting::from_managed(store, &client).await {
        Some(Ok(i)) => {
            tracing::info!(gateway = %i.gateway, "moved to the managed gateway; restarting");
            std::process::exit(0);
        }
        Some(Err(e)) => health::update(|h| h.managed_error = Some(e)),
        None => health::update(|h| {
            h.managed_error = Some(format!(
                "the managed configuration names {}, but this device is enrolled with {}; add an enrollment_token to move it",
                m.base_url, engine.control.gateway
            ))
        }),
    }
}

async fn sync(engine: Arc<Engine>, store: Store, assume_trusted: bool, http: net::HttpClient) {
    let mut reported = None;
    let mut wrapped = None;
    let mut catalog = None;
    wrap(&engine, &mut wrapped).await;
    report(&engine, &mut reported).await;
    // The first round at once: Diagnostics and the tray need fresh state.
    let mut first = true;
    loop {
        if !first {
            let secs = engine.policy().config.settings.poll_interval_seconds.max(5);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
                _ = engine.resync.notified() => {}
            }
        }
        first = false;
        follow_managed(&engine, &store, &http).await;
        let fetched = engine.control.config().await;
        health::update(|h| match &fetched {
            Ok(_) => {
                h.config_ok_at = Some(health::now());
                h.config_error = None;
            }
            Err(e) => h.config_error = Some(format!("{e:#}")),
        });
        if fetched.is_ok() {
            fetch_usage(&engine).await;
        }
        match fetched {
            Ok(c) => {
                if c != engine.policy().config {
                    tracing::info!("policy updated");
                    if !assume_trusted && let Some(pem) = &c.ca_pem {
                        service::auto_trust(&store.0, pem);
                    }
                    if let Err(e) = store.save_config(&c) {
                        tracing::warn!(error = %e, "cannot save policy");
                    }
                }
                engine.set_policy(policy(c, assume_trusted));
                wrap(&engine, &mut wrapped).await;
                app_pickers(&engine, &mut catalog).await;
                report(&engine, &mut reported).await;
            }
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "policy sync failed"),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn capture(engine: Arc<Engine>) -> anyhow::Result<()> {
    tun::run(engine).await
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn capture(_: Arc<Engine>) -> anyhow::Result<()> {
    anyhow::bail!("capture is not implemented on this system yet")
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("signal handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
