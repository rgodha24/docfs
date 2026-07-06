//! Daemon runtime: mount, IPC server, freshness loop, clean shutdown.
//!
//! Called inline by `mintfs mount --foreground` and by the hidden
//! `daemon-inner` subcommand that `mintfs mount` re-execs itself into
//! (smfs's detach pattern: spawn self, setsid in the child, pidfile,
//! unix-socket control channel, logs under the cache dir).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::Notify;

use smfs_core::mount::{mount_fs, MountBackend, MountOpts};

use crate::client::Client;
use crate::db::Db;
use crate::fs::MintFs;
use crate::ipc::{DaemonState, DomainStatus, Request, Response, StatusInfo};
use crate::paths;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub mount_path: PathBuf,
    pub mountpoint_fallback: bool,
    pub cache_cap: Option<u64>,
}

pub async fn run(cfg: DaemonConfig) -> Result<()> {
    std::fs::create_dir_all(paths::cache_dir())?;
    std::fs::create_dir_all(&cfg.mount_path)
        .with_context(|| format!("creating mountpoint {}", cfg.mount_path.display()))?;

    // Stale-daemon guard: refuse to start when another daemon is alive.
    let sock_path = paths::socket_path();
    if sock_path.exists() {
        if crate::ipc::daemon_alive(&sock_path).await {
            anyhow::bail!("another mintfs daemon is already running (see `mintfs status`)");
        }
        let _ = std::fs::remove_file(&sock_path);
    }

    let db = Arc::new(Db::open(&paths::db_path())?);
    let client = Client::new()?;
    #[allow(unsafe_code)]
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let fs = MintFs::new(db.clone(), client, uid, gid, cfg.cache_cap);

    match fs.warm_start() {
        Ok(domains) if !domains.is_empty() => {
            tracing::info!(count = domains.len(), ?domains, "warm-started domains")
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "warm start failed; starting cold"),
    }

    std::fs::write(paths::pid_path(), std::process::id().to_string())?;

    let opts = MountOpts::new(cfg.mount_path.clone(), MountBackend::default())
        .with_fsname("mintfs".to_string())
        .with_ownership(uid, gid);
    let handle = mount_fs(fs.clone(), opts).await.context("mounting mintfs")?;
    tracing::info!(mountpoint = %cfg.mount_path.display(), "mintfs mounted");

    // State file signals readiness to the parent process.
    let state = DaemonState {
        mount_path: cfg.mount_path.display().to_string(),
        pid: std::process::id(),
        started_at: crate::db::now_epoch(),
        mountpoint_fallback: cfg.mountpoint_fallback,
    };
    std::fs::write(paths::state_path(), serde_json::to_string(&state)?)?;

    let started = Instant::now();
    let shutdown = Arc::new(Notify::new());

    // Freshness loop.
    let refresh_task = tokio::spawn(fs.clone().refresh_loop());

    // IPC server.
    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("binding {}", sock_path.display()))?;
    let ipc_fs = fs.clone();
    let ipc_db = db.clone();
    let ipc_shutdown = shutdown.clone();
    let ipc_cfg = cfg.clone();
    let ipc_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let fs = ipc_fs.clone();
            let db = ipc_db.clone();
            let shutdown = ipc_shutdown.clone();
            let cfg = ipc_cfg.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if reader.read_line(&mut line).await.is_err() {
                    return;
                }
                let resp = match serde_json::from_str::<Request>(line.trim()) {
                    Err(e) => Response::err(format!("bad request: {e}")),
                    Ok(Request::Status) => {
                        let sizes: std::collections::HashMap<String, u64> =
                            db.domain_sizes().unwrap_or_default().into_iter().collect();
                        let domains = fs
                            .resolved_domains()
                            .into_iter()
                            .map(|(domain, pages)| DomainStatus {
                                cache_bytes: sizes.get(&domain).copied().unwrap_or(0),
                                domain,
                                pages,
                            })
                            .collect();
                        Response {
                            ok: true,
                            message: String::new(),
                            status: Some(StatusInfo {
                                mount_path: cfg.mount_path.display().to_string(),
                                pid: std::process::id(),
                                uptime_secs: started.elapsed().as_secs(),
                                mountpoint_fallback: cfg.mountpoint_fallback,
                                cache_bytes: fs.cache_bytes(),
                                db_path: paths::db_path().display().to_string(),
                                domains,
                            }),
                        }
                    }
                    Ok(Request::Sync { domain }) => match fs.refresh_domain(&domain, true).await {
                        Ok(true) => Response::ok(format!("{domain}: deployment changed, tree rebuilt")),
                        Ok(false) => Response::ok(format!("{domain}: up to date")),
                        Err(e) => Response::err(e.to_string()),
                    },
                    Ok(Request::Evict { domain }) => match fs.evict_domain(&domain) {
                        Ok(()) => Response::ok(format!("{domain}: evicted")),
                        Err(e) => Response::err(e.to_string()),
                    },
                    Ok(Request::Shutdown) => {
                        shutdown.notify_one();
                        Response::ok("shutting down")
                    }
                };
                let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false}".into());
                out.push('\n');
                let _ = w.write_all(out.as_bytes()).await;
            });
        }
    });

    // Wait for a stop signal.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT"),
        _ = sigterm.recv() => tracing::info!("SIGTERM"),
        _ = shutdown.notified() => tracing::info!("shutdown via IPC"),
    }

    // Give the IPC response a moment to flush before tearing down.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    refresh_task.abort();
    ipc_task.abort();
    drop(handle); // unmounts
    let _ = std::fs::remove_file(&sock_path);
    let _ = std::fs::remove_file(paths::pid_path());
    let _ = std::fs::remove_file(paths::state_path());
    tracing::info!("mintfs daemon exited cleanly");
    Ok(())
}
