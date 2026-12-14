use std::path::{Path, PathBuf};

use serde_json::Value;

/// Loaded `config.json` (schema-compatible with Bifrost's `transports/config.schema.json`).
///
/// M0 keeps the document as raw JSON; typed sections are introduced
/// milestone by milestone as each subsystem is ported.
#[derive(Debug, Clone)]
pub struct ConfigFile {
    pub path: PathBuf,
    pub raw: Value,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing {path}: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
}

impl ConfigFile {
    /// Load `<app_dir>/config.json`. A missing file is not an error: the
    /// gateway starts with zero configuration, like Bifrost.
    pub fn load(app_dir: &Path) -> Result<Option<Self>, ConfigError> {
        let path = app_dir.join("config.json");
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(ConfigError::Io { path, source }),
        };
        let raw = serde_json::from_slice(&bytes).map_err(|source| ConfigError::Parse {
            path: path.clone(),
            source,
        })?;
        Ok(Some(Self { path, raw }))
    }

    /// `server.base_path` from the config, if set.
    pub fn base_path(&self) -> Option<&str> {
        self.raw.pointer("/server/base_path")?.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_config_is_zero_config() {
        let dir = std::env::temp_dir().join(format!("ogr-test-missing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(ConfigFile::load(&dir).unwrap().is_none());
    }

    #[test]
    fn loads_base_path() {
        let dir = std::env::temp_dir().join(format!("ogr-test-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.json"),
            r#"{"server":{"base_path":"/ogr"}}"#,
        )
        .unwrap();
        let cfg = ConfigFile::load(&dir).unwrap().unwrap();
        assert_eq!(cfg.base_path(), Some("/ogr"));
    }
}
