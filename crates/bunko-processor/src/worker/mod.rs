//! This server's OCR worker: the local processor's session hub in a child process, so
//! the server itself never loads an OCR runtime (the GPU runtime, the models, the
//! native allocators) and gets that memory back whenever the worker exits.
//!
//! The server and its worker speak JSON lines over the worker's standard input and
//! output ([`wire`]); its standard error carries its log. The worker side is
//! [`serve_child`]: ops in, events out, with the in-process local link's semantics
//! ([`crate::local`]): archives read in place, sidecars written under the results
//! directory for the server to collect.

pub mod child;
pub mod wire;

pub use child::{ChildOptions, serve_child};

/// This build's version: a worker's `hello` says it, and a server refuses a worker of
/// another build.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
