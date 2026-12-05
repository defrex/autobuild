//! Adapter errors and the `GitHubApiError` → JSON-RPC error-code mapping.

use std::time::{Duration, SystemTime};

use ab_github::{GitHubApiError, InvalidRequestReason};
use ab_ticket_protocol::{
    ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_NOT_FOUND, ERR_RATE_LIMITED,
    ERR_UNSUPPORTED_CAPABILITY, ERR_UPSTREAM_ERROR,
};
use serde_json::{Value, json};

pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL: i64 = -32603;

/// A JSON-RPC error returned by the adapter.
#[derive(Clone, Debug, PartialEq)]
pub struct AdapterError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl AdapterError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ERR_INVALID_INPUT, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ERR_NOT_FOUND, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ERR_UNSUPPORTED_CAPABILITY, message)
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::new(ERR_AUTH_OR_PERMISSION, message)
    }

    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new(ERR_UPSTREAM_ERROR, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ERR_INTERNAL, message)
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(ERR_INVALID_PARAMS, message)
    }

    /// Prefixes the message, keeping the code and `data` (including
    /// `retry_after_seconds`).
    pub fn context(mut self, prefix: impl AsRef<str>) -> Self {
        self.message = format!("{}{}", prefix.as_ref(), self.message);
        self
    }

    /// Whether this error must fail a whole `ticket.list` / `ticket.get`
    /// rather than being downgraded to a per-issue diagnostic.
    pub fn is_fatal_for_reads(&self) -> bool {
        matches!(self.code, ERR_AUTH_OR_PERMISSION | ERR_RATE_LIMITED)
    }

    /// Maps a client error. `now` computes `retry_after_seconds` for rate
    /// limits. 404/410 here means a repository-level call failed; callers that
    /// expect an item to be missing handle those statuses before mapping.
    pub fn from_github(err: &GitHubApiError, now: SystemTime) -> Self {
        let text = err.to_string();
        match err {
            GitHubApiError::RateLimited(_) => {
                let mut e = Self::new(ERR_RATE_LIMITED, text);
                if let Some(after) = err.retry_after(now) {
                    e.data = Some(json!({ "retry_after_seconds": ceil_secs(after) }));
                }
                e
            }
            GitHubApiError::Auth(_) => Self::auth(text),
            GitHubApiError::Http(h) => match h.status() {
                401 | 403 => Self::auth(text),
                422 => Self::invalid_input(text),
                404 | 410 => Self::auth(format!(
                    "repository not found or not accessible with this token ({text})"
                )),
                _ => Self::upstream(text),
            },
            GitHubApiError::InvalidRequest {
                reason: InvalidRequestReason::TooManyPages { limit },
            } => Self::upstream(format!(
                "repository has more than {} issues ({limit} pages of 100); a single listing is capped at {limit} pages: {text}",
                limit.saturating_mul(100)
            )),
            GitHubApiError::Transport(_) | GitHubApiError::Decode { .. } => Self::upstream(text),
            GitHubApiError::GraphQl(_) => Self::upstream(text),
            GitHubApiError::InvalidRequest { .. } => Self::internal(text),
            // Only the watch worker cancels, and it never reports the error.
            GitHubApiError::Cancelled => Self::internal(text),
        }
    }

    pub fn retry_after_seconds(&self) -> Option<u64> {
        self.data
            .as_ref()
            .and_then(|d| d.get("retry_after_seconds"))
            .and_then(Value::as_u64)
    }
}

/// Whole seconds, rounded up.
pub fn ceil_secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for AdapterError {}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io;
    use std::sync::Arc;

    use ab_github::testing::{FakeCommandRunner, FakeGitHubTransport, ManualClock, json_response};
    use ab_github::{
        Clock, EnvSource, GitHubClient, Method, RawResponse, TransportError, TransportErrorKind,
    };

    use super::*;

    const T0: u64 = 1_700_000_000;

    struct H {
        transport: Arc<FakeGitHubTransport>,
        clock: Arc<ManualClock>,
        client: GitHubClient,
    }

    fn harness(token: bool) -> H {
        let mut env = HashMap::new();
        if token {
            env.insert("GITHUB_TOKEN".to_string(), "test-token".to_string());
        }
        let env: Arc<dyn EnvSource> = Arc::new(env);
        let runner = Arc::new(FakeCommandRunner::new());
        runner.push_error(io::ErrorKind::NotFound, "no gh");
        let transport = Arc::new(FakeGitHubTransport::new());
        let clock = Arc::new(ManualClock::at_epoch_secs(T0));
        let client = GitHubClient::from_env(env, runner, clock.clone(), transport.clone())
            .build()
            .unwrap();
        H {
            transport,
            clock,
            client,
        }
    }

    fn map_get(h: &H, resp: RawResponse) -> AdapterError {
        h.transport.push(Method::Get, "/x", resp);
        let err = h.client.get_json::<Value>("/x").unwrap_err();
        AdapterError::from_github(&err, h.clock.now())
    }

    fn status(code: u16) -> RawResponse {
        json_response(code, json!({"message": format!("status {code}")}))
    }

    #[test]
    fn http_statuses() {
        let h = harness(true);
        for (code, want) in [
            (401, ERR_AUTH_OR_PERMISSION),
            (403, ERR_AUTH_OR_PERMISSION),
            (422, ERR_INVALID_INPUT),
            (404, ERR_AUTH_OR_PERMISSION),
            (410, ERR_AUTH_OR_PERMISSION),
            (500, ERR_UPSTREAM_ERROR),
            (502, ERR_UPSTREAM_ERROR),
            (409, ERR_UPSTREAM_ERROR),
        ] {
            let e = map_get(&h, status(code));
            assert_eq!(e.code, want, "{code}: {e:?}");
            assert_eq!(e.data, None, "{code}");
        }
        let e = map_get(&h, status(404));
        assert!(e.message.contains("repository not found or not accessible"));
    }

    #[test]
    fn rate_limits_carry_retry_after_rounded_up() {
        let h = harness(true);
        // 403 with Retry-After is a rate limit, not an auth failure.
        let e = map_get(&h, status(403).with_header("retry-after", "30"));
        assert_eq!(e.code, ERR_RATE_LIMITED);
        assert_eq!(e.retry_after_seconds(), Some(30));

        // A local refusal during the cooldown, part-way through a second.
        h.clock.advance(std::time::Duration::from_millis(10_500));
        let err = h.client.get_json::<Value>("/x").unwrap_err();
        assert!(err.is_local_refusal());
        let e = AdapterError::from_github(&err, h.clock.now());
        assert_eq!(e.code, ERR_RATE_LIMITED);
        assert_eq!(e.retry_after_seconds(), Some(20), "19.5s rounds up");
        assert_eq!(ceil_secs(std::time::Duration::from_millis(1)), 1);
        assert_eq!(ceil_secs(std::time::Duration::ZERO), 0);

        let h = harness(true);
        let e = map_get(
            &h,
            status(403)
                .with_header("x-ratelimit-remaining", "0")
                .with_header("x-ratelimit-limit", "5000")
                .with_header("x-ratelimit-reset", (T0 + 120).to_string()),
        );
        assert_eq!(e.code, ERR_RATE_LIMITED);
        assert_eq!(e.retry_after_seconds(), Some(120));
    }

    #[test]
    fn auth_transport_decode_graphql_and_invalid() {
        let h = harness(false);
        let err = h.client.get_json::<Value>("/x").unwrap_err();
        assert!(matches!(err, GitHubApiError::Auth(_)));
        assert_eq!(
            AdapterError::from_github(&err, h.clock.now()).code,
            ERR_AUTH_OR_PERMISSION
        );

        let h = harness(true);
        h.transport.push_error(
            Method::Get,
            "/x",
            TransportError::new(TransportErrorKind::Connect, "refused"),
        );
        let err = h.client.get_json::<Value>("/x").unwrap_err();
        assert!(matches!(err, GitHubApiError::Transport(_)));
        assert_eq!(
            AdapterError::from_github(&err, h.clock.now()).code,
            ERR_UPSTREAM_ERROR
        );

        h.transport.push(
            Method::Get,
            "/x",
            RawResponse::new(200).with_body("not json"),
        );
        let err = h.client.get_json::<Value>("/x").unwrap_err();
        assert!(matches!(err, GitHubApiError::Decode { .. }), "{err:?}");
        assert_eq!(
            AdapterError::from_github(&err, h.clock.now()).code,
            ERR_UPSTREAM_ERROR
        );

        h.transport.push(
            Method::Post,
            "/graphql",
            json_response(200, json!({"errors": [{"message": "boom"}]})),
        );
        let err = h.client.graphql("query { x }", json!({})).unwrap_err();
        assert!(matches!(err, GitHubApiError::GraphQl(_)));
        assert_eq!(
            AdapterError::from_github(&err, h.clock.now()).code,
            ERR_UPSTREAM_ERROR
        );

        let err = h.client.get_json::<Value>("//evil").unwrap_err();
        assert!(matches!(err, GitHubApiError::InvalidRequest { .. }));
        assert_eq!(
            AdapterError::from_github(&err, h.clock.now()).code,
            crate::error::ERR_INTERNAL
        );
    }

    #[test]
    fn too_many_pages_is_upstream_not_internal() {
        let h = harness(true);
        h.transport.respond_with(|req| {
            let next = format!("{}&n=1", req.url);
            json_response(200, json!([])).with_header("link", format!("<{next}>; rel=\"next\""))
        });
        let err = h
            .client
            .paginate("/repos/o/r/issues?state=open&per_page=100", None)
            .unwrap_err();
        assert!(matches!(
            err,
            GitHubApiError::InvalidRequest {
                reason: InvalidRequestReason::TooManyPages { .. }
            }
        ));
        let e = AdapterError::from_github(&err, h.clock.now());
        assert_eq!(e.code, ERR_UPSTREAM_ERROR);
        assert!(
            e.message.contains("more than 10000 issues"),
            "{}",
            e.message
        );
    }

    #[test]
    fn context_keeps_code_and_data() {
        let e = AdapterError {
            code: ERR_RATE_LIMITED,
            message: "slow down".into(),
            data: Some(json!({"retry_after_seconds": 5})),
        }
        .context("#3 reopened but re-close failed: ");
        assert_eq!(e.code, ERR_RATE_LIMITED);
        assert_eq!(e.retry_after_seconds(), Some(5));
        assert_eq!(e.message, "#3 reopened but re-close failed: slow down");
        assert!(e.is_fatal_for_reads());
        assert!(AdapterError::auth("x").is_fatal_for_reads());
        assert!(!AdapterError::upstream("x").is_fatal_for_reads());
    }
}
