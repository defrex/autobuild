//! Shared GitHub client for Autobuild's companion adapters
//! (`ab-tickets-github`, `ab-forge-github`). Never linked into core `ab`.
//!
//! - [`repo`]: `owner/name` resolution from an override or `origin`.
//! - [`auth`]: `GITHUB_TOKEN` → `GH_TOKEN` → lazy `gh auth token`, with a 60s
//!   miss TTL and a single-flight refresh after `401 Unauthorized`.
//! - [`transport`]: the [`GitHubTransport`] seam and the blocking `ureq`
//!   [`HttpTransport`] (rustls/ring, webpki roots, no redirects).
//! - [`client`]: REST (`2022-11-28`) + GraphQL, conditional requests,
//!   `Link` pagination with an [`EtagCache`], and typed [`GitHubApiError`]s.
//! - [`ratelimit`]: primary/secondary cooldown tracking; the client never
//!   sleeps and surfaces [`RateLimitTransition`]s instead.
//!
//! Public errors and diagnostics never contain subprocess output, remote or
//! override text, `io::Error` messages, or credentials; see [`sanitize`].
//!
//! See `docs/design/forge.md` §6.1.

pub mod auth;
pub mod client;
pub mod error;
pub mod etag;
pub mod ratelimit;
pub mod repo;
pub mod sanitize;
pub mod sys;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
pub mod transport;

#[cfg(test)]
mod tests;

pub use auth::{AuthError, Credential, CredentialProvider, GhStatus, Token, TokenSource};
pub use client::encode_component as encode_path_segment;
pub use client::{
    API_BASE_ENV, API_VERSION, ApiResponse, CachedGet, DEFAULT_API_BASE, DEFAULT_USER_AGENT,
    GitHubClient, GitHubClientBuilder, Guarded, MAX_PAGES, Paginated, RestOutcome, RestRequest,
    parse_link_next,
};
pub use error::{
    ApiBaseProblem, GitHubApiError, GraphQlError, GraphQlFailure, GraphQlPathSegment, HttpError,
    InvalidRequestReason, RateLimitOrigin, RateLimitedError, UrlProblem,
};
pub use etag::{CachedPage, EtagCache};
pub use ratelimit::{
    Cooldown, CooldownCause, Observation, ObserveHints, RateLimitKind, RateLimitSnapshot,
    RateLimitTracker, RateLimitTransition, RateScope,
};
pub use repo::{
    OriginFailure, OverrideProblem, RemoteKind, RemoteRejection, RemoteSummary, RepoError,
    RepoSlug, SafeHost, parse_remote_url, resolve_repo,
};
pub use sanitize::{DocUrl, GraphQlCode, GraphQlKind, RequestId, SafeResource};
pub use sys::{
    Clock, CommandOutput, CommandRunner, EnvSource, ProcessEnv, SystemClock, SystemCommandRunner,
};
pub use transport::{
    GitHubTransport, HttpConfig, HttpTransport, Method, RawRequest, RawResponse, TransportError,
    TransportErrorKind,
};
