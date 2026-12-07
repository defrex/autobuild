//! `ab-tickets-github`: Autobuild's first-party GitHub Issues ticket adapter.
//!
//! A standalone companion binary speaking the stdio NDJSON JSON-RPC 2.0
//! protocol (`ab-ticket-protocol`) and talking to GitHub through the shared
//! `ab-github` client. Core `ab` never links this crate or any HTTP stack.
//!
//! - [`server`]—the bounded NDJSON read loop and method dispatch.
//! - [`ops`]—the session context and `ticket.list/get/validate`.
//! - [`watch`]—the conditional-polling watch engine (`watch.start`).
//! - [`search`]—`ticket.search` over the Issue Search API.
//! - [`writes`]—`ticket.create/update` (validation phase, then write phase).
//! - [`blockers`]—`ticket.add_blocker/remove_blocker`.
//! - [`relations`]—blocker/parent hydration and integration-tree checks.
//! - [`assignees`]—`me` resolution, assignability and diagnostics.
//! - [`mapping`]—pure issue ↔ ticket mapping and write planning.
//! - [`priority`], [`tree`], [`refs`]—pure priority, node and reference models.
//! - [`github`]—a typed wrapper over `GitHubClient` for one repository.
//! - [`config`], [`ids`], [`error`]—configuration, ID parsing, error codes.
//!
//! See `docs/design/tickets.md` §5.

pub mod assignees;
pub mod blockers;
pub mod config;
pub mod error;
pub mod github;
pub mod ids;
pub mod mapping;
pub mod ops;
pub mod priority;
pub mod refs;
pub mod relations;
pub mod search;
pub mod server;
pub mod tree;
pub mod watch;
pub mod writes;

pub use server::{Deps, Session, run, run_with_limit};

/// The adapter name reported in `initialize`.
pub const ADAPTER_NAME: &str = "github";
/// The adapter version reported in `initialize` and `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
