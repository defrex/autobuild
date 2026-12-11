//! The Linear GraphQL client: one `POST` per operation, error mapping to
//! JSON-RPC codes, and the rate-limit cooldown.
//!
//! - **Auth:** `LINEAR_API_KEY`, sent as `Authorization: <key>` (Linear's
//!   personal-key convention, no `Bearer`). The key never appears in an error,
//!   diagnostic or `Debug` output: server text is sanitized and any echo of
//!   the key is redacted.
//! - **Rate limits:** a GraphQL `RATELIMITED` error (Linear answers it with
//!   HTTP 400) or HTTP 429 opens a cooldown until the latest of
//!   `X-RateLimit-Requests-Reset` / `X-RateLimit-Complexity-Reset` (epoch
//!   milliseconds), else `Retry-After`, else 60 s. While it is active every
//!   request is refused locally with `-32005` without being sent.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use ab_ticket_protocol::{ERR_NOT_FOUND, sanitize_display};
use serde_json::{Value, json};

use crate::error::AdapterError;
use crate::sys::{Clock, EnvSource};
use crate::time::{ms_system, parse_http_date_ms, system_ms};
use crate::transport::{LinearTransport, RawRequest, RawResponse};

/// Linear's GraphQL endpoint.
pub const DEFAULT_API_URL: &str = "https://api.linear.app/graphql";
/// Test seam overriding [`DEFAULT_API_URL`]. Core strips `AB_*` from adapter
/// children, so only an explicit `env` wrapper in `[tickets].command` sets it.
pub const API_URL_ENV: &str = "AB_LINEAR_API_URL";
/// The credential variable.
pub const API_KEY_ENV: &str = "LINEAR_API_KEY";
/// Cooldown when a rate-limit answer carries no usable reset.
pub const DEFAULT_COOLDOWN: Duration = Duration::from_secs(60);
/// Longest server message quoted in an error.
const MAX_MESSAGE_CHARS: usize = 300;

/// The actionable error for a missing key.
pub fn missing_key_message() -> String {
    format!(
        "{API_KEY_ENV} is not set; create a personal API key in Linear (Settings → Security & access → Personal API keys) and export {API_KEY_ENV}"
    )
}

/// A successful GraphQL answer.
#[derive(Clone, Debug)]
pub struct GqlResponse {
    /// The `data` object.
    pub data: Value,
    /// The HTTP `Date` header (server time), epoch milliseconds.
    pub date_ms: Option<i64>,
}

/// One Linear API client (per adapter session).
pub struct LinearClient {
    url: String,
    key: String,
    transport: Arc<dyn LinearTransport>,
    clock: Arc<dyn Clock>,
    cooldown: Mutex<Option<SystemTime>>,
}

impl std::fmt::Debug for LinearClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinearClient")
            .field("url", &self.url)
            .finish()
    }
}

impl LinearClient {
    /// Builds a client from the environment; `Err` (`-32004`) when the key
    /// is missing or blank.
    pub fn from_env(
        env: &dyn EnvSource,
        transport: Arc<dyn LinearTransport>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, AdapterError> {
        let key = env
            .var(API_KEY_ENV)
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| AdapterError::auth(missing_key_message()))?;
        let url = env
            .var(API_URL_ENV)
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_API_URL.to_string());
        Ok(Self {
            url,
            key,
            transport,
            clock,
            cooldown: Mutex::new(None),
        })
    }

    /// The active cooldown's end, if one is active now.
    pub fn cooldown(&self) -> Option<SystemTime> {
        let now = self.clock.now();
        self.cooldown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .filter(|until| *until > now)
    }

    pub fn now(&self) -> SystemTime {
        self.clock.now()
    }

    fn redact(&self, s: &str) -> String {
        let mut clean = sanitize_display(s);
        if !self.key.is_empty() {
            clean = clean.replace(&self.key, "<redacted>");
        }
        if clean.chars().count() > MAX_MESSAGE_CHARS {
            clean = clean.chars().take(MAX_MESSAGE_CHARS).collect::<String>() + "…";
        }
        clean
    }

    fn rate_limited(&self, op: &str, until: SystemTime) -> AdapterError {
        let now = self.clock.now();
        let left = until.duration_since(now).unwrap_or(Duration::ZERO);
        AdapterError::rate_limited(
            format!(
                "linear {op}: Linear API rate limit reached; retry after {} (epoch seconds)",
                system_ms(until).div_euclid(1000) + i64::from(system_ms(until) % 1000 != 0)
            ),
            left,
        )
    }

    fn open_cooldown(&self, resp: &RawResponse) -> SystemTime {
        let now = self.clock.now();
        let now_ms = system_ms(now);
        let resets: Vec<i64> = ["x-ratelimit-requests-reset", "x-ratelimit-complexity-reset"]
            .iter()
            .filter_map(|h| resp.header(h)?.trim().parse::<i64>().ok())
            .filter(|ms| *ms > now_ms && *ms <= now_ms + 24 * 3_600_000)
            .collect();
        let until = match resets.iter().max() {
            Some(ms) => ms_system(*ms),
            None => match resp
                .header("retry-after")
                .and_then(|v| v.trim().parse::<u64>().ok())
            {
                Some(secs) if secs > 0 => now + Duration::from_secs(secs.min(86_400)),
                _ => now + DEFAULT_COOLDOWN,
            },
        };
        let mut cd = self.cooldown.lock().unwrap_or_else(PoisonError::into_inner);
        let until = match *cd {
            Some(prev) if prev > until => prev,
            _ => until,
        };
        *cd = Some(until);
        until
    }

    /// Runs one GraphQL operation. `proceed`, when given, is consulted before
    /// sending; once it returns false the call fails without a request.
    pub fn query(
        &self,
        op: &str,
        query: &str,
        variables: Value,
        proceed: Option<&dyn Fn() -> bool>,
    ) -> Result<GqlResponse, AdapterError> {
        if let Some(until) = self.cooldown() {
            return Err(self.rate_limited(op, until));
        }
        if proceed.is_some_and(|p| !p()) {
            return Err(AdapterError::internal("cancelled"));
        }
        let body = json!({ "operationName": op, "query": query, "variables": variables });
        let req = RawRequest {
            url: self.url.clone(),
            headers: vec![
                ("Authorization".into(), self.key.clone()),
                ("Content-Type".into(), "application/json".into()),
                (
                    "User-Agent".into(),
                    format!("ab-tickets-linear/{}", crate::VERSION),
                ),
            ],
            body: body.to_string().into_bytes(),
        };
        let resp = self
            .transport
            .post(&req)
            .map_err(|e| AdapterError::upstream(format!("linear {op}: {}", self.redact(&e.0))))?;
        self.decode(op, &resp)
    }

    fn decode(&self, op: &str, resp: &RawResponse) -> Result<GqlResponse, AdapterError> {
        let date_ms = resp.header("date").and_then(parse_http_date_ms);
        let parsed: Option<Value> = serde_json::from_slice(&resp.body).ok();
        let errors: Vec<&Value> = parsed
            .as_ref()
            .and_then(|v| v.get("errors"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter(|e| e.is_object()).collect())
            .unwrap_or_default();
        let code_of = |e: &Value| {
            e.get("extensions")
                .and_then(|x| x.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase()
        };
        let msg_of = |e: &Value| {
            e.get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        if resp.status == 429 || errors.iter().any(|e| code_of(e) == "RATELIMITED") {
            let until = self.open_cooldown(resp);
            return Err(self.rate_limited(op, until));
        }
        let first = errors
            .first()
            .map(|e| (code_of(e), self.redact(&msg_of(e))));
        let described = |fallback: String| match &first {
            Some((code, msg)) if !code.is_empty() => format!("linear {op}: {msg} ({code})"),
            Some((_, msg)) if !msg.is_empty() => format!("linear {op}: {msg}"),
            _ => fallback,
        };
        if resp.status == 401
            || resp.status == 403
            || errors
                .iter()
                .any(|e| matches!(code_of(e).as_str(), "AUTHENTICATION_ERROR" | "FORBIDDEN"))
        {
            return Err(AdapterError::auth(described(format!(
                "linear {op}: HTTP {}: the API key was rejected; check {API_KEY_ENV}",
                resp.status
            ))));
        }
        if let Some((code, msg)) = &first {
            if msg.to_ascii_lowercase().contains("entity not found") {
                return Err(AdapterError::not_found(format!("linear {op}: {msg}")));
            }
            return Err(match code.as_str() {
                "INPUT_ERROR" | "BAD_USER_INPUT" | "INVALID_INPUT" => {
                    AdapterError::invalid_input(described(String::new()))
                }
                _ => AdapterError::upstream(described(String::new())),
            });
        }
        if resp.status != 200 {
            return Err(AdapterError::upstream(format!(
                "linear {op}: HTTP {}",
                resp.status
            )));
        }
        let data = parsed
            .and_then(|mut v| v.get_mut("data").map(Value::take))
            .filter(Value::is_object)
            .ok_or_else(|| {
                AdapterError::upstream(format!("linear {op}: response has no `data` object"))
            })?;
        Ok(GqlResponse { data, date_ms })
    }
}

/// Whether `e` is Linear's "entity not found".
pub fn is_not_found(e: &AdapterError) -> bool {
    e.code == ERR_NOT_FOUND
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use ab_ticket_protocol::{
        ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_RATE_LIMITED, ERR_UPSTREAM_ERROR,
    };

    use super::*;
    use crate::sys::ManualClock;
    use crate::transport::TransportError;

    const T0: u64 = 1_700_000_000;
    const KEY: &str = "lin_api_TESTKEY123";

    struct Scripted(
        Mutex<Vec<Result<RawResponse, TransportError>>>,
        Mutex<Vec<RawRequest>>,
    );

    impl LinearTransport for Scripted {
        fn post(&self, req: &RawRequest) -> Result<RawResponse, TransportError> {
            self.1.lock().unwrap().push(req.clone());
            self.0.lock().unwrap().remove(0)
        }
    }

    fn client(
        resps: Vec<Result<RawResponse, TransportError>>,
    ) -> (LinearClient, Arc<Scripted>, Arc<ManualClock>) {
        let env: HashMap<String, String> = [(API_KEY_ENV.to_string(), KEY.to_string())].into();
        let t = Arc::new(Scripted(Mutex::new(resps), Mutex::new(Vec::new())));
        let clock = Arc::new(ManualClock::at_epoch_secs(T0));
        let c = LinearClient::from_env(&env, t.clone(), clock.clone()).unwrap();
        (c, t, clock)
    }

    fn err(code: &str, msg: &str) -> Value {
        json!({ "errors": [{ "message": msg, "extensions": { "code": code } }] })
    }

    #[test]
    fn sends_key_without_bearer_and_operation_name() {
        let (c, t, _) = client(vec![Ok(RawResponse::json(
            200,
            &json!({"data": {"viewer": {}}}),
        )
        .with_header("date", "Thu, 10 Dec 2026 22:41:09 GMT"))]);
        let r = c
            .query(
                "AbViewer",
                "query AbViewer { viewer { id } }",
                json!({}),
                None,
            )
            .unwrap();
        assert!(r.data.get("viewer").is_some());
        assert!(r.date_ms.is_some());
        let req = &t.1.lock().unwrap()[0];
        assert_eq!(req.header("authorization"), Some(KEY));
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["operationName"], "AbViewer");
    }

    #[test]
    fn missing_key_is_auth() {
        let env: HashMap<String, String> = HashMap::new();
        let e = LinearClient::from_env(
            &env,
            Arc::new(Scripted(Mutex::new(vec![]), Mutex::new(vec![]))),
            Arc::new(ManualClock::at_epoch_secs(T0)),
        )
        .unwrap_err();
        assert_eq!(e.code, ERR_AUTH_OR_PERMISSION);
        assert!(e.message.contains("LINEAR_API_KEY"));
    }

    #[test]
    fn error_mapping() {
        let cases = vec![
            (RawResponse::new(401), ERR_AUTH_OR_PERMISSION),
            (
                RawResponse::json(400, &err("AUTHENTICATION_ERROR", "bad key")),
                ERR_AUTH_OR_PERMISSION,
            ),
            (
                RawResponse::json(200, &err("FORBIDDEN", "no")),
                ERR_AUTH_OR_PERMISSION,
            ),
            (
                RawResponse::json(200, &err("INPUT_ERROR", "Entity not found: Issue")),
                ERR_NOT_FOUND,
            ),
            (
                RawResponse::json(400, &err("INPUT_ERROR", "bad title")),
                ERR_INVALID_INPUT,
            ),
            (
                RawResponse::json(400, &err("QUERY_COMPLEXITY", "too complex")),
                ERR_UPSTREAM_ERROR,
            ),
            (RawResponse::new(502), ERR_UPSTREAM_ERROR),
            (
                RawResponse::new(200).with_body("not json"),
                ERR_UPSTREAM_ERROR,
            ),
        ];
        for (resp, want) in cases {
            let (c, _, _) = client(vec![Ok(resp.clone())]);
            let e = c
                .query("AbX", "query AbX { x }", json!({}), None)
                .unwrap_err();
            assert_eq!(e.code, want, "{resp:?}: {e:?}");
            assert!(!e.message.contains(KEY));
        }
        let (c, _, _) = client(vec![Err(TransportError(format!("refused {KEY}")))]);
        let e = c.query("AbX", "q", json!({}), None).unwrap_err();
        assert_eq!(e.code, ERR_UPSTREAM_ERROR);
        assert!(!e.message.contains(KEY), "{}", e.message);
    }

    #[test]
    fn rate_limit_opens_cooldown_from_reset_headers() {
        let reset_ms = (T0 + 90) * 1000 + 500;
        let resp = RawResponse::json(400, &err("RATELIMITED", "slow down"))
            .with_header("x-ratelimit-requests-reset", reset_ms.to_string())
            .with_header(
                "x-ratelimit-complexity-reset",
                ((T0 + 30) * 1000).to_string(),
            );
        let (c, t, clock) = client(vec![Ok(resp)]);
        let e = c.query("AbX", "q", json!({}), None).unwrap_err();
        assert_eq!(e.code, ERR_RATE_LIMITED);
        assert_eq!(e.retry_after_seconds(), Some(91), "90.5 s rounds up");
        // Refused locally while the cooldown lasts: no request sent.
        let e = c.query("AbX", "q", json!({}), None).unwrap_err();
        assert_eq!(e.code, ERR_RATE_LIMITED);
        assert_eq!(t.1.lock().unwrap().len(), 1);
        assert!(c.cooldown().is_some());
        clock.advance(Duration::from_secs(91));
        assert!(c.cooldown().is_none());
    }

    #[test]
    fn bare_429_uses_default_cooldown() {
        let (c, _, _) = client(vec![Ok(RawResponse::new(429))]);
        let e = c.query("AbX", "q", json!({}), None).unwrap_err();
        assert_eq!(e.code, ERR_RATE_LIMITED);
        assert_eq!(e.retry_after_seconds(), Some(60));
    }

    #[test]
    fn proceed_false_sends_nothing() {
        let (c, t, _) = client(vec![]);
        let no = || false;
        assert!(c.query("AbX", "q", json!({}), Some(&no)).is_err());
        assert!(t.1.lock().unwrap().is_empty());
    }
}
