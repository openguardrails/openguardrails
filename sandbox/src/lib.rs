//! One-shot offline workloads. This process owns the runtime credentials.
//! Provisioning a VM alone never attests a Gateway request.
mod kubernetes;
mod local;
mod process;
mod session;
pub use session::Session;

use anyhow::{Context, Result, bail, ensure};
pub use kubernetes::Kubernetes;
use process::{Output, invoke};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

// Multi-architecture Alpine 3.22 OCI index.
pub const ALPINE: &str = "docker.io/library/alpine@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f";

pub enum Backend {
    Local,
    Kata(Kubernetes),
}

pub struct Job {
    pub backend: Backend,
    pub image: String,
    pub cpus: u16,
    pub memory_mib: u32,
    pub timeout: u32,
    pub startup_timeout: u32,
    pub command: Vec<String>,
}

pub struct Report {
    pub id: String,
    pub backend: &'static str,
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub startup_ms: u128,
    pub execution_ms: u128,
    pub cleanup_ms: u128,
}

impl Report {
    pub fn json(&self) -> Value {
        json!({"id":self.id,"backend":self.backend,"exit_code":self.exit_code,
            "stdout":String::from_utf8_lossy(&self.stdout),"stderr":String::from_utf8_lossy(&self.stderr),
            "truncated":self.truncated,"startup_ms":self.startup_ms,"execution_ms":self.execution_ms,
            "cleanup_ms":self.cleanup_ms})
    }
}

trait Driver {
    fn name(&self) -> &'static str;
    fn plan(&self, job: &Job, id: &str) -> Value;
    async fn preflight(&self) -> Result<()> {
        Ok(())
    }
    async fn create(&self, job: &Job, id: &str) -> Result<String>;
    fn exec(&self, job: &Job, id: &str) -> Command;
    async fn delete(&self, id: &str) -> Result<()>;
}

fn pinned_image(image: &str) -> bool {
    let Some((repo, digest)) = image.split_once("@sha256:") else {
        return false;
    };
    let Some((host, path)) = repo.split_once('/') else {
        return false;
    };
    host.contains('.')
        && host.split('.').all(kubernetes::label)
        && path.split('/').all(|s| {
            !s.is_empty()
                && s.as_bytes()[0].is_ascii_alphanumeric()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        })
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Job {
    fn validate(&self) -> Result<()> {
        ensure!(
            pinned_image(&self.image),
            "expected registry.example/repository@sha256:<64 lowercase hex digits>"
        );
        ensure!(
            (1..=64).contains(&self.cpus) && (128..=262144).contains(&self.memory_mib),
            "CPU or memory outside supported range"
        );
        ensure!(
            (1..=86400).contains(&self.timeout) && (1..=3600).contains(&self.startup_timeout),
            "invalid execution or startup timeout"
        );
        ensure!(
            self.command.first().is_some_and(|c| !c.is_empty())
                && self.command.iter().all(|s| !s.contains('\0')),
            "missing or invalid guest command"
        );
        if let Backend::Kata(k) = &self.backend {
            k.validate()?
        }
        Ok(())
    }

    // A crash deadline, independent of activity. No automatic idle suspension.
    fn lease(&self) -> u32 {
        self.startup_timeout + self.timeout + 30
    }

    pub fn plan(&self) -> Result<Value> {
        self.validate()?;
        let id = "ogr-preview";
        Ok(match &self.backend {
            Backend::Local => local::Local.plan(self, id),
            Backend::Kata(k) => k.plan(self, id),
        })
    }

    pub async fn run(&self) -> Result<Report> {
        self.validate()?;
        match &self.backend {
            Backend::Local => self.run_with(&local::Local).await,
            Backend::Kata(k) => self.run_with(k).await,
        }
    }

    async fn run_with(&self, driver: &impl Driver) -> Result<Report> {
        let id = format!("ogr-{}", Uuid::new_v4().simple());
        timeout(Duration::from_secs(20), driver.preflight())
            .await
            .context("runtime preflight timed out")??;
        let start = Instant::now();
        let execute = async {
            timeout(
                Duration::from_secs(self.startup_timeout.into()),
                driver.create(self, &id),
            )
            .await
            .context("sandbox startup timed out")??;
            let ready = Instant::now();
            let out = timeout(
                Duration::from_secs(self.timeout.into()),
                invoke(driver.exec(self, &id), None),
            )
            .await
            .context("sandbox command timed out")??;
            Ok::<_, anyhow::Error>((ready, out))
        };
        let outcome = tokio::select! {
            result = execute => result,
            result = interrupted() => result.and_then(|_|Err(anyhow::anyhow!("sandbox interrupted"))),
        };
        let finished = Instant::now();
        // The backend may have accepted creation even if its reply was lost.
        // IDs are random and not caller-supplied. Always attempt removal.
        let cleanup = timeout(Duration::from_secs(30), driver.delete(&id))
            .await
            .context("cleanup timed out")
            .and_then(|r| r);
        if let Err(e) = cleanup {
            let primary = outcome
                .err()
                .map(|err| format!("{err:#}. "))
                .unwrap_or_default();
            bail!("{primary}could not confirm removal of {id}: {e:#}");
        }
        let (
            ready,
            Output {
                code,
                stdout,
                stderr,
                truncated,
            },
        ) = outcome?;
        Ok(Report {
            id,
            backend: driver.name(),
            exit_code: code,
            stdout,
            stderr,
            truncated,
            startup_ms: ready.duration_since(start).as_millis(),
            execution_ms: finished.duration_since(ready).as_millis(),
            cleanup_ms: finished.elapsed().as_millis(),
        })
    }
}

async fn interrupted() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result=tokio::signal::ctrl_c()=>result?,
            _=terminate.recv()=>{},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
