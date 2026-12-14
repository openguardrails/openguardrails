use std::path::PathBuf;

/// Resolve the application data directory.
///
/// An explicit, non-empty `dir` wins. Otherwise use the OS config directory
/// (`$XDG_CONFIG_HOME/ogr`, `~/.config/ogr`, or `%APPDATA%\ogr`),
/// matching Bifrost's "empty means OS-specific config dir" default.
pub fn resolve(dir: Option<&str>) -> PathBuf {
    if let Some(d) = dir.filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    if let Ok(x) = std::env::var("XDG_CONFIG_HOME")
        && !x.is_empty()
    {
        return PathBuf::from(x).join("ogr");
    }
    if cfg!(windows)
        && let Ok(a) = std::env::var("APPDATA")
    {
        return PathBuf::from(a).join("ogr");
    }
    match std::env::var("HOME") {
        Ok(h) => PathBuf::from(h).join(".config").join("ogr"),
        Err(_) => PathBuf::from(".").join("ogr-data"),
    }
}
