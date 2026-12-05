//! Adapter errors and the `GitHubApiError` → JSON-RPC error-code mapping.

use std::time::{Duration, SystemTime};

use ab_forge_protocol::{
    ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_NOT_FOUND, ERR_NOT_MERGEABLE, ERR_RATE_LIMITED,
    ERR_SHA_MISMATCH, ERR_UPSTREAM_ERROR,
};
use ab_github::GitHubApiError;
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

    pub fn auth(message: impl Into<String>) -> Self {
        Self::new(ERR_AUTH_OR_PERMISSION, message)
    }

    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new(ERR_UPSTREAM_ERROR, message)
    }

    pub fn not_mergeable(message: impl Into<String>) -> Self {
        Self::new(ERR_NOT_MERGEABLE, message)
    }

    /// `-32007` with `data.remote_head_sha` (read by the host).
    pub fn sha_mismatch(remote_head_sha: &str, expected: &str) -> Self {
        Self {
            code: ERR_SHA_MISMATCH,
            message: format!(
                "remote PR head {remote_head_sha} does not match the verified head {expected}; push the verified commit (or pull and re-verify)"
            ),
            data: Some(json!({ "remote_head_sha": remote_head_sha })),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ERR_INTERNAL, message)
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(ERR_INVALID_PARAMS, message)
    }

    /// Maps a client error (forge.md §4.2). Messages come only from the
    /// sanitized `Display`; bodies and env values are never echoed.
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
                404 | 410 => Self::not_found(text),
                422 => Self::invalid_input(text),
                _ => Self::upstream(text),
            },
            GitHubApiError::Transport(_)
            | GitHubApiError::Decode { .. }
            | GitHubApiError::GraphQl(_) => Self::upstream(text),
            // Refused locally before sending (incl. a pre-send guard): internal.
            GitHubApiError::InvalidRequest { .. } | GitHubApiError::Cancelled => {
                Self::internal(text)
            }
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
    use super::*;

    #[test]
    fn sha_mismatch_carries_remote_head() {
        let e = AdapterError::sha_mismatch("bbb", "aaa");
        assert_eq!(e.code, ERR_SHA_MISMATCH);
        assert_eq!(e.data, Some(json!({"remote_head_sha": "bbb"})));
        assert_eq!(ceil_secs(Duration::from_millis(1500)), 2);
        assert_eq!(ceil_secs(Duration::ZERO), 0);
    }

    #[test]
    fn cancelled_maps_to_internal() {
        let e = AdapterError::from_github(&GitHubApiError::Cancelled, SystemTime::UNIX_EPOCH);
        assert_eq!(e.code, ERR_INTERNAL);
        assert_eq!(e.data, None);
    }
}
