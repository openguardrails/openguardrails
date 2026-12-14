//! Bound output even when a workload never stops writing. Keep draining after
//! the limit so the guest cannot deadlock on a full pipe.
use anyhow::{Context, Result, ensure};
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const LIMIT: usize = 1024 * 1024;

async fn drain(mut stream: impl AsyncRead + Unpin) -> std::io::Result<(Vec<u8>, bool)> {
    let mut data = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok((data, truncated));
        }
        let take = n.min(LIMIT - data.len());
        data.extend_from_slice(&buf[..take]);
        truncated |= n > take;
    }
}

pub(crate) struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

pub(crate) async fn invoke(mut cmd: Command, body: Option<Vec<u8>>) -> Result<Output> {
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(if body.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {:?}", cmd.as_std().get_program()))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stdin = child.stdin.take();
    let write = async move {
        if let (Some(mut input), Some(bytes)) = (stdin, body) {
            input.write_all(&bytes).await?;
        }
        std::io::Result::Ok(())
    };
    let (status, (stdout, a), (stderr, b), ()) =
        tokio::try_join!(child.wait(), drain(stdout), drain(stderr), write)?;
    Ok(Output {
        code: status.code().unwrap_or(1),
        stdout,
        stderr,
        truncated: a || b,
    })
}

pub(crate) async fn checked(cmd: Command, body: Option<Vec<u8>>) -> Result<Vec<u8>> {
    let res = invoke(cmd, body).await?;
    ensure!(
        res.code == 0,
        "runtime returned {}: {}",
        res.code,
        String::from_utf8_lossy(&res.stderr).trim()
    );
    ensure!(!res.truncated, "oversized runtime control response");
    Ok(res.stdout)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn large_output_is_drained_but_bounded() {
        let bytes = vec![b'x'; super::LIMIT + 1024];
        let (data, truncated) = super::drain(&bytes[..]).await.unwrap();
        assert_eq!(data.len(), super::LIMIT);
        assert!(truncated);
    }
}
