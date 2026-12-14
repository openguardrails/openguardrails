//! OpenGuardrails HTTP gateway.
//!
//! Flags mirror Bifrost's `bifrost-http` (`-host`, `-port`, `-app-dir`,
//! `-base-path`, `-log-level`, `-log-style`) with `OGR_*` environment overrides.

// Scaffolding is used incrementally as subsystems land.
#![allow(dead_code)]

mod adaptive_routing;
mod cluster;
mod handlers;
mod plugins;
mod server;
mod state;
mod ui;

use clap::Parser;

#[derive(Parser, Debug, Clone)]
#[command(name = "ogr-http", version, about = "OpenGuardrails gateway")]
pub struct Args {
    /// Host to bind the server to.
    #[arg(long, env = "OGR_HOST", default_value = "localhost")]
    pub host: String,

    /// Port to run the server on.
    #[arg(long, env = "OGR_PORT", default_value_t = 8080)]
    pub port: u16,

    /// Application data directory (contains config.json and logs).
    /// Empty means the OS-specific config directory.
    #[arg(long, env = "OGR_APP_DIR", default_value = "")]
    pub app_dir: String,

    /// URL path prefix behind a reverse proxy, e.g. /ogr. "/" forces the
    /// domain root over server.base_path in config.json.
    #[arg(long, env = "OGR_BASE_PATH")]
    pub base_path: Option<String>,

    /// Logger level (debug, info, warn, error).
    #[arg(long, env = "LOG_LEVEL", default_value = "info")]
    pub log_level: String,

    /// Logger output style (json or pretty).
    #[arg(long = "log-style", env = "OGR_LOG_STYLE", default_value = "json")]
    pub log_style: String,
}

/// mimalloc instead of the system allocator: streaming allocates and frees many
/// small buffers per chunk across worker threads, where glibc malloc contends.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    init_tracing(&args);
    server::run(args).await
}

fn init_tracing(args: &Args) {
    use tracing_subscriber::{EnvFilter, fmt};
    let filter = EnvFilter::try_new(&args.log_level).unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = fmt().with_env_filter(filter);
    if args.log_style == "pretty" {
        builder.init();
    } else {
        builder.json().init();
    }
}
