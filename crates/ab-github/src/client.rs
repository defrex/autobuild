//! The blocking GitHub REST/GraphQL client.
//!
//! No lock is ever held across IO: the rate-limit tracker, transition queue,
//! ETag cache and credential state are each locked only briefly around pure
//! bookkeeping. The client never sleeps.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::auth::{Credential, CredentialProvider};
use crate::error::{
    ApiBaseProblem, GitHubApiError, GraphQlError, GraphQlFailure, GraphQlPathSegment, HttpError,
    InvalidRequestReason, RateLimitOrigin, RateLimitedError, UrlProblem,
};
use crate::etag::{CachedPage, EtagCache};
use crate::ratelimit::{
    Cooldown, ObserveHints, RateLimitSnapshot, RateLimitTracker, RateLimitTransition, RateScope,
};
use crate::sanitize::{
    DocUrl, GraphQlCode, GraphQlKind, RequestId, Sanitizer, Secrets, sanitize_value,
};
use crate::sys::{Clock, CommandRunner, EnvSource, ProcessEnv, SystemClock, SystemCommandRunner};
use crate::transport::{
    GitHubTransport, HttpConfig, HttpTransport, Method, RawRequest, RawResponse, TransportError,
};

/// Default REST/GraphQL API base.
pub const DEFAULT_API_BASE: &str = "https://api.github.com";
/// Environment variable overriding the API base (tests / mock servers).
pub const API_BASE_ENV: &str = "AB_GITHUB_API_BASE";
/// The REST API version sent as `X-GitHub-Api-Version`.
pub const API_VERSION: &str = "2022-11-28";
/// Default `User-Agent`; companion binaries should pass their own.
pub const DEFAULT_USER_AGENT: &str = concat!("autobuild-github/", env!("CARGO_PKG_VERSION"));
/// Hard cap on pages followed by [`GitHubClient::paginate`].
pub const MAX_PAGES: usize = 100;

const MESSAGE_CAP: usize = 512;
const DIAG_CAP: usize = 300;
const PATH_SEGMENT_CAP: usize = 256;

/// A REST request. `path_or_url` is either a `/`-relative path joined to the
/// API base, or an absolute URL that must share the API base origin.
#[derive(Clone, Debug)]
pub struct RestRequest {
    pub method: Method,
    pub path_or_url: String,
    pub query: Vec<(String, String)>,
    pub json_body: Option<Value>,
    pub if_none_match: Option<String>,
    /// Extra headers; they replace a standard header of the same name, except
    /// `Authorization`, which cannot be overridden.
    pub headers: Vec<(String, String)>,
}

impl RestRequest {
    pub fn new(method: Method, path_or_url: impl Into<String>) -> Self {
        Self {
            method,
            path_or_url: path_or_url.into(),
            query: Vec::new(),
            json_body: None,
            if_none_match: None,
            headers: Vec::new(),
        }
    }

    pub fn get(path_or_url: impl Into<String>) -> Self {
        Self::new(Method::Get, path_or_url)
    }

    pub fn query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.push((key.into(), value.into()));
        self
    }

    pub fn json(mut self, body: Value) -> Self {
        self.json_body = Some(body);
        self
    }

    pub fn if_none_match(mut self, etag: impl Into<String>) -> Self {
        self.if_none_match = Some(etag.into());
        self
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// A successful (2xx) response. `Debug` shows `etag`/`link_next` only as
/// present or absent.
#[derive(Clone, PartialEq)]
pub struct ApiResponse {
    pub status: u16,
    pub etag: Option<String>,
    /// The raw `rel="next"` URL; origin-validated before it is ever followed.
    pub link_next: Option<String>,
    pub rate_limit: RateLimitSnapshot,
    /// Decoded JSON body (`Null` for an empty body).
    pub body: Value,
}

impl fmt::Debug for ApiResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiResponse")
            .field("status", &self.status)
            .field("etag", &self.etag.as_ref().map(|_| "<present>"))
            .field("link_next", &self.link_next.as_ref().map(|_| "<present>"))
            .field("rate_limit", &self.rate_limit)
            .finish_non_exhaustive()
    }
}

/// Outcome of a (possibly conditional) REST request.
#[derive(Clone, Debug, PartialEq)]
pub enum RestOutcome {
    Modified(ApiResponse),
    NotModified { rate_limit: RateLimitSnapshot },
}

/// All items across pages.
#[derive(Clone, Debug, PartialEq)]
pub struct Paginated {
    pub items: Vec<Value>,
    /// True only if every page was `304 Not Modified`.
    pub unchanged: bool,
}

/// The result of [`GitHubClient::get_json_cached`].
#[derive(Clone, Debug, PartialEq)]
pub struct CachedGet {
    pub body: Value,
    /// The validator now cached for the URL (`None`: the 200 carried none and
    /// nothing is cached).
    pub etag: Option<String>,
    /// Served from the cache after a `304 Not Modified`.
    pub not_modified: bool,
}

type Proceed<'a> = Option<&'a dyn Fn() -> bool>;

/// A [`GitHubClient`] view with a pre-send guard; see
/// [`GitHubClient::guarded`].
#[derive(Clone, Copy)]
pub struct Guarded<'a> {
    client: &'a GitHubClient,
    proceed: Proceed<'a>,
}

impl fmt::Debug for Guarded<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guarded")
            .field("client", self.client)
            .field("guarded", &self.proceed.is_some())
            .finish()
    }
}

impl<'a> Guarded<'a> {
    pub fn client(&self) -> &'a GitHubClient {
        self.client
    }

    /// See [`GitHubClient::rest`].
    pub fn rest(&self, req: RestRequest) -> Result<RestOutcome, GitHubApiError> {
        self.client
            .rest_inner(self.proceed, &req)
            .map(|(outcome, _)| outcome)
    }

    /// See [`GitHubClient::get_json`].
    pub fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, GitHubApiError> {
        self.client
            .decode_modified(self.proceed, &RestRequest::get(path))
    }

    /// See [`GitHubClient::send_json`].
    pub fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Value,
    ) -> Result<T, GitHubApiError> {
        self.client
            .decode_modified(self.proceed, &RestRequest::new(method, path).json(body))
    }

    /// See [`GitHubClient::graphql`].
    pub fn graphql(&self, query: &str, variables: Value) -> Result<Value, GitHubApiError> {
        self.client.graphql_inner(self.proceed, query, variables)
    }

    /// See [`GitHubClient::paginate`].
    pub fn paginate(
        &self,
        path: &str,
        cache: Option<&EtagCache>,
    ) -> Result<Paginated, GitHubApiError> {
        self.client.paginate_inner(self.proceed, path, cache)
    }

    /// See [`GitHubClient::get_json_cached`].
    pub fn get_json_cached(
        &self,
        path: &str,
        cache: &EtagCache,
    ) -> Result<CachedGet, GitHubApiError> {
        self.client.get_json_cached_inner(self.proceed, path, cache)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ApiBase {
    pub(crate) base: String,
    scheme: String,
    host: String,
    port: u16,
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "http" { 80 } else { 443 }
}

pub(crate) fn parse_api_base(raw: &str) -> Result<ApiBase, ApiBaseProblem> {
    if raw
        .chars()
        .any(|c| matches!(c, '#' | '?' | '\\') || c.is_whitespace() || c.is_control())
    {
        return Err(ApiBaseProblem::ForbiddenCharacter);
    }
    let trimmed = raw.strip_suffix('/').unwrap_or(raw);
    let uri: http::Uri = trimmed.parse().map_err(|_| ApiBaseProblem::Unparseable)?;
    let scheme = uri
        .scheme_str()
        .ok_or(ApiBaseProblem::Unparseable)?
        .to_ascii_lowercase();
    let authority = uri.authority().ok_or(ApiBaseProblem::Unparseable)?;
    if authority.as_str().contains('@') {
        return Err(ApiBaseProblem::Userinfo);
    }
    if !matches!(uri.path(), "" | "/") {
        return Err(ApiBaseProblem::HasPath);
    }
    let host = authority.host().to_ascii_lowercase();
    if host.is_empty() {
        return Err(ApiBaseProblem::Unparseable);
    }
    match scheme.as_str() {
        "https" => {}
        "http" if matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]") => {}
        "http" => return Err(ApiBaseProblem::InsecureNonLoopback),
        _ => return Err(ApiBaseProblem::UnsupportedScheme),
    }
    let port = authority
        .port_u16()
        .unwrap_or_else(|| default_port(&scheme));
    Ok(ApiBase {
        base: format!("{scheme}://{}", authority.as_str().to_ascii_lowercase()),
        scheme,
        host,
        port,
    })
}

/// Percent-encodes everything except RFC 3986 unreserved characters, making
/// `s` safe as a single URL path segment or query component. Re-exported as
/// [`crate::encode_path_segment`].
pub fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Returns the `rel="next"` URL from a `Link` header.
pub fn parse_link_next(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let part = part.trim();
        let open = part.find('<')?;
        let close = part[open..].find('>')? + open;
        let url = part[open + 1..close].trim();
        let is_next = part[close + 1..].split(';').any(|param| {
            let param = param.trim();
            let Some((key, value)) = param.split_once('=') else {
                return false;
            };
            key.trim().eq_ignore_ascii_case("rel")
                && value
                    .trim()
                    .trim_matches('"')
                    .split_whitespace()
                    .any(|rel| rel.eq_ignore_ascii_case("next"))
        });
        is_next.then(|| url.to_owned())
    })
}

#[derive(Clone, Debug)]
struct Target {
    url: String,
    scope: RateScope,
}

struct Exchange {
    resp: RawResponse,
    sanitizer: Sanitizer,
    snapshot: RateLimitSnapshot,
}

/// Builder for [`GitHubClient`].
pub struct GitHubClientBuilder {
    transport: Arc<dyn GitHubTransport>,
    creds: CredentialProvider,
    api_base: Option<String>,
    user_agent: String,
    clock: Arc<dyn Clock>,
}

impl GitHubClientBuilder {
    pub fn api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = Some(base.into());
        self
    }

    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Validates the API base and builds the client. An invalid base yields
    /// `InvalidRequest` and the value is never echoed.
    pub fn build(self) -> Result<GitHubClient, GitHubApiError> {
        let raw = self.api_base.as_deref().unwrap_or(DEFAULT_API_BASE);
        let api_base = parse_api_base(raw).map_err(|p| GitHubApiError::InvalidRequest {
            reason: InvalidRequestReason::InvalidApiBase(p),
        })?;
        Ok(GitHubClient {
            transport: self.transport,
            creds: self.creds,
            tracker: Mutex::new(RateLimitTracker::new()),
            transitions: Mutex::new(Vec::new()),
            api_base,
            user_agent: self.user_agent,
            clock: self.clock,
        })
    }
}

/// Blocking, `Send + Sync` GitHub client.
pub struct GitHubClient {
    transport: Arc<dyn GitHubTransport>,
    creds: CredentialProvider,
    tracker: Mutex<RateLimitTracker>,
    transitions: Mutex<Vec<RateLimitTransition>>,
    api_base: ApiBase,
    user_agent: String,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for GitHubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubClient")
            .field("api_base", &self.api_base.base)
            .field("user_agent", &self.user_agent)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn json_message(json: Option<&Value>, body: &[u8], s: &Sanitizer) -> String {
    if let Some(message) = json.and_then(|j| j.get("message")).and_then(Value::as_str) {
        return s.text(message, MESSAGE_CAP);
    }
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.is_empty() {
        "(empty response body)".to_owned()
    } else {
        s.text(text, MESSAGE_CAP)
    }
}

/// Most `errors[]` reasons kept on an [`HttpError`].
const MAX_ERROR_DETAILS: usize = 5;

/// REST `errors[]`: each object's `message`, else `field`/`code` joined, or a bare string; empty
/// entries skipped; every value through the sanitizer.
fn error_details(json: Option<&Value>, s: &Sanitizer) -> Vec<String> {
    let Some(errors) = json.and_then(|j| j.get("errors")).and_then(Value::as_array) else {
        return Vec::new();
    };
    errors
        .iter()
        .filter_map(|e| {
            let raw = match e {
                Value::String(text) => text.clone(),
                Value::Object(_) => {
                    let text = |k: &str| {
                        e.get(k)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                    };
                    match text("message") {
                        Some(m) => m.to_owned(),
                        None => [text("field"), text("code")]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" "),
                    }
                }
                _ => return None,
            };
            let raw = raw.trim();
            (!raw.is_empty()).then(|| s.text(raw, MESSAGE_CAP))
        })
        .take(MAX_ERROR_DETAILS)
        .collect()
}

fn graphql_errors(json: Option<&Value>, s: &Sanitizer) -> Vec<GraphQlError> {
    let Some(errors) = json.and_then(|j| j.get("errors")).and_then(Value::as_array) else {
        return Vec::new();
    };
    errors
        .iter()
        .map(|e| GraphQlError {
            message: e
                .get("message")
                .and_then(Value::as_str)
                .map(|m| s.text(m, MESSAGE_CAP))
                .unwrap_or_default(),
            kind: e
                .get("type")
                .and_then(Value::as_str)
                .and_then(|k| GraphQlKind::parse(k, s)),
            code: e
                .pointer("/extensions/code")
                .and_then(Value::as_str)
                .and_then(|c| GraphQlCode::parse(c, s)),
            path: e
                .get("path")
                .and_then(Value::as_array)
                .map(|segments| {
                    segments
                        .iter()
                        .filter_map(|seg| match seg {
                            Value::String(field) => {
                                Some(GraphQlPathSegment::Field(s.text(field, PATH_SEGMENT_CAP)))
                            }
                            Value::Number(n) => n.as_u64().map(GraphQlPathSegment::Index),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect()
}

/// Raw (pre-sanitization) GraphQL `RATE_LIMITED` errors' messages.
fn raw_graphql_rate_limited(json: Option<&Value>) -> Vec<&str> {
    json.and_then(|j| j.get("errors"))
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter(|e| e.get("type").and_then(Value::as_str) == Some("RATE_LIMITED"))
                .map(|e| e.get("message").and_then(Value::as_str).unwrap_or(""))
                .collect()
        })
        .unwrap_or_default()
}

/// Classification inputs computed from the raw response before it is
/// discarded. Tainted values never affect classification, only retention.
fn raw_hints(resp: &RawResponse, json: Option<&Value>, graphql: bool) -> ObserveHints {
    let body = String::from_utf8_lossy(&resp.body).to_ascii_lowercase();
    ObserveHints {
        secondary_message: body.contains("secondary rate limit") || body.contains("abuse"),
        retry_after_present: resp.header("retry-after").is_some(),
        graphql_rate_limited: graphql && !raw_graphql_rate_limited(json).is_empty(),
    }
}

impl GitHubClient {
    pub fn builder(
        transport: Arc<dyn GitHubTransport>,
        creds: CredentialProvider,
    ) -> GitHubClientBuilder {
        GitHubClientBuilder {
            transport,
            creds,
            api_base: None,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            clock: Arc::new(SystemClock),
        }
    }

    /// A builder wired from an environment: credentials from `env` + `runner`,
    /// and the API base from `AB_GITHUB_API_BASE` when set.
    pub fn from_env(
        env: Arc<dyn EnvSource>,
        runner: Arc<dyn CommandRunner>,
        clock: Arc<dyn Clock>,
        transport: Arc<dyn GitHubTransport>,
    ) -> GitHubClientBuilder {
        let api_base = env.var(API_BASE_ENV).filter(|v| !v.trim().is_empty());
        let creds = CredentialProvider::new(env, runner, clock.clone());
        let builder = Self::builder(transport, creds).clock(clock);
        match api_base {
            Some(base) => builder.api_base(base),
            None => builder,
        }
    }

    /// Production wiring: process env, real `gh`/`git`, system clock and the
    /// `ureq` transport (honoring `HTTPS_PROXY`/`NO_PROXY`).
    pub fn from_process_env(user_agent: impl Into<String>) -> Result<Self, GitHubApiError> {
        Self::from_env(
            Arc::new(ProcessEnv),
            Arc::new(SystemCommandRunner),
            Arc::new(SystemClock),
            Arc::new(HttpTransport::new(HttpConfig::default())),
        )
        .user_agent(user_agent)
        .build()
    }

    pub fn api_base(&self) -> &str {
        &self.api_base.base
    }

    pub fn credentials(&self) -> &CredentialProvider {
        &self.creds
    }

    /// Drains queued cooldown transitions (for adapters' diagnostics).
    pub fn take_rate_limit_transitions(&self) -> Vec<RateLimitTransition> {
        std::mem::take(&mut *lock(&self.transitions))
    }

    /// The active cooldown ending latest, if any.
    pub fn rate_limit_cooldown(&self) -> Option<Cooldown> {
        let now = self.clock.now();
        lock(&self.tracker).latest_active(now)
    }

    fn same_origin(&self, uri: &http::Uri) -> bool {
        let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
            return false;
        };
        let scheme = scheme.to_ascii_lowercase();
        scheme == self.api_base.scheme
            && authority.host().eq_ignore_ascii_case(&self.api_base.host)
            && authority
                .port_u16()
                .unwrap_or_else(|| default_port(&scheme))
                == self.api_base.port
    }

    fn resolve(
        &self,
        path_or_url: &str,
        query: &[(String, String)],
    ) -> Result<Target, GitHubApiError> {
        if path_or_url
            .chars()
            .any(|c| matches!(c, '#' | '\\') || c.is_whitespace() || c.is_control())
        {
            return Err(GitHubApiError::invalid_url(UrlProblem::ForbiddenCharacter));
        }
        let (mut url, path) = if path_or_url.starts_with("//") {
            return Err(GitHubApiError::invalid_url(UrlProblem::SchemeRelative));
        } else if path_or_url.starts_with('/') {
            let path = path_or_url
                .split('?')
                .next()
                .unwrap_or(path_or_url)
                .to_owned();
            (format!("{}{}", self.api_base.base, path_or_url), path)
        } else {
            let uri: http::Uri = path_or_url
                .parse()
                .map_err(|_| GitHubApiError::invalid_url(UrlProblem::NotPathOrAbsoluteUrl))?;
            let Some(authority) = uri.authority() else {
                return Err(GitHubApiError::invalid_url(
                    UrlProblem::NotPathOrAbsoluteUrl,
                ));
            };
            if uri.scheme().is_none() {
                return Err(GitHubApiError::invalid_url(
                    UrlProblem::NotPathOrAbsoluteUrl,
                ));
            }
            if authority.as_str().contains('@') {
                return Err(GitHubApiError::invalid_url(UrlProblem::Userinfo));
            }
            if !self.same_origin(&uri) {
                return Err(GitHubApiError::invalid_url(UrlProblem::ForeignOrigin));
            }
            (path_or_url.to_owned(), uri.path().to_owned())
        };
        for (k, v) in query {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&encode_component(k));
            url.push('=');
            url.push_str(&encode_component(v));
        }
        Ok(Target {
            url,
            scope: RateScope::from_path(&path),
        })
    }

    /// Resolves a page URL and appends `per_page=100` once when absent.
    fn page_target(&self, path_or_url: &str) -> Result<Target, GitHubApiError> {
        let mut target = self.resolve(path_or_url, &[])?;
        let has_per_page = target.url.split_once('?').is_some_and(|(_, q)| {
            q.split('&')
                .any(|kv| kv.split('=').next() == Some("per_page"))
        });
        if !has_per_page {
            let sep = if target.url.contains('?') { '&' } else { '?' };
            target.url = format!("{}{sep}per_page=100", target.url);
        }
        Ok(target)
    }

    fn sanitizer(&self, used: &[String]) -> Sanitizer {
        Sanitizer::new(Secrets::new(
            used.iter().cloned().chain(self.creds.known_secrets()),
        ))
    }

    fn push_transitions(&self, transitions: Vec<RateLimitTransition>) {
        if !transitions.is_empty() {
            lock(&self.transitions).extend(transitions);
        }
    }

    /// Sweeps expired cooldowns and refuses locally during an active one.
    fn precheck(&self, scope: &RateScope) -> Result<(), GitHubApiError> {
        let now = self.clock.now();
        let (cleared, check) = {
            let mut tracker = lock(&self.tracker);
            let cleared = tracker.sweep(now);
            (cleared, tracker.check(now, scope))
        };
        self.push_transitions(cleared);
        check.map_err(|cooldown| {
            GitHubApiError::RateLimited(Box::new(RateLimitedError::local(*cooldown)))
        })
    }

    fn build_request(
        &self,
        method: Method,
        url: &str,
        cred: &Credential,
        extra: &[(String, String)],
        if_none_match: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> RawRequest {
        let mut headers: Vec<(String, String)> = vec![
            (
                "Authorization".into(),
                format!("Bearer {}", cred.token().expose_secret()),
            ),
            ("Accept".into(), "application/vnd.github+json".into()),
            ("X-GitHub-Api-Version".into(), API_VERSION.into()),
            ("User-Agent".into(), self.user_agent.clone()),
        ];
        if let Some(etag) = if_none_match {
            headers.push(("If-None-Match".into(), etag.into()));
        }
        if body.is_some() {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        for (name, value) in extra {
            if name.eq_ignore_ascii_case("authorization") {
                continue;
            }
            match headers
                .iter_mut()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
            {
                Some(existing) => existing.1 = value.clone(),
                None => headers.push((name.clone(), value.clone())),
            }
        }
        RawRequest {
            method,
            url: url.to_owned(),
            headers,
            body,
        }
    }

    /// Sends with credentials, cooldown checks, rate-limit observation and at
    /// most one 401 refresh-and-resend.
    #[allow(clippy::too_many_arguments)]
    fn exchange(
        &self,
        proceed: Proceed<'_>,
        method: Method,
        target: &Target,
        extra: &[(String, String)],
        if_none_match: Option<&str>,
        body: Option<Vec<u8>>,
        graphql: bool,
    ) -> Result<Exchange, GitHubApiError> {
        let mut cred = self.creds.current()?;
        let mut used = vec![cred.token().expose_secret().to_owned()];
        let mut retried = false;
        loop {
            // The guard runs before every send, including a 401 resend.
            if proceed.is_some_and(|ok| !ok()) {
                return Err(GitHubApiError::Cancelled);
            }
            self.precheck(&target.scope)?;
            let req = self.build_request(
                method,
                &target.url,
                &cred,
                extra,
                if_none_match,
                body.clone(),
            );
            let sent = self.transport.send(&req);
            drop(req);
            let sanitizer = self.sanitizer(&used);
            let resp = match sent {
                Ok(resp) => resp,
                Err(err) => {
                    return Err(GitHubApiError::Transport(TransportError::new(
                        err.kind(),
                        sanitizer.text(err.message(), DIAG_CAP),
                    )));
                }
            };
            let snapshot = RateLimitSnapshot::from_headers(&resp.headers, &sanitizer);
            let json: Option<Value> = serde_json::from_slice(&resp.body).ok();
            let hints = raw_hints(&resp, json.as_ref(), graphql);
            let now = self.clock.now();
            // Keep the retained snapshot consistent with the tracker's view of
            // an unrepresentable `Retry-After` (dropped, 60s fallback).
            let snapshot = snapshot.without_unusable_retry_after(now);
            let observation = lock(&self.tracker).observe(
                now,
                target.scope.clone(),
                resp.status,
                &snapshot,
                hints,
            );
            self.push_transitions(observation.transitions);
            if let Some(cooldown) = observation.limited {
                return Err(self.rate_limited(
                    cooldown,
                    &resp,
                    json.as_ref(),
                    &sanitizer,
                    snapshot,
                    graphql,
                ));
            }
            if resp.status == 401 && !retried {
                match self.creds.refresh_after_unauthorized(&cred) {
                    Ok(Some(fresh)) if fresh.token() != cred.token() => {
                        used.push(fresh.token().expose_secret().to_owned());
                        cred = fresh;
                        retried = true;
                        continue;
                    }
                    Ok(_) => {}
                    Err(err) => return Err(GitHubApiError::Auth(err)),
                }
            }
            return Ok(Exchange {
                resp,
                sanitizer,
                snapshot,
            });
        }
    }

    fn rate_limited(
        &self,
        cooldown: Cooldown,
        resp: &RawResponse,
        json: Option<&Value>,
        s: &Sanitizer,
        snapshot: RateLimitSnapshot,
        graphql: bool,
    ) -> GitHubApiError {
        let graphql_rl = if graphql {
            raw_graphql_rate_limited(json)
        } else {
            Vec::new()
        };
        let message = match graphql_rl.first() {
            Some(first) => s.text(first, MESSAGE_CAP),
            None => json_message(json, &resp.body, s),
        };
        GitHubApiError::RateLimited(Box::new(RateLimitedError {
            cooldown,
            origin: RateLimitOrigin::Response,
            status: Some(resp.status),
            message: Some(message),
            documentation_url: doc_url(json, s),
            request_id: request_id(resp, s),
            rate_limit: Some(snapshot),
            graphql_errors: if graphql_rl.is_empty() {
                Vec::new()
            } else {
                graphql_errors(json, s)
            },
        }))
    }

    fn http_error(ex: &Exchange) -> GitHubApiError {
        let json: Option<Value> = serde_json::from_slice(&ex.resp.body).ok();
        GitHubApiError::Http(Box::new(HttpError {
            status: ex.resp.status,
            message: json_message(json.as_ref(), &ex.resp.body, &ex.sanitizer),
            details: error_details(json.as_ref(), &ex.sanitizer),
            documentation_url: doc_url(json.as_ref(), &ex.sanitizer),
            request_id: request_id(&ex.resp, &ex.sanitizer),
            rate_limit: ex.snapshot.clone(),
        }))
    }

    fn decode_error(s: &Sanitizer, err: impl fmt::Display) -> GitHubApiError {
        GitHubApiError::Decode {
            message: s.text(&err.to_string(), DIAG_CAP),
        }
    }

    fn rest_target(
        &self,
        proceed: Proceed<'_>,
        method: Method,
        target: &Target,
        req: &RestRequest,
        if_none_match: Option<&str>,
    ) -> Result<(RestOutcome, Sanitizer), GitHubApiError> {
        let body = req
            .json_body
            .as_ref()
            .map(|v| serde_json::to_vec(v).expect("serde_json::Value always serializes"));
        let ex = self.exchange(
            proceed,
            method,
            target,
            &req.headers,
            if_none_match,
            body,
            false,
        )?;
        match ex.resp.status {
            304 => Ok((
                RestOutcome::NotModified {
                    rate_limit: ex.snapshot,
                },
                ex.sanitizer,
            )),
            200..=299 => {
                let body = if ex.resp.body.iter().all(u8::is_ascii_whitespace) {
                    Value::Null
                } else {
                    serde_json::from_slice(&ex.resp.body)
                        .map_err(|e| Self::decode_error(&ex.sanitizer, e))?
                };
                let response = ApiResponse {
                    status: ex.resp.status,
                    etag: ex.resp.header("etag").map(str::to_owned),
                    link_next: ex.resp.header("link").and_then(parse_link_next),
                    rate_limit: ex.snapshot,
                    body,
                };
                Ok((RestOutcome::Modified(response), ex.sanitizer))
            }
            _ => Err(Self::http_error(&ex)),
        }
    }

    fn rest_inner(
        &self,
        proceed: Proceed<'_>,
        req: &RestRequest,
    ) -> Result<(RestOutcome, Sanitizer), GitHubApiError> {
        let target = self.resolve(&req.path_or_url, &req.query)?;
        self.rest_target(
            proceed,
            req.method,
            &target,
            req,
            req.if_none_match.as_deref(),
        )
    }

    fn decode_modified<T: DeserializeOwned>(
        &self,
        proceed: Proceed<'_>,
        req: &RestRequest,
    ) -> Result<T, GitHubApiError> {
        match self.rest_inner(proceed, req)? {
            (RestOutcome::Modified(resp), s) => {
                serde_json::from_value(resp.body).map_err(|e| Self::decode_error(&s, e))
            }
            (RestOutcome::NotModified { .. }, _) => Err(GitHubApiError::Decode {
                message: "unexpected 304 Not Modified for an unconditional request".into(),
            }),
        }
    }

    /// A view of this client whose every HTTP exchange (each page, each
    /// unconditional 304 fallback, each 401 resend) first consults `proceed`;
    /// `false` fails the call with [`GitHubApiError::Cancelled`] before
    /// anything is sent. `None` never cancels.
    pub fn guarded<'a>(&'a self, proceed: Option<&'a dyn Fn() -> bool>) -> Guarded<'a> {
        Guarded {
            client: self,
            proceed,
        }
    }

    /// Sends a REST request. Non-2xx/304 responses are errors; a 304 is
    /// [`RestOutcome::NotModified`].
    pub fn rest(&self, req: RestRequest) -> Result<RestOutcome, GitHubApiError> {
        self.guarded(None).rest(req)
    }

    /// `GET path` decoded as `T`.
    pub fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, GitHubApiError> {
        self.guarded(None).get_json(path)
    }

    /// Conditional `GET` with an optional ETag.
    pub fn get_conditional(
        &self,
        path: &str,
        etag: Option<&str>,
    ) -> Result<RestOutcome, GitHubApiError> {
        let mut req = RestRequest::get(path);
        req.if_none_match = etag.map(str::to_owned);
        self.rest(req)
    }

    /// Sends a JSON body and decodes the response as `T` (an empty body
    /// decodes from `null`).
    pub fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Value,
    ) -> Result<T, GitHubApiError> {
        self.guarded(None).send_json(method, path, body)
    }

    /// POSTs a GraphQL query to `{base}/graphql` and returns `data`.
    pub fn graphql(&self, query: &str, variables: Value) -> Result<Value, GitHubApiError> {
        self.guarded(None).graphql(query, variables)
    }

    /// Follows `rel="next"` links (at most [`MAX_PAGES`]), collecting JSON
    /// array items. With a cache, every page is requested conditionally and a
    /// 304 reuses the cached page and its cached next link.
    pub fn paginate(
        &self,
        path: &str,
        cache: Option<&EtagCache>,
    ) -> Result<Paginated, GitHubApiError> {
        self.guarded(None).paginate(path, cache)
    }

    /// A conditional `GET path` through `cache` (keyed by the resolved URL):
    /// sends `If-None-Match` when an entry exists and serves a 304 from it. A
    /// 304 without an entry invalidates and refetches once unconditionally. A
    /// 200 without an `ETag` stores nothing (and evicts a stale entry).
    pub fn get_json_cached(
        &self,
        path: &str,
        cache: &EtagCache,
    ) -> Result<CachedGet, GitHubApiError> {
        self.guarded(None).get_json_cached(path, cache)
    }

    fn graphql_inner(
        &self,
        proceed: Proceed<'_>,
        query: &str,
        variables: Value,
    ) -> Result<Value, GitHubApiError> {
        let target = self.resolve("/graphql", &[])?;
        let body = serde_json::to_vec(&json!({ "query": query, "variables": variables }))
            .expect("serde_json::Value always serializes");
        let ex = self.exchange(proceed, Method::Post, &target, &[], None, Some(body), true)?;
        if !(200..300).contains(&ex.resp.status) {
            return Err(Self::http_error(&ex));
        }
        let mut json: Value = serde_json::from_slice(&ex.resp.body)
            .map_err(|e| Self::decode_error(&ex.sanitizer, e))?;
        let has_errors = json
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| !errors.is_empty());
        let data = json
            .get_mut("data")
            .map(Value::take)
            .filter(|d| !d.is_null());
        if has_errors {
            return Err(GitHubApiError::GraphQl(Box::new(GraphQlFailure {
                errors: graphql_errors(Some(&json), &ex.sanitizer),
                data: data.map(|d| sanitize_value(d, &ex.sanitizer)),
                status: ex.resp.status,
                rate_limit: ex.snapshot,
            })));
        }
        data.ok_or_else(|| GitHubApiError::Decode {
            message: "GraphQL response has neither `data` nor `errors`".into(),
        })
    }

    fn paginate_inner(
        &self,
        proceed: Proceed<'_>,
        path: &str,
        cache: Option<&EtagCache>,
    ) -> Result<Paginated, GitHubApiError> {
        let mut target = self.page_target(path)?;
        let mut items = Vec::new();
        let mut unchanged = true;
        let mut pages = 0;
        loop {
            if pages == MAX_PAGES {
                return Err(GitHubApiError::InvalidRequest {
                    reason: InvalidRequestReason::TooManyPages { limit: MAX_PAGES },
                });
            }
            pages += 1;
            let req = RestRequest::get(target.url.clone());
            let cached = cache.and_then(|c| c.get(&target.url));
            let etag = cached.as_ref().map(|p| p.etag.as_str());
            let (outcome, s) = self.rest_target(proceed, Method::Get, &target, &req, etag)?;
            let (body, next) = match (outcome, cached) {
                (RestOutcome::Modified(resp), _) => {
                    unchanged = false;
                    self.store_page(cache, &target.url, &resp);
                    (resp.body, resp.link_next)
                }
                (RestOutcome::NotModified { .. }, Some(page)) => (page.body, page.link_next),
                (RestOutcome::NotModified { .. }, None) => {
                    // A 304 we did not ask for: protocol error. Invalidate and
                    // refetch this page once, unconditionally.
                    if let Some(cache) = cache {
                        cache.remove(&target.url);
                    }
                    match self
                        .rest_target(proceed, Method::Get, &target, &req, None)?
                        .0
                    {
                        RestOutcome::Modified(resp) => {
                            unchanged = false;
                            self.store_page(cache, &target.url, &resp);
                            (resp.body, resp.link_next)
                        }
                        RestOutcome::NotModified { .. } => {
                            return Err(GitHubApiError::Decode {
                                message:
                                    "unexpected 304 Not Modified for an unconditional page request"
                                        .into(),
                            });
                        }
                    }
                }
            };
            match body {
                Value::Array(page_items) => items.extend(page_items),
                _ => {
                    return Err(Self::decode_error(&s, "expected a JSON array page"));
                }
            }
            match next {
                Some(next) => target = self.page_target(&next)?,
                None => break,
            }
        }
        Ok(Paginated { items, unchanged })
    }

    fn get_json_cached_inner(
        &self,
        proceed: Proceed<'_>,
        path: &str,
        cache: &EtagCache,
    ) -> Result<CachedGet, GitHubApiError> {
        let target = self.resolve(path, &[])?;
        let req = RestRequest::get(target.url.clone());
        let cached = cache.get(&target.url);
        let etag = cached.as_ref().map(|p| p.etag.as_str());
        let fresh = |resp: ApiResponse| {
            self.store_page(Some(cache), &target.url, &resp);
            CachedGet {
                body: resp.body,
                etag: resp.etag,
                not_modified: false,
            }
        };
        match (
            self.rest_target(proceed, Method::Get, &target, &req, etag)?
                .0,
            cached,
        ) {
            (RestOutcome::Modified(resp), _) => Ok(fresh(resp)),
            (RestOutcome::NotModified { .. }, Some(page)) => Ok(CachedGet {
                body: page.body,
                etag: Some(page.etag),
                not_modified: true,
            }),
            (RestOutcome::NotModified { .. }, None) => {
                cache.remove(&target.url);
                match self
                    .rest_target(proceed, Method::Get, &target, &req, None)?
                    .0
                {
                    RestOutcome::Modified(resp) => Ok(fresh(resp)),
                    RestOutcome::NotModified { .. } => Err(GitHubApiError::Decode {
                        message: "unexpected 304 Not Modified for an unconditional request".into(),
                    }),
                }
            }
        }
    }

    fn store_page(&self, cache: Option<&EtagCache>, url: &str, resp: &ApiResponse) {
        let Some(cache) = cache else { return };
        match &resp.etag {
            Some(etag) => cache.put(
                url,
                CachedPage {
                    etag: etag.clone(),
                    body: resp.body.clone(),
                    link_next: resp.link_next.clone(),
                },
            ),
            None => {
                cache.remove(url);
            }
        }
    }
}

fn doc_url(json: Option<&Value>, s: &Sanitizer) -> Option<DocUrl> {
    json.and_then(|j| j.get("documentation_url"))
        .and_then(Value::as_str)
        .and_then(|raw| DocUrl::parse(raw, s))
}

fn request_id(resp: &RawResponse, s: &Sanitizer) -> Option<RequestId> {
    resp.header("x-github-request-id")
        .and_then(|raw| RequestId::parse(raw.trim(), s))
}
