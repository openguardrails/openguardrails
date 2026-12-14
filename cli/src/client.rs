//! HTTP client for the gateway.

use anyhow::{Context as _, Result, bail};
use futures::StreamExt;
use reqwest::{Method, StatusCode};
use serde_json::Value;
use std::io::Write;

use crate::config::GatewayContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthKind {
    /// No credentials.
    None,
    /// Virtual key (inference).
    Inference,
    /// Management credential.
    Management,
    /// Inference for /v1, /openai, /anthropic, /genai, /mcp paths; management otherwise.
    Auto,
}

pub struct Client {
    http: reqwest::Client,
    pub ctx: GatewayContext,
    /// Extra headers sent with every request (`ogr request -H`).
    pub extra_headers: Vec<(String, String)>,
}

pub struct ApiResponse {
    pub status: StatusCode,
    pub body: Value,
}

impl Client {
    pub fn new(ctx: GatewayContext) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("ogr-cli/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("http client");
        Self {
            http,
            ctx,
            extra_headers: Vec::new(),
        }
    }

    fn is_inference_path(path: &str) -> bool {
        ["/v1/", "/openai/", "/anthropic/", "/genai/", "/mcp"]
            .iter()
            .any(|p| path.starts_with(p))
    }

    fn builder(&self, method: Method, path: &str, auth: AuthKind) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.ctx.url, path);
        let mut b = self.http.request(method, url);
        for (k, v) in &self.extra_headers {
            b = b.header(k, v);
        }
        let auth = match auth {
            AuthKind::Auto if Self::is_inference_path(path) => AuthKind::Inference,
            AuthKind::Auto => AuthKind::Management,
            a => a,
        };
        match auth {
            AuthKind::Inference => {
                if let Some(vk) = &self.ctx.virtual_key {
                    b = b.bearer_auth(vk);
                }
            }
            AuthKind::Management => {
                if let Some(t) = &self.ctx.management_token {
                    b = b.bearer_auth(t);
                }
            }
            _ => {}
        }
        b
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        auth: AuthKind,
    ) -> Result<ApiResponse> {
        let mut b = self.builder(method.clone(), path, auth);
        if let Some(body) = body {
            b = b.json(body);
        }
        let resp = b.send().await.with_context(|| {
            format!(
                "{method} {}{path} (is the gateway running? try `ogr status`)",
                self.ctx.url
            )
        })?;
        let status = resp.status();
        let text = resp.text().await?;
        let body = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        Ok(ApiResponse { status, body })
    }

    /// Request that must succeed (2xx); returns the JSON body.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        auth: AuthKind,
    ) -> Result<Value> {
        let r = self.request(method.clone(), path, body, auth).await?;
        if !r.status.is_success() {
            bail!(ApiFailure {
                status: r.status.as_u16(),
                body: r.body
            });
        }
        Ok(r.body)
    }

    /// Stream an SSE response to stdout as raw lines.
    pub async fn stream(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        auth: AuthKind,
    ) -> Result<()> {
        let mut b = self.builder(method, path, auth);
        if let Some(body) = body {
            b = b.json(body);
        }
        let resp = b.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!(ApiFailure {
                status: status.as_u16(),
                body: serde_json::from_str(&text).unwrap_or(Value::String(text)),
            });
        }
        let mut s = resp.bytes_stream();
        let mut out = std::io::stdout().lock();
        while let Some(chunk) = s.next().await {
            out.write_all(&chunk?)?;
            out.flush()?;
        }
        Ok(())
    }
}

/// Non-2xx API response, printed as JSON with exit code mapping.
#[derive(Debug)]
pub struct ApiFailure {
    pub status: u16,
    pub body: Value,
}

impl std::fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = self
            .body
            .pointer("/error/message")
            .or_else(|| self.body.get("message"))
            .or_else(|| self.body.get("error"))
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| self.body.to_string());
        write!(f, "HTTP {}: {}", self.status, msg)
    }
}

impl std::error::Error for ApiFailure {}
