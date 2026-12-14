use super::{
    Driver, Job,
    process::{checked, invoke},
};
use anyhow::Result;
use serde_json::{Value, json};
use tokio::process::Command;

pub(super) struct Local;

fn create_args(job: &Job, id: &str) -> Vec<String> {
    [
        "create",
        "--local",
        "--quiet",
        "--name",
        id,
        "--cpus",
        &job.cpus.to_string(),
        "--memory",
        &format!("{}M", job.memory_mib),
        "--max-duration",
        &format!("{}s", job.lease()),
        "--no-net",
        "--security",
        "restricted",
        "--user",
        "65534:65534",
        &job.image,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

impl Driver for Local {
    fn name(&self) -> &'static str {
        "local"
    }
    fn plan(&self, job: &Job, id: &str) -> Value {
        json!({"backend":self.name(),"program":"msb","create":create_args(job,id)})
    }
    async fn create(&self, job: &Job, id: &str) -> Result<String> {
        let mut cmd = Command::new("msb");
        cmd.args(create_args(job, id));
        checked(cmd, None).await?;
        Ok(id.into())
    }
    fn exec(&self, job: &Job, id: &str) -> Command {
        let mut cmd = Command::new("msb");
        cmd.args([
            "exec",
            "--local",
            "--no-tty",
            "--no-stdin",
            "--user",
            "65534:65534",
            "--workdir",
            "/tmp",
            "--timeout",
            &format!("{}s", job.timeout),
            id,
            "--",
        ])
        .args(&job.command);
        cmd
    }
    async fn delete(&self, id: &str) -> Result<()> {
        let mut cmd = Command::new("msb");
        cmd.args(["remove", "--local", "--force", id]);
        let result = invoke(cmd, None).await?;
        let reason = String::from_utf8_lossy(&result.stderr);
        // Creation can fail before msb has allocated the name.
        if result.code != 0 && reason.trim() != format!("error: sandbox not found: {id}") {
            anyhow::bail!("msb remove failed: {reason}");
        }
        Ok(())
    }
}
