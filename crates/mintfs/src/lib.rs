//! mintfs — a read-only lazy filesystem that mounts any Mintlify-hosted docs
//! site by its public domain.
//!
//! Built on the vendored smfs-core vfs/mount layers. See README.md for the
//! resolution protocol and architecture notes.

pub mod client;
pub mod daemon;
pub mod db;
pub mod fs;
pub mod ipc;
pub mod manifest;
pub mod names;
pub mod paths;

/// Version reported in `User-Agent` and `mintfs --version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
