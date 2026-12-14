//! Persistent instances owned by the management service. The runtime is selected
//! by the operator. Never use a caller-provided command as the VM entrypoint.
use super::{
    Backend, Driver, Job,
    local::Local,
    process::{checked, invoke},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::{
    process::Command,
    time::{Duration, timeout},
};
use uuid::Uuid;

pub struct Session {
    id: String,
    job: Job,
}

impl Session {
    pub fn new(
        id: Uuid,
        backend: Backend,
        image: String,
        cpus: u16,
        memory: u32,
        lifetime: u32,
    ) -> Result<Self> {
        let job = Job {
            backend,
            image,
            cpus,
            memory_mib: memory,
            timeout: lifetime,
            startup_timeout: 120,
            command: vec!["true".into()],
        };
        job.validate()?;
        Ok(Self {
            id: format!("ogr-{}", id.simple()),
            job,
        })
    }

    pub async fn probe(backend: &Backend) -> Result<()> {
        timeout(Duration::from_secs(15), async {
            match backend {
                Backend::Local => {
                    let mut cmd = Command::new("msb");
                    cmd.arg("--version");
                    let version = checked(cmd, None).await?;
                    ensure!(
                        String::from_utf8_lossy(&version).trim() == "msb 0.8.5",
                        "expected msb 0.8.5"
                    );
                    Ok(())
                }
                Backend::Kata(k) => {
                    k.validate()?;
                    k.preflight().await
                }
            }
        })
        .await
        .context("runtime preflight timed out")?
    }

    pub async fn create(&self) -> Result<String> {
        Self::probe(&self.job.backend).await?;
        timeout(
            Duration::from_secs(self.job.startup_timeout.into()),
            async {
                match &self.job.backend {
                    Backend::Local => Local.create(&self.job, &self.id).await,
                    Backend::Kata(k) => k.create(&self.job, &self.id).await,
                }
            },
        )
        .await
        .context("instance startup timed out")?
    }

    pub async fn verify(&self, uid: &str) -> Result<()> {
        timeout(Duration::from_secs(15), async {
            match &self.job.backend {
                Backend::Local => {
                    ensure!(uid == self.id, "mismatched instance");
                    let mut cmd = Command::new("msb");
                    cmd.args(["ping", "--local", &self.id]);
                    checked(cmd, None).await?;
                    Ok(())
                }
                Backend::Kata(k) => {
                    k.preflight().await?;
                    let pod = k.query(&["get", "pod", &self.id], None).await?;
                    k.verify_pod(&pod, uid, &self.job)
                }
            }
        })
        .await
        .context("instance verification timed out")?
    }

    pub async fn execute(mut self, uid: &str, command: String, seconds: u32) -> Result<Value> {
        self.verify(uid).await?;
        self.job.timeout = seconds;
        self.job.command = vec!["/bin/sh".into(), "-c".into(), command];
        self.job.validate()?;
        let cmd = match &self.job.backend {
            Backend::Local => Local.exec(&self.job, &self.id),
            Backend::Kata(k) => k.exec(&self.job, &self.id),
        };
        let output = timeout(Duration::from_secs(seconds.into()), invoke(cmd, None))
            .await
            .context("command timed out")??;
        Ok(
            json!({"stdout":String::from_utf8_lossy(&output.stdout),"stderr":String::from_utf8_lossy(&output.stderr),
              "exit_code":output.code,"truncated":output.truncated}),
        )
    }

    pub async fn delete(&self) -> Result<()> {
        timeout(Duration::from_secs(30), async {
            match &self.job.backend {
                Backend::Local => Local.delete(&self.id).await,
                Backend::Kata(k) => k.delete(&self.id).await,
            }
        })
        .await
        .context("cleanup timed out")?
    }
}
