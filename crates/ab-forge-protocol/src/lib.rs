//! Wire protocol for Autobuild out-of-process forge adapters (`docs/design/forge.md` §4).
//!
//! The transport (JSON-RPC 2.0 over stdio NDJSON, 64 MiB line cap, envelope types and codec) is
//! shared with ticket adapters and re-exported from [`ab_ticket_protocol`] so there is exactly one
//! codec. This crate adds the forge-specific methods, payloads, events and error codes.
//!
//! Every payload decodes leniently: unknown fields are ignored (never `deny_unknown_fields`) and
//! optional / collection fields default when omitted, so adapters can evolve additively.

use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use ab_ticket_protocol::{
    DiagnosticLevel, ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_NOT_FOUND, ERR_RATE_LIMITED,
    ERR_UNSUPPORTED_CAPABILITY, ERR_UPSTREAM_ERROR, EmptyParams, EventDiagnosticParams,
    IncomingMessage, JSONRPC_VERSION, JsonRpcError, JsonRpcId, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse, MAX_NDJSON_LINE_BYTES, ProtocolError, ShutdownResult, WatchStartResult,
    WatchStopResult, decode_incoming_line, decode_request_line, encode_ndjson_line,
};

pub const PROTOCOL_VERSION: u32 = 1;

/// How long the host waits for a `pr.merge` response (`docs/design/forge.md` §4.5).
///
/// The clock starts when the host begins the `pr.merge` call (request serialization and write
/// included), after the `initialize` handshake. An adapter must answer or fail within this
/// budget; a host that hears nothing reports that the merge *may have landed* rather than
/// failing it. Every other method uses the host's session default.
pub const PR_MERGE_TIMEOUT: Duration = Duration::from_secs(420);

/// The remote PR head does not match the verified `head_sha` passed to `pr.merge`.
pub const ERR_SHA_MISMATCH: i64 = -32007;
/// The PR cannot be merged (conflicts, failing required checks, missing reviews).
pub const ERR_NOT_MERGEABLE: i64 = -32008;

/// Symbolic name of a forge error code (shared codes delegate to the ticket protocol).
pub fn error_code_name(code: i64) -> &'static str {
    match code {
        ERR_SHA_MISMATCH => "sha_mismatch",
        ERR_NOT_MERGEABLE => "not_mergeable",
        other => ab_ticket_protocol::error_code_name(other),
    }
}

pub const METHOD_INITIALIZE: &str = "initialize";
pub const METHOD_WATCH_START: &str = "watch.start";
pub const METHOD_WATCH_SET_TRACKED: &str = "watch.set_tracked";
pub const METHOD_WATCH_STOP: &str = "watch.stop";
pub const METHOD_PR_GET: &str = "pr.get";
pub const METHOD_PR_MERGE: &str = "pr.merge";
/// Optional (`capabilities.create_pr`): open a PR, or report the open one for `head -> base`.
pub const METHOD_PR_CREATE: &str = "pr.create";
pub const METHOD_FORGE_VALIDATE: &str = "forge.validate";
pub const METHOD_SHUTDOWN: &str = "shutdown";

pub const EVENT_PR_UPDATED: &str = "event.pr_updated";
pub const EVENT_CI_STATUS: &str = "event.ci_status";
pub const EVENT_PR_REVIEW: &str = "event.pr_review";
pub const EVENT_PR_MERGED: &str = "event.pr_merged";
pub const EVENT_PR_CLOSED: &str = "event.pr_closed";
pub const EVENT_DIAGNOSTIC: &str = "event.diagnostic";

// --- Handshake ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForgeCapabilities {
    pub watch: bool,
    pub merge: bool,
    pub validate: bool,
    /// Optional `pr.create` support. Additive: absent decodes as `false`, so hosts must gate
    /// `pr.create` on it.
    pub create_pr: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForgeAdapterConfig {
    pub repo: Option<String>,
    pub merge_method: String,
    pub auto_merge: bool,
    pub delete_branch_on_merge: bool,
    pub ignore_bot_comments: bool,
}

impl Default for ForgeAdapterConfig {
    fn default() -> Self {
        Self {
            repo: None,
            merge_method: "auto".to_string(),
            auto_merge: false,
            delete_branch_on_merge: true,
            ignore_bot_comments: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForgeInitConfig {
    pub merge_policy: String,
    pub poll_interval_seconds: u64,
    pub adapter: ForgeAdapterConfig,
}

impl Default for ForgeInitConfig {
    fn default() -> Self {
        Self {
            merge_policy: "director".to_string(),
            poll_interval_seconds: 30,
            adapter: ForgeAdapterConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InitializeParams {
    pub protocol_version: u32,
    pub repo_root: String,
    pub base_branch: String,
    pub config: ForgeInitConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub name: String,
    pub version: String,
    pub capabilities: ForgeCapabilities,
    pub warnings: Vec<String>,
}

// --- Watch ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackedBuild {
    pub build_id: String,
    pub slug: String,
    pub branch: String,
    pub target_branch: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchStartParams {
    pub tracked: Vec<TrackedBuild>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchSetTrackedParams {
    pub tracked: Vec<TrackedBuild>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchSetTrackedResult {
    pub tracked_count: u64,
}

// --- Pull requests ---

/// PR state. Unknown values decode to [`PrState::Unknown`], which the host treats as "do not
/// update the cached `pr_state`".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrState {
    Draft,
    Open,
    Merged,
    Closed,
    #[default]
    #[serde(other)]
    Unknown,
}

impl PrState {
    /// The Board `pr_state` value, or `None` for [`PrState::Unknown`].
    pub fn as_board_state(&self) -> Option<&'static str> {
        match self {
            Self::Draft => Some("draft"),
            Self::Open => Some("open"),
            Self::Merged => Some("merged"),
            Self::Closed => Some("closed"),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WirePullRequest {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: PrState,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: String,
    pub mergeable: Option<bool>,
    pub merged: bool,
    pub merge_commit_sha: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrGetParams {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub include_merge_status: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrGetResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_status: Option<MergeStatus>,
    pub pr: Option<WirePullRequest>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrMergeParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_head_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_base_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    pub head_sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_merge: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete_branch: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrMergeStatus {
    Merged,
    Queued,
    AlreadyMerged,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrMergeResult {
    pub status: PrMergeStatus,
    pub head_sha: Option<String>,
    pub merge_commit_sha: Option<String>,
    pub message: Option<String>,
    pub diagnostics: Vec<String>,
}

/// `pr.create` parameters. `head` is a branch in the configured repository (no `owner:` fork
/// prefix); `base` is the target branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrCreateParams {
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// `pr.create` result. `existing` is `true` when an open PR for `head -> base` already existed
/// and was returned unchanged (its title, body and draft state are not updated).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrCreateResult {
    pub number: u64,
    pub url: String,
    pub head_sha: String,
    pub state: PrState,
    pub existing: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForgeValidateResult {
    pub ok: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

// --- Events ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EventPrUpdated {
    pub build_id: Option<String>,
    pub branch: String,
    pub pr: WirePullRequest,
    pub changes: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CiState {
    Pending,
    Passed,
    Failed,
    #[default]
    #[serde(other)]
    Unknown,
}

impl CiState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FailedCheck {
    pub name: String,
    pub url: Option<String>,
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EventCiStatus {
    pub build_id: Option<String>,
    pub branch: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub head_sha: String,
    pub state: CiState,
    pub summary: String,
    pub failed_checks: Vec<FailedCheck>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewKind {
    #[default]
    Review,
    Comment,
    #[serde(other)]
    Unknown,
}

impl ReviewKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Comment => "comment",
            Self::Unknown => "activity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
    #[serde(other)]
    Unknown,
}

impl ReviewState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes requested",
            Self::Commented => "commented",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EventPrReview {
    pub build_id: Option<String>,
    pub branch: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub event_id: String,
    pub kind: ReviewKind,
    pub state: Option<ReviewState>,
    pub author: String,
    pub author_is_bot: bool,
    /// The body carries the Autobuild agent attribution on its first line
    /// (`docs/design/forge.md` §7.1). Additive: absent decodes as `false`.
    /// Hosts record such events without posting or waking anyone.
    pub agent_authored: bool,
    pub body_excerpt: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EventPrMerged {
    pub head_sha: Option<String>,
    pub build_id: Option<String>,
    pub branch: String,
    pub target_branch: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub merge_commit_sha: Option<String>,
    pub merged_by: Option<String>,
    pub merged_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EventPrClosed {
    pub build_id: Option<String>,
    pub branch: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub closed_by: Option<String>,
    pub closed_at: Option<String>,
}

/// `event.diagnostic` reuses the ticket protocol's shape (`{level, code, message}`).
pub type EventDiagnostic = EventDiagnosticParams;

/// A decoded forge push notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeEvent {
    PrUpdated(Box<EventPrUpdated>),
    CiStatus(EventCiStatus),
    PrReview(EventPrReview),
    PrMerged(EventPrMerged),
    PrClosed(EventPrClosed),
    Diagnostic(EventDiagnostic),
}

fn decode_params<T: serde::de::DeserializeOwned>(
    notif: &JsonRpcNotification,
) -> Result<T, ProtocolError> {
    serde_json::from_value(notif.params.clone())
        .map_err(|e| ProtocolError::Deserialize(e.to_string()))
}

impl ForgeEvent {
    /// Decodes a notification. Unknown methods yield [`ProtocolError::UnknownEventMethod`]; the
    /// host logs them (deduplicated) and keeps going.
    pub fn from_notification(notif: &JsonRpcNotification) -> Result<Self, ProtocolError> {
        match notif.method.as_str() {
            EVENT_PR_UPDATED => Ok(Self::PrUpdated(Box::new(decode_params(notif)?))),
            EVENT_CI_STATUS => Ok(Self::CiStatus(decode_params(notif)?)),
            EVENT_PR_REVIEW => Ok(Self::PrReview(decode_params(notif)?)),
            EVENT_PR_MERGED => Ok(Self::PrMerged(decode_params(notif)?)),
            EVENT_PR_CLOSED => Ok(Self::PrClosed(decode_params(notif)?)),
            EVENT_DIAGNOSTIC => Ok(Self::Diagnostic(decode_params(notif)?)),
            other => Err(ProtocolError::UnknownEventMethod(other.to_string())),
        }
    }

    /// The JSON-RPC method this event was decoded from.
    pub fn method(&self) -> &'static str {
        match self {
            Self::PrUpdated(_) => EVENT_PR_UPDATED,
            Self::CiStatus(_) => EVENT_CI_STATUS,
            Self::PrReview(_) => EVENT_PR_REVIEW,
            Self::PrMerged(_) => EVENT_PR_MERGED,
            Self::PrClosed(_) => EVENT_PR_CLOSED,
            Self::Diagnostic(_) => EVENT_DIAGNOSTIC,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeStatus {
    pub head_sha: String,
    pub ci: MergeCiStatus,
    pub human_changes_requested: bool,
    pub auto_merge_enabled: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeCiStatus {
    None,
    Pending,
    Passed,
    Failed,
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_pr() -> WirePullRequest {
        WirePullRequest {
            number: 42,
            url: "https://github.com/o/r/pull/42".to_string(),
            title: "Add forge".to_string(),
            state: PrState::Open,
            head_branch: "ab/add-forge".to_string(),
            base_branch: "main-v2".to_string(),
            head_sha: "abc123".to_string(),
            mergeable: Some(true),
            merged: false,
            merge_commit_sha: None,
            updated_at: Some("2026-12-05T15:00:00Z".to_string()),
        }
    }

    fn round_trip_request<P>(method: &str, params: &P)
    where
        P: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let req = JsonRpcRequest::new(JsonRpcId::Number(7), method, params).unwrap();
        let line = encode_ndjson_line(&req).unwrap();
        let decoded = decode_request_line(&line).unwrap();
        assert_eq!(decoded.method, method);
        let back: P = decoded.parse_params().unwrap();
        assert_eq!(&back, params);
    }

    fn round_trip_result<R>(result: &R)
    where
        R: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let resp = JsonRpcResponse::ok(JsonRpcId::Number(3), result).unwrap();
        let line = encode_ndjson_line(&resp).unwrap();
        match decode_incoming_line(&line).unwrap() {
            IncomingMessage::Response(r) => {
                let back: R = serde_json::from_value(r.result.unwrap()).unwrap();
                assert_eq!(&back, result);
            }
            other => panic!("expected response, got {other:?}"),
        }
    }

    fn round_trip_event(method: &str, params: serde_json::Value) -> ForgeEvent {
        let notif = JsonRpcNotification::new(method, &params).unwrap();
        let line = encode_ndjson_line(&notif).unwrap();
        match decode_incoming_line(&line).unwrap() {
            IncomingMessage::Notification(n) => {
                let ev = ForgeEvent::from_notification(&n).unwrap();
                assert_eq!(ev.method(), method);
                ev
            }
            other => panic!("expected notification, got {other:?}"),
        }
    }

    #[test]
    fn round_trip_every_rpc_and_result() {
        let tracked = vec![TrackedBuild {
            build_id: "bld_1".to_string(),
            slug: "add-forge".to_string(),
            branch: "ab/add-forge".to_string(),
            target_branch: "main-v2".to_string(),
            pr_number: Some(42),
            pr_url: Some("https://github.com/o/r/pull/42".to_string()),
        }];
        round_trip_request(
            METHOD_INITIALIZE,
            &InitializeParams {
                protocol_version: PROTOCOL_VERSION,
                repo_root: "/repo".to_string(),
                base_branch: "main-v2".to_string(),
                config: ForgeInitConfig {
                    merge_policy: "human".to_string(),
                    poll_interval_seconds: 15,
                    adapter: ForgeAdapterConfig {
                        repo: Some("o/r".to_string()),
                        merge_method: "squash".to_string(),
                        auto_merge: true,
                        delete_branch_on_merge: false,
                        ignore_bot_comments: false,
                    },
                },
            },
        );
        round_trip_request(
            METHOD_WATCH_START,
            &WatchStartParams {
                tracked: tracked.clone(),
            },
        );
        round_trip_request(METHOD_WATCH_SET_TRACKED, &WatchSetTrackedParams { tracked });
        round_trip_request(METHOD_WATCH_STOP, &EmptyParams {});
        round_trip_request(
            METHOD_PR_GET,
            &PrGetParams {
                include_merge_status: false,
                pr_number: Some(42),
                pr_url: None,
                branch: Some("ab/x".to_string()),
            },
        );
        round_trip_request(
            METHOD_PR_MERGE,
            &PrMergeParams {
                expected_base_branch: None,
                expected_head_branch: None,
                pr_number: Some(42),
                pr_url: Some("https://github.com/o/r/pull/42".to_string()),
                head_sha: "abc".to_string(),
                method: Some("squash".to_string()),
                auto_merge: Some(false),
                delete_branch: Some(true),
            },
        );
        round_trip_request(
            METHOD_PR_CREATE,
            &PrCreateParams {
                head: "ab/x".to_string(),
                base: "main".to_string(),
                title: "Upgrade skills".to_string(),
                body: "Mechanical upgrade".to_string(),
                draft: true,
            },
        );
        round_trip_request(METHOD_FORGE_VALIDATE, &EmptyParams {});
        round_trip_request(METHOD_SHUTDOWN, &EmptyParams {});

        round_trip_result(&InitializeResult {
            protocol_version: 1,
            name: "github".to_string(),
            version: "0.1.0".to_string(),
            capabilities: ForgeCapabilities {
                watch: true,
                merge: true,
                validate: false,
                create_pr: true,
            },
            warnings: vec!["w".to_string()],
        });
        round_trip_result(&WatchStartResult { watching: true });
        round_trip_result(&WatchSetTrackedResult { tracked_count: 3 });
        round_trip_result(&PrGetResult {
            merge_status: None,
            pr: Some(sample_pr()),
            diagnostics: vec![],
        });
        round_trip_result(&PrMergeResult {
            status: PrMergeStatus::AlreadyMerged,
            head_sha: Some("abc".into()),
            merge_commit_sha: Some("def".to_string()),
            message: None,
            diagnostics: vec!["d".to_string()],
        });
        round_trip_result(&PrCreateResult {
            number: 43,
            url: "https://github.com/o/r/pull/43".to_string(),
            head_sha: "abc".to_string(),
            state: PrState::Draft,
            existing: true,
        });
        round_trip_result(&ForgeValidateResult {
            ok: false,
            errors: vec!["no token".to_string()],
            warnings: vec![],
        });
        round_trip_result(&ShutdownResult { ok: true });
    }

    #[test]
    fn round_trip_every_notification() {
        let ev = round_trip_event(
            EVENT_PR_UPDATED,
            json!({"branch": "ab/x", "pr": sample_pr(), "changes": ["merge_conflict_detected"]}),
        );
        let ForgeEvent::PrUpdated(p) = ev else {
            panic!()
        };
        assert_eq!(p.pr.number, 42);
        assert_eq!(p.changes, vec!["merge_conflict_detected"]);

        let ev = round_trip_event(
            EVENT_CI_STATUS,
            json!({"build_id": "bld_1", "branch": "ab/x", "pr_number": 42, "pr_url": "u",
                   "head_sha": "abc", "state": "failed", "summary": "1 failing",
                   "failed_checks": [{"name": "test", "url": "https://ci/1", "conclusion": "failure"}]}),
        );
        let ForgeEvent::CiStatus(c) = ev else {
            panic!()
        };
        assert_eq!(c.state, CiState::Failed);
        assert_eq!(c.failed_checks[0].name, "test");

        let ev = round_trip_event(
            EVENT_PR_REVIEW,
            json!({"branch": "ab/x", "pr_number": 42, "pr_url": "u", "event_id": "r1",
                   "kind": "review", "state": "changes_requested", "author": "alice",
                   "author_is_bot": false, "body_excerpt": "please fix", "url": "https://r"}),
        );
        let ForgeEvent::PrReview(r) = ev else {
            panic!()
        };
        assert_eq!(r.state, Some(ReviewState::ChangesRequested));
        assert_eq!(r.kind, ReviewKind::Review);
        assert!(!r.agent_authored, "absent agent_authored decodes as false");

        let ev = round_trip_event(
            EVENT_PR_REVIEW,
            json!({"branch": "ab/x", "pr_number": 42, "event_id": "r2", "kind": "comment",
                   "author": "alice", "author_is_bot": false, "agent_authored": true,
                   "body_excerpt": "Fixed"}),
        );
        let ForgeEvent::PrReview(r) = ev else {
            panic!()
        };
        assert!(r.agent_authored);

        let ev = round_trip_event(
            EVENT_PR_MERGED,
            json!({"branch": "ab/x", "target_branch": "main", "pr_number": 42, "pr_url": "u",
                   "merge_commit_sha": "m1", "merged_by": "bob", "merged_at": "t"}),
        );
        let ForgeEvent::PrMerged(m) = ev else {
            panic!()
        };
        assert_eq!(m.merge_commit_sha.as_deref(), Some("m1"));

        let ev = round_trip_event(
            EVENT_PR_CLOSED,
            json!({"branch": "ab/x", "pr_number": 42, "pr_url": "u", "closed_by": "c"}),
        );
        assert!(matches!(ev, ForgeEvent::PrClosed(_)));

        let ev = round_trip_event(
            EVENT_DIAGNOSTIC,
            json!({"level": "error", "code": "upstream_unreachable", "message": "down"}),
        );
        let ForgeEvent::Diagnostic(d) = ev else {
            panic!()
        };
        assert_eq!(d.level, DiagnosticLevel::Error);
    }

    #[test]
    fn lenient_decoding_of_minimal_payloads_and_unknown_fields() {
        // Minimal §4 payloads with unknown extra fields and unknown enum values.
        let init: InitializeResult =
            serde_json::from_value(json!({"protocol_version": 1, "name": "x", "future": {"a": 1}}))
                .unwrap();
        assert_eq!(init.capabilities, ForgeCapabilities::default());
        assert!(init.warnings.is_empty());

        let pr: WirePullRequest =
            serde_json::from_value(json!({"number": 5, "state": "locked", "extra": true})).unwrap();
        assert_eq!(pr.state, PrState::Unknown);
        assert_eq!(pr.state.as_board_state(), None);
        assert_eq!(pr.mergeable, None);

        let merged = ForgeEvent::from_notification(
            &JsonRpcNotification::new(EVENT_PR_MERGED, &json!({"branch": "ab/x"})).unwrap(),
        )
        .unwrap();
        let ForgeEvent::PrMerged(m) = merged else {
            panic!()
        };
        assert_eq!(m.pr_number, None);
        assert_eq!(m.merge_commit_sha, None);

        let ci: EventCiStatus =
            serde_json::from_value(json!({"branch": "b", "state": "neutral"})).unwrap();
        assert_eq!(ci.state, CiState::Unknown);
        assert!(ci.failed_checks.is_empty());

        let res: PrMergeResult = serde_json::from_value(json!({"status": "weird"})).unwrap();
        assert_eq!(res.status, PrMergeStatus::Unknown);

        let params: PrCreateParams = serde_json::from_value(
            json!({"head": "ab/x", "base": "main", "title": "t", "body": "b"}),
        )
        .unwrap();
        assert!(!params.draft, "absent draft decodes as false");
        let created: PrCreateResult =
            serde_json::from_value(json!({"number": 1, "state": "weird"})).unwrap();
        assert_eq!(created.number, 1);
        assert_eq!(created.state, PrState::Unknown);
        assert!(!created.existing, "absent existing decodes as false");

        let unknown = ForgeEvent::from_notification(
            &JsonRpcNotification::new("event.future", &json!({})).unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            unknown,
            ProtocolError::UnknownEventMethod("event.future".to_string())
        );
    }

    #[test]
    fn legacy_capabilities_without_create_pr_decode_as_unsupported() {
        let init: InitializeResult = serde_json::from_value(json!({
            "protocol_version": 1,
            "name": "legacy",
            "capabilities": {"watch": true, "merge": true, "validate": true}
        }))
        .unwrap();
        assert_eq!(
            init.capabilities,
            ForgeCapabilities {
                watch: true,
                merge: true,
                validate: true,
                create_pr: false,
            }
        );
    }

    #[test]
    fn error_code_names_cover_forge_and_shared_codes() {
        assert_eq!(error_code_name(ERR_SHA_MISMATCH), "sha_mismatch");
        assert_eq!(error_code_name(ERR_NOT_MERGEABLE), "not_mergeable");
        assert_eq!(error_code_name(ERR_NOT_FOUND), "not_found");
        assert_eq!(error_code_name(ERR_INVALID_INPUT), "invalid_input");
        assert_eq!(
            error_code_name(ERR_UNSUPPORTED_CAPABILITY),
            "unsupported_capability"
        );
        assert_eq!(
            error_code_name(ERR_AUTH_OR_PERMISSION),
            "auth_or_permission"
        );
        assert_eq!(error_code_name(ERR_RATE_LIMITED), "rate_limited");
        assert_eq!(error_code_name(ERR_UPSTREAM_ERROR), "upstream_error");
        assert_eq!(error_code_name(-1), "unknown_error");
    }

    #[test]
    fn ndjson_size_cap_applies_via_reexported_codec() {
        let huge = format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"event.diagnostic\",\"params\":{{\"m\":\"{}\"}}}}",
            "x".repeat(MAX_NDJSON_LINE_BYTES)
        );
        assert!(matches!(
            decode_incoming_line(&huge),
            Err(ProtocolError::LineTooLong { .. })
        ));
    }

    #[test]
    fn adapter_side_dispatcher_ergonomics() {
        // An adapter decodes a request line, handles it and answers with `JsonRpcResponse::ok`.
        let req = JsonRpcRequest::new(
            JsonRpcId::Number(4),
            METHOD_PR_MERGE,
            &PrMergeParams {
                pr_number: Some(42),
                head_sha: "abc".to_string(),
                ..PrMergeParams::default()
            },
        )
        .unwrap();
        let line = encode_ndjson_line(&req).unwrap();
        let decoded = decode_request_line(&line).unwrap();
        let params: PrMergeParams = decoded.parse_params().unwrap();
        let result = if params.head_sha == "abc" {
            JsonRpcResponse::ok(
                decoded.id.clone(),
                &PrMergeResult {
                    status: PrMergeStatus::Merged,
                    merge_commit_sha: Some("m".to_string()),
                    ..PrMergeResult::default()
                },
            )
            .unwrap()
        } else {
            JsonRpcResponse::err(Some(decoded.id.clone()), ERR_SHA_MISMATCH, "mismatch", None)
        };
        let out = encode_ndjson_line(&result).unwrap();
        assert!(out.contains("\"status\":\"merged\""), "{out}");
    }
}
