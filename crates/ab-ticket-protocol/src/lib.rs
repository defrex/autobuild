use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod repo_slug;

pub const JSONRPC_VERSION: &str = "2.0";
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum NDJSON line size (64 MiB) accepted by the host and codec.
///
/// Full `event.snapshot` payloads must fit within this cap. In streaming watch mode,
/// oversized lines are drained to the next `\n` and surfaced as a `ProtocolError`
/// without tearing down the adapter session.
pub const MAX_NDJSON_LINE_BYTES: usize = 64 * 1024 * 1024;

pub const ERR_NOT_FOUND: i64 = -32001;
pub const ERR_INVALID_INPUT: i64 = -32002;
pub const ERR_UNSUPPORTED_CAPABILITY: i64 = -32003;
pub const ERR_AUTH_OR_PERMISSION: i64 = -32004;
pub const ERR_RATE_LIMITED: i64 = -32005;
pub const ERR_UPSTREAM_ERROR: i64 = -32006;

pub fn error_code_name(code: i64) -> &'static str {
    match code {
        ERR_NOT_FOUND => "not_found",
        ERR_INVALID_INPUT => "invalid_input",
        ERR_UNSUPPORTED_CAPABILITY => "unsupported_capability",
        ERR_AUTH_OR_PERMISSION => "auth_or_permission",
        ERR_RATE_LIMITED => "rate_limited",
        ERR_UPSTREAM_ERROR => "upstream_error",
        -32700 => "parse_error",
        -32600 => "invalid_request",
        -32601 => "method_not_found",
        -32602 => "invalid_params",
        -32603 => "internal_error",
        _ => "unknown_error",
    }
}

pub const METHOD_INITIALIZE: &str = "initialize";
pub const METHOD_TICKET_LIST: &str = "ticket.list";
pub const METHOD_TICKET_GET: &str = "ticket.get";
pub const METHOD_TICKET_CREATE: &str = "ticket.create";
pub const METHOD_TICKET_UPDATE: &str = "ticket.update";
pub const METHOD_TICKET_ADD_BLOCKER: &str = "ticket.add_blocker";
pub const METHOD_TICKET_REMOVE_BLOCKER: &str = "ticket.remove_blocker";
pub const METHOD_TICKET_VALIDATE: &str = "ticket.validate";
pub const METHOD_TICKET_SEARCH: &str = "ticket.search";
pub const METHOD_WATCH_START: &str = "watch.start";
pub const METHOD_WATCH_STOP: &str = "watch.stop";
pub const METHOD_SHUTDOWN: &str = "shutdown";

pub const EVENT_SNAPSHOT: &str = "event.snapshot";
pub const EVENT_TICKET_UPSERTED: &str = "event.ticket_upserted";
pub const EVENT_TICKET_REMOVED: &str = "event.ticket_removed";
pub const EVENT_DIAGNOSTIC: &str = "event.diagnostic";

/// `event.ticket_removed` reason for an issue that lost `[tickets].scope_label`.
pub const REMOVED_OUT_OF_SCOPE: &str = "out_of_scope";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    LineTooLong { len: usize, max: usize },
    Serialize(String),
    Deserialize(String),
    InvalidEnvelope(String),
    UnknownEventMethod(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLong { len, max } => {
                write!(
                    f,
                    "NDJSON line length {len} bytes exceeds cap of {max} bytes"
                )
            }
            Self::Serialize(msg) => write!(f, "failed to serialize protocol message: {msg}"),
            Self::Deserialize(msg) => write!(f, "failed to deserialize protocol message: {msg}"),
            Self::InvalidEnvelope(msg) => write!(f, "invalid JSON-RPC 2.0 envelope: {msg}"),
            Self::UnknownEventMethod(method) => {
                write!(f, "unknown adapter notification method `{method}`")
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Serde helper for tri-state nullable fields (`Option<Option<T>>`):
/// - Field omitted in JSON → `None` (no change)
/// - Field explicitly `null` in JSON → `Some(None)` (clear field)
/// - Field set to value `v` in JSON → `Some(Some(v))` (set field)
pub mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T, S>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: Serialize,
        S: Serializer,
    {
        match value {
            None => serializer.serialize_none(),
            Some(None) => serializer.serialize_none(),
            Some(Some(v)) => serializer.serialize_some(v),
        }
    }

    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    Number(i64),
    String(String),
}

impl fmt::Display for JsonRpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(n) => write!(f, "{n}"),
            Self::String(s) => write!(f, "{s}"),
        }
    }
}

fn default_json_object() -> Value {
    Value::Object(serde_json::Map::new())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: JsonRpcId,
    pub method: String,
    #[serde(default = "default_json_object")]
    pub params: Value,
}

impl JsonRpcRequest {
    pub fn new<P: Serialize>(
        id: JsonRpcId,
        method: impl Into<String>,
        params: &P,
    ) -> Result<Self, ProtocolError> {
        let params_val =
            serde_json::to_value(params).map_err(|e| ProtocolError::Serialize(e.to_string()))?;
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            method: method.into(),
            params: params_val,
        })
    }

    pub fn parse_params<P: DeserializeOwned>(&self) -> Result<P, ProtocolError> {
        serde_json::from_value(self.params.clone())
            .map_err(|e| ProtocolError::Deserialize(e.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcError {
    pub fn retry_after_seconds(&self) -> Option<u64> {
        self.data
            .as_ref()
            .and_then(|d| d.get("retry_after_seconds"))
            .and_then(|v| v.as_u64())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<JsonRpcId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn ok<R: Serialize>(id: JsonRpcId, result: &R) -> Result<Self, ProtocolError> {
        let val =
            serde_json::to_value(result).map_err(|e| ProtocolError::Serialize(e.to_string()))?;
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: Some(id),
            result: Some(val),
            error: None,
        })
    }

    pub fn err(
        id: Option<JsonRpcId>,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default = "default_json_object")]
    pub params: Value,
}

impl JsonRpcNotification {
    pub fn new<P: Serialize>(method: impl Into<String>, params: &P) -> Result<Self, ProtocolError> {
        let params_val =
            serde_json::to_value(params).map_err(|e| ProtocolError::Serialize(e.to_string()))?;
        Ok(Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.into(),
            params: params_val,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum IncomingMessage {
    Response(JsonRpcResponse),
    Notification(JsonRpcNotification),
}

// --- Capabilities & Handshake ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    pub watch: bool,
    pub priority: bool,
    pub assignees: bool,
    pub blockers: bool,
    pub integration_tree: bool,
    /// The adapter honours `config.scope_label` (tickets.md §1, Tracker
    /// Scope). Core refuses an adapter without it while `scope_label` is set.
    pub scope: bool,
    pub validate: bool,
    /// The adapter implements `ticket.search` (tickets.md §3.2). Core checks
    /// this before calling and refuses with an actionable error when it is
    /// unset; older adapters that omit it decode as `false`.
    pub search: bool,
}

fn default_poll_interval_seconds() -> u64 {
    30
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdapterInitConfig {
    /// `[tickets].scope_label`: only issues carrying this label are managed.
    /// Omitted from the wire when unset, so unscoped installs are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<String>,
    pub create_labels: Vec<String>,
    pub ready_labels: Vec<String>,
    pub create_assignee: Option<String>,
    pub ready_assignee: Option<String>,
    #[serde(default = "default_poll_interval_seconds")]
    pub poll_interval_seconds: u64,
    #[serde(default = "default_json_object")]
    pub adapter: Value,
}

impl Default for AdapterInitConfig {
    fn default() -> Self {
        Self {
            scope_label: None,
            create_labels: Vec::new(),
            ready_labels: Vec::new(),
            create_assignee: None,
            ready_assignee: None,
            poll_interval_seconds: default_poll_interval_seconds(),
            adapter: default_json_object(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub protocol_version: u32,
    pub repo_root: String,
    pub base_branch: String,
    #[serde(default)]
    pub config: AdapterInitConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Login the adapter resolved for its credential. Filled only when
    /// `config.ready_assignee == "me"`; core substitutes it for `"me"` in its effective
    /// ready-eligibility config. Additive: absent (older adapters) decodes as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticated_user: Option<String>,
}

// --- Canonical WireTicket ---

fn default_priority() -> String {
    "normal".to_string()
}

fn default_kind() -> String {
    "work".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireTicket {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub status: String,
    #[serde(default)]
    pub target_branch: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default = "default_priority")]
    pub priority: String,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    #[serde(default = "default_true")]
    pub blockers_resolved: bool,
    #[serde(default)]
    pub unresolved_blockers: Vec<String>,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub external_url: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

// --- RPC Params & Results ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketListParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub include_closed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketListResult {
    pub tickets: Vec<WireTicket>,
    pub diagnostics: Vec<String>,
}

/// `ticket.search` limit used when the caller omits `limit`.
pub const DEFAULT_SEARCH_LIMIT: u32 = 30;
/// Upper bound on `ticket.search` results; adapters clamp `limit` to it.
pub const MAX_SEARCH_LIMIT: u32 = 100;

/// `ticket.search` params (tickets.md §3.2). Query semantics are
/// adapter-defined: each adapter passes `query` to its backend's native search
/// (e.g. GitHub Issue Search syntax for `ab-tickets-github`), so which fields
/// match and whether qualifiers or negation apply vary by adapter. Every
/// adapter honours the shared contract: `status` absent means every status
/// (including done/closed) and, when set, filters on the canonical status;
/// `limit` absent means [`DEFAULT_SEARCH_LIMIT`], and adapters clamp it to
/// [`MAX_SEARCH_LIMIT`]. Result order is adapter-defined (most relevant or
/// most recently updated first).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketSearchParams {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketSearchResult {
    pub tickets: Vec<WireTicket>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketGetParams {
    pub id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketGetResult {
    pub ticket: Option<WireTicket>,
    pub diagnostics: Vec<String>,
    /// Canonical id the adapter resolved the requested id to (e.g. `5` -> `#5`).
    ///
    /// Optional and adapter-owned; core treats it as opaque display text. May be set
    /// even when `ticket` is `null` so a not-found message can name the canonical id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketCreateParams {
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignees: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketCreateResult {
    pub ticket: WireTicket,
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketUpdateParams {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignees: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_id: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketUpdateResult {
    pub ticket: WireTicket,
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketBlockerParams {
    pub id: String,
    pub blocker_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketBlockerResult {
    pub ticket: WireTicket,
    #[serde(default)]
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketValidateParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TicketValidateResult {
    pub ok: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmptyParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchStartResult {
    pub watching: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchStopResult {
    pub watching: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShutdownResult {
    pub ok: bool,
}

// --- Streaming Push Notifications ---

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EventSnapshotParams {
    pub tickets: Vec<WireTicket>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventTicketUpsertedParams {
    pub ticket: WireTicket,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventTicketRemovedParams {
    pub id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticLevel {
    Info,
    Warn,
    Error,
}

impl DiagnosticLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for DiagnosticLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventDiagnosticParams {
    pub level: DiagnosticLevel,
    #[serde(default)]
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterEvent {
    Snapshot(EventSnapshotParams),
    TicketUpserted(Box<EventTicketUpsertedParams>),
    TicketRemoved(EventTicketRemovedParams),
    Diagnostic(EventDiagnosticParams),
}

impl AdapterEvent {
    /// Decodes a push notification into a typed event.
    ///
    /// Decode errors name the event method and, where available, the ticket id the
    /// payload refers to (or the failing `event.snapshot` entry index). Only that
    /// contextual id is sanitized (control characters stripped, length capped,
    /// debug-quoted); serde's own error text may still quote adapter-supplied strings.
    pub fn from_notification(notif: &JsonRpcNotification) -> Result<Self, ProtocolError> {
        let params = &notif.params;
        match notif.method.as_str() {
            EVENT_SNAPSHOT => decode_snapshot(params).map(Self::Snapshot),
            EVENT_TICKET_UPSERTED => {
                let decoded: EventTicketUpsertedParams = serde_json::from_value(params.clone())
                    .map_err(|e| {
                        let id = params.get("ticket").and_then(|t| t.get("id"));
                        ProtocolError::Deserialize(format!(
                            "`{EVENT_TICKET_UPSERTED}` for ticket {}: {e}",
                            context_id(id)
                        ))
                    })?;
                Ok(Self::TicketUpserted(Box::new(decoded)))
            }
            EVENT_TICKET_REMOVED => {
                let decoded: EventTicketRemovedParams = serde_json::from_value(params.clone())
                    .map_err(|e| {
                        ProtocolError::Deserialize(format!(
                            "`{EVENT_TICKET_REMOVED}` for ticket {}: {e}",
                            context_id(params.get("id"))
                        ))
                    })?;
                Ok(Self::TicketRemoved(decoded))
            }
            EVENT_DIAGNOSTIC => {
                let decoded: EventDiagnosticParams = serde_json::from_value(params.clone())
                    .map_err(|e| {
                        ProtocolError::Deserialize(format!("`{EVENT_DIAGNOSTIC}`: {e}"))
                    })?;
                Ok(Self::Diagnostic(decoded))
            }
            other => Err(ProtocolError::UnknownEventMethod(other.to_string())),
        }
    }
}

/// Intermediate `event.snapshot` envelope. Keeps the same container-level defaults as
/// [`EventSnapshotParams`] so omitted `tickets`/`diagnostics` still decode as empty.
#[derive(Deserialize, Default)]
#[serde(default)]
struct SnapshotEnvelope {
    tickets: Vec<Value>,
    diagnostics: Vec<String>,
}

fn decode_snapshot(params: &Value) -> Result<EventSnapshotParams, ProtocolError> {
    let envelope: SnapshotEnvelope = serde_json::from_value(params.clone())
        .map_err(|e| ProtocolError::Deserialize(format!("`{EVENT_SNAPSHOT}` envelope: {e}")))?;
    let mut tickets = Vec::with_capacity(envelope.tickets.len());
    for (i, entry) in envelope.tickets.into_iter().enumerate() {
        let ticket: WireTicket = serde_json::from_value(entry.clone()).map_err(|e| {
            ProtocolError::Deserialize(format!(
                "`{EVENT_SNAPSHOT}` entry {i} (ticket {}): {e}",
                context_id(entry.get("id"))
            ))
        })?;
        tickets.push(ticket);
    }
    Ok(EventSnapshotParams {
        tickets,
        diagnostics: envelope.diagnostics,
    })
}

/// Maximum number of characters of an adapter-supplied id quoted in an error message.
const CONTEXT_ID_MAX_CHARS: usize = 120;

/// Strips every control character (C0, DEL and C1, including ESC) from `s` so it is
/// safe to print on a terminal. Does not truncate.
pub fn sanitize_display(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Renders an adapter-supplied ticket id for inclusion in a decode error message:
/// sanitized, capped at [`CONTEXT_ID_MAX_CHARS`] characters and debug-quoted.
fn context_id(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => {
            let clean = sanitize_display(s);
            let mut capped: String = clean.chars().take(CONTEXT_ID_MAX_CHARS).collect();
            if clean.chars().nth(CONTEXT_ID_MAX_CHARS).is_some() {
                capped.push('…');
            }
            format!("{capped:?}")
        }
        Some(_) => "(non-string id)".to_string(),
        None => "(ticket id unavailable)".to_string(),
    }
}

// --- NDJSON Codec ---

/// Encodes `value` as a single compact JSON line terminated by `\n`.
pub fn encode_ndjson_line<T: Serialize>(value: &T) -> Result<String, ProtocolError> {
    let mut line =
        serde_json::to_string(value).map_err(|e| ProtocolError::Serialize(e.to_string()))?;
    if line.contains('\n') || line.contains('\r') {
        return Err(ProtocolError::Serialize(
            "serialized JSON unexpectedly contained newline characters".to_string(),
        ));
    }
    line.push('\n');
    if line.len() > MAX_NDJSON_LINE_BYTES {
        return Err(ProtocolError::LineTooLong {
            len: line.len(),
            max: MAX_NDJSON_LINE_BYTES,
        });
    }
    Ok(line)
}

/// Decodes a single NDJSON line received from an adapter (`stdout`) into either a
/// JSON-RPC 2.0 `Response` or `Notification`.
pub fn decode_incoming_line(line: &str) -> Result<IncomingMessage, ProtocolError> {
    if line.len() > MAX_NDJSON_LINE_BYTES {
        return Err(ProtocolError::LineTooLong {
            len: line.len(),
            max: MAX_NDJSON_LINE_BYTES,
        });
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidEnvelope(
            "empty NDJSON line".to_string(),
        ));
    }
    let raw: Value =
        serde_json::from_str(trimmed).map_err(|e| ProtocolError::Deserialize(e.to_string()))?;
    let obj = raw.as_object().ok_or_else(|| {
        ProtocolError::InvalidEnvelope("JSON-RPC message must be a JSON object".to_string())
    })?;
    let version = obj.get("jsonrpc").and_then(|v| v.as_str());
    if version != Some(JSONRPC_VERSION) {
        return Err(ProtocolError::InvalidEnvelope(format!(
            "expected jsonrpc == \"2.0\", got {version:?}"
        )));
    }

    let has_method = obj.contains_key("method");
    let has_result = obj.contains_key("result");
    let has_error = obj.contains_key("error");
    let has_id = obj.contains_key("id");

    if has_method && !has_result && !has_error && !has_id {
        let notif: JsonRpcNotification =
            serde_json::from_value(raw).map_err(|e| ProtocolError::Deserialize(e.to_string()))?;
        return Ok(IncomingMessage::Notification(notif));
    }

    if has_method && has_id && !has_result && !has_error {
        return Err(ProtocolError::InvalidEnvelope(
            "adapter sent a JSON-RPC request (with both `method` and `id`), expected response or notification"
                .to_string(),
        ));
    }

    if has_result && has_error {
        return Err(ProtocolError::InvalidEnvelope(
            "JSON-RPC response must not contain both `result` and `error`".to_string(),
        ));
    }
    if !has_result && !has_error {
        return Err(ProtocolError::InvalidEnvelope(
            "JSON-RPC response must contain either `result` or `error`".to_string(),
        ));
    }

    let resp: JsonRpcResponse =
        serde_json::from_value(raw).map_err(|e| ProtocolError::Deserialize(e.to_string()))?;
    if resp.result.is_some() && resp.error.is_some() {
        return Err(ProtocolError::InvalidEnvelope(
            "JSON-RPC response must not contain both `result` and `error`".to_string(),
        ));
    }
    Ok(IncomingMessage::Response(resp))
}

/// Decodes a single NDJSON line received by an adapter (`stdin`) into a JSON-RPC 2.0 `Request`.
pub fn decode_request_line(line: &str) -> Result<JsonRpcRequest, ProtocolError> {
    if line.len() > MAX_NDJSON_LINE_BYTES {
        return Err(ProtocolError::LineTooLong {
            len: line.len(),
            max: MAX_NDJSON_LINE_BYTES,
        });
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidEnvelope(
            "empty NDJSON line".to_string(),
        ));
    }
    let req: JsonRpcRequest =
        serde_json::from_str(trimmed).map_err(|e| ProtocolError::Deserialize(e.to_string()))?;
    if req.jsonrpc != JSONRPC_VERSION {
        return Err(ProtocolError::InvalidEnvelope(format!(
            "expected jsonrpc == \"2.0\", got `{}`",
            req.jsonrpc
        )));
    }
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_ticket() -> WireTicket {
        WireTicket {
            id: "#42".to_string(),
            title: "Add stdio protocol".to_string(),
            body: "Spec body".to_string(),
            status: "ready".to_string(),
            target_branch: Some("main-v2".to_string()),
            labels: vec!["backend".to_string()],
            priority: "high".to_string(),
            assignees: vec!["alice".to_string()],
            blocked_by: vec!["#40".to_string()],
            blockers_resolved: false,
            unresolved_blockers: vec!["#40".to_string()],
            kind: "work".to_string(),
            parent_id: Some("#10".to_string()),
            external_url: Some("https://github.com/org/repo/issues/42".to_string()),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-02T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn error_codes_and_retry_after_helper() {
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
        assert_eq!(error_code_name(-32999), "unknown_error");

        let err = JsonRpcError {
            code: ERR_RATE_LIMITED,
            message: "rate limited".to_string(),
            data: Some(json!({ "retry_after_seconds": 45 })),
        };
        assert_eq!(err.retry_after_seconds(), Some(45));

        let err_none = JsonRpcError {
            code: ERR_UPSTREAM_ERROR,
            message: "boom".to_string(),
            data: None,
        };
        assert_eq!(err_none.retry_after_seconds(), None);
    }

    #[test]
    fn tri_state_parent_id_round_trips() {
        // 1. Omitted -> None
        let omitted = TicketUpdateParams {
            id: "#42".to_string(),
            title: Some("Renamed".to_string()),
            ..TicketUpdateParams::default()
        };
        let omitted_json = serde_json::to_string(&omitted).unwrap();
        assert!(!omitted_json.contains("parent_id"));
        let decoded_omitted: TicketUpdateParams = serde_json::from_str(&omitted_json).unwrap();
        assert_eq!(decoded_omitted.parent_id, None);

        // 2. Explicit null -> Some(None)
        let cleared = TicketUpdateParams {
            id: "#42".to_string(),
            parent_id: Some(None),
            ..TicketUpdateParams::default()
        };
        let cleared_json = serde_json::to_string(&cleared).unwrap();
        assert!(cleared_json.contains("\"parent_id\":null"));
        let decoded_cleared: TicketUpdateParams = serde_json::from_str(&cleared_json).unwrap();
        assert_eq!(decoded_cleared.parent_id, Some(None));

        // 3. Explicit value -> Some(Some("#1"))
        let set = TicketUpdateParams {
            id: "#42".to_string(),
            parent_id: Some(Some("#1".to_string())),
            ..TicketUpdateParams::default()
        };
        let set_json = serde_json::to_string(&set).unwrap();
        assert!(set_json.contains("\"parent_id\":\"#1\""));
        let decoded_set: TicketUpdateParams = serde_json::from_str(&set_json).unwrap();
        assert_eq!(decoded_set.parent_id, Some(Some("#1".to_string())));
    }

    #[test]
    fn init_config_scope_label_is_omitted_when_unset_and_round_trips_when_set() {
        let unset = serde_json::to_value(AdapterInitConfig::default()).unwrap();
        assert!(
            unset.get("scope_label").is_none(),
            "unset scope_label must not appear on the wire: {unset}"
        );
        let decoded: AdapterInitConfig = serde_json::from_value(unset).unwrap();
        assert_eq!(decoded.scope_label, None);

        let set = AdapterInitConfig {
            scope_label: Some("Auto Build ✓".to_string()),
            ..AdapterInitConfig::default()
        };
        let json = serde_json::to_value(&set).unwrap();
        assert_eq!(json["scope_label"], "Auto Build ✓");
        let decoded: AdapterInitConfig = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, set);
    }

    #[test]
    fn capabilities_without_scope_decode_as_unscoped() {
        let caps: Capabilities = serde_json::from_value(json!({
            "watch": true,
            "priority": true,
            "assignees": true,
            "blockers": true,
            "integration_tree": true,
            "validate": true
        }))
        .unwrap();
        assert!(!caps.scope);
        assert!(caps.watch);
    }

    #[test]
    fn capabilities_without_search_decode_as_false() {
        let caps: Capabilities = serde_json::from_value(json!({
            "watch": true,
            "scope": true,
            "validate": true
        }))
        .unwrap();
        assert!(!caps.search);
        assert!(caps.scope);
        let caps: Capabilities = serde_json::from_value(json!({ "search": true })).unwrap();
        assert!(caps.search);
    }

    #[test]
    fn search_params_omit_unset_status_and_limit_on_the_wire() {
        let params = TicketSearchParams {
            query: "needle".to_string(),
            status: None,
            limit: None,
        };
        let wire = serde_json::to_value(&params).unwrap();
        assert_eq!(wire, json!({ "query": "needle" }));
        let decoded: TicketSearchParams = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, params);
        let empty: TicketSearchResult = serde_json::from_value(json!({})).unwrap();
        assert!(empty.tickets.is_empty() && empty.diagnostics.is_empty());
    }

    #[test]
    fn round_trip_all_rpc_and_notification_messages() {
        let init_req = JsonRpcRequest::new(
            JsonRpcId::Number(1),
            METHOD_INITIALIZE,
            &InitializeParams {
                protocol_version: PROTOCOL_VERSION,
                repo_root: "/tmp/repo".to_string(),
                base_branch: "main-v2".to_string(),
                config: AdapterInitConfig {
                    scope_label: Some("ab-managed".to_string()),
                    create_labels: vec!["autobuild".to_string()],
                    ready_labels: vec!["ready".to_string()],
                    create_assignee: Some("alice".to_string()),
                    ready_assignee: Some("bob".to_string()),
                    poll_interval_seconds: 15,
                    adapter: json!({ "repo": "org/repo" }),
                },
            },
        )
        .unwrap();
        let encoded = encode_ndjson_line(&init_req).unwrap();
        assert!(encoded.ends_with('\n'));
        let decoded_req = decode_request_line(&encoded).unwrap();
        assert_eq!(decoded_req, init_req);
        let parsed_init: InitializeParams = decoded_req.parse_params().unwrap();
        assert_eq!(parsed_init.protocol_version, 1);

        let init_resp = JsonRpcResponse::ok(
            JsonRpcId::Number(1),
            &InitializeResult {
                protocol_version: PROTOCOL_VERSION,
                name: "github".to_string(),
                version: "0.1.0".to_string(),
                capabilities: Capabilities {
                    watch: true,
                    priority: true,
                    assignees: true,
                    blockers: true,
                    integration_tree: true,
                    scope: true,
                    validate: true,
                    search: true,
                },
                warnings: vec!["heads up".to_string()],
                authenticated_user: Some("octocat".to_string()),
            },
        )
        .unwrap();
        let line = encode_ndjson_line(&init_resp).unwrap();
        match decode_incoming_line(&line).unwrap() {
            IncomingMessage::Response(resp) => {
                let res: InitializeResult = serde_json::from_value(resp.result.unwrap()).unwrap();
                assert_eq!(res.name, "github");
                assert!(res.capabilities.watch);
                assert!(res.capabilities.search);
                assert_eq!(res.authenticated_user.as_deref(), Some("octocat"));
            }
            other => panic!("expected response, got {other:?}"),
        }

        let search_req = JsonRpcRequest::new(
            JsonRpcId::Number(2),
            METHOD_TICKET_SEARCH,
            &TicketSearchParams {
                query: "dup terms".to_string(),
                status: Some("done".to_string()),
                limit: Some(5),
            },
        )
        .unwrap();
        let decoded_search =
            decode_request_line(&encode_ndjson_line(&search_req).unwrap()).unwrap();
        assert_eq!(decoded_search, search_req);
        let parsed_search: TicketSearchParams = decoded_search.parse_params().unwrap();
        assert_eq!(parsed_search.query, "dup terms");
        assert_eq!(parsed_search.status.as_deref(), Some("done"));
        assert_eq!(parsed_search.limit, Some(5));

        let search_resp = JsonRpcResponse::ok(
            JsonRpcId::Number(2),
            &TicketSearchResult {
                tickets: vec![sample_ticket()],
                diagnostics: vec!["partial".to_string()],
            },
        )
        .unwrap();
        match decode_incoming_line(&encode_ndjson_line(&search_resp).unwrap()).unwrap() {
            IncomingMessage::Response(resp) => {
                let res: TicketSearchResult = serde_json::from_value(resp.result.unwrap()).unwrap();
                assert_eq!(res.tickets, vec![sample_ticket()]);
                assert_eq!(res.diagnostics, vec!["partial"]);
            }
            other => panic!("expected response, got {other:?}"),
        }

        // Notifications
        let ticket = sample_ticket();
        for (method, params) in [
            (
                EVENT_SNAPSHOT,
                serde_json::to_value(EventSnapshotParams {
                    tickets: vec![ticket.clone()],
                    diagnostics: vec!["synced".to_string()],
                })
                .unwrap(),
            ),
            (
                EVENT_TICKET_UPSERTED,
                serde_json::to_value(EventTicketUpsertedParams {
                    ticket: ticket.clone(),
                })
                .unwrap(),
            ),
            (
                EVENT_TICKET_REMOVED,
                serde_json::to_value(EventTicketRemovedParams {
                    id: "#42".to_string(),
                    reason: Some("deleted".to_string()),
                })
                .unwrap(),
            ),
            (
                EVENT_DIAGNOSTIC,
                serde_json::to_value(EventDiagnosticParams {
                    level: DiagnosticLevel::Warn,
                    code: "rate_limit".to_string(),
                    message: "cooling down".to_string(),
                })
                .unwrap(),
            ),
        ] {
            let notif = JsonRpcNotification {
                jsonrpc: JSONRPC_VERSION.to_string(),
                method: method.to_string(),
                params,
            };
            let encoded = encode_ndjson_line(&notif).unwrap();
            match decode_incoming_line(&encoded).unwrap() {
                IncomingMessage::Notification(n) => {
                    let ev = AdapterEvent::from_notification(&n).unwrap();
                    match (method, ev) {
                        (EVENT_SNAPSHOT, AdapterEvent::Snapshot(s)) => {
                            assert_eq!(s.tickets.len(), 1);
                            assert_eq!(s.diagnostics, vec!["synced"]);
                        }
                        (EVENT_TICKET_UPSERTED, AdapterEvent::TicketUpserted(u)) => {
                            assert_eq!(u.ticket.id, "#42");
                        }
                        (EVENT_TICKET_REMOVED, AdapterEvent::TicketRemoved(r)) => {
                            assert_eq!(r.id, "#42");
                            assert_eq!(r.reason.as_deref(), Some("deleted"));
                        }
                        (EVENT_DIAGNOSTIC, AdapterEvent::Diagnostic(d)) => {
                            assert_eq!(d.level, DiagnosticLevel::Warn);
                            assert_eq!(d.code, "rate_limit");
                        }
                        other => panic!("unexpected event variant: {other:?}"),
                    }
                }
                other => panic!("expected notification, got {other:?}"),
            }
        }
    }

    #[test]
    fn lenient_decoding_tolerates_minimal_spec_payloads_and_unknown_fields() {
        // Minimal WireTicket with omitted optional fields + unknown future field
        let minimal_ticket: WireTicket = serde_json::from_value(json!({
            "id": "#7",
            "title": "Minimal",
            "status": "ready",
            "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-01T00:00:00Z",
            "future_extension": { "nested": true }
        }))
        .unwrap();
        assert_eq!(minimal_ticket.body, "");
        assert_eq!(minimal_ticket.priority, "normal");
        assert_eq!(minimal_ticket.kind, "work");
        assert!(minimal_ticket.blockers_resolved);
        assert!(minimal_ticket.labels.is_empty());

        // TicketBlockerResult from spec-shaped `{ "ticket": ... }` (no diagnostics)
        let blocker_res: TicketBlockerResult = serde_json::from_value(json!({
            "ticket": minimal_ticket,
            "extra_field": 123
        }))
        .unwrap();
        assert_eq!(blocker_res.ticket.id, "#7");
        assert!(blocker_res.diagnostics.is_empty());

        // EventSnapshotParams without diagnostics
        let snap: EventSnapshotParams = serde_json::from_value(json!({
            "tickets": [],
            "cursor": "future-token"
        }))
        .unwrap();
        assert!(snap.tickets.is_empty());
        assert!(snap.diagnostics.is_empty());

        // InitializeResult without warnings + additive fields
        let init: InitializeResult = serde_json::from_value(json!({
            "protocol_version": 1,
            "name": "minimal-adapter",
            "version": "1.0.0",
            "capabilities": { "watch": true, "future_cap": true },
            "authenticated_user": "alice"
        }))
        .unwrap();
        assert_eq!(init.name, "minimal-adapter");
        assert!(init.capabilities.watch);
        assert!(!init.capabilities.priority);
        assert!(init.warnings.is_empty());

        // TicketValidateResult without errors/warnings
        let val: TicketValidateResult = serde_json::from_value(json!({ "ok": true })).unwrap();
        assert!(val.ok);
        assert!(val.errors.is_empty());
        assert!(val.warnings.is_empty());

        // TicketListResult / TicketGetResult / TicketCreateResult / TicketUpdateResult minimal
        let list_res: TicketListResult = serde_json::from_value(json!({})).unwrap();
        assert!(list_res.tickets.is_empty());
        let get_res: TicketGetResult = serde_json::from_value(json!({ "ticket": null })).unwrap();
        assert!(get_res.ticket.is_none());
        let removed: EventTicketRemovedParams =
            serde_json::from_value(json!({ "id": "#7" })).unwrap();
        assert_eq!(removed.reason, None);
    }

    #[test]
    fn decode_incoming_line_validation_and_size_cap() {
        // Invalid jsonrpc version
        assert!(matches!(
            decode_incoming_line(r#"{"jsonrpc":"1.0","id":1,"result":{}}"#),
            Err(ProtocolError::InvalidEnvelope(_))
        ));
        // Missing both result and error
        assert!(matches!(
            decode_incoming_line(r#"{"jsonrpc":"2.0","id":1}"#),
            Err(ProtocolError::InvalidEnvelope(_))
        ));
        // Both result and error
        assert!(matches!(
            decode_incoming_line(
                r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32001,"message":"nope"}}"#
            ),
            Err(ProtocolError::InvalidEnvelope(_))
        ));
        // Invalid JSON
        assert!(matches!(
            decode_incoming_line("{not valid json"),
            Err(ProtocolError::Deserialize(_))
        ));
        // Empty line
        assert!(matches!(
            decode_incoming_line("   \n"),
            Err(ProtocolError::InvalidEnvelope(_))
        ));
        // Oversized line check
        let huge = "a".repeat(MAX_NDJSON_LINE_BYTES + 1);
        assert!(matches!(
            decode_incoming_line(&huge),
            Err(ProtocolError::LineTooLong { .. })
        ));
    }

    #[test]
    fn rust_in_memory_adapter_side_dispatcher_ergonomics() {
        // Exercises adapter-side usage of decode_request_line, TicketUpdateParams double_option,
        // and encode_ndjson_line directly in Rust (NB12).
        let mut stored = sample_ticket();
        stored.parent_id = Some("#10".to_string());

        let mut handle_line = |line: &str| -> String {
            let req = decode_request_line(line).unwrap();
            match req.method.as_str() {
                METHOD_TICKET_UPDATE => {
                    let params: TicketUpdateParams = req.parse_params().unwrap();
                    if let Some(title) = params.title {
                        stored.title = title;
                    }
                    match params.parent_id {
                        None => {}
                        Some(None) => stored.parent_id = None,
                        Some(Some(pid)) => stored.parent_id = Some(pid),
                    }
                    let resp = JsonRpcResponse::ok(
                        req.id,
                        &TicketUpdateResult {
                            ticket: stored.clone(),
                            diagnostics: Vec::new(),
                        },
                    )
                    .unwrap();
                    encode_ndjson_line(&resp).unwrap()
                }
                _ => {
                    let resp = JsonRpcResponse::err(Some(req.id), -32601, "method not found", None);
                    encode_ndjson_line(&resp).unwrap()
                }
            }
        };

        // 1. Omitted parent_id keeps "#10"
        let req1 = JsonRpcRequest::new(
            JsonRpcId::Number(1),
            METHOD_TICKET_UPDATE,
            &TicketUpdateParams {
                id: "#42".to_string(),
                title: Some("Title A".to_string()),
                ..TicketUpdateParams::default()
            },
        )
        .unwrap();
        let resp1_line = handle_line(&encode_ndjson_line(&req1).unwrap());
        let IncomingMessage::Response(resp1) = decode_incoming_line(&resp1_line).unwrap() else {
            panic!("expected response");
        };
        let res1: TicketUpdateResult = serde_json::from_value(resp1.result.unwrap()).unwrap();
        assert_eq!(res1.ticket.title, "Title A");
        assert_eq!(res1.ticket.parent_id.as_deref(), Some("#10"));

        // 2. Explicit null clears parent_id
        let req2 = JsonRpcRequest::new(
            JsonRpcId::Number(2),
            METHOD_TICKET_UPDATE,
            &TicketUpdateParams {
                id: "#42".to_string(),
                parent_id: Some(None),
                ..TicketUpdateParams::default()
            },
        )
        .unwrap();
        let resp2_line = handle_line(&encode_ndjson_line(&req2).unwrap());
        let IncomingMessage::Response(resp2) = decode_incoming_line(&resp2_line).unwrap() else {
            panic!("expected response");
        };
        let res2: TicketUpdateResult = serde_json::from_value(resp2.result.unwrap()).unwrap();
        assert_eq!(res2.ticket.parent_id, None);

        // 3. Explicit Some("#99") sets parent_id
        let req3 = JsonRpcRequest::new(
            JsonRpcId::Number(3),
            METHOD_TICKET_UPDATE,
            &TicketUpdateParams {
                id: "#42".to_string(),
                parent_id: Some(Some("#99".to_string())),
                ..TicketUpdateParams::default()
            },
        )
        .unwrap();
        let resp3_line = handle_line(&encode_ndjson_line(&req3).unwrap());
        let IncomingMessage::Response(resp3) = decode_incoming_line(&resp3_line).unwrap() else {
            panic!("expected response");
        };
        let res3: TicketUpdateResult = serde_json::from_value(resp3.result.unwrap()).unwrap();
        assert_eq!(res3.ticket.parent_id.as_deref(), Some("#99"));
    }

    fn notif(method: &str, params: Value) -> JsonRpcNotification {
        JsonRpcNotification {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.to_string(),
            params,
        }
    }

    fn decode_err(method: &str, params: Value) -> String {
        match AdapterEvent::from_notification(&notif(method, params)) {
            Err(ProtocolError::Deserialize(msg)) => msg,
            other => panic!("expected Deserialize error, got {other:?}"),
        }
    }

    fn ticket_json(id: &str) -> Value {
        json!({
            "id": id,
            "title": "t",
            "status": "ready",
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:00Z",
        })
    }

    #[test]
    fn upsert_decode_error_names_event_and_ticket() {
        let mut t = ticket_json("#42");
        t.as_object_mut().unwrap().remove("status");
        let msg = decode_err(EVENT_TICKET_UPSERTED, json!({ "ticket": t }));
        assert!(msg.contains("`event.ticket_upserted`"), "{msg}");
        assert!(msg.contains("\"#42\""), "{msg}");
        assert!(msg.contains("status"), "{msg}");
    }

    #[test]
    fn snapshot_bad_entry_names_index_and_rejects_whole_snapshot() {
        let mut bad = ticket_json("#7");
        bad.as_object_mut().unwrap().remove("title");
        let msg = decode_err(
            EVENT_SNAPSHOT,
            json!({ "tickets": [ticket_json("#1"), bad], "diagnostics": [] }),
        );
        assert!(msg.contains("`event.snapshot` entry 1"), "{msg}");
        assert!(msg.contains("\"#7\""), "{msg}");
        assert!(!msg.contains("entry 0"), "{msg}");
    }

    #[test]
    fn snapshot_envelope_keeps_defaults() {
        for params in [
            json!({}),
            json!({ "diagnostics": ["x"] }),
            json!({ "tickets": [ticket_json("#1")] }),
        ] {
            let expected: EventSnapshotParams = serde_json::from_value(params.clone()).unwrap();
            match AdapterEvent::from_notification(&notif(EVENT_SNAPSHOT, params)).unwrap() {
                AdapterEvent::Snapshot(s) => assert_eq!(s, expected),
                other => panic!("expected snapshot, got {other:?}"),
            }
        }
        match AdapterEvent::from_notification(&notif(EVENT_SNAPSHOT, json!({}))).unwrap() {
            AdapterEvent::Snapshot(s) => {
                assert!(s.tickets.is_empty());
                assert!(s.diagnostics.is_empty());
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
    }

    #[test]
    fn snapshot_envelope_type_errors_name_envelope() {
        for params in [
            json!({ "tickets": 5 }),
            json!({ "diagnostics": 5 }),
            json!("not an object"),
        ] {
            let msg = decode_err(EVENT_SNAPSHOT, params);
            assert!(msg.contains("`event.snapshot` envelope"), "{msg}");
        }
    }

    #[test]
    fn snapshot_valid_entries_apply_wire_defaults() {
        let ev = AdapterEvent::from_notification(&notif(
            EVENT_SNAPSHOT,
            json!({ "tickets": [ticket_json("#1"), ticket_json("#2")], "diagnostics": ["d"] }),
        ))
        .unwrap();
        let AdapterEvent::Snapshot(s) = ev else {
            panic!("expected snapshot");
        };
        assert_eq!(s.tickets.len(), 2);
        assert_eq!(s.diagnostics, vec!["d"]);
        assert_eq!(s.tickets[0].priority, "normal");
        assert_eq!(s.tickets[0].kind, "work");
        assert!(s.tickets[0].blockers_resolved);
        assert_eq!(s.tickets[1].id, "#2");
    }

    #[test]
    fn removed_decode_error_context_for_odd_ids() {
        let msg = decode_err(EVENT_TICKET_REMOVED, json!({ "id": 5 }));
        assert!(msg.contains("`event.ticket_removed`"), "{msg}");
        assert!(msg.contains("(non-string id)"), "{msg}");
        let msg = decode_err(EVENT_TICKET_REMOVED, json!({ "reason": "gone" }));
        assert!(msg.contains("(ticket id unavailable)"), "{msg}");
    }

    #[test]
    fn diagnostic_decode_error_names_method() {
        let msg = decode_err(EVENT_DIAGNOSTIC, json!({ "level": "loud", "message": "x" }));
        assert!(msg.starts_with("`event.diagnostic`: "), "{msg}");
    }

    #[test]
    fn context_id_strips_controls_caps_and_keeps_unicode() {
        let msg = decode_err(
            EVENT_TICKET_UPSERTED,
            json!({ "ticket": { "id": "#4\u{1b}[31m2\nX" } }),
        );
        assert!(!msg.contains('\u{1b}'), "{msg:?}");
        assert!(!msg.contains('\n'), "{msg:?}");
        assert!(msg.contains("\"#4[31m2X\""), "{msg}");

        let long = "a".repeat(500);
        let ctx = context_id(Some(&Value::String(long)));
        assert_eq!(ctx, format!("\"{}…\"", "a".repeat(120)));
        let exact = "b".repeat(120);
        assert_eq!(
            context_id(Some(&Value::String(exact.clone()))),
            format!("\"{exact}\"")
        );

        let msg = decode_err(
            EVENT_TICKET_UPSERTED,
            json!({ "ticket": { "id": "#票-1" } }),
        );
        assert!(msg.contains("\"#票-1\""), "{msg}");
    }

    #[test]
    fn sanitize_display_strips_controls_without_truncating() {
        let long = "d".repeat(500);
        assert_eq!(sanitize_display(&long), long);
        assert_eq!(sanitize_display("a\u{1b}[0mb\u{7f}c\u{9b}d\te"), "a[0mbcde");
        assert_eq!(sanitize_display("票"), "票");
    }

    #[test]
    fn ticket_get_result_resolved_id_is_optional_on_the_wire() {
        let old: TicketGetResult =
            serde_json::from_value(json!({ "ticket": null, "diagnostics": [] })).unwrap();
        assert_eq!(old.resolved_id, None);
        let encoded = serde_json::to_value(&old).unwrap();
        assert!(encoded.get("resolved_id").is_none(), "{encoded}");

        let with = TicketGetResult {
            ticket: None,
            diagnostics: vec!["d".to_string()],
            resolved_id: Some("#9".to_string()),
        };
        let encoded = serde_json::to_value(&with).unwrap();
        assert_eq!(encoded["resolved_id"], "#9");
        let back: TicketGetResult = serde_json::from_value(encoded).unwrap();
        assert_eq!(back, with);
    }

    #[test]
    fn initialize_result_authenticated_user_is_additive() {
        let base = json!({ "protocol_version": 1, "name": "x", "version": "0" });
        let absent: InitializeResult = serde_json::from_value(base.clone()).unwrap();
        assert_eq!(absent.authenticated_user, None);

        let mut null = base.clone();
        null["authenticated_user"] = serde_json::Value::Null;
        let null: InitializeResult = serde_json::from_value(null).unwrap();
        assert_eq!(null.authenticated_user, None);

        let mut present = base;
        present["authenticated_user"] = json!("octocat");
        let present: InitializeResult = serde_json::from_value(present).unwrap();
        assert_eq!(present.authenticated_user.as_deref(), Some("octocat"));

        let encoded = serde_json::to_value(&absent).unwrap();
        assert!(encoded.get("authenticated_user").is_none(), "{encoded}");
        let encoded = serde_json::to_value(&present).unwrap();
        assert_eq!(encoded["authenticated_user"], "octocat");
    }
}
