//! `ogr-edge tray`: the menu-bar / tray icon and the Diagnostics window. Runs
//! as the signed-in user and only asks the daemon over its local socket.

use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Window, WindowBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::mcpipc::{self, Request};

const REFRESH: Duration = Duration::from_secs(15);

enum UserEvent {
    Summary(Value),
    Menu(MenuEvent),
    /// Run this script in the Diagnostics window.
    Eval(String),
    /// Run this script in the Sign in window.
    SignInEval(String),
    CloseSignIn,
}

/// Work done off the UI thread, against the daemon.
enum Job {
    Summary,
    Status,
    CopyReport,
    Logs,
    RefreshTrust,
    SupportFile,
    Enroll(String, String),
    ApproveCert,
    RefreshModels,
    SelectKey(String),
}

pub fn run(open_diag: bool) -> anyhow::Result<()> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let p = proxy.clone();
    let p = std::sync::Mutex::new(p);
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e| {
        let _ = p.lock().unwrap().send_event(UserEvent::Menu(e));
    })));
    let jobs = worker(proxy.clone());
    let j = jobs.clone();
    std::thread::spawn(move || {
        loop {
            if j.send(Job::Summary).is_err() {
                return;
            }
            std::thread::sleep(REFRESH);
        }
    });

    let mut tray: Option<TrayIcon> = None;
    let mut summary = json!({"status": "starting"});
    let mut diag: Option<(Window, wry::WebView)> = None;
    let mut signin: Option<(Window, wry::WebView)> = None;
    event_loop.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        match event {
            // macOS wants the icon created once the loop runs.
            Event::NewEvents(StartCause::Init) => {
                let builder = TrayIconBuilder::new();
                #[cfg(target_os = "macos")]
                let builder = builder.with_icon_templated(icon());
                #[cfg(not(target_os = "macos"))]
                let builder = builder.with_icon(icon());
                tray = builder
                    .with_tooltip("OpenGuardrails Edge")
                    .with_menu(Box::new(menu(&summary)))
                    .build()
                    .inspect_err(|e| eprintln!("ogr-edge: cannot show the tray icon: {e}"))
                    .ok();
                if open_diag {
                    diag = open_diagnostics(target, &proxy, &jobs);
                }
            }
            Event::UserEvent(UserEvent::Summary(s)) => {
                summary = s;
                if let Some(t) = &tray {
                    t.set_menu(Some(Box::new(menu(&summary))));
                }
            }
            Event::UserEvent(UserEvent::Menu(e)) => match e.id.0.as_str() {
                "diagnostics" => {
                    if let Some((w, _)) = &diag {
                        w.set_focus();
                    } else {
                        diag = open_diagnostics(target, &proxy, &jobs);
                    }
                }
                "signin" => {
                    if let Some((w, _)) = &signin {
                        w.set_focus();
                    } else {
                        signin = open_signin(target, &proxy, &jobs);
                        if let Some((_, v)) = &signin {
                            let url = summary["gateway"].as_str().unwrap_or_default();
                            let _ = v.evaluate_script(&format!("prefill({})", json!(url)));
                        }
                    }
                }
                "console" => open_url(summary["gateway"].as_str().unwrap_or_default()),
                "approve-cert" => {
                    let _ = jobs.send(Job::ApproveCert);
                }
                "copy-device" => copy(summary["device_id"].as_str().unwrap_or_default()),
                "copy-report" => {
                    let _ = jobs.send(Job::CopyReport);
                }
                "support" => {
                    let _ = jobs.send(Job::SupportFile);
                }
                "refresh" => {
                    let _ = jobs.send(Job::Summary);
                }
                "refresh-models" => {
                    let _ = jobs.send(Job::RefreshModels);
                }
                "quit" => *flow = ControlFlow::Exit,
                id => {
                    if let Some(k) = id.strip_prefix("key:") {
                        let _ = jobs.send(Job::SelectKey(k.to_string()));
                    }
                }
            },
            Event::UserEvent(UserEvent::Eval(js)) => {
                if let Some((_, w)) = &diag {
                    let _ = w.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::SignInEval(js)) => {
                if let Some((_, w)) = &signin {
                    let _ = w.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::CloseSignIn) => signin = None,
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } => {
                if diag.as_ref().is_some_and(|(w, _)| w.id() == window_id) {
                    diag = None;
                }
                if signin.as_ref().is_some_and(|(w, _)| w.id() == window_id) {
                    signin = None;
                }
            }
            _ => {}
        }
    })
}

fn worker(proxy: EventLoopProxy<UserEvent>) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        for job in rx {
            let send = |e| {
                let _ = proxy.send_event(e);
            };
            match job {
                Job::Summary => {
                    let s = rt
                        .block_on(mcpipc::ask::<Value>(&Request::Summary))
                        .unwrap_or_else(
                            |e| json!({"status": "stopped", "error": format!("{e:#}")}),
                        );
                    send(UserEvent::Summary(s));
                }
                Job::Status => {
                    let r = rt.block_on(crate::diag::collect());
                    send(UserEvent::Eval(format!("render({r})")));
                }
                Job::CopyReport => {
                    let r = rt.block_on(crate::diag::collect());
                    copy(&crate::diag::render(&r));
                }
                Job::Logs => {
                    let l = rt
                        .block_on(mcpipc::ask::<Value>(&Request::Logs))
                        .unwrap_or_else(|e| json!({"lines": [format!("logs unavailable: {e:#}")]}));
                    send(UserEvent::Eval(format!("renderLogs({})", l["lines"])));
                }
                Job::RefreshTrust => {
                    let _ = rt.block_on(mcpipc::ask::<Value>(&Request::RefreshTrust));
                    let r = rt.block_on(crate::diag::collect());
                    send(UserEvent::Eval(format!("render({r})")));
                }
                Job::SelectKey(id) => {
                    let r = rt
                        .block_on(mcpipc::ask::<Value>(&Request::SelectKey { id }))
                        .unwrap_or_else(|e| json!({"ok": false, "error": format!("{e:#}")}));
                    if r["ok"] != true {
                        tracing::warn!(error = %r["error"], "cannot switch key");
                    }
                    let s = rt
                        .block_on(mcpipc::ask::<Value>(&Request::Summary))
                        .unwrap_or_else(|_| json!({"status": "starting"}));
                    send(UserEvent::Summary(s));
                }
                Job::Enroll(gateway, token) => {
                    // No token: single sign-on in the browser hands one back.
                    let token = if token.trim().is_empty() {
                        rt.block_on(async {
                            let gw = crate::control::gateway_url(&gateway, false)?;
                            crate::signin::run(&gw).await
                        })
                        .map(|s| s.token)
                    } else {
                        Ok(token)
                    };
                    let r = match token {
                        Ok(token) => rt
                            .block_on(mcpipc::ask::<Value>(&Request::Enroll { gateway, token }))
                            .unwrap_or_else(|e| json!({"ok": false, "error": format!("{e:#}")})),
                        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
                    };
                    send(UserEvent::SignInEval(format!("done({r})")));
                    if r["ok"] == true {
                        // The service starts on the new enrollment; show it.
                        std::thread::sleep(Duration::from_secs(3));
                        let s = rt
                            .block_on(mcpipc::ask::<Value>(&Request::Summary))
                            .unwrap_or_else(|_| json!({"status": "starting"}));
                        send(UserEvent::Summary(s));
                    }
                }
                Job::ApproveCert => {
                    let msg = match approve_certificate() {
                        Ok(()) => {
                            let _ = rt.block_on(mcpipc::ask::<Value>(&Request::RefreshTrust));
                            "Certificate trusted. Restart the computer before testing AI apps."
                                .to_string()
                        }
                        Err(e) => format!("The certificate was not trusted: {e}"),
                    };
                    let r = rt.block_on(crate::diag::collect());
                    send(UserEvent::Eval(format!(
                        "render({r}); toast({})",
                        json!(msg)
                    )));
                    let s = rt
                        .block_on(mcpipc::ask::<Value>(&Request::Summary))
                        .unwrap_or_else(|_| json!({"status": "starting"}));
                    send(UserEvent::Summary(s));
                }
                Job::RefreshModels => {
                    let r = rt
                        .block_on(mcpipc::ask::<Value>(&Request::RefreshModels))
                        .unwrap_or_else(|e| json!({"ok": false, "error": format!("{e:#}")}));
                    alert(&if r["ok"] == true {
                        format!(
                            "Model list refreshed: {} models allowed.",
                            r["models"].as_u64().unwrap_or(0)
                        )
                    } else {
                        format!(
                            "The model list was not refreshed; the last one is kept. {}",
                            r["error"].as_str().unwrap_or_default()
                        )
                    });
                }
                Job::SupportFile => {
                    let path = support_path();
                    let msg = match rt.block_on(crate::diag::bundle(&path)) {
                        Ok(()) => {
                            reveal(&path);
                            format!("Saved {}", path.display())
                        }
                        Err(e) => format!("Could not save the support file: {e:#}"),
                    };
                    send(UserEvent::Eval(format!("toast({})", json!(msg))));
                }
            }
        }
    });
    tx
}

fn open_diagnostics(
    target: &EventLoopWindowTarget<UserEvent>,
    proxy: &EventLoopProxy<UserEvent>,
    jobs: &mpsc::Sender<Job>,
) -> Option<(Window, wry::WebView)> {
    let window = WindowBuilder::new()
        .with_title("OpenGuardrails Edge Diagnostics")
        .with_inner_size(tao::dpi::LogicalSize::new(1100.0, 780.0))
        .with_theme(Some(tao::window::Theme::Dark))
        .build(target)
        .ok()?;
    let jobs = jobs.clone();
    let proxy = proxy.clone();
    let builder = wry::WebViewBuilder::new()
        // A real origin: IPC does not reach a page loaded from a string.
        .with_custom_protocol("ogr-edge".into(), |_, _| {
            wry::http::Response::builder()
                .header("content-type", "text/html; charset=utf-8")
                .body(std::borrow::Cow::Owned(page().into_bytes()))
                .expect("static response")
        })
        .with_url(if cfg!(windows) {
            "http://ogr-edge.localhost/"
        } else {
            "ogr-edge://localhost/"
        })
        .with_ipc_handler(move |req| match req.body().as_str() {
            "refresh" => {
                let _ = jobs.send(Job::Status);
            }
            "logs" => {
                let _ = jobs.send(Job::Logs);
            }
            "trust" => {
                let _ = jobs.send(Job::RefreshTrust);
            }
            "support" => {
                let _ = jobs.send(Job::SupportFile);
            }
            "approve-cert" => {
                let _ = jobs.send(Job::ApproveCert);
            }
            other => {
                if let Some(text) = other.strip_prefix("copy:") {
                    copy(text);
                    let _ = proxy.send_event(UserEvent::Eval("toast('Copied')".into()));
                }
            }
        });
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix as _;
        use wry::WebViewBuilderExtUnix as _;
        builder.build_gtk(window.gtk_window()).ok()?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window).ok()?;
    Some((window, webview))
}

fn open_signin(
    target: &EventLoopWindowTarget<UserEvent>,
    proxy: &EventLoopProxy<UserEvent>,
    jobs: &mpsc::Sender<Job>,
) -> Option<(Window, wry::WebView)> {
    let window = WindowBuilder::new()
        .with_title("Sign in to OpenGuardrails Edge")
        .with_inner_size(tao::dpi::LogicalSize::new(520.0, 420.0))
        .with_resizable(false)
        .with_theme(Some(tao::window::Theme::Dark))
        .build(target)
        .ok()?;
    let jobs = jobs.clone();
    let proxy = proxy.clone();
    let html = include_str!("signin.html")
        .replace("{{LOGO}}", include_str!("../assets/ogr-logo-dark.svg"));
    let builder = wry::WebViewBuilder::new()
        .with_custom_protocol("ogr-edge".into(), move |_, _| {
            wry::http::Response::builder()
                .header("content-type", "text/html; charset=utf-8")
                .body(std::borrow::Cow::Owned(html.clone().into_bytes()))
                .expect("static response")
        })
        .with_url(if cfg!(windows) {
            "http://ogr-edge.localhost/"
        } else {
            "ogr-edge://localhost/"
        })
        .with_ipc_handler(move |req| {
            let body = req.body();
            if body == "close" {
                let _ = proxy.send_event(UserEvent::CloseSignIn);
            } else if let Some(j) = body.strip_prefix("enroll:")
                && let Ok(v) = serde_json::from_str::<Value>(j)
            {
                let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
                let _ = jobs.send(Job::Enroll(s("gateway"), s("token")));
            }
        });
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix as _;
        use wry::WebViewBuilderExtUnix as _;
        builder.build_gtk(window.gtk_window()).ok()?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window).ok()?;
    Some((window, webview))
}

/// The Diagnostics page, with the OpenGuardrails logo in its header.
fn page() -> String {
    include_str!("diagnostics.html")
        .replace("{{LOGO}}", include_str!("../assets/ogr-logo-dark.svg"))
}

/// One line of the tray menu, before it becomes a native menu.
#[derive(Debug, PartialEq)]
enum Entry {
    /// Shown, not clickable.
    Info(String),
    /// Shown as a normal line; no action (top models and apps).
    Line(String),
    Item(&'static str, String, bool),
    /// One of the user's keys; ticked when in use.
    Key(String, String, bool),
    Sep,
    Sub(&'static str, Vec<Entry>),
}

fn money(v: &Value) -> String {
    format!("${:.2}", v.as_f64().unwrap_or(0.0))
}

fn app_name(key: &str) -> String {
    const NAMES: &[(&str, &str)] = &[
        ("claude-code", "Claude Code"),
        ("claude-desktop", "Claude Desktop"),
        ("codex-cli", "Codex CLI"),
        ("codex-desktop", "Codex Desktop"),
        ("chatgpt-desktop", "ChatGPT Desktop"),
        ("chatgpt-web", "ChatGPT Web"),
        ("claude-web", "Claude Web"),
        ("cursor", "Cursor"),
        ("opencode", "OpenCode"),
        ("antigravity-cli", "Antigravity CLI"),
        ("antigravity-desktop", "Antigravity Desktop"),
        ("gemini-cli", "Gemini CLI"),
        ("qwen-code", "Qwen Code"),
        ("windsurf", "Windsurf"),
        ("hermes", "Hermes"),
        ("openclaw", "OpenClaw"),
        ("dsh", "DeepSeek Harness"),
    ];
    match NAMES.iter().find(|(k, _)| *k == key) {
        Some((_, n)) => (*n).into(),
        None if key.is_empty() => "Unknown".into(),
        None => key.into(),
    }
}

/// `■□□□…`: 25 cells, one per 4%.
fn bar(pct: f64) -> String {
    let full = ((pct / 4.0).round().max(0.0) as usize).min(25);
    "■".repeat(full) + &"□".repeat(25 - full)
}

/// The menu for a daemon summary, laid out like Bifrost Edge's.
fn entries(s: &Value) -> Vec<Entry> {
    use Entry::*;
    let mut m = Vec::new();
    let status = match s["status"].as_str() {
        Some("connected") if s["intercepting"] == true => "Connected",
        Some("connected") => "Connected (not intercepting)",
        Some("disconnected") => "Gateway unreachable",
        Some("stopped") => "Edge service is not running",
        Some("signed_out") => "Not signed in",
        _ => "Starting…",
    };
    m.push(Info(format!("Status: {status}")));
    if s["status"] == "signed_out" {
        m.push(Item("signin", "Sign in…".into(), true));
    }
    // macOS asks an administrator; Linux and Windows trust it themselves.
    if cfg!(target_os = "macos") && s["ca_present"] == true && s["ca_trusted"] == false {
        m.push(Item("approve-cert", "Approve certificate…".into(), true));
    }
    if let Some(b) = s["budget"].as_object() {
        let used = b["used"].as_f64().unwrap_or(0.0);
        let limit = b["limit"].as_f64().unwrap_or(0.0);
        let pct = if limit > 0.0 {
            used / limit * 100.0
        } else {
            0.0
        };
        m.push(Sep);
        m.push(Info(format!(
            "Budget used: {pct:.0}% ({} / {})",
            money(&b["used"]),
            money(&b["limit"])
        )));
        m.push(Info(bar(pct)));
        if let Some(t) = b["resets_at"]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        {
            let local = t.with_timezone(&chrono::Local);
            m.push(Info(format!(
                "Resets on: {}",
                local.format("%b %-d, %-I:%M %p")
            )));
        }
    }
    for (title, key, apps) in [
        ("Top models", "top_models", false),
        ("Top apps", "top_apps", true),
    ] {
        let rows = s[key].as_array().cloned().unwrap_or_default();
        if rows.is_empty() {
            continue;
        }
        m.push(Sep);
        m.push(Info(title.into()));
        for (i, r) in rows.iter().enumerate() {
            let name = r["name"].as_str().unwrap_or_default();
            let name = if apps {
                app_name(name)
            } else {
                name.to_string()
            };
            m.push(Line(format!(
                "{}. {name} {} · {} req",
                i + 1,
                money(&r["cost"]),
                r["requests"].as_i64().unwrap_or(0)
            )));
        }
    }
    m.push(Sep);
    let who = s["account"].as_str().unwrap_or("no virtual key");
    m.push(Sub(
        "Account",
        vec![
            Info(format!("Signed in as {who}")),
            Info(format!("Device {}", s["device_id"].as_str().unwrap_or("-"))),
            Info(format!("Gateway {}", s["gateway"].as_str().unwrap_or("-"))),
            Item("console", "Open console".into(), s["gateway"].is_string()),
        ],
    ));
    // Users with more than one key pick which one this device uses.
    let keys = s["keys"].as_array().cloned().unwrap_or_default();
    if keys.len() > 1 {
        let mut items = Vec::new();
        for k in &keys {
            let name = k["name"].as_str().unwrap_or_default();
            let label = match k["budget"].as_object() {
                Some(b) if b["limit"].as_f64().unwrap_or(0.0) > 0.0 => {
                    let used = b["used"].as_f64().unwrap_or(0.0);
                    let limit = b["limit"].as_f64().unwrap_or(0.0);
                    format!(
                        "{name} · {:.0}% of {}",
                        used / limit * 100.0,
                        money(&b["limit"])
                    )
                }
                _ => name.to_string(),
            };
            items.push(Key(
                format!("key:{}", k["id"].as_str().unwrap_or_default()),
                label,
                k["current"] == true,
            ));
        }
        m.push(Sub("Virtual key", items));
    }
    m.push(Sep);
    m.push(Item("diagnostics", "Diagnostics".into(), true));
    m.push(Item(
        "refresh-models",
        "Refresh model list".into(),
        s["device_id"].is_string(),
    ));
    m.push(Sub(
        "Support",
        vec![
            Item("support", "Save support file…".into(), true),
            Item("copy-report", "Copy diagnostics report".into(), true),
        ],
    ));
    m.push(Sep);
    m.push(Info(format!(
        "OpenGuardrails Edge v{}",
        env!("CARGO_PKG_VERSION")
    )));
    m.push(Sep);
    m.push(Sub(
        "Developer Options",
        vec![
            Item(
                "copy-device",
                "Copy device ID".into(),
                s["device_id"].is_string(),
            ),
            Item("refresh", "Refresh now".into(), true),
            Item("quit", "Quit tray".into(), true),
        ],
    ));
    m
}

fn append(target: &dyn Fn(&dyn tray_icon::menu::IsMenuItem), entries: Vec<Entry>) {
    for e in entries {
        match e {
            Entry::Info(t) => target(&MenuItem::new(t, false, None)),
            Entry::Line(t) => target(&MenuItem::new(t, true, None)),
            Entry::Item(id, t, on) => target(&MenuItem::with_id(id, t, on, None)),
            Entry::Key(id, t, on) => target(&CheckMenuItem::with_id(id, t, true, on, None)),
            Entry::Sep => target(&PredefinedMenuItem::separator()),
            Entry::Sub(title, items) => {
                let sub = Submenu::new(title, true);
                append(
                    &|i| {
                        let _ = sub.append(i);
                    },
                    items,
                );
                target(&sub);
            }
        }
    }
}

fn menu(s: &Value) -> Menu {
    let m = Menu::new();
    append(
        &|i| {
            let _ = m.append(i);
        },
        entries(s),
    );
    m
}

/// The OpenGuardrails mark (`ui/public/favicon.svg`), drawn from its geometry:
/// one stroked path of lines and quarter arcs, and two rings. Coordinates
/// are the SVG's.
fn mark_coverage(x: f32, y: f32, px: f32) -> f32 {
    fn seg(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        ((p.0 - a.0 - t * dx).powi(2) + (p.1 - a.1 - t * dy).powi(2)).sqrt()
    }
    // A quarter arc of radius 14 around `c`, in the quadrant `q`.
    fn arc(p: (f32, f32), c: (f32, f32), q: (f32, f32)) -> f32 {
        let (vx, vy) = (p.0 - c.0, p.1 - c.1);
        if vx * q.0 >= 0.0 && vy * q.1 >= 0.0 {
            ((vx * vx + vy * vy).sqrt() - 14.0).abs()
        } else {
            f32::MAX
        }
    }
    let p = (x, y);
    let path = [
        seg(p, (35.0, 13.0), (25.0, 13.0)),
        arc(p, (25.0, 27.0), (-1.0, -1.0)),
        seg(p, (11.0, 27.0), (11.0, 39.0)),
        arc(p, (25.0, 39.0), (-1.0, 1.0)),
        seg(p, (25.0, 53.0), (39.0, 53.0)),
        arc(p, (39.0, 39.0), (1.0, 1.0)),
        seg(p, (53.0, 39.0), (53.0, 35.0)),
        seg(p, (53.0, 35.0), (41.0, 35.0)),
    ]
    .into_iter()
    .fold(f32::MAX, f32::min);
    let ring = |c: (f32, f32)| (((x - c.0).powi(2) + (y - c.1).powi(2)).sqrt() - 8.0).abs();
    // Signed distance outside the ink, in pixels: half a pixel of blur.
    let outside = (path - 3.0)
        .min(ring((45.0, 13.0)) - 2.75)
        .min(ring((31.0, 35.0)) - 2.75);
    (0.5 - outside / px).clamp(0.0, 1.0)
}

fn icon() -> Icon {
    const N: u32 = 44;
    // The mark spans about x 8–56, y 2–56: centre it with a little margin.
    let (cx, cy, span) = (31.9_f32, 29.1_f32, 62.0_f32);
    let unit = span / N as f32;
    // macOS colours a template image itself; Linux panels are dark.
    let rgb: [u8; 3] = if cfg!(target_os = "macos") {
        [0, 0, 0]
    } else {
        [255, 255, 255]
    };
    let mut px = Vec::with_capacity((N * N * 4) as usize);
    for j in 0..N {
        for i in 0..N {
            let x = cx - span / 2.0 + (i as f32 + 0.5) * unit;
            let y = cy - span / 2.0 + (j as f32 + 0.5) * unit;
            let a = (mark_coverage(x, y, unit) * 255.0).round() as u8;
            px.extend_from_slice(&[rgb[0], rgb[1], rgb[2], a]);
        }
    }
    Icon::from_rgba(px, N, N).expect("valid icon")
}

/// The administrator prompt, then the daemon's own trust install.
fn approve_certificate() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let bin = ["/usr/local/bin/ogr-edge"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
            .ok_or("OpenGuardrails Edge is not installed")?;
        let script = format!(
            "do shell script \"{bin} trust install\" with prompt \"OpenGuardrails Edge wants to trust your organization's certificate to inspect AI traffic.\" with administrator privileges"
        );
        let out = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("the service trusts the certificate itself on this system".into())
    }
}

/// A native message box with an OK button.
fn alert(msg: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("osascript")
        .args([
            "-e",
            &format!(
                "display dialog {} with title \"OpenGuardrails Edge\" buttons {{\"OK\"}} default button 1",
                applescript_string(msg)
            ),
        ])
        .spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("zenity")
        .args([
            "--info",
            "--title=OpenGuardrails Edge",
            "--no-markup",
            "--text",
            msg,
        ])
        .spawn()
        .or_else(|_| {
            std::process::Command::new("notify-send")
                .args(["OpenGuardrails Edge", msg])
                .spawn()
        });
    #[cfg(windows)]
    let _ = std::process::Command::new("msg").args(["*", msg]).spawn();
}

#[cfg(any(target_os = "macos", test))]
fn applescript_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn copy(text: &str) {
    if let Ok(mut c) = arboard::Clipboard::new() {
        let _ = c.set_text(text.to_string());
    }
}

fn open_url(url: &str) {
    if url.is_empty() {
        return;
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(url).spawn();
}

fn support_path() -> std::path::PathBuf {
    let dir = std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join("Downloads"))
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    dir.join(format!("ogr-edge-support-{stamp}.txt"))
}

fn reveal(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn();
    #[cfg(target_os = "linux")]
    if let Some(d) = path.parent() {
        let _ = std::process::Command::new("xdg-open").arg(d).spawn();
    }
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer")
        .arg("/select,")
        .arg(path)
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use Entry::*;

    #[test]
    fn applescript_strings_are_quoted() {
        assert_eq!(applescript_string(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }

    #[test]
    fn menu_matches_bifrost_layout() {
        let s = json!({
            "status": "connected", "intercepting": true, "account": "alice",
            "device_id": "d1", "gateway": "https://gw",
            "budget": {"used": 10.99, "limit": 400.0, "resets_at": "2026-09-13T20:17:00Z"},
            "top_models": [{"name": "anthropic/claude-x", "cost": 1.46, "requests": 4}],
            "top_apps": [{"name": "codex-cli", "cost": 0.4, "requests": 9}, {"name": "weird", "cost": 0, "requests": 1}],
        });
        let m = entries(&s);
        assert_eq!(m[0], Info("Status: Connected".into()));
        assert_eq!(m[2], Info("Budget used: 3% ($10.99 / $400.00)".into()));
        assert_eq!(m[3], Info(format!("■{}", "□".repeat(24))));
        assert!(matches!(&m[4], Info(t) if t.starts_with("Resets on: Sep 1")));
        assert!(m.contains(&Line("1. anthropic/claude-x $1.46 · 4 req".into())));
        assert!(m.contains(&Line("1. Codex CLI $0.40 · 9 req".into())));
        assert!(m.contains(&Line("2. weird $0.00 · 1 req".into())));
        assert!(m.contains(&Item("diagnostics", "Diagnostics".into(), true)));
        let titles: Vec<&str> = m
            .iter()
            .filter_map(|e| if let Sub(t, _) = e { Some(*t) } else { None })
            .collect();
        assert_eq!(titles, ["Account", "Support", "Developer Options"]);
    }

    #[test]
    fn icon_is_the_mark() {
        // On the ink: the top of the path, a ring; off it: the centre, a corner.
        assert_eq!(mark_coverage(30.0, 13.0, 1.0), 1.0);
        assert_eq!(mark_coverage(45.0, 5.0, 1.0), 1.0);
        assert_eq!(mark_coverage(31.0, 35.0, 1.0), 0.0);
        assert_eq!(mark_coverage(2.0, 60.0, 1.0), 0.0);
        assert!(page().contains("<svg") && !page().contains("{{LOGO}}"));
    }

    #[test]
    fn users_with_several_keys_pick_one() {
        let keys = json!([
            {"id": "k1", "name": "ann", "current": true, "budget": {"used": 25.0, "limit": 100.0}},
            {"id": "k2", "name": "ann-research", "current": false, "budget": null},
        ]);
        let m = entries(&json!({"status": "connected", "keys": keys}));
        let picker = m.iter().find_map(|e| match e {
            Sub("Virtual key", items) => Some(items),
            _ => None,
        });
        assert_eq!(
            picker.unwrap(),
            &vec![
                Key("key:k1".into(), "ann · 25% of $100.00".into(), true),
                Key("key:k2".into(), "ann-research".into(), false),
            ]
        );
        // One key: nothing to pick.
        let m = entries(&json!({"status": "connected", "keys": [keys[0]]}));
        assert!(!m.iter().any(|e| matches!(e, Sub("Virtual key", _))));
    }

    #[test]
    fn no_daemon_no_budget() {
        let m = entries(&json!({"status": "stopped"}));
        assert_eq!(m[0], Info("Status: Edge service is not running".into()));
        assert!(
            !m.iter()
                .any(|e| matches!(e, Info(t) if t.starts_with("Budget")))
        );
        assert_eq!(bar(250.0).chars().filter(|c| *c == '■').count(), 25);
    }
}
