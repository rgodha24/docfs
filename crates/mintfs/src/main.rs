//! mintfs CLI: mount / unmount / status / sync / evict, plus the hidden
//! `daemon-inner` subcommand used for detaching.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use mintfs::daemon::{self, DaemonConfig};
use mintfs::ipc::{self, DaemonState, Request};
use mintfs::paths;

#[derive(Parser, Debug)]
#[command(name = "mintfs", version, about = "Mount any Mintlify-hosted docs site as a read-only filesystem")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Mount mintfs (default: /Volumes/mintfs, falling back to /tmp/mintfs).
    Mount {
        /// Mountpoint override.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Run in the foreground instead of detaching.
        #[arg(long)]
        foreground: bool,
        /// Content cache cap in MiB (default 2048).
        #[arg(long)]
        cache_cap_mb: Option<u64>,
    },
    /// Unmount and stop the daemon.
    Unmount,
    /// Show daemon status: mountpoint, pid, uptime, domains, cache size.
    Status,
    /// Force a freshness check for a domain right now.
    Sync { domain: String },
    /// Drop all cached state for a domain.
    Evict { domain: String },
    /// Hidden: daemon body, exec'd by `mount` for detaching.
    #[command(hide = true)]
    DaemonInner {
        #[arg(long)]
        mount: PathBuf,
        #[arg(long, default_value_t = false)]
        fallback: bool,
        #[arg(long)]
        cache_cap_mb: Option<u64>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        match cli.cmd {
            Cmd::Mount {
                path,
                foreground,
                cache_cap_mb,
            } => cmd_mount(path, foreground, cache_cap_mb).await,
            Cmd::Unmount => cmd_unmount().await,
            Cmd::Status => cmd_status().await,
            Cmd::Sync { domain } => cmd_simple(Request::Sync { domain }).await,
            Cmd::Evict { domain } => cmd_evict(domain).await,
            Cmd::DaemonInner {
                mount,
                fallback,
                cache_cap_mb,
            } => cmd_daemon_inner(mount, fallback, cache_cap_mb).await,
        }
    })
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
}

/// Resolve the mountpoint: `--path` override, else /Volumes/mintfs with
/// automatic /tmp/mintfs fallback.
fn resolve_mountpoint(path: Option<PathBuf>) -> Result<(PathBuf, bool)> {
    match path {
        Some(p) => {
            std::fs::create_dir_all(&p)
                .with_context(|| format!("creating mountpoint {}", p.display()))?;
            Ok((p, false))
        }
        None => {
            let choice = paths::resolve_default_mountpoint()?;
            if choice.fallback {
                eprintln!(
                    "note: /Volumes/mintfs is not writable without sudo; using {} instead",
                    choice.path.display()
                );
            }
            Ok((choice.path, choice.fallback))
        }
    }
}

async fn cmd_mount(path: Option<PathBuf>, foreground: bool, cache_cap_mb: Option<u64>) -> Result<()> {
    let sock = paths::socket_path();
    if ipc::daemon_alive(&sock).await {
        anyhow::bail!("mintfs is already mounted (run `mintfs status` or `mintfs unmount`)");
    }
    let (mount_path, fallback) = resolve_mountpoint(path)?;
    let cache_cap = cache_cap_mb.map(|mb| mb * 1024 * 1024);

    if foreground {
        init_tracing();
        return daemon::run(DaemonConfig {
            mount_path,
            mountpoint_fallback: fallback,
            cache_cap,
        })
        .await;
    }

    // Detach: re-exec self as `daemon-inner` with stdio to the log file.
    std::fs::create_dir_all(paths::log_dir())?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::log_path())?;
    let log_err = log.try_clone()?;
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("daemon-inner")
        .arg("--mount")
        .arg(&mount_path)
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log_err);
    if fallback {
        cmd.arg("--fallback");
    }
    if let Some(mb) = cache_cap_mb {
        cmd.arg("--cache-cap-mb").arg(mb.to_string());
    }
    // Remove any stale state file so we can detect fresh readiness.
    let _ = std::fs::remove_file(paths::state_path());
    let mut child = cmd.spawn().context("spawning daemon")?;

    // Wait for readiness: the daemon writes the state file after mounting.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait()? {
            let tail = std::fs::read_to_string(paths::log_path())
                .map(|s| s.lines().rev().take(15).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            anyhow::bail!("daemon exited during startup ({status}). Last log lines:\n{tail}");
        }
        if paths::state_path().exists() && ipc::daemon_alive(&sock).await {
            println!("mintfs mounted at {}", mount_path.display());
            if fallback {
                println!("(default /Volumes/mintfs unavailable without sudo; fell back to /tmp/mintfs)");
            }
            println!("try: ls {}/mintlify.com/docs/", mount_path.display());
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!(
                "daemon did not become ready within 20s; check {}",
                paths::log_path().display()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn cmd_daemon_inner(mount: PathBuf, fallback: bool, cache_cap_mb: Option<u64>) -> Result<()> {
    // Detach from the controlling TTY so the parent shell's exit doesn't
    // HUP us (same as smfs's daemon-inner).
    #[allow(unsafe_code)]
    unsafe {
        libc::setsid();
    }
    init_tracing();
    daemon::run(DaemonConfig {
        mount_path: mount,
        mountpoint_fallback: fallback,
        cache_cap: cache_cap_mb.map(|mb| mb * 1024 * 1024),
    })
    .await
}

async fn cmd_unmount() -> Result<()> {
    let sock = paths::socket_path();
    let state: Option<DaemonState> = std::fs::read_to_string(paths::state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    match ipc::send_request(&sock, &Request::Shutdown).await {
        Ok(_) => {}
        Err(e) => {
            // No live daemon; try to clean up a stale mount anyway.
            if let Some(st) = &state {
                let _ = std::process::Command::new("/sbin/umount")
                    .arg("-f")
                    .arg(&st.mount_path)
                    .output();
            }
            anyhow::bail!("daemon not reachable ({e}); attempted stale-mount cleanup");
        }
    }

    // Wait for the daemon to exit and the mount to disappear.
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if !sock.exists() && !paths::state_path().exists() {
            println!("mintfs unmounted");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Forceful fallback.
    if let Some(st) = &state {
        let _ = std::process::Command::new("/sbin/umount")
            .arg("-f")
            .arg(&st.mount_path)
            .output();
        #[allow(unsafe_code)]
        unsafe {
            libc::kill(st.pid as i32, libc::SIGKILL);
        }
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_file(paths::state_path());
        let _ = std::fs::remove_file(paths::pid_path());
        println!("mintfs force-unmounted");
        return Ok(());
    }
    anyhow::bail!("unmount timed out and no state file was found")
}

async fn cmd_status() -> Result<()> {
    let sock = paths::socket_path();
    let resp = match ipc::send_request(&sock, &Request::Status).await {
        Ok(r) => r,
        Err(_) => {
            println!("mintfs: not mounted");
            return Ok(());
        }
    };
    let Some(s) = resp.status else {
        println!("mintfs: daemon answered without status ({})", resp.message);
        return Ok(());
    };
    println!("mountpoint : {}", s.mount_path);
    if s.mountpoint_fallback {
        println!("             (fallback: /Volumes/mintfs not writable without sudo)");
    }
    println!("pid        : {}", s.pid);
    println!("uptime     : {}s", s.uptime_secs);
    println!("cache      : {} ({} bytes)", s.db_path, s.cache_bytes);
    if s.domains.is_empty() {
        println!("domains    : (none resolved yet)");
    } else {
        println!("domains    :");
        for d in &s.domains {
            println!("  {:<40} {:>5} pages  {:>10} bytes cached", d.domain, d.pages, d.cache_bytes);
        }
    }
    Ok(())
}

async fn cmd_simple(req: Request) -> Result<()> {
    let resp = ipc::send_request(&paths::socket_path(), &req)
        .await
        .context("is the mintfs daemon running? (`mintfs mount`)")?;
    if resp.ok {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("{}", resp.message)
    }
}

async fn cmd_evict(domain: String) -> Result<()> {
    let sock = paths::socket_path();
    if ipc::daemon_alive(&sock).await {
        return cmd_simple(Request::Evict { domain }).await;
    }
    // No daemon: evict directly from the cache database.
    let db = mintfs::db::Db::open(&paths::db_path())?;
    db.evict_domain(&domain)?;
    println!("{domain}: evicted (daemon not running; cleared cache db directly)");
    Ok(())
}
