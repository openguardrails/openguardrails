//! `ogr` — the OpenGuardrails CLI, built for coding agents first and humans second.
//!
//! * Output is JSON whenever stdout is not a terminal (or with `--output json`),
//!   so agents can parse every command.
//! * Every command is non-interactive. Mutations take `--body JSON` or `--file PATH`;
//!   `--dry-run` previews and destructive actions need `--yes`.
//! * Exit codes: 0 ok, 1 usage/local error, 2 HTTP 4xx, 3 HTTP 5xx, 4 gateway unreachable.

mod client;
mod config;
mod decide;
mod hooks;
mod init;
mod launch;
mod resources;
mod sandbox;

use std::io::IsTerminal;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::{Args, Parser, Subcommand};
use reqwest::Method;
use serde_json::{Value, json};

use client::{ApiFailure, AuthKind, Client};
use config::{CliConfig, GatewayContext};

#[derive(Parser)]
#[command(
    name = "ogr",
    version,
    about = "OpenGuardrails CLI: operate the gateway and guardrails from your terminal or your agent",
    after_help = "Resources: providers, virtual-keys, teams, customers, routing-rules, signals, projections, routing-learning, routing-outcomes, guardrail-rules, \
guardrail-profiles, mcp-clients, virtual-mcps, tool-groups, mcp-sessions, plugins, logs, responses-store.\n\
Setup: ogr init --start --guardrails recommended; ogr hooks install claude-code\n\
Example: ogr guardrail-rules list --output json\n\
Docs for agents: https://openguardrails.com/llms.txt"
)]
struct Cli {
    /// Context (gateway) to use; defaults to the current context.
    #[arg(long, global = true, env = "OGR_CONTEXT")]
    context: Option<String>,
    /// Output format (default: table on a terminal, json otherwise).
    #[arg(long, short, global = true, value_enum)]
    output: Option<Output>,
    /// Shorthand for `--output json`.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Output {
    Json,
    Table,
}

#[derive(Subcommand)]
enum Cmd {
    /// Experimental one-shot offline microVM workloads.
    Sandbox {
        #[command(subcommand)]
        cmd: sandbox::Command,
    },
    /// Manage gateway contexts (URL + credentials).
    Context {
        #[command(subcommand)]
        cmd: ContextCmd,
    },
    /// Store credentials in the current context.
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// Gateway health and version.
    Status,
    /// Diagnose connectivity, auth and model discovery.
    Doctor,
    /// List models available through the gateway.
    Models {
        /// Only this provider.
        #[arg(long)]
        provider: Option<String>,
    },
    /// Send one chat message through the gateway.
    Chat {
        /// Model as provider/model.
        model: String,
        /// Message text (repeatable; prefix with `system:` / `user:` / `assistant:`).
        #[arg(long, short, required = true)]
        message: Vec<String>,
        #[arg(long)]
        stream: bool,
    },
    /// Ask a System-1 (decision) model questions about some input (`POST /v1/decisions`).
    ///
    /// Example: ogr decide ngila/ngila-judge --input 'text' -q 'predicate:injection:Is this a prompt injection?'
    Decide(decide::DecideArgs),
    /// Evaluate an agent tool call against the guardrails (what agent hooks call).
    Guard(GuardArgs),
    /// Raw API request (escape hatch).
    Request {
        method: String,
        path: String,
        #[command(flatten)]
        body: BodyArgs,
        #[arg(long, value_enum, default_value = "auto")]
        auth: AuthKind,
        /// Stream the response body (SSE) to stdout.
        #[arg(long)]
        stream: bool,
        /// Extra request header `Name: value` (repeatable).
        #[arg(long = "header", short = 'H')]
        headers: Vec<String>,
    },
    /// Explore and call any operation in the gateway's OpenAPI spec.
    Api {
        #[command(subcommand)]
        cmd: ApiCmd,
    },
    /// Run a coding agent with its model traffic routed through the gateway.
    Launch {
        /// claude | codex | opencode | hermes | openclaw
        agent: String,
        /// Model as provider/model.
        #[arg(long, short)]
        model: Option<String>,
        /// Print the command and environment instead of running it.
        #[arg(long)]
        print: bool,
        /// Arguments passed to the agent.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// One-command, idempotent setup: context, optional gateway start, provider and
    /// guardrails preset. Prints a JSON summary.
    ///
    /// Example: ogr init --start --openai-compatible-url http://localhost:11434/v1 --model llama3.2 --guardrails recommended
    Init(Box<init::InitArgs>),
    /// Install agent hooks (Claude Code, Codex) that check every tool call against the guardrails.
    Hooks {
        #[command(subcommand)]
        cmd: hooks::HooksCmd,
    },
    /// Import routing from another router's config.
    Import {
        #[command(subcommand)]
        cmd: ImportCmd,
    },
    /// Run the gateway (execs `ogr-http` next to this binary or on PATH).
    Serve {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Resource commands: `ogr <resource> <action> [id]`.
    #[command(external_subcommand)]
    Resource(Vec<String>),
}

#[derive(Subcommand)]
enum ImportCmd {
    /// Import a vLLM Semantic Router config (`config.yaml`, or a recipe
    /// directory holding one) as signals, projections, routing rules and model
    /// routers (a decision's selection algorithm), and print what did not
    /// import and why.
    ///
    /// Example: ogr import vllm-sr config/recipes/balance --dry-run --map qwen/qwen3.5-rocm=vllm/qwen3.5
    #[command(name = "vllm-sr")]
    VllmSr {
        /// config.yaml, or a directory holding one.
        path: std::path::PathBuf,
        /// Show the plan and the loss report without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// The import's name: importing again under it replaces what it created.
        #[arg(long)]
        name: Option<String>,
        /// Scope of the rules (global, team, customer, virtual_key, user).
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        scope_id: Option<String>,
        /// The first rule's priority (default 1000).
        #[arg(long)]
        priority_base: Option<i64>,
        /// Model mapping `vllm-sr-model=provider/model` (repeatable).
        #[arg(long = "map")]
        map: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ContextCmd {
    /// Add or replace a context and make it current.
    Add {
        name: String,
        #[arg(long)]
        url: String,
        #[arg(long)]
        virtual_key: Option<String>,
        #[arg(long)]
        management_token: Option<String>,
    },
    /// Switch the current context.
    Use {
        name: String,
    },
    List,
    /// Show the resolved current context (secrets masked).
    Show,
    Remove {
        name: String,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    SetVirtualKey {
        key: String,
    },
    SetManagementToken {
        token: String,
    },
    /// Log in with dashboard username/password and store the session token.
    Login {
        #[arg(long)]
        username: String,
        #[arg(long, env = "OGR_PASSWORD")]
        password: String,
    },
    Status,
}

#[derive(Subcommand)]
enum ApiCmd {
    /// List operations (optionally filtered).
    List {
        #[arg(long)]
        search: Option<String>,
    },
    /// Show one operation.
    Describe { operation_id: String },
    /// Call an operation by id with `--param name=value` path/query params.
    Call {
        operation_id: String,
        #[arg(long = "param", short = 'p')]
        params: Vec<String>,
        #[command(flatten)]
        body: BodyArgs,
    },
}

#[derive(Args, Clone, Default)]
struct BodyArgs {
    /// JSON body.
    #[arg(long)]
    body: Option<String>,
    /// Read the JSON body from a file (`-` for stdin).
    #[arg(long)]
    file: Option<String>,
}

#[derive(Args)]
struct GuardArgs {
    /// What is checked (`apply_to`): tool_call | tool_result | input | output |
    /// mcp_tool_call | mcp_tool_result.
    #[arg(long, default_value = "tool_call")]
    phase: String,
    /// Tool name, e.g. Bash.
    #[arg(long)]
    tool: Option<String>,
    /// Tool input as JSON.
    #[arg(long)]
    input: Option<String>,
    /// Calling surface (claude-code, codex, sdk, cli).
    #[arg(long, default_value = "cli")]
    surface: String,
    #[arg(long)]
    session: Option<String>,
    #[arg(long)]
    cwd: Option<String>,
    /// Full JSON request body (overrides the flags above).
    #[command(flatten)]
    body: BodyArgs,
}

impl BodyArgs {
    fn read(&self) -> Result<Option<Value>> {
        if let Some(b) = &self.body {
            return Ok(Some(
                serde_json::from_str(b).context("--body is not valid JSON")?,
            ));
        }
        if let Some(f) = &self.file {
            let text = if f == "-" {
                std::io::read_to_string(std::io::stdin())?
            } else {
                std::fs::read_to_string(f).with_context(|| format!("reading {f}"))?
            };
            return Ok(Some(
                serde_json::from_str(&text).with_context(|| format!("{f} is not valid JSON"))?,
            ));
        }
        Ok(None)
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_out = cli.json
        || match cli.output {
            Some(Output::Json) => true,
            Some(Output::Table) => false,
            None => !std::io::stdout().is_terminal(),
        };
    match run(cli, json_out).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let (code, payload) = if let Some(f) = e.downcast_ref::<ApiFailure>() {
                (
                    if f.status >= 500 { 3 } else { 2 },
                    json!({"error": f.to_string(), "status": f.status, "body": f.body}),
                )
            } else if e.chain().any(|c| {
                c.downcast_ref::<reqwest::Error>()
                    .is_some_and(|r| r.is_connect())
            }) {
                (4, json!({"error": format!("{e:#}")}))
            } else {
                (1, json!({"error": format!("{e:#}")}))
            };
            if json_out {
                eprintln!("{payload}");
            } else {
                eprintln!("error: {e:#}");
            }
            ExitCode::from(code)
        }
    }
}

async fn run(cli: Cli, json_out: bool) -> Result<()> {
    // Offline sandbox runs do not use the gateway or its stored credentials.
    let mut cfg = if matches!(cli.cmd, Cmd::Sandbox { .. }) {
        CliConfig::default()
    } else {
        CliConfig::load()?
    };
    let print = |v: &Value| print_value(v, json_out);
    match cli.cmd {
        Cmd::Sandbox { cmd } => std::process::exit(sandbox::execute(cmd, json_out).await?),
        Cmd::Context { cmd } => match cmd {
            ContextCmd::Add {
                name,
                url,
                virtual_key,
                management_token,
            } => {
                cfg.contexts.insert(
                    name.clone(),
                    GatewayContext {
                        url: url.trim_end_matches('/').into(),
                        virtual_key,
                        management_token,
                    },
                );
                cfg.current = Some(name.clone());
                cfg.save()?;
                print(&json!({"ok": true, "current": name}));
            }
            ContextCmd::Use { name } => {
                if !cfg.contexts.contains_key(&name) {
                    bail!("unknown context '{name}'");
                }
                cfg.current = Some(name.clone());
                cfg.save()?;
                print(&json!({"ok": true, "current": name}));
            }
            ContextCmd::List => {
                let list: Vec<Value> = cfg
                    .contexts
                    .iter()
                    .map(|(n, c)| json!({"name": n, "url": c.url, "current": cfg.current.as_deref() == Some(n)}))
                    .collect();
                print(&Value::Array(list));
            }
            ContextCmd::Show => {
                let (name, c) = cfg.resolve(cli.context.as_deref())?;
                print(&json!({
                    "name": name, "url": c.url,
                    "virtual_key": c.virtual_key.as_deref().map(mask),
                    "management_token": c.management_token.as_deref().map(mask),
                    "config_file": config::path(),
                }));
            }
            ContextCmd::Remove { name } => {
                cfg.contexts.remove(&name);
                if cfg.current.as_deref() == Some(&name) {
                    cfg.current = None;
                }
                cfg.save()?;
                print(&json!({"ok": true}));
            }
        },
        Cmd::Auth { cmd } => {
            let (name, mut c) = cfg.resolve(cli.context.as_deref())?;
            match cmd {
                AuthCmd::SetVirtualKey { key } => c.virtual_key = Some(key),
                AuthCmd::SetManagementToken { token } => c.management_token = Some(token),
                AuthCmd::Login { username, password } => {
                    let client = Client::new(c.clone());
                    let v = client
                        .call(
                            Method::POST,
                            "/api/session/login",
                            Some(&json!({"username": username, "password": password})),
                            AuthKind::None,
                        )
                        .await?;
                    let token = v
                        .get("token")
                        .and_then(Value::as_str)
                        .context("login response has no token")?;
                    c.management_token = Some(token.to_string());
                }
                AuthCmd::Status => {
                    print(&json!({
                        "context": name,
                        "virtual_key": c.virtual_key.is_some(),
                        "management_token": c.management_token.is_some(),
                    }));
                    return Ok(());
                }
            }
            cfg.contexts.insert(name.clone(), c);
            if cfg.current.is_none() {
                cfg.current = Some(name);
            }
            cfg.save()?;
            print(&json!({"ok": true}));
        }
        Cmd::Status => {
            let client = client(&cfg, cli.context.as_deref())?;
            let health = client
                .call(Method::GET, "/health", None, AuthKind::None)
                .await?;
            let version = client
                .request(Method::GET, "/api/version", None, AuthKind::Management)
                .await
                .map(|r| r.body)
                .unwrap_or(Value::Null);
            print(&json!({"url": client.ctx.url, "health": health, "version": version}));
        }
        Cmd::Doctor => {
            let client = client(&cfg, cli.context.as_deref())?;
            let mut checks = Vec::new();
            let health = client
                .request(Method::GET, "/health", None, AuthKind::None)
                .await;
            checks.push(check(
                "gateway reachable",
                health
                    .as_ref()
                    .map(|r| r.status.is_success())
                    .unwrap_or(false),
                health
                    .as_ref()
                    .map(|r| r.body.to_string())
                    .unwrap_or_else(|e| format!("{e:#}")),
            ));
            if health.is_ok() {
                let mgmt = client
                    .request(Method::GET, "/api/providers", None, AuthKind::Management)
                    .await?;
                checks.push(check(
                    "management auth",
                    mgmt.status.is_success(),
                    format!("HTTP {}", mgmt.status),
                ));
                let models = client
                    .request(Method::GET, "/v1/models", None, AuthKind::Inference)
                    .await?;
                let n = models
                    .body
                    .get("data")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                checks.push(check(
                    "model discovery",
                    models.status.is_success() && n > 0,
                    format!("{n} models"),
                ));
                let guard = client
                    .request(
                        Method::GET,
                        "/api/guardrails/rules",
                        None,
                        AuthKind::Management,
                    )
                    .await?;
                checks.push(check(
                    "guardrails api",
                    guard.status.is_success(),
                    format!("HTTP {}", guard.status),
                ));
            }
            let ok = checks.iter().all(|c| c["ok"] == json!(true));
            print(&json!({"ok": ok, "checks": checks}));
            if !ok {
                bail!("doctor found problems");
            }
        }
        Cmd::Models { provider } => {
            let client = client(&cfg, cli.context.as_deref())?;
            let path = match &provider {
                Some(p) => format!("/v1/models?provider={}", resources::encode(p)),
                None => "/v1/models".into(),
            };
            let v = client
                .call(Method::GET, &path, None, AuthKind::Inference)
                .await?;
            print(v.get("data").unwrap_or(&v));
        }
        Cmd::Chat {
            model,
            message,
            stream,
        } => {
            let client = client(&cfg, cli.context.as_deref())?;
            let messages: Vec<Value> = message
                .iter()
                .map(|m| {
                    for role in ["system", "user", "assistant"] {
                        if let Some(rest) = m.strip_prefix(&format!("{role}:")) {
                            return json!({"role": role, "content": rest.trim_start()});
                        }
                    }
                    json!({"role": "user", "content": m})
                })
                .collect();
            let body = json!({"model": model, "messages": messages, "stream": stream});
            if stream {
                client
                    .stream(
                        Method::POST,
                        "/v1/chat/completions",
                        Some(&body),
                        AuthKind::Inference,
                    )
                    .await?;
            } else {
                let v = client
                    .call(
                        Method::POST,
                        "/v1/chat/completions",
                        Some(&body),
                        AuthKind::Inference,
                    )
                    .await?;
                if json_out {
                    print(&v);
                } else {
                    println!(
                        "{}",
                        v.pointer("/choices/0/message/content")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    );
                }
            }
        }
        Cmd::Decide(d) => {
            let mut client = client(&cfg, cli.context.as_deref())?;
            let base = BodyArgs {
                body: d.body.clone(),
                file: d.file.clone(),
            }
            .read()?;
            let body = decide::build_body(&d, base)?;
            if d.emulate {
                client.extra_headers.push((
                    "x-ogr-compat".into(),
                    "convert_decision_to_responses".into(),
                ));
            }
            let v = client
                .call(
                    Method::POST,
                    "/v1/decisions",
                    Some(&body),
                    AuthKind::Inference,
                )
                .await?;
            if json_out {
                print(&v);
            } else {
                println!("{}", decide::render(&v));
            }
        }
        Cmd::Import {
            cmd:
                ImportCmd::VllmSr {
                    path,
                    dry_run,
                    name,
                    scope,
                    scope_id,
                    priority_base,
                    map,
                },
        } => {
            let client = client(&cfg, cli.context.as_deref())?;
            let file = if path.is_dir() {
                path.join("config.yaml")
            } else {
                path.clone()
            };
            let config = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            let mut model_map = serde_json::Map::new();
            for m in &map {
                let (k, v) = m
                    .split_once('=')
                    .with_context(|| format!("--map {m:?}: expected NAME=provider/model"))?;
                model_map.insert(k.trim().to_string(), json!(v.trim()));
            }
            let name = name.or_else(|| {
                let stem = if path.is_dir() {
                    path.file_name()
                } else {
                    path.parent().and_then(|p| p.file_name())
                };
                stem.and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty() && *s != ".")
                    .map(String::from)
            });
            let body = json!({
                "config": config, "dry_run": dry_run, "name": name, "scope": scope,
                "scope_id": scope_id, "priority_base": priority_base, "model_map": model_map,
            });
            let v = client
                .call(
                    Method::POST,
                    "/api/routing/import/vllm-sr",
                    Some(&body),
                    AuthKind::Management,
                )
                .await?;
            if json_out {
                print(&v);
            } else {
                print!("{}", v["text"].as_str().unwrap_or(""));
                println!(
                    "{}",
                    if v["applied"] == json!(true) {
                        "Imported."
                    } else {
                        "Dry run: nothing was written."
                    }
                );
            }
        }
        Cmd::Guard(g) => {
            let client = client(&cfg, cli.context.as_deref())?;
            let body = match g.body.read()? {
                Some(b) => b,
                None => {
                    let input = match &g.input {
                        Some(i) => serde_json::from_str(i).unwrap_or(Value::String(i.clone())),
                        None => Value::Null,
                    };
                    json!({
                        "surface": g.surface, "phase": g.phase, "tool_name": g.tool,
                        "tool_input": input, "session": g.session, "cwd": g.cwd,
                    })
                }
            };
            let v = client
                .call(
                    Method::POST,
                    "/api/guardrails/evaluate",
                    Some(&body),
                    AuthKind::Management,
                )
                .await?;
            print(&v);
        }
        Cmd::Request {
            method,
            path,
            body,
            auth,
            stream,
            headers,
        } => {
            let mut client = client(&cfg, cli.context.as_deref())?;
            for h in &headers {
                let (k, v) = h
                    .split_once(':')
                    .with_context(|| format!("--header must be `Name: value`, got {h:?}"))?;
                client
                    .extra_headers
                    .push((k.trim().to_string(), v.trim().to_string()));
            }
            let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes())?;
            let body = body.read()?;
            if stream {
                client.stream(method, &path, body.as_ref(), auth).await?;
            } else {
                let r = client.request(method, &path, body.as_ref(), auth).await?;
                print(&r.body);
                if !r.status.is_success() {
                    bail!(ApiFailure {
                        status: r.status.as_u16(),
                        body: r.body
                    });
                }
            }
        }
        Cmd::Api { cmd } => {
            let client = client(&cfg, cli.context.as_deref())?;
            let spec = client
                .call(Method::GET, "/openapi.json", None, AuthKind::None)
                .await?;
            let ops = operations(&spec);
            match cmd {
                ApiCmd::List { search } => {
                    let q = search.map(|s| s.to_lowercase());
                    let list: Vec<Value> = ops
                        .iter()
                        .filter(|o| q.as_ref().is_none_or(|q| o.to_string().to_lowercase().contains(q)))
                        .map(|o| json!({"operation_id": o["operation_id"], "method": o["method"], "path": o["path"], "summary": o["summary"]}))
                        .collect();
                    print(&Value::Array(list));
                }
                ApiCmd::Describe { operation_id } => {
                    let op = find_op(&ops, &operation_id)?;
                    print(op);
                }
                ApiCmd::Call {
                    operation_id,
                    params,
                    body,
                } => {
                    let op = find_op(&ops, &operation_id)?;
                    let mut path = op["path"].as_str().unwrap_or_default().to_string();
                    let mut query = Vec::new();
                    for p in &params {
                        let (k, v) = p.split_once('=').context("--param must be name=value")?;
                        let placeholder = format!("{{{k}}}");
                        if path.contains(&placeholder) {
                            path = path.replace(&placeholder, &resources::encode(v));
                        } else {
                            query.push(format!(
                                "{}={}",
                                resources::encode(k),
                                resources::encode(v)
                            ));
                        }
                    }
                    if path.contains('{') {
                        bail!("missing path params for {path}");
                    }
                    if !query.is_empty() {
                        path = format!("{path}?{}", query.join("&"));
                    }
                    let method =
                        Method::from_bytes(op["method"].as_str().unwrap_or("GET").as_bytes())?;
                    let v = client
                        .call(method, &path, body.read()?.as_ref(), AuthKind::Auto)
                        .await?;
                    print(&v);
                }
            }
        }
        Cmd::Launch {
            agent,
            model,
            print: dry,
            args,
        } => {
            let (_, c) = cfg.resolve(cli.context.as_deref())?;
            let plan = launch::plan(&agent, &c, model.as_deref(), &args)?;
            if dry {
                let env: serde_json::Map<String, Value> = plan
                    .env
                    .iter()
                    .map(|(k, v)| {
                        let shown = if k.contains("KEY") || k.contains("TOKEN") {
                            mask(v)
                        } else {
                            v.clone()
                        };
                        (k.clone(), Value::String(shown))
                    })
                    .collect();
                print(&json!({"program": plan.program, "args": plan.args, "env": env}));
                return Ok(());
            }
            let status = tokio::process::Command::new(&plan.program)
                .args(&plan.args)
                .envs(plan.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .status()
                .await
                .with_context(|| {
                    format!("starting {} (is it installed and on PATH?)", plan.program)
                })?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Cmd::Init(args) => {
            let v = init::run(*args, &mut cfg, cli.context.as_deref()).await?;
            // Always JSON: the summary is meant to be parsed.
            print_value(&v, true);
        }
        Cmd::Hooks { cmd } => {
            let (_, c) = cfg.resolve(cli.context.as_deref())?;
            print(&hooks::run(cmd, &c.url)?);
        }
        Cmd::Serve { args } => {
            let status = tokio::process::Command::new(init::gateway_binary())
                .args(&args)
                .status()
                .await
                .context("starting ogr-http")?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Cmd::Resource(argv) => resource_cmd(&cfg, cli.context.as_deref(), argv, json_out).await?,
    }
    Ok(())
}

async fn resource_cmd(
    cfg: &CliConfig,
    context: Option<&str>,
    argv: Vec<String>,
    json_out: bool,
) -> Result<()> {
    let name = argv.first().cloned().unwrap_or_default();
    let Some(r) = resources::find(&name) else {
        bail!(
            "unknown command '{name}'. Resources: {}",
            resources::RESOURCES
                .iter()
                .map(|r| r.name)
                .collect::<Vec<_>>()
                .join(", ")
        );
    };
    let mut action: Option<String> = None;
    let mut id: Option<String> = None;
    let mut body_args = BodyArgs::default();
    let mut preset: Option<String> = None;
    let mut query = Vec::new();
    let (mut dry_run, mut yes) = (false, false);
    let mut json_out = json_out;
    let mut context_override: Option<String> = None;
    let mut it = argv.into_iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--body" => body_args.body = it.next(),
            "--file" => body_args.file = it.next(),
            // `ogr signals create --preset domain`: start from a preset.
            "--preset" => preset = Some(it.next().context("--preset needs a preset id")?),
            "--dry-run" => dry_run = true,
            // Global output flags are also accepted after the resource name.
            "--json" => json_out = true,
            "-o" | "--output" => {
                json_out = match it.next().as_deref() {
                    Some("json") => true,
                    Some("table") => false,
                    other => bail!("invalid --output value {other:?} (json|table)"),
                }
            }
            "--context" => {
                context_override = it.next();
            }
            "--yes" | "-y" => yes = true,
            "--help" | "-h" => {
                println!(
                    "ogr {} <action> [id] [--body JSON|--file PATH] [--query k=v] [--dry-run] [--yes]\n{}\nactions: {}",
                    r.name,
                    r.about,
                    resources::actions(r).join(", ")
                );
                return Ok(());
            }
            "--query" | "-q" => {
                let kv = it.next().context("--query needs k=v")?;
                let (k, v) = kv.split_once('=').context("--query must be k=v")?;
                query.push((k.to_string(), v.to_string()));
            }
            _ if action.is_none() => action = Some(a),
            _ if id.is_none() => id = Some(a),
            _ => bail!("unexpected argument '{a}'"),
        }
    }
    let action = action.unwrap_or_else(|| "list".into());
    let client = client(cfg, context_override.as_deref().or(context))?;
    let v = resources::run(
        &client,
        r,
        resources::Invocation {
            action: &action,
            id: id.as_deref(),
            body: with_preset(body_args.read()?, preset)?,
            query,
            dry_run,
            yes,
        },
    )
    .await?;
    print_value(&v, json_out);
    Ok(())
}

fn client(cfg: &CliConfig, context: Option<&str>) -> Result<Client> {
    let (_, c) = cfg.resolve(context)?;
    Ok(Client::new(c))
}

fn check(name: &str, ok: bool, detail: String) -> Value {
    json!({"check": name, "ok": ok, "detail": detail})
}

fn mask(s: &str) -> String {
    if s.len() <= 10 {
        "***".into()
    } else {
        format!("{}…{}", &s[..7], &s[s.len() - 3..])
    }
}

/// Flatten an OpenAPI document into operations.
fn operations(spec: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(paths) = spec.get("paths").and_then(Value::as_object) {
        for (path, item) in paths {
            if let Some(item) = item.as_object() {
                for (method, op) in item {
                    if !["get", "post", "put", "patch", "delete"].contains(&method.as_str()) {
                        continue;
                    }
                    out.push(json!({
                        "operation_id": op.get("operationId").cloned().unwrap_or(Value::Null),
                        "method": method.to_uppercase(),
                        "path": path,
                        "summary": op.get("summary").cloned().unwrap_or(Value::Null),
                        "description": op.get("description").cloned().unwrap_or(Value::Null),
                        "parameters": op.get("parameters").cloned().unwrap_or(Value::Null),
                        "request_body": op.get("requestBody").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    out
}

fn find_op<'a>(ops: &'a [Value], id: &str) -> Result<&'a Value> {
    ops.iter()
        .find(|o| o["operation_id"].as_str() == Some(id))
        .with_context(|| format!("no operation '{id}' (see `ogr api list --search …`)"))
}

fn print_value(v: &Value, json_out: bool) {
    if json_out {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        return;
    }
    match v {
        Value::Array(rows) if rows.iter().all(Value::is_object) && !rows.is_empty() => {
            print_table(rows)
        }
        Value::String(s) => println!("{s}"),
        other => println!(
            "{}",
            serde_json::to_string_pretty(other).unwrap_or_default()
        ),
    }
}

fn print_table(rows: &[Value]) {
    let mut cols: Vec<String> = Vec::new();
    for r in rows {
        for (k, v) in r.as_object().unwrap() {
            if !v.is_object() && !v.is_array() && !cols.contains(k) && cols.len() < 6 {
                cols.push(k.clone());
            }
        }
    }
    let cell = |r: &Value, c: &str| -> String {
        match r.get(c) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(v) => v.to_string(),
        }
    };
    let widths: Vec<usize> = cols
        .iter()
        .map(|c| {
            rows.iter()
                .map(|r| cell(r, c).chars().count())
                .max()
                .unwrap_or(0)
                .max(c.len())
                .min(48)
        })
        .collect();
    let line = |vals: Vec<String>| {
        vals.iter()
            .zip(&widths)
            .map(|(v, w)| {
                let v: String = v.chars().take(*w).collect();
                format!("{v:<w$}")
            })
            .collect::<Vec<_>>()
            .join("  ")
    };
    println!("{}", line(cols.iter().map(|c| c.to_uppercase()).collect()));
    for r in rows {
        println!("{}", line(cols.iter().map(|c| cell(r, c)).collect()));
    }
}

/// `--preset <id>` adds `"preset": id` to the body (or is the whole body).
fn with_preset(body: Option<Value>, preset: Option<String>) -> Result<Option<Value>> {
    let Some(p) = preset else { return Ok(body) };
    match body {
        None => Ok(Some(json!({ "preset": p }))),
        Some(Value::Object(mut o)) => {
            o.insert("preset".into(), json!(p));
            Ok(Some(Value::Object(o)))
        }
        Some(_) => bail!("--preset needs a JSON object body"),
    }
}

#[cfg(test)]
mod preset_tests {
    use super::*;

    #[test]
    fn preset_flag_fills_the_body() {
        assert_eq!(
            with_preset(None, Some("domain".into())).unwrap(),
            Some(json!({"preset": "domain"}))
        );
        assert_eq!(
            with_preset(Some(json!({"name": "topic"})), Some("domain".into())).unwrap(),
            Some(json!({"name": "topic", "preset": "domain"}))
        );
        assert_eq!(with_preset(None, None).unwrap(), None);
        assert!(with_preset(Some(json!([1])), Some("x".into())).is_err());
    }
}
