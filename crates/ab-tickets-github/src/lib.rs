//! `ab-tickets-github`: Autobuild's first-party GitHub Issues ticket adapter.
//!
//! A standalone companion binary speaking the stdio NDJSON JSON-RPC 2.0
//! protocol (`ab-ticket-protocol`) and talking to GitHub through the shared
//! `ab-github` client. Core `ab` never links this crate or any HTTP stack.
//!
//! - [`server`]—the bounded NDJSON read loop and method dispatch.
//! - [`ops`]—`ticket.list/get/create/update/validate`.
//! - [`mapping`]—pure issue ↔ ticket mapping and write planning.
//! - [`github`]—a typed wrapper over `GitHubClient` for one repository.
//! - [`config`], [`ids`], [`error`]—configuration, ID parsing, error codes.
//!
//! See `docs/design/tickets.md` §5.

pub mod config;
pub mod error;
pub mod github;
pub mod ids;
pub mod mapping;
pub mod ops;
pub mod server;

pub use server::{Deps, Session, run, run_with_limit};

/// The adapter name reported in `initialize`.
pub const ADAPTER_NAME: &str = "github";
/// The adapter version reported in `initialize` and `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
