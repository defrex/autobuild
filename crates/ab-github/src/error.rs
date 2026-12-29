//! Typed GitHub API errors.
//!
//! Every retained upstream-derived value has passed the [`crate::sanitize`]
//! choke point at construction: free text is scrubbed, typed values are
//! discarded on a secret match. No foreign error type (`io::Error`,
//! `ureq::Error`, `serde_json::Error`) is retained anywhere.

use std::fmt;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::auth::AuthError;
use crate::ratelimit::{Cooldown, RateLimitSnapshot};
use crate::sanitize::{DocUrl, GraphQlCode, GraphQlKind, RequestId};
use crate::transport::TransportError;

/// A non-2xx/304 HTTP response that was not a rate limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpError {
    pub(crate) status: u16,
    pub(crate) message: String,
    /// Sanitized `errors[]` reasons (see [`Self::details`]).
    pub(crate) details: Vec<String>,
    pub(crate) documentation_url: Option<DocUrl>,
    pub(crate) request_id: Option<RequestId>,
    pub(crate) rate_limit: RateLimitSnapshot,
}

impl HttpError {
    pub fn status(&self) -> u16 {
        self.status
    }

    /// GitHub's JSON `message` (or a truncated body), sanitized.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The reasons in GitHub's JSON `errors[]` (each entry's `message`, else its `field` /
    /// `code`, or a bare string entry), sanitized, at most five. A `422`'s `message` is often
    /// only "Validation Failed"; the cause (e.g. "No commits between main and ab/x") is here.
    /// Not part of `Display`.
    pub fn details(&self) -> &[String] {
        &self.details
    }

    pub fn documentation_url(&self) -> Option<&DocUrl> {
        self.documentation_url.as_ref()
    }

    pub fn request_id(&self) -> Option<&RequestId> {
        self.request_id.as_ref()
    }

    pub fn rate_limit(&self) -> &RateLimitSnapshot {
        &self.rate_limit
    }
}

/// Whether a rate-limit error came from GitHub or from the local cooldown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateLimitOrigin {
    Response,
    LocalRefusal,
}

/// A rate-limited response, or a request refused locally during a cooldown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateLimitedError {
    pub(crate) cooldown: Cooldown,
    pub(crate) origin: RateLimitOrigin,
    pub(crate) status: Option<u16>,
    pub(crate) message: Option<String>,
    pub(crate) documentation_url: Option<DocUrl>,
    pub(crate) request_id: Option<RequestId>,
    pub(crate) rate_limit: Option<RateLimitSnapshot>,
    pub(crate) graphql_errors: Vec<GraphQlError>,
}

impl RateLimitedError {
    pub(crate) fn local(cooldown: Cooldown) -> Self {
        Self {
            rate_limit: cooldown.trigger.clone(),
            cooldown,
            origin: RateLimitOrigin::LocalRefusal,
            status: None,
            message: None,
            documentation_url: None,
            request_id: None,
            graphql_errors: Vec::new(),
        }
    }

    pub fn cooldown(&self) -> &Cooldown {
        &self.cooldown
    }

    pub fn origin(&self) -> RateLimitOrigin {
        self.origin
    }

    /// The HTTP status for a response; `None` for a local refusal.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    pub fn documentation_url(&self) -> Option<&DocUrl> {
        self.documentation_url.as_ref()
    }

    pub fn request_id(&self) -> Option<&RequestId> {
        self.request_id.as_ref()
    }

    /// This response's snapshot, or for a local refusal the snapshot that
    /// opened the cooldown (if any).
    pub fn rate_limit(&self) -> Option<&RateLimitSnapshot> {
        self.rate_limit.as_ref()
    }

    /// Non-empty only for a GraphQL `RATE_LIMITED` response.
    pub fn graphql_errors(&self) -> &[GraphQlError] {
        &self.graphql_errors
    }
}

/// One GraphQL path element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphQlPathSegment {
    /// Sanitized, capped at 256 chars.
    Field(String),
    Index(u64),
}

/// One GraphQL error with sanitized message, path, type and
/// `extensions.code`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphQlError {
    pub(crate) message: String,
    pub(crate) kind: Option<GraphQlKind>,
    pub(crate) code: Option<GraphQlCode>,
    pub(crate) path: Vec<GraphQlPathSegment>,
}

impl GraphQlError {
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The error `type` (e.g. `NOT_FOUND`), when present and safe.
    pub fn kind(&self) -> Option<&GraphQlKind> {
        self.kind.as_ref()
    }

    /// The `extensions.code` (e.g. `undefinedField` for a static schema
    /// validation error), when present and safe.
    pub fn code(&self) -> Option<&GraphQlCode> {
        self.code.as_ref()
    }

    pub fn path(&self) -> &[GraphQlPathSegment] {
        &self.path
    }
}

/// An HTTP 2xx GraphQL response carrying a non-empty `errors` array.
#[derive(Clone, PartialEq)]
pub struct GraphQlFailure {
    pub(crate) errors: Vec<GraphQlError>,
    /// Recursively sanitized partial data.
    pub(crate) data: Option<Value>,
    pub(crate) status: u16,
    pub(crate) rate_limit: RateLimitSnapshot,
}

impl GraphQlFailure {
    pub fn errors(&self) -> &[GraphQlError] {
        &self.errors
    }

    pub fn data(&self) -> Option<&Value> {
        self.data.as_ref()
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn rate_limit(&self) -> &RateLimitSnapshot {
        &self.rate_limit
    }
}

impl fmt::Debug for GraphQlFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Elided(usize);
        impl fmt::Debug for Elided {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "<elided, {} bytes>", self.0)
            }
        }
        f.debug_struct("GraphQlFailure")
            .field("errors", &self.errors)
            .field(
                "data",
                &self.data.as_ref().map(|d| Elided(d.to_string().len())),
            )
            .field("status", &self.status)
            .field("rate_limit", &self.rate_limit)
            .finish()
    }
}

/// Problems with an API base URL. The rejected value is never echoed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiBaseProblem {
    ForbiddenCharacter,
    Unparseable,
    UnsupportedScheme,
    InsecureNonLoopback,
    Userinfo,
    HasPath,
}

impl fmt::Display for ApiBaseProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ForbiddenCharacter => {
                "contains a forbidden character (`#`, `?`, `\\`, whitespace or control character)"
            }
            Self::Unparseable => "is not an absolute URL",
            Self::UnsupportedScheme => "must use https",
            Self::InsecureNonLoopback => {
                "plain http is only allowed for 127.0.0.1, localhost or [::1]"
            }
            Self::Userinfo => "must not contain userinfo",
            Self::HasPath => "must not contain a path (GitHub Enterprise is not supported)",
        })
    }
}

/// Problems with a request path, absolute URL or `Link` URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlProblem {
    ForbiddenCharacter,
    SchemeRelative,
    NotPathOrAbsoluteUrl,
    Userinfo,
    ForeignOrigin,
}

impl fmt::Display for UrlProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ForbiddenCharacter => {
                "contains a forbidden character (`#`, `\\`, whitespace or control character)"
            }
            Self::SchemeRelative => "is scheme-relative (`//host`)",
            Self::NotPathOrAbsoluteUrl => "is neither a `/`-relative path nor an absolute URL",
            Self::Userinfo => "contains userinfo",
            Self::ForeignOrigin => "does not share the API base origin",
        })
    }
}

/// Why a request was refused before sending. Static text only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidRequestReason {
    InvalidApiBase(ApiBaseProblem),
    InvalidUrl(UrlProblem),
    TooManyPages { limit: usize },
}

impl fmt::Display for InvalidRequestReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidApiBase(p) => write!(
                f,
                "invalid GitHub API base (AB_GITHUB_API_BASE): it {p}; expected `https://host` or `http://127.0.0.1:<port>`"
            ),
            Self::InvalidUrl(p) => write!(f, "request URL {p}"),
            Self::TooManyPages { limit } => write!(f, "pagination exceeded {limit} pages"),
        }
    }
}

/// Every failure the client can return.
#[derive(Clone, Debug, PartialEq)]
pub enum GitHubApiError {
    Http(Box<HttpError>),
    RateLimited(Box<RateLimitedError>),
    GraphQl(Box<GraphQlFailure>),
    Auth(AuthError),
    Transport(TransportError),
    Decode {
        message: String,
    },
    InvalidRequest {
        reason: InvalidRequestReason,
    },
    /// The caller's pre-send guard (see [`crate::Guarded`]) refused the
    /// request; nothing was sent.
    Cancelled,
}

impl GitHubApiError {
    pub(crate) fn invalid_url(problem: UrlProblem) -> Self {
        Self::InvalidRequest {
            reason: InvalidRequestReason::InvalidUrl(problem),
        }
    }

    /// The HTTP status: `Some` for `Http`, `GraphQl` and response-origin
    /// `RateLimited`; `None` for local refusals and non-HTTP failures.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http(e) => Some(e.status),
            Self::GraphQl(e) => Some(e.status),
            Self::RateLimited(e) => e.status,
            _ => None,
        }
    }

    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Http(e) => Some(&e.message),
            Self::RateLimited(e) => e.message.as_deref(),
            Self::GraphQl(e) => e.errors.first().map(|e| e.message.as_str()),
            Self::Transport(e) => Some(e.message()),
            Self::Decode { message } => Some(message),
            _ => None,
        }
    }

    /// [`HttpError::details`] for `Http`; empty otherwise.
    pub fn details(&self) -> &[String] {
        match self {
            Self::Http(e) => &e.details,
            _ => &[],
        }
    }

    pub fn rate_limit(&self) -> Option<&RateLimitSnapshot> {
        match self {
            Self::Http(e) => Some(&e.rate_limit),
            Self::RateLimited(e) => e.rate_limit.as_ref(),
            Self::GraphQl(e) => Some(&e.rate_limit),
            _ => None,
        }
    }

    pub fn request_id(&self) -> Option<&RequestId> {
        match self {
            Self::Http(e) => e.request_id.as_ref(),
            Self::RateLimited(e) => e.request_id.as_ref(),
            _ => None,
        }
    }

    pub fn documentation_url(&self) -> Option<&DocUrl> {
        match self {
            Self::Http(e) => e.documentation_url.as_ref(),
            Self::RateLimited(e) => e.documentation_url.as_ref(),
            _ => None,
        }
    }

    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::RateLimited(_))
    }

    pub fn is_local_refusal(&self) -> bool {
        matches!(self, Self::RateLimited(e) if e.origin == RateLimitOrigin::LocalRefusal)
    }

    pub fn cooldown(&self) -> Option<&Cooldown> {
        match self {
            Self::RateLimited(e) => Some(&e.cooldown),
            _ => None,
        }
    }

    /// When the request may be retried (rate limits only).
    pub fn retry_at(&self) -> Option<SystemTime> {
        self.cooldown().map(|c| c.until)
    }

    /// Time remaining until [`Self::retry_at`]; adapters map this to
    /// `retry_after_seconds`.
    pub fn retry_after(&self, now: SystemTime) -> Option<Duration> {
        self.cooldown().map(|c| c.retry_after(now))
    }

    pub fn is_not_found(&self) -> bool {
        self.status() == Some(404)
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status() == Some(401)
    }
}

impl fmt::Display for GitHubApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(e) => {
                write!(f, "GitHub API returned HTTP {}: {}", e.status, e.message)?;
                if let Some(id) = &e.request_id {
                    write!(f, " (request id {id})")?;
                }
                Ok(())
            }
            Self::RateLimited(e) => {
                match e.origin {
                    RateLimitOrigin::Response => {
                        write!(f, "rate limited by GitHub")?;
                        if let Some(status) = e.status {
                            write!(f, " (HTTP {status})")?;
                        }
                        write!(f, ": {}", e.cooldown)?;
                        if let Some(message) = &e.message {
                            write!(f, ": {message}")?;
                        }
                    }
                    RateLimitOrigin::LocalRefusal => {
                        write!(f, "request not sent; cooldown active: {}", e.cooldown)?;
                    }
                }
                Ok(())
            }
            Self::GraphQl(e) => {
                write!(f, "GitHub GraphQL error")?;
                if let Some(first) = e.errors.first() {
                    write!(f, ": {}", first.message)?;
                }
                if e.errors.len() > 1 {
                    write!(f, " (+{} more)", e.errors.len() - 1)?;
                }
                Ok(())
            }
            Self::Auth(e) => write!(f, "{e}"),
            Self::Transport(e) => {
                write!(f, "GitHub transport error ({}): {}", e.kind(), e.message())
            }
            Self::Decode { message } => write!(f, "failed to decode GitHub response: {message}"),
            Self::InvalidRequest { reason } => write!(f, "invalid GitHub request: {reason}"),
            Self::Cancelled => write!(f, "GitHub request cancelled before it was sent"),
        }
    }
}

impl std::error::Error for GitHubApiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Auth(e) => Some(e),
            _ => None,
        }
    }
}

impl From<AuthError> for GitHubApiError {
    fn from(e: AuthError) -> Self {
        Self::Auth(e)
    }
}
