//! Filesystem locations used by mintfs: cache directory (XDG), SQLite path,
//! daemon control files, and the default-mountpoint resolution logic.

use std::path::PathBuf;

/// Cache directory: `$XDG_CACHE_HOME/mintfs` or `~/.cache/mintfs`.
pub fn cache_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_CACHE_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("mintfs");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".cache").join("mintfs")
}

pub fn db_path() -> PathBuf {
    cache_dir().join("mintfs.db")
}

pub fn socket_path() -> PathBuf {
    cache_dir().join("daemon.sock")
}

pub fn pid_path() -> PathBuf {
    cache_dir().join("daemon.pid")
}

/// JSON state file written by the daemon once the mount is live.
pub fn state_path() -> PathBuf {
    cache_dir().join("daemon.json")
}

pub fn log_dir() -> PathBuf {
    cache_dir().join("logs")
}

pub fn log_path() -> PathBuf {
    log_dir().join("daemon.log")
}

/// The chosen mountpoint plus whether we fell back from `/Volumes/mintfs`.
#[derive(Debug, Clone)]
pub struct MountpointChoice {
    pub path: PathBuf,
    /// True when `/Volumes/mintfs` was not creatable (root-owned `/Volumes`
    /// on modern macOS) and we fell back to `/tmp/mintfs`.
    pub fallback: bool,
}

/// Resolve the default mountpoint: try `/Volumes/mintfs`, and on
/// EPERM/EACCES (or any create failure) fall back to `/tmp/mintfs`.
pub fn resolve_default_mountpoint() -> anyhow::Result<MountpointChoice> {
    let volumes = PathBuf::from("/Volumes/mintfs");
    match std::fs::create_dir(&volumes) {
        Ok(()) => {
            return Ok(MountpointChoice {
                path: volumes,
                fallback: false,
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Exists from a previous run (or created by hand with sudo).
            return Ok(MountpointChoice {
                path: volumes,
                fallback: false,
            });
        }
        Err(e) => {
            tracing::debug!(error = %e, "cannot create /Volumes/mintfs; falling back to /tmp/mintfs");
        }
    }
    let tmp = PathBuf::from("/tmp/mintfs");
    std::fs::create_dir_all(&tmp)?;
    Ok(MountpointChoice {
        path: tmp,
        fallback: true,
    })
}
