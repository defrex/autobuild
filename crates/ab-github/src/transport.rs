//! The HTTP transport seam and the production `ureq` implementation.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// Maximum response body accepted from GitHub.
pub const MAX_BODY_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Post,
    Patch,
    Put,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A fully-built HTTP request. `Debug` redacts the `Authorization` value.
#[derive(Clone, PartialEq, Eq)]
pub struct RawRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl RawRequest {
    /// First header value with this name (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    /// The path and query of `url` (everything from the first `/` after the
    /// authority).
    pub fn path_and_query(&self) -> &str {
        let after_scheme = self.url.find("://").map(|i| i + 3).unwrap_or(0);
        match self.url[after_scheme..].find('/') {
            Some(i) => &self.url[after_scheme + i..],
            None => "/",
        }
    }
}

impl fmt::Debug for RawRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if k.eq_ignore_ascii_case("authorization") {
                    (k.as_str(), "<redacted>")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("RawRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("body_len", &self.body.as_ref().map(Vec::len))
            .finish()
    }
}

/// A raw HTTP response. Non-2xx statuses (including 304) are responses, not
/// errors. Header names are lowercased.
#[derive(Clone, PartialEq, Eq)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawResponse {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// First header value with this name (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    /// Builder: appends a header (name lowercased).
    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_ascii_lowercase(), value.into()));
        self
    }

    /// Builder: sets the body.
    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }
}

impl fmt::Debug for RawResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("RawResponse")
            .field("status", &self.status)
            .field("header_names", &names)
            .field("body_len", &self.body.len())
            .finish()
    }
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportErrorKind {
    Connect,
    Dns,
    Tls,
    Timeout,
    BodyTooLarge,
    Io,
    Other,
}

impl fmt::Display for TransportErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Connect => "connection failed",
            Self::Dns => "DNS lookup failed",
            Self::Tls => "TLS error",
            Self::Timeout => "timed out",
            Self::BodyTooLarge => "response body too large",
            Self::Io => "I/O error",
            Self::Other => "transport error",
        })
    }
}

/// A network-level failure (no HTTP response). When surfaced through
/// [`crate::GitHubApiError::Transport`] the message has been sanitized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    kind: TransportErrorKind,
    message: String,
}

impl TransportError {
    pub fn new(kind: TransportErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> TransportErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for TransportError {}

/// Sends one HTTP request. `Err` means no HTTP response was received
/// (network, DNS, TLS, timeout); every HTTP status is `Ok`.
pub trait GitHubTransport: Send + Sync {
    fn send(&self, req: &RawRequest) -> Result<RawResponse, TransportError>;
}

/// Production transport configuration.
#[derive(Clone, Copy, Debug)]
pub struct HttpConfig {
    /// Honor `HTTPS_PROXY` / `NO_PROXY` from the environment.
    pub use_env_proxy: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            use_env_proxy: true,
        }
    }
}

/// Blocking `ureq` transport over rustls (ring) with compiled-in webpki roots.
/// Redirects are never followed, so a token is never forwarded.
pub struct HttpTransport {
    agent: Agent,
}

impl fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HttpTransport")
    }
}

/// Connect timeout of every [`HttpTransport`] request.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole-request timeout of every [`HttpTransport`] request (connect, send and body read).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

impl HttpTransport {
    // ring is chosen deliberately over ureq's default aws-lc-rs: it needs no
    // cmake/C toolchain beyond `cc`, so static musl and macOS release builds
    // stay simple. rustls 0.23.48 deprecates the ring provider only to nudge
    // toward post-quantum key exchange, which ring does not implement.
    #[allow(deprecated)]
    pub fn new(config: HttpConfig) -> Self {
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .build();
        let mut builder = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .tls_config(tls);
        if !config.use_env_proxy {
            builder = builder.proxy(None);
        }
        Self {
            agent: builder.build().new_agent(),
        }
    }
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new(HttpConfig::default())
    }
}

fn map_ureq_error(err: ureq::Error) -> TransportError {
    let kind = match &err {
        ureq::Error::Timeout(_) => TransportErrorKind::Timeout,
        ureq::Error::HostNotFound => TransportErrorKind::Dns,
        ureq::Error::ConnectionFailed => TransportErrorKind::Connect,
        ureq::Error::BodyExceedsLimit(_) => TransportErrorKind::BodyTooLarge,
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::Pem(_) => {
            TransportErrorKind::Tls
        }
        ureq::Error::Io(io) => match io.kind() {
            std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected => TransportErrorKind::Connect,
            std::io::ErrorKind::TimedOut => TransportErrorKind::Timeout,
            _ => TransportErrorKind::Io,
        },
        _ => TransportErrorKind::Other,
    };
    TransportError::new(kind, err.to_string())
}

impl GitHubTransport for HttpTransport {
    fn send(&self, req: &RawRequest) -> Result<RawResponse, TransportError> {
        let mut builder = http::Request::builder()
            .method(req.method.as_str())
            .uri(req.url.as_str());
        for (k, v) in &req.headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        let result = match &req.body {
            Some(body) => builder
                .body(body.clone())
                .map_err(|e| TransportError::new(TransportErrorKind::Other, e.to_string()))
                .and_then(|r| self.agent.run(r).map_err(map_ureq_error)),
            None => builder
                .body(())
                .map_err(|e| TransportError::new(TransportErrorKind::Other, e.to_string()))
                .and_then(|r| self.agent.run(r).map_err(map_ureq_error)),
        };
        let response = result?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = response
            .into_body()
            .into_with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_vec()
            .map_err(map_ureq_error)?;
        Ok(RawResponse {
            status,
            headers,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_request_debug_redacts_authorization() {
        let req = RawRequest {
            method: Method::Get,
            url: "https://api.github.com/user".into(),
            headers: vec![
                ("Authorization".into(), "Bearer ghp_SECRET123".into()),
                ("Accept".into(), "application/vnd.github+json".into()),
            ],
            body: None,
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("ghp_SECRET123"));
        assert!(dbg.contains("<redacted>"));
        assert_eq!(req.header("authorization"), Some("Bearer ghp_SECRET123"));
        assert_eq!(req.path_and_query(), "/user");
    }

    #[test]
    fn raw_response_debug_omits_values_and_body() {
        let resp = RawResponse::new(200)
            .with_header("ETag", "\"ghp_SECRET123\"")
            .with_body("ghp_SECRET123");
        let dbg = format!("{resp:?}");
        assert!(!dbg.contains("ghp_SECRET123"));
        assert_eq!(resp.header("etag"), Some("\"ghp_SECRET123\""));
    }
}
