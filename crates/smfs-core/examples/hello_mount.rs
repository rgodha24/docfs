//! De-risk example: mount an in-memory filesystem via the platform backend
//! (NFSv3-over-localhost on macOS) and keep it mounted until Ctrl-C.
//!
//! Usage: cargo run -p smfs-core --example hello_mount -- /tmp/hello-mnt

use std::sync::Arc;

use smfs_core::mount::{mount_fs, MountBackend, MountOpts};
use smfs_core::vfs::{FileSystem, MemFs};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let mountpoint = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/hello-mnt".to_string());
    std::fs::create_dir_all(&mountpoint)?;

    let fs = Arc::new(MemFs::new());
    // Seed a file: /hello.txt
    let (_attr, handle) = fs.create_file(1, "hello.txt", 0o644, 501, 20).await?;
    handle.write(0, b"hello from mintfs vendored smfs-core\n").await?;
    handle.flush().await?;

    let opts = MountOpts::new(mountpoint.clone().into(), MountBackend::default())
        .with_fsname("hellofs".to_string());
    let handle = mount_fs(fs, opts).await?;
    println!("mounted at {} — Ctrl-C to unmount", handle.mountpoint().display());

    tokio::signal::ctrl_c().await?;
    drop(handle);
    println!("unmounted");
    Ok(())
}
