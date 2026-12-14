//! The device's side of the control plane: enrollment, policy sync, signing.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{Method, Request, Uri, header};
use ogr_edge_proto::{
    AgentConfig, EnrollRequest, EnrollResponse, Inventory, SignRequest, SignResponse,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::net::{Body, HttpClient};

#[derive(Clone, Serialize, Deserialize)]
pub struct Identity {
    pub gateway: String,
    pub device_id: String,
    pub device_token: String,
}

pub struct Store(pub PathBuf);

impl Store {
    pub fn identity(&self) -> anyhow::Result<Identity> {
        let p = self.0.join("identity.json");
        let s = std::fs::read(&p)
            .with_context(|| format!("reading {} (run `ogr-edge enroll` first)", p.display()))?;
        Ok(serde_json::from_slice(&s)?)
    }

    pub fn save_identity(&self, i: &Identity) -> anyhow::Result<()> {
        self.write("identity.json", &serde_json::to_vec_pretty(i)?)
    }

    /// Last policy received, so a reboot without network still enforces it.
    pub fn cached_config(&self) -> Option<AgentConfig> {
        serde_json::from_slice(&std::fs::read(self.0.join("policy.json")).ok()?).ok()
    }

    pub fn save_config(&self, c: &AgentConfig) -> anyhow::Result<()> {
        self.write("policy.json", &serde_json::to_vec_pretty(c)?)
    }

    /// Owner-only, replaced atomically: both files hold credentials.
    fn write(&self, name: &str, data: &[u8]) -> anyhow::Result<()> {
        use std::io::Write as _;
        std::fs::create_dir_all(&self.0)?;
        let tmp = self.0.join(format!(".{name}.tmp"));
        let _ = std::fs::remove_file(&tmp);
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, self.0.join(name))?;
        Ok(())
    }
}

pub fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|i| i.is_loopback())
}

/// Normalize a gateway URL; plain http only for loopback unless allowed, since
/// the device token and prompts travel over it.
pub fn gateway_url(s: &str, allow_http: bool) -> anyhow::Result<String> {
    let s = s.trim().trim_end_matches('/');
    let uri: Uri = s.parse().context("invalid gateway URL")?;
    let host = uri.host().context("gateway URL has no host")?;
    let loopback = is_loopback(host);
    match uri.scheme_str() {
        Some("https") => {}
        Some("http") if loopback || allow_http => {}
        Some("http") => bail!("refusing plain http to {host}; use https or --allow-http"),
        _ => bail!("gateway URL must start with https://"),
    }
    Ok(s.to_string())
}

pub struct Control {
    pub gateway: String,
    pub token: String,
    pub http: HttpClient,
}

impl Control {
    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> anyhow::Result<T> {
        let mut r = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.gateway))
            .header(header::CONTENT_TYPE, "application/json");
        if !self.token.is_empty() {
            r = r.header(header::AUTHORIZATION, format!("Bearer {}", self.token));
        }
        let body: Body = Full::new(Bytes::from(body.unwrap_or_default()))
            .map_err(|e| match e {})
            .boxed();
        let work = async {
            let resp = self.http.request(r.body(body)?).await?;
            let status = resp.status();
            let data = Limited::new(resp.into_body(), 64 << 20)
                .collect()
                .await
                .map_err(|e| anyhow::anyhow!(e))?
                .to_bytes();
            if !status.is_success() {
                // The message only: never echo a whole response into logs.
                let msg = serde_json::from_slice::<serde_json::Value>(&data)
                    .ok()
                    .and_then(|v| v["error"]["message"].as_str().map(String::from))
                    .unwrap_or_default();
                bail!("gateway answered {status} on {path}: {msg}");
            }
            Ok(serde_json::from_slice(&data)?)
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), work)
            .await
            .context("gateway timed out")?
    }

    pub async fn enroll(&self, token: &str) -> anyhow::Result<EnrollResponse> {
        let req = EnrollRequest {
            token: token.into(),
            hostname: hostname(),
            platform: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            agent_version: env!("CARGO_PKG_VERSION").into(),
        };
        self.call(
            Method::POST,
            "/edge/v1/enroll",
            Some(serde_json::to_vec(&req)?),
        )
        .await
    }

    pub async fn config(&self) -> anyhow::Result<AgentConfig> {
        self.call(Method::GET, "/edge/v1/config", None).await
    }

    pub async fn usage(&self) -> anyhow::Result<serde_json::Value> {
        self.call(Method::GET, "/edge/v1/usage", None).await
    }

    /// Use another of the signed-in user's keys on this device.
    pub async fn select_key(&self, id: &str) -> anyhow::Result<serde_json::Value> {
        let body = serde_json::to_vec(&serde_json::json!({ "id": id }))?;
        self.call(Method::POST, "/edge/v1/key", Some(body)).await
    }

    pub async fn report(&self, inv: &Inventory) -> anyhow::Result<()> {
        let body = serde_json::to_vec(inv)?;
        self.call::<serde_json::Value>(Method::POST, "/edge/v1/inventory", Some(body))
            .await
            .map(|_| ())
    }

    pub async fn inspect(
        &self,
        call: &ogr_edge_proto::McpInspect,
    ) -> anyhow::Result<ogr_edge_proto::McpVerdict> {
        let body = serde_json::to_vec(call)?;
        self.call(Method::POST, "/edge/v1/mcp/inspect", Some(body))
            .await
    }

    /// The models this device's key may use.
    pub async fn allowed_models(&self) -> anyhow::Result<ogr_edge_proto::AllowedModels> {
        self.call(Method::GET, "/edge/v1/models", None).await
    }

    /// Guardrails on a prompt typed into a chat app.
    pub async fn inspect_prompt(
        &self,
        p: &ogr_edge_proto::PromptInspect,
    ) -> anyhow::Result<ogr_edge_proto::PromptVerdict> {
        let body = serde_json::to_vec(p)?;
        self.call(Method::POST, "/edge/v1/inspect", Some(body))
            .await
    }

    pub async fn sign(&self, host: &str, public_key_pem: String) -> anyhow::Result<SignResponse> {
        let req = SignRequest {
            host: host.into(),
            public_key_pem,
        };
        self.call(
            Method::POST,
            "/edge/v1/sign",
            Some(serde_json::to_vec(&req)?),
        )
        .await
    }
}

pub fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

/// Whether the system trust store holds this CA.
pub fn is_trusted(ca_pem: &str) -> bool {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let Ok(ca) = CertificateDer::from_pem_slice(ca_pem.as_bytes()) else {
        return false;
    };
    rustls_native_certs::load_native_certs().certs.contains(&ca)
}

pub fn default_state_dir() -> &'static Path {
    Path::new(if cfg!(target_os = "macos") {
        "/Library/Application Support/OpenGuardrails Edge"
    } else {
        "/var/lib/ogr-edge"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_urls() {
        assert_eq!(gateway_url("https://g/x/", false).unwrap(), "https://g/x");
        assert!(gateway_url("http://127.0.0.1:8080", false).is_ok());
        assert!(gateway_url("http://localhost.evil.com", false).is_err());
        assert!(gateway_url("http://10.0.0.1", false).is_err());
        assert!(gateway_url("http://10.0.0.1", true).is_ok());
        assert!(gateway_url("ftp://g", true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn identity_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let s = Store(d.path().into());
        let i = Identity {
            gateway: "https://g".into(),
            device_id: "d".into(),
            device_token: "t".into(),
        };
        s.save_identity(&i).unwrap();
        s.save_identity(&i).unwrap();
        let m = std::fs::metadata(d.path().join("identity.json")).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        assert_eq!(s.identity().unwrap().device_token, "t");
    }
}
