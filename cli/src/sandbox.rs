use anyhow::{Result, ensure};
use clap::{Subcommand, ValueEnum};
use ogr_sandbox::{Backend, Job, Kubernetes};

#[derive(Clone, Copy, ValueEnum)]
pub enum Target {
    /// Local Microsandbox (msb 0.8.5), Apple Silicon or Linux/KVM.
    Local,
    /// SIG Agent Sandbox on Kubernetes with a Kata RuntimeClass.
    Kata,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run one command with no host mounts or network access, then destroy the sandbox.
    Run {
        #[arg(long, value_enum, default_value = "local")]
        backend: Target,
        /// Explicit kubectl context for Kata, never inferred from the gateway.
        #[arg(long)]
        kube_context: Option<String>,
        /// Dedicated namespace with default-deny NetworkPolicy.
        #[arg(long)]
        namespace: Option<String>,
        /// Name of an installed Kata RuntimeClass (default kata).
        #[arg(long)]
        runtime_class: Option<String>,
        /// Fully qualified OCI image pinned by sha256. Requires /bin/sleep for Kata.
        #[arg(long, default_value = ogr_sandbox::ALPINE)]
        image: String,
        #[arg(long, default_value_t = 1)]
        cpus: u16,
        #[arg(long, default_value_t = 512)]
        memory_mib: u32,
        /// Execution deadline in seconds, separate from provisioning.
        #[arg(long, default_value_t = 60)]
        timeout: u32,
        #[arg(long, default_value_t = 120)]
        startup_timeout: u32,
        /// Print provisioning details without contacting either runtime.
        #[arg(long)]
        dry_run: bool,
        /// Guest executable and arguments after --. No implicit shell.
        #[arg(last = true, required = true, num_args=1..)]
        command: Vec<String>,
    },
}

pub async fn execute(cmd: Command, json: bool) -> Result<i32> {
    let Command::Run {
        backend,
        kube_context,
        namespace,
        runtime_class,
        image,
        cpus,
        memory_mib,
        timeout,
        startup_timeout,
        dry_run,
        command,
    } = cmd;
    let backend = match backend {
        Target::Local => {
            ensure!(
                kube_context.is_none() && namespace.is_none() && runtime_class.is_none(),
                "Kubernetes options require --backend kata"
            );
            Backend::Local
        }
        Target::Kata => Backend::Kata(Kubernetes {
            context: kube_context.unwrap_or_default(),
            namespace: namespace.unwrap_or_default(),
            runtime_class: runtime_class.unwrap_or_else(|| "kata".into()),
        }),
    };
    let job = Job {
        backend,
        image,
        cpus,
        memory_mib,
        timeout,
        startup_timeout,
        command,
    };
    if dry_run {
        super::print_value(&job.plan()?, true);
        return Ok(0);
    }
    let result = job.run().await?;
    if json {
        super::print_value(&result.json(), true);
    } else {
        use std::io::Write;
        std::io::stdout().write_all(&result.stdout)?;
        std::io::stderr().write_all(&result.stderr)?;
        if result.truncated {
            eprintln!("sandbox output truncated");
        }
    }
    Ok(result.exit_code)
}
