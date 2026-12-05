//! `ab-forge-github`: Autobuild's first-party GitHub forge adapter.
//!
//! A standalone companion binary speaking the stdio NDJSON JSON-RPC 2.0
//! protocol (`ab-forge-protocol`) and talking to GitHub through the shared
//! `ab-github` client. Core `ab` never links this crate or any HTTP stack.
//!
//! - [`server`]—the bounded NDJSON read loop, method dispatch and the shared
//!   line writer.
//! - [`pr`]—`pr.get` and `pr.merge` (merged-first reconciliation).
//! - [`validate`]—`forge.validate`.
//! - [`watch`]—the conditional (ETag) PR watcher: session fencing
//!   ([`watch::shared`]), the per-build engine ([`watch::engine`]) and
//!   outage/rate-limit episodes ([`watch::diag`]).
//! - [`pages`]—the conditional page-chain fetcher used by the watcher.
//! - [`model`], [`ci`]—pure PR/review mapping and CI aggregation.
//! - [`config`], [`ctx`], [`error`]—configuration, session context, errors.
//!
//! See `docs/design/forge.md` §6.

pub mod ci;
pub mod config;
pub mod ctx;
pub mod error;
pub mod model;
pub mod pages;
pub mod pr;
pub mod server;
pub mod validate;
pub mod watch;

pub use server::{Deps, Output, run, run_with_limit};

/// The adapter name reported in `initialize`.
pub const ADAPTER_NAME: &str = "github";
/// The adapter version reported in `initialize` and `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
