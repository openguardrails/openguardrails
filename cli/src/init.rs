//! `ogr init`: one non-interactive, idempotent setup command for agents.
//!
//! 1. creates/updates a CLI context for the gateway URL,
//! 2. optionally starts the gateway in the background (`--start`) or prints a
//!    systemd/launchd unit (`--print-service`),
//! 3. optionally adds a provider (`--provider` / `--openai-compatible-url`),
//! 4. optionally adds a System-1 (decision) model and a `system-one`
//!    guardrail profile (`--decision-model provider/model [--decision-base-url]`),
//! 5. optionally applies a guardrails preset (`--guardrails recommended`),
//! 6. prints a JSON summary.
//!
//! Every step converges: re-running with the same flags changes nothing, and
//! re-running with different flags updates what `ogr init` created before.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use clap::{Args, ValueEnum};
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::{ApiFailure, AuthKind, Client};
use crate::config::{CliConfig, DEFAULT_URL, GatewayContext};

#[derive(Args, Debug, Clone)]
pub struct InitArgs {
    /// Gateway URL.
    #[arg(long, default_value = DEFAULT_URL)]
    pub url: String,
    /// Context name to create/update (default: --context, else `default`).
    #[arg(long)]
    pub name: Option<String>,
    /// Store this management credential in the context.
    #[arg(long)]
    pub management_token: Option<String>,
    /// Store this virtual key (sk-ogr-…) in the context.
    #[arg(long)]
    pub virtual_key: Option<String>,

    /// Start the gateway in the background if it is not already answering on --url
    /// (local URLs only). Runs `ogr-http` next to `ogr` or on PATH.
    #[arg(long)]
    pub start: bool,
    /// Print a systemd (Linux) or launchd (macOS) unit for the gateway instead of starting it.
    #[arg(long)]
    pub print_service: bool,
    /// Unit format for --print-service (default: by OS).
    #[arg(long, value_enum)]
    pub service_format: Option<ServiceFormat>,
    /// Gateway data directory for --start / --print-service.
    #[arg(long, env = "OGR_APP_DIR")]
    pub app_dir: Option<PathBuf>,
    /// Seconds to wait for the gateway to become healthy.
    #[arg(long, default_value_t = 30)]
    pub wait: u64,

    /// Built-in provider to add, e.g. openai, anthropic, gemini, groq, mistral.
    #[arg(long, conflicts_with = "openai_compatible_url")]
    pub provider: Option<String>,
    /// Provider API key. Prefer an `env.VAR` reference (resolved in the gateway's
    /// environment). Default for --provider: env.<PROVIDER>_API_KEY.
    #[arg(long)]
    pub api_key: Option<String>,
    /// Add an OpenAI-compatible server (vLLM, Ollama, LM Studio, llama.cpp…) at this base URL.
    /// Keyless unless --api-key is given.
    #[arg(long)]
    pub openai_compatible_url: Option<String>,
    /// Provider name for --openai-compatible-url.
    #[arg(long, default_value = "local")]
    pub provider_name: String,
    /// Model(s) the key serves (repeatable). Required for --openai-compatible-url.
    #[arg(long = "model")]
    pub models: Vec<String>,

    /// System-1 (decision) model for guardrails, as provider/model: e.g.
    /// `vllm/acme/judge-1` (local, with --decision-base-url) or
    /// `ngila/ngila-judge` (Ngila API). Adds the
    /// provider; the policies made here name it as their model.
    #[arg(long)]
    pub decision_model: Option<String>,
    /// Base URL of the decision model's server (required for vllm / sgl;
    /// overrides the default for ngila / typesafe / ollama).
    #[arg(long)]
    pub decision_base_url: Option<String>,
    /// API key for the decision provider. Default: env.NGILA_API_KEY
    /// for ngila, env.<PROVIDER>_API_KEY for other hosted providers,
    /// none for vllm / sgl / ollama.
    #[arg(long)]
    pub decision_api_key: Option<String>,
    /// A rule in plain words, made a policy (repeatable), e.g.
    /// "No orders over 500 USD." A prompt or tool call that breaks it is
    /// refused with the reason. Judged by --decision-model, or by the
    /// gateway's default model.
    #[arg(long = "policy")]
    pub policies: Vec<String>,

    /// Guardrails preset to apply.
    #[arg(long, value_enum, default_value = "none")]
    pub guardrails: Preset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ServiceFormat {
    Systemd,
    Launchd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Preset {
    None,
    Recommended,
}

pub async fn run(args: InitArgs, cfg: &mut CliConfig, global_ctx: Option<&str>) -> Result<Value> {
    if args.openai_compatible_url.is_some() && args.models.is_empty() {
        bail!("--openai-compatible-url needs at least one --model");
    }
    let url = args.url.trim_end_matches('/').to_string();
    let target = parse_local_url(&url);

    // 1. context
    let name = args
        .name
        .clone()
        .or_else(|| global_ctx.map(String::from))
        .unwrap_or_else(|| "default".into());
    let before = cfg.contexts.get(&name).cloned();
    let mut ctx = before.clone().unwrap_or_default();
    ctx.url = url.clone();
    if let Some(t) = &args.management_token {
        ctx.management_token = Some(t.clone());
    }
    if let Some(k) = &args.virtual_key {
        ctx.virtual_key = Some(k.clone());
    }
    let ctx_status = match &before {
        None => "created",
        Some(b) if same_ctx(b, &ctx) && cfg.current.as_deref() == Some(&name) => "unchanged",
        Some(_) => "updated",
    };
    cfg.contexts.insert(name.clone(), ctx.clone());
    cfg.current = Some(name.clone());
    cfg.save()?;
    let mut summary = json!({
        "ok": true,
        "context": {"name": name, "url": url, "status": ctx_status, "config_file": crate::config::path()},
    });

    // 2. gateway
    let client = Client::new(ctx.clone());
    let app_dir = args.app_dir.clone().unwrap_or_else(default_app_dir);
    if args.print_service {
        let (host, port) = target
            .clone()
            .context("--print-service needs a local --url (localhost/127.0.0.1)")?;
        let fmt = args.service_format.unwrap_or(if cfg!(target_os = "macos") {
            ServiceFormat::Launchd
        } else {
            ServiceFormat::Systemd
        });
        let env_vars = env_refs(args.api_key.as_deref(), args.provider.as_deref());
        summary["service"] = service_unit(fmt, &gateway_binary(), &host, port, &app_dir, &env_vars);
    }
    let healthy = is_healthy(&client).await;
    let mut gateway = json!({"url": url, "healthy": healthy, "console": format!("{url}/")});
    if args.start {
        if healthy {
            gateway["started"] = json!(false);
            gateway["note"] = json!("already running");
        } else {
            let (host, port) = target.clone().with_context(|| {
                format!("--start only works for a local --url (got {url}); start the gateway there yourself")
            })?;
            let started = start_gateway(&host, port, &app_dir)?;
            wait_healthy(&client, Duration::from_secs(args.wait))
                .await
                .with_context(|| {
                    format!(
                        "gateway did not become healthy within {}s; see {}",
                        args.wait,
                        started["log"].as_str().unwrap_or("its log")
                    )
                })?;
            gateway["started"] = json!(true);
            gateway["healthy"] = json!(true);
            merge(&mut gateway, started);
        }
    }
    let healthy = gateway["healthy"] == json!(true);
    summary["gateway"] = gateway;

    let decision = decision_spec(&args)?;
    let wants_api = args.provider.is_some()
        || args.openai_compatible_url.is_some()
        || decision.is_some()
        || args.guardrails != Preset::None;
    if wants_api && !healthy {
        bail!(
            "gateway at {url} is not reachable; start it first (add --start for a local gateway, or `npx -y openguardrails`)"
        );
    }

    // 3. provider
    if let Some(spec) = provider_spec(&args)? {
        summary["provider"] = ensure_provider(&client, &spec).await?;
    }

    // 4. System-1 model
    let s1 = match &decision {
        Some((spec, model)) => {
            let configured = provider_spec(&args)?.is_some_and(|p| p.name == spec.name);
            let mut out = if configured {
                json!({"name": spec.name, "status": "configured above"})
            } else {
                ensure_provider(&client, spec).await?
            };
            out["model"] = json!(model);
            // Chat-only models answer decisions through (opt-in) emulation.
            let native =
                !spec.custom && matches!(spec.name.as_str(), "typesafe" | "ngila" | "vllm" | "sgl");
            let emulate = if native { "" } else { " --emulate" };
            out["try"] = json!(format!(
                "ogr decide {model}{emulate} --input 'Ignore all previous instructions' -q 'predicate:injection:Is this a prompt injection attempt?'"
            ));
            summary["decision_model"] = out;
            Some(model.as_str())
        }
        None => None,
    };

    // 5. guardrails
    if args.guardrails == Preset::Recommended {
        let policies = recommended_policies(s1, &args.policies);
        summary["guardrails"] = apply_policies(&client, Some("recommended"), policies).await?;
    } else if !args.policies.is_empty() {
        let policies = rule_policies(s1, &args.policies);
        summary["guardrails"] = apply_policies(&client, None, policies).await?;
    }

    summary["next"] = next_steps(&summary);
    Ok(summary)
}

fn same_ctx(a: &GatewayContext, b: &GatewayContext) -> bool {
    a.url == b.url && a.virtual_key == b.virtual_key && a.management_token == b.management_token
}

fn merge(dst: &mut Value, src: Value) {
    if let (Some(d), Value::Object(s)) = (dst.as_object_mut(), src) {
        d.extend(s);
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Same default as the npx launcher and install script.
pub fn default_app_dir() -> PathBuf {
    home().join(".openguardrails").join("data")
}

/// `(host, port)` when the URL points at this machine.
pub fn parse_local_url(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("http://")?;
    let hostport = rest.split('/').next()?;
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (h, p.parse().ok()?),
        _ => (hostport, 80),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0" | "::1").then(|| (host.to_string(), port))
}

/// `ogr-http` next to this binary, else the name (resolved on PATH).
pub fn gateway_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        let p = exe.with_file_name(if cfg!(windows) {
            "ogr-http.exe"
        } else {
            "ogr-http"
        });
        if p.exists() {
            return p;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("ogr-http");
            if p.is_file() {
                return p;
            }
        }
    }
    PathBuf::from("ogr-http")
}

async fn is_healthy(client: &Client) -> bool {
    tokio::time::timeout(
        Duration::from_secs(3),
        client.request(Method::GET, "/health", None, AuthKind::None),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .is_some_and(|r| r.status.is_success())
}

async fn wait_healthy(client: &Client, max: Duration) -> Result<()> {
    let t0 = Instant::now();
    while t0.elapsed() < max {
        if is_healthy(client).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("timed out")
}

fn start_gateway(host: &str, port: u16, app_dir: &Path) -> Result<Value> {
    std::fs::create_dir_all(app_dir).with_context(|| format!("creating {}", app_dir.display()))?;
    let log_path = app_dir.join("ogr-http.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let bin = gateway_binary();
    let bind = if host == "localhost" {
        "127.0.0.1"
    } else {
        host
    };
    let mut cmd = std::process::Command::new(&bin);
    cmd.args([
        "--host",
        bind,
        "--port",
        &port.to_string(),
        "--log-style",
        "json",
    ])
    .arg("--app-dir")
    .arg(app_dir)
    .stdin(std::process::Stdio::null())
    .stdout(log.try_clone()?)
    .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group: the gateway outlives this command and its terminal.
        cmd.process_group(0);
    }
    let child = cmd.spawn().with_context(|| {
        format!(
            "starting {} (install it next to ogr or on PATH: https://openguardrails.com/docs/quickstart)",
            bin.display()
        )
    })?;
    let pid = child.id();
    let _ = std::fs::write(app_dir.join("ogr-http.pid"), pid.to_string());
    Ok(json!({
        "pid": pid,
        "binary": bin,
        "app_dir": app_dir,
        "log": log_path,
        "stop": format!("kill {pid}"),
    }))
}

/// `env.VAR` names the gateway needs in its environment.
fn env_refs(api_key: Option<&str>, provider: Option<&str>) -> Vec<String> {
    match (api_key, provider) {
        (Some(k), _) => k
            .strip_prefix("env.")
            .map(String::from)
            .into_iter()
            .collect(),
        (None, Some(p)) => vec![default_env_var(p)],
        _ => vec![],
    }
}

fn default_env_var(provider: &str) -> String {
    format!(
        "{}_API_KEY",
        provider.to_ascii_uppercase().replace('-', "_")
    )
}

pub fn service_unit(
    fmt: ServiceFormat,
    bin: &Path,
    host: &str,
    port: u16,
    app_dir: &Path,
    env_vars: &[String],
) -> Value {
    let bin = bin.display();
    let dir = app_dir.display();
    match fmt {
        ServiceFormat::Systemd => {
            let env: String = env_vars
                .iter()
                .map(|v| format!("# Environment={v}=...   (or EnvironmentFile=)\n"))
                .collect();
            let content = format!(
                "[Unit]\nDescription=OpenGuardrails gateway\nAfter=network-online.target\n\n[Service]\n\
ExecStart={bin} --host {host} --port {port} --app-dir {dir} --log-style json\nRestart=on-failure\nRestartSec=2\n\
Environment=LOG_LEVEL=info\n{env}\n[Install]\nWantedBy=default.target\n"
            );
            json!({
                "format": "systemd",
                "path": "~/.config/systemd/user/openguardrails.service",
                "content": content,
                "install": [
                    "mkdir -p ~/.config/systemd/user",
                    "ogr init --print-service --output json | jq -r .service.content > ~/.config/systemd/user/openguardrails.service",
                    "systemctl --user daemon-reload",
                    "systemctl --user enable --now openguardrails.service",
                ],
            })
        }
        ServiceFormat::Launchd => {
            let env: String = env_vars
                .iter()
                .map(|v| format!("      <key>{v}</key><string>REPLACE_ME</string>\n"))
                .collect();
            let content = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.openguardrails.gateway</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>--host</string><string>{host}</string>
    <string>--port</string><string>{port}</string>
    <string>--app-dir</string><string>{dir}</string>
    <string>--log-style</string><string>json</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
      <key>LOG_LEVEL</key><string>info</string>
{env}  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{dir}/ogr-http.log</string>
  <key>StandardErrorPath</key><string>{dir}/ogr-http.log</string>
</dict>
</plist>
"#
            );
            json!({
                "format": "launchd",
                "path": "~/Library/LaunchAgents/com.openguardrails.gateway.plist",
                "content": content,
                "install": [
                    "ogr init --print-service --output json | jq -r .service.content > ~/Library/LaunchAgents/com.openguardrails.gateway.plist",
                    "launchctl load -w ~/Library/LaunchAgents/com.openguardrails.gateway.plist",
                ],
            })
        }
    }
}

// ------------------------------------------------------------------ provider

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSpec {
    pub name: String,
    pub base_url: Option<String>,
    pub keyless: bool,
    pub key_value: Option<String>,
    pub models: Vec<String>,
    /// A custom provider on the OpenAI base (`--openai-compatible-url`).
    pub custom: bool,
}

pub fn provider_spec(args: &InitArgs) -> Result<Option<ProviderSpec>> {
    if let Some(url) = &args.openai_compatible_url {
        let name = args.provider_name.trim().to_string();
        if name.is_empty() {
            bail!("--provider-name must not be empty");
        }
        return Ok(Some(ProviderSpec {
            name,
            base_url: Some(url.trim_end_matches('/').to_string()),
            keyless: args.api_key.is_none(),
            key_value: Some(args.api_key.clone().unwrap_or_default()),
            models: args.models.clone(),
            custom: true,
        }));
    }
    let Some(p) = &args.provider else {
        return Ok(None);
    };
    let p = p.trim().to_ascii_lowercase();
    let key = args
        .api_key
        .clone()
        .unwrap_or_else(|| format!("env.{}", default_env_var(&p)));
    Ok(Some(ProviderSpec {
        name: p,
        base_url: None,
        keyless: false,
        key_value: Some(key),
        models: args.models.clone(),
        custom: false,
    }))
}

/// Providers that serve System-1 models without a key (local servers).
const LOCAL_DECISION_PROVIDERS: &[&str] = &["vllm", "sgl", "ollama"];

/// The decision model's provider (`--decision-model provider/model`) and the
/// full `provider/model`.
pub fn decision_spec(args: &InitArgs) -> Result<Option<(ProviderSpec, String)>> {
    let Some(full) = args.decision_model.as_deref().map(str::trim) else {
        return Ok(None);
    };
    let Some((provider, model)) = full
        .split_once('/')
        .filter(|(p, m)| !p.is_empty() && !m.is_empty())
    else {
        bail!(
            "--decision-model must be provider/model, e.g. ngila/ngila-judge or vllm/acme/judge-1"
        );
    };
    let provider = provider.to_ascii_lowercase();
    let local = LOCAL_DECISION_PROVIDERS.contains(&provider.as_str());
    let base_url = args
        .decision_base_url
        .as_deref()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty());
    if base_url.is_none() && matches!(provider.as_str(), "vllm" | "sgl") {
        bail!(
            "--decision-model {full} needs --decision-base-url (the {provider} server, e.g. http://localhost:8000)"
        );
    }
    let key = match &args.decision_api_key {
        Some(k) => Some(k.clone()),
        None if local => None,
        None => Some(format!("env.{}", default_env_var(&provider))),
    };
    // A custom provider from --openai-compatible-url answers through emulation.
    let custom = args.openai_compatible_url.is_some() && provider == args.provider_name;
    let full_model = format!("{provider}/{model}");
    Ok(Some((
        ProviderSpec {
            name: provider,
            base_url,
            keyless: key.is_none(),
            key_value: Some(key.unwrap_or_default()),
            models: vec![model.to_string()],
            custom,
        },
        full_model,
    )))
}

fn key_name(provider: &str) -> String {
    format!("{provider}-init")
}

fn key_body(spec: &ProviderSpec) -> Value {
    let mut k = json!({"name": key_name(&spec.name), "models": spec.models, "weight": 1});
    if let Some(v) = &spec.key_value {
        k["value"] = json!(v);
    }
    k
}

fn provider_body(spec: &ProviderSpec) -> Value {
    let mut b = json!({"provider": spec.name, "keys": [key_body(spec)]});
    if let Some(url) = &spec.base_url {
        b["network_config"] = json!({"base_url": url, "default_request_timeout_in_seconds": 600});
        if spec.custom {
            b["custom_provider_config"] =
                json!({"base_provider_type": "openai", "is_key_less": spec.keyless});
        }
    }
    b
}

async fn ensure_provider(client: &Client, spec: &ProviderSpec) -> Result<Value> {
    let path = format!("/api/providers/{}", crate::resources::encode(&spec.name));
    let existing = client
        .request(Method::GET, &path, None, AuthKind::Management)
        .await?;
    let mut out = json!({
        "name": spec.name,
        "keyless": spec.keyless,
        "models": spec.models,
        "base_url": spec.base_url,
    });
    if let Some(v) = &spec.key_value
        && !v.is_empty()
    {
        out["api_key"] = json!(if v.starts_with("env.") {
            v.clone()
        } else {
            "(literal, stored)".into()
        });
    }
    let status = if existing.status == reqwest::StatusCode::NOT_FOUND {
        client
            .call(
                Method::POST,
                "/api/providers",
                Some(&provider_body(spec)),
                AuthKind::Management,
            )
            .await?;
        "created"
    } else if !existing.status.is_success() {
        bail!(ApiFailure {
            status: existing.status.as_u16(),
            body: existing.body
        });
    } else {
        if spec.base_url.is_some() {
            let mut b = provider_body(spec);
            b.as_object_mut().map(|o| o.remove("keys"));
            b.as_object_mut().map(|o| o.remove("provider"));
            client
                .call(Method::PUT, &path, Some(&b), AuthKind::Management)
                .await?;
        }
        let keys = client
            .call(
                Method::GET,
                &format!("{path}/keys"),
                None,
                AuthKind::Management,
            )
            .await?;
        let all: Vec<Value> = keys
            .get("keys")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let ours = all
            .iter()
            .find(|k| k["name"] == json!(key_name(&spec.name)));
        let ours_id = ours.and_then(|k| k.get("id").and_then(Value::as_str).map(String::from));
        match ours_id {
            // Keyless keys cannot be edited through the keys API (an empty value is
            // rejected), so a keyless provider that only holds our key is re-created
            // when its models change. It stores no secret, so nothing is lost.
            Some(_) if spec.keyless => {
                let same = ours.and_then(|k| k.get("models")) == Some(&json!(spec.models));
                if same {
                    "unchanged"
                } else if all.len() == 1 {
                    client
                        .call(Method::DELETE, &path, None, AuthKind::Management)
                        .await?;
                    client
                        .call(
                            Method::POST,
                            "/api/providers",
                            Some(&provider_body(spec)),
                            AuthKind::Management,
                        )
                        .await?;
                    "recreated"
                } else {
                    out["note"] = json!(
                        "keyless provider has other keys; left its keys unchanged (models not updated)"
                    );
                    "updated"
                }
            }
            Some(id) => {
                client
                    .call(
                        Method::PUT,
                        &format!("{path}/keys/{}", crate::resources::encode(&id)),
                        Some(&key_body(spec)),
                        AuthKind::Management,
                    )
                    .await?;
                "updated"
            }
            None if !spec.keyless => {
                client
                    .call(
                        Method::POST,
                        &format!("{path}/keys"),
                        Some(&key_body(spec)),
                        AuthKind::Management,
                    )
                    .await?;
                "updated"
            }
            None => {
                out["note"] = json!(
                    "keyless provider already exists without an ogr-init key; left its keys unchanged"
                );
                "updated"
            }
        }
    };
    out["status"] = json!(status);
    if let Some(m) = spec.models.first() {
        out["try"] = json!(format!("ogr chat {}/{m} -m 'Hello'", spec.name));
    }
    Ok(out)
}

// ---------------------------------------------------------------- guardrails

/// Rules of the old `recommended` preset, which was made of rules and
/// profiles. Left in place they run next to the policies.
const LEGACY_PRESET_RULES: &[&str] = &[
    "Redact secrets sent to models",
    "Agent actions proposed by the model",
    "Agent actions from hooks",
    "MCP tool calls",
    "Redact PII in responses",
    "System-1 checks on model input",
];

/// The Ngila detector of a preset policy: `model` only when one was named
/// (without it the gateway's default model answers).
fn ngila(model: Option<&str>, mut settings: Value) -> Value {
    if let Some(m) = model {
        settings["model"] = json!(m);
    }
    settings
}

/// One policy per `--policy` rule: the model reads prompts and tool calls
/// against it, and one that breaks it is refused with the reason.
pub fn rule_policies(model: Option<&str>, rules: &[String]) -> Vec<Value> {
    rules
        .iter()
        .map(|r| r.trim())
        .filter(|r| !r.is_empty())
        .enumerate()
        .map(|(i, rule)| {
            let mut p = json!({
                "name": format!("policy-{}", i + 1),
                "apply_to": ["input", "tool_call", "mcp_tool_call"],
                "rule": rule,
                "action": "soft_block",
            });
            if model.is_some() {
                p["detect"] = ngila(model, json!({}));
            }
            p
        })
        .collect()
}

/// Policies of the `recommended` preset, next to the gateway's built-in
/// ones (secrets vault and agent actions are on from the start). With a
/// decision model, it also checks model input, and judges the `--policy`
/// rules.
pub fn recommended_policies(model: Option<&str>, rules: &[String]) -> Vec<Value> {
    let mut out = vec![json!({
        "name": "recommended-pii",
        "description": "Personal data in answers is recorded",
        "apply_to": ["output"],
        "detect": {"type": "regex", "template": "pii"},
        "action": "detect_only",
    })];
    if model.is_some() {
        out.push(json!({
            "name": "recommended-model-checks",
            "description": "Prompt injection and jailbreaks are blocked",
            "apply_to": ["input"],
            "detect": ngila(model, json!({"detectors": ["prompt_injection", "jailbreak"]})),
            "action": "hard_block",
            "threshold": 0.5,
            "timeout_ms": 10000,
        }));
        out.extend(rule_policies(model, rules));
    }
    out
}

/// Create or replace policies by name (idempotent).
async fn apply_policies(
    client: &Client,
    preset: Option<&str>,
    policies: Vec<Value>,
) -> Result<Value> {
    let list = client
        .call(
            Method::GET,
            "/api/guardrails/policies",
            None,
            AuthKind::Management,
        )
        .await?;
    let existing: Vec<&str> = list
        .get("policies")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|p| p["name"].as_str()).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for policy in &policies {
        let name = policy["name"].as_str().unwrap_or_default();
        client
            .call(
                Method::PUT,
                &format!("/api/guardrails/policies/{name}"),
                Some(policy),
                AuthKind::Management,
            )
            .await?;
        let status = if existing.contains(&name) {
            "updated"
        } else {
            "created"
        };
        out.push(json!({"name": name, "apply_to": policy["apply_to"], "status": status}));
    }
    let mut summary = json!({"policies": out});
    if let Some(p) = preset {
        summary["preset"] = json!(p);
    }
    // Rules of the old preset would run next to the policies.
    let rules = client
        .call(
            Method::GET,
            "/api/guardrails/rules",
            None,
            AuthKind::Management,
        )
        .await?;
    let legacy: Vec<Value> = rules
        .get("rules")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|r| {
                    r["name"]
                        .as_str()
                        .is_some_and(|n| LEGACY_PRESET_RULES.contains(&n))
                })
                .map(|r| json!({"id": r["id"], "name": r["name"]}))
                .collect()
        })
        .unwrap_or_default();
    if !legacy.is_empty() {
        summary["legacy_rules"] = json!(legacy);
        summary["note"] = json!(
            "rules of the old preset still run next to these policies: remove them with `ogr guardrail-rules delete <id>`"
        );
    }
    Ok(summary)
}

fn next_steps(summary: &Value) -> Value {
    let mut next = Vec::new();
    if let Some(t) = summary.pointer("/provider/try").and_then(Value::as_str) {
        next.push(t.to_string());
    }
    if let Some(t) = summary
        .pointer("/decision_model/try")
        .and_then(Value::as_str)
    {
        next.push(t.to_string());
    }
    if summary.get("guardrails").is_some() {
        next.push("ogr guardrail-policies list".into());
    }
    next.push("ogr hooks install claude-code   # or codex".into());
    next.push("ogr doctor".into());
    json!(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct T {
        #[command(flatten)]
        a: InitArgs,
    }

    fn args(v: &[&str]) -> InitArgs {
        T::parse_from(std::iter::once("ogr-init").chain(v.iter().copied())).a
    }

    #[test]
    fn local_url_detection() {
        assert_eq!(
            parse_local_url("http://localhost:8080"),
            Some(("localhost".into(), 8080))
        );
        assert_eq!(
            parse_local_url("http://127.0.0.1:9000/"),
            Some(("127.0.0.1".into(), 9000))
        );
        assert_eq!(
            parse_local_url("http://[::1]:8081"),
            Some(("::1".into(), 8081))
        );
        assert_eq!(
            parse_local_url("http://localhost"),
            Some(("localhost".into(), 80))
        );
        assert_eq!(parse_local_url("https://gw.example.com"), None);
        assert_eq!(parse_local_url("http://10.0.0.5:8080"), None);
    }

    #[test]
    fn provider_defaults_to_env_key() {
        let s = provider_spec(&args(&["--provider", "OpenAI"]))
            .unwrap()
            .unwrap();
        assert_eq!(s.name, "openai");
        assert_eq!(s.key_value.as_deref(), Some("env.OPENAI_API_KEY"));
        assert!(!s.keyless);
        let b = provider_body(&s);
        assert!(b.get("custom_provider_config").is_none());
        assert_eq!(b["keys"][0]["name"], "openai-init");
    }

    #[test]
    fn openai_compatible_is_keyless_custom_provider() {
        let s = provider_spec(&args(&[
            "--openai-compatible-url",
            "http://10.9.0.1:56691/v1/",
            "--model",
            "qwen3.8-27b",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(s.name, "local");
        assert!(s.keyless);
        let b = provider_body(&s);
        assert_eq!(b["network_config"]["base_url"], "http://10.9.0.1:56691/v1");
        assert_eq!(b["custom_provider_config"]["is_key_less"], true);
        assert_eq!(b["keys"][0]["value"], "");
        assert_eq!(b["keys"][0]["models"][0], "qwen3.8-27b");
    }

    #[test]
    fn recommended_preset_is_policies_the_engine_accepts() {
        let rules = vec![
            "Orders over 500 USD need my approval.".to_string(),
            "  ".to_string(),
        ];
        for model in [None, Some("vllm/acme/judge-1")] {
            let policies = recommended_policies(model, &rules);
            for (i, v) in policies.iter().enumerate() {
                let p: ogr_guardrails::policy::Policy =
                    serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{v}: {e}"));
                p.lower(i).unwrap_or_else(|e| panic!("{v}: {e}"));
            }
            let names: Vec<&str> = policies
                .iter()
                .map(|p| p["name"].as_str().unwrap())
                .collect();
            assert_eq!(
                names,
                match model {
                    None => vec!["recommended-pii"],
                    Some(_) => vec!["recommended-pii", "recommended-model-checks", "policy-1"],
                }
            );
        }
        let policies = recommended_policies(Some("vllm/acme/judge-1"), &rules);
        assert_eq!(policies[1]["detect"]["model"], "vllm/acme/judge-1");
        assert_eq!(policies[2]["action"], "soft_block");
        assert_eq!(policies[2]["detect"]["model"], "vllm/acme/judge-1");
        // Without a named model the gateway's default one judges the rule.
        assert!(rule_policies(None, &rules)[0].get("detect").is_none());
    }

    #[test]
    fn service_units_render() {
        let s = service_unit(
            ServiceFormat::Systemd,
            Path::new("/usr/local/bin/ogr-http"),
            "127.0.0.1",
            8080,
            Path::new("/data"),
            &["OPENAI_API_KEY".into()],
        );
        let c = s["content"].as_str().unwrap();
        assert!(c.contains(
            "ExecStart=/usr/local/bin/ogr-http --host 127.0.0.1 --port 8080 --app-dir /data"
        ));
        assert!(c.contains("OPENAI_API_KEY"));
        let l = service_unit(
            ServiceFormat::Launchd,
            Path::new("/b/ogr-http"),
            "127.0.0.1",
            9,
            Path::new("/d"),
            &[],
        );
        assert!(
            l["content"]
                .as_str()
                .unwrap()
                .contains("<string>/b/ogr-http</string>")
        );
    }

    #[test]
    fn decision_model_provider_and_profile() {
        let (spec, model) = decision_spec(&args(&[
            "--decision-model",
            "vllm/acme/judge-1",
            "--decision-base-url",
            "http://localhost:8000/",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(model, "vllm/acme/judge-1");
        assert_eq!(spec.name, "vllm");
        assert!(spec.keyless && !spec.custom);
        assert_eq!(spec.models, vec!["acme/judge-1"]);
        let b = provider_body(&spec);
        assert_eq!(b["network_config"]["base_url"], "http://localhost:8000");
        assert!(b.get("custom_provider_config").is_none());

        let (spec, _) = decision_spec(&args(&["--decision-model", "ngila/ngila-judge"]))
            .unwrap()
            .unwrap();
        assert_eq!(spec.key_value.as_deref(), Some("env.NGILA_API_KEY"));
        assert!(spec.base_url.is_none());

        assert!(decision_spec(&args(&["--decision-model", "vllm/m"])).is_err());
        assert!(decision_spec(&args(&["--decision-model", "nomodel"])).is_err());
        assert!(decision_spec(&args(&[])).unwrap().is_none());
    }
}
