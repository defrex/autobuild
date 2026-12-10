//! `ab-tickets-linear`: Autobuild's first-party Linear ticket adapter.
//!
//! A standalone companion binary speaking the stdio NDJSON JSON-RPC 2.0
//! protocol (`ab-ticket-protocol`) and talking to Linear's GraphQL API with
//! `LINEAR_API_KEY`. Core `ab` never links this crate or any HTTP stack.
//!
//! - [`server`]—the bounded NDJSON read loop and method dispatch (ported
//!   from `ab-tickets-github`).
//! - [`ops`]—the session context and `ticket.list/get/validate`.
//! - [`watch`]—hybrid full/delta polling (`watch.start`).
//! - [`search`], [`writes`], [`blockers`]—`ticket.search`, `create/update`,
//!   `add_blocker/remove_blocker`.
//! - [`mapping`], [`team`], [`status`], [`ids`]—pure issue ↔ ticket mapping,
//!   workflow-state resolution and ID parsing.
//! - [`labels`], [`users`]—label and assignee resolution.
//! - [`client`], [`transport`], [`queries`], [`complexity`]—the GraphQL
//!   client, HTTP seam, every query and the complexity estimator.
//!
//! See `docs/design/tickets.md` §6.

pub mod blockers;
pub mod client;
pub mod complexity;
pub mod config;
pub mod error;
pub mod ids;
pub mod labels;
pub mod mapping;
pub mod model;
pub mod ops;
pub mod queries;
pub mod search;
pub mod server;
pub mod status;
pub mod sys;
pub mod team;
pub mod time;
pub mod transport;
pub mod users;
pub mod watch;
pub mod writes;

pub use server::{Deps, Session, run, run_with_limit};

/// The adapter name reported in `initialize`.
pub const ADAPTER_NAME: &str = "linear";
/// The adapter version reported in `initialize` and `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The label marking an integration node (exact spelling).
pub const NODE_LABEL: &str = "node";
