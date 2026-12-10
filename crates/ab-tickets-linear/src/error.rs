//! Adapter errors and their JSON-RPC codes.

use std::time::Duration;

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

    /// A rate limit with `data.retry_after_seconds` (rounded up).
    pub fn rate_limited(message: impl Into<String>, retry_after: Duration) -> Self {
        let mut e = Self::new(ERR_RATE_LIMITED, message);
        e.data = Some(json!({ "retry_after_seconds": ceil_secs(retry_after) }));
        e
    }

    /// Prefixes the message, keeping the code and `data`.
    pub fn context(mut self, prefix: impl AsRef<str>) -> Self {
        self.message = format!("{}{}", prefix.as_ref(), self.message);
        self
    }

    /// Whether this error must fail a whole read (listing, poll) rather than
    /// being downgraded to a per-issue omission.
    pub fn is_fatal_for_reads(&self) -> bool {
        matches!(self.code, ERR_AUTH_OR_PERMISSION | ERR_RATE_LIMITED)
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
    fn context_keeps_code_and_data() {
        let e = AdapterError::rate_limited("slow down", Duration::from_millis(4_200))
            .context("ENG-3 was created, but: ");
        assert_eq!(e.code, ERR_RATE_LIMITED);
        assert_eq!(e.retry_after_seconds(), Some(5));
        assert_eq!(e.message, "ENG-3 was created, but: slow down");
        assert!(e.is_fatal_for_reads());
        assert!(AdapterError::auth("x").is_fatal_for_reads());
        assert!(!AdapterError::upstream("x").is_fatal_for_reads());
        assert_eq!(ceil_secs(Duration::ZERO), 0);
        assert_eq!(ceil_secs(Duration::from_millis(1)), 1);
        let _ = (
            ERR_NOT_FOUND,
            ERR_INVALID_INPUT,
            ERR_UNSUPPORTED_CAPABILITY,
            ERR_UPSTREAM_ERROR,
        );
    }
}
