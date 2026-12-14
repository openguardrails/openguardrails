//! CLI contexts (`~/.config/ogr/cli.json`): one entry per gateway, each with its
//! own credentials so a credential for one environment is never sent to another.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_URL: &str = "http://localhost:8080";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CliConfig {
    #[serde(default)]
    pub current: Option<String>,
    #[serde(default)]
    pub contexts: BTreeMap<String, GatewayContext>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GatewayContext {
    pub url: String,
    /// Virtual key (`sk-ogr-…`) used for inference and coding-agent launches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_key: Option<String>,
    /// Management credential (admin API key or dashboard session token).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_token: Option<String>,
}

pub fn path() -> PathBuf {
    if let Ok(p) = std::env::var("OGR_CLI_CONFIG") {
        return PathBuf::from(p);
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("ogr").join("cli.json")
}

impl CliConfig {
    pub fn load() -> Result<Self> {
        let p = path();
        match std::fs::read(&p) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| format!("parsing {}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
        }
    }

    pub fn save(&self) -> Result<()> {
        let p = path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &p)?;
        Ok(())
    }

    /// Resolve the active context: `--context`/`OGR_CONTEXT`, else current, else a
    /// default pointing at `OGR_URL` or localhost:8080. Env overrides apply on top.
    pub fn resolve(&self, name: Option<&str>) -> Result<(String, GatewayContext)> {
        let name = name
            .map(String::from)
            .or_else(|| self.current.clone())
            .unwrap_or_else(|| "default".into());
        let mut ctx = match self.contexts.get(&name) {
            Some(c) => c.clone(),
            None if name == "default" => GatewayContext {
                url: DEFAULT_URL.into(),
                ..Default::default()
            },
            None => anyhow::bail!("unknown context '{name}' (see `ogr context list`)"),
        };
        if let Ok(u) = std::env::var("OGR_URL")
            && !u.is_empty()
        {
            ctx.url = u;
        }
        if let Ok(k) = std::env::var("OGR_VIRTUAL_KEY")
            && !k.is_empty()
        {
            ctx.virtual_key = Some(k);
        }
        if let Ok(k) = std::env::var("OGR_MANAGEMENT_TOKEN")
            && !k.is_empty()
        {
            ctx.management_token = Some(k);
        }
        ctx.url = ctx.url.trim_end_matches('/').to_string();
        Ok((name, ctx))
    }
}
