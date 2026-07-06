//! Vendored subset of smfs-core (https://github.com/supermemoryai/smfs, MIT).
//!
//! Only the generic, reusable pieces are kept:
//!
//! - [`vfs`] — the `FileSystem`/`File` traits, `MemFs` reference
//!   implementation, and supporting types.
//! - [`mount`] — FUSE (Linux) and NFSv3-over-localhost (macOS) mount adapters.
//!
//! Upstream's Supermemory API client, SQLite cache, sync engine, and daemon
//! modules are intentionally omitted; mintfs implements its own.

#![forbid(unsafe_code)]

pub mod mount;
pub mod vfs;

/// Crate version, exposed for diagnostics.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
