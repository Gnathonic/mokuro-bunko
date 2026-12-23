//! Shared foundations of mokuro-bunko: configuration, the storage layout, user
//! roles and the OCR engine/generation registry.
//!
//! Nothing here touches the network or a database; every other crate builds on it. The
//! optional `tokio` feature adds [`mem::spawn_blocking`], the way the server's crates hand
//! work to tokio's blocking pool.

pub mod casefold_table;
pub mod config;
pub mod engines;
#[cfg(test)]
mod fold_fastpath_diff;
pub mod fold_groups;
pub mod generations;
pub mod gpu_packs;
pub mod ignorable_table;
pub mod local_names;
pub mod mem;
pub mod names;
pub mod open_retry;
pub mod presets;
pub mod reader_tree;
pub mod roles;
pub mod sidecar_names;
mod stalled;
pub mod storage;

pub use config::{Config, ConfigError, LibraryBackend};
pub use roles::{Perm, Role, has_perm};
pub use stalled::BodyStalled;
pub use storage::StorageLayout;

/// The version string reported everywhere (`generator`, update checks, `/api/version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
