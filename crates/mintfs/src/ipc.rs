//! Unix-socket JSON IPC between the CLI and the daemon.
//!
//! Wire format: one JSON request per connection, newline-terminated; one
//! JSON response back. (Same shape as smfs's daemon control channel.)

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    Sync { domain: String },
    Evict { domain: String },
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DomainStatus {
    pub domain: String,
    pub pages: usize,
    pub cache_bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StatusInfo {
    pub mount_path: String,
    pub pid: u32,
    pub uptime_secs: u64,
    /// True when the default `/Volumes/mintfs` was not creatable and the
    /// daemon fell back to `/tmp/mintfs`.
    pub mountpoint_fallback: bool,
    pub cache_bytes: u64,
    pub db_path: String,
    pub domains: Vec<DomainStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusInfo>,
}

impl Response {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            status: None,
        }
    }
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            status: None,
        }
    }
}

/// State file written by the daemon once the mount is live.
#[derive(Debug, Serialize, Deserialize)]
pub struct DaemonState {
    pub mount_path: String,
    pub pid: u32,
    pub started_at: i64,
    pub mountpoint_fallback: bool,
}

/// Send one request to the daemon and read the response.
pub async fn send_request(sock: &Path, req: &Request) -> Result<Response> {
    let stream = UnixStream::connect(sock)
        .await
        .with_context(|| format!("connecting to daemon socket {}", sock.display()))?;
    let (r, mut w) = stream.into_split();
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    w.write_all(line.as_bytes()).await?;
    w.shutdown().await.ok();
    let mut reader = BufReader::new(r);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await?;
    Ok(serde_json::from_str(&resp_line)?)
}

/// Is a daemon alive behind this socket?
pub async fn daemon_alive(sock: &Path) -> bool {
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), send_request(sock, &Request::Status)).await,
        Ok(Ok(r)) if r.ok
    )
}
