//! Sign in through the browser: the gateway's single sign-on, then a one-use
//! enrollment token handed back to Edge on this computer's loopback address
//! (the native-app pattern of RFC 8252).

use std::time::Duration;

use anyhow::{Context, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// How long the browser has to come back.
const WAIT: Duration = Duration::from_secs(300);

/// Who signed in, and the token to enroll with.
pub struct Signed {
    pub token: String,
    pub user: String,
}

/// Open the gateway's sign-in page and wait for it to return.
pub async fn run(gateway: &str) -> anyhow::Result<Signed> {
    run_with(gateway, open).await
}

async fn run_with(
    gateway: &str,
    open: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<Signed> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let state = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let url = format!(
        "{}/api/edge/signin?port={port}&state={state}",
        gateway.trim_end_matches('/')
    );
    open(&url).with_context(|| format!("cannot open a browser; open {url}"))?;
    tokio::time::timeout(WAIT, wait(&listener, &state))
        .await
        .context("the browser sign-in did not finish in time")?
}

async fn wait(listener: &TcpListener, state: &str) -> anyhow::Result<Signed> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let mut n = 0;
        // The request line and headers; a GET has no body.
        while n < buf.len() {
            match tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf[n..])).await {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(k)) => n += k,
                Ok(Err(_)) => break,
            }
            if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf[..n]);
        let target = head
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("GET "))
            .and_then(|l| l.split(' ').next())
            .unwrap_or("");
        let Some(query) = target.strip_prefix("/callback?") else {
            reply(&mut sock, "404 Not Found", "Not found.").await;
            continue;
        };
        let q: std::collections::HashMap<String, String> = form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        if q.get("state").map(String::as_str) != Some(state) {
            // Not from the sign-in Edge started.
            reply(
                &mut sock,
                "400 Bad Request",
                "This sign-in was not started by Edge. Start again from Edge.",
            )
            .await;
            continue;
        }
        if let Some(e) = q.get("error") {
            reply(&mut sock, "200 OK", e).await;
            bail!("{e}");
        }
        let Some(token) = q.get("token").filter(|t| !t.is_empty()) else {
            reply(&mut sock, "400 Bad Request", "The gateway sent no token.").await;
            bail!("the gateway sent no token");
        };
        let user = q.get("user").cloned().unwrap_or_default();
        reply(
            &mut sock,
            "200 OK",
            "You are signed in to OpenGuardrails Edge. You can close this tab.",
        )
        .await;
        return Ok(Signed {
            token: token.clone(),
            user,
        });
    }
}

async fn reply(sock: &mut tokio::net::TcpStream, status: &str, message: &str) {
    let message = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>OpenGuardrails Edge</title>\
         <body style=\"font:15px system-ui;margin:60px auto;max-width:520px\">\
         <h2>OpenGuardrails Edge</h2><p>{message}</p></body>"
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// The user's default browser.
fn open(url: &str) -> anyhow::Result<()> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        // `start` would split the URL at `&`.
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    let status = cmd.status()?;
    if !status.success() {
        bail!("{status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A browser that follows the gateway back to Edge.
    fn browser(back: &'static str) -> impl FnOnce(&str) -> anyhow::Result<()> {
        move |url: &str| {
            let u = url.to_string();
            tokio::spawn(async move {
                let q = u.split_once('?').unwrap().1;
                let p: std::collections::HashMap<String, String> =
                    form_urlencoded::parse(q.as_bytes()).into_owned().collect();
                let addr = format!("127.0.0.1:{}", p["port"]);
                // Something else first: ignored.
                let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
                s.write_all(b"GET /favicon.ico HTTP/1.1\r\n\r\n")
                    .await
                    .unwrap();
                let mut out = String::new();
                s.read_to_string(&mut out).await.unwrap();
                assert!(out.starts_with("HTTP/1.1 404"));
                // A forged return with another state: refused.
                let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
                s.write_all(b"GET /callback?token=evil&state=x HTTP/1.1\r\n\r\n")
                    .await
                    .unwrap();
                let mut out = String::new();
                s.read_to_string(&mut out).await.unwrap();
                assert!(out.starts_with("HTTP/1.1 400"));
                let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
                let req = format!(
                    "GET /callback?{back}&state={} HTTP/1.1\r\nhost: x\r\n\r\n",
                    p["state"]
                );
                s.write_all(req.as_bytes()).await.unwrap();
                let mut out = String::new();
                s.read_to_string(&mut out).await.unwrap();
                assert!(out.starts_with("HTTP/1.1 200"));
            });
            assert!(url.starts_with("https://gw.example/api/edge/signin?port="));
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_browser_hands_back_a_token() {
        let s = run_with(
            "https://gw.example/",
            browser("token=ogr_enroll_1&user=ann%40example.com"),
        )
        .await
        .unwrap();
        assert_eq!(s.token, "ogr_enroll_1");
        assert_eq!(s.user, "ann@example.com");
    }

    #[tokio::test]
    async fn or_why_it_cannot() {
        let e = run_with(
            "https://gw.example",
            browser("error=User+provisioning+not+set+up+-+contact+your+OpenGuardrails+admin"),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(
            e.to_string(),
            "User provisioning not set up - contact your OpenGuardrails admin"
        );
    }
}
