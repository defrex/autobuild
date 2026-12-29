//! Ticket adapter client and watch handle (T-24): thin wrappers over the shared
//! [`crate::adapter_host`] that keep every user-facing `ticket adapter ...` string byte-identical.

#[cfg(test)]
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
#[cfg(test)]
use std::thread;
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

use anyhow::{Result, bail};

use crate::adapter_host::{
    self, HostLabel, InitInfo, SessionSpec, StderrCallback, WatchHandle, WatchItem, WatchSpec,
};
pub use crate::adapter_host::{AdapterCommand, SHUTDOWN_GRACE, SessionStopped};
#[cfg(test)]
pub(crate) use crate::adapter_host::{StdoutMsg, read_bounded_line, strip_inherited_ab_env};
use crate::config::{Config, TicketsConfig};
#[cfg(test)]
use crate::proc_group::{GroupChild as AdapterProcess, LeaderState};
use crate::tickets::protocol::{
    AdapterEvent, Capabilities, EmptyParams, InitializeParams, InitializeResult, JsonRpcError,
    METHOD_TICKET_ADD_BLOCKER, METHOD_TICKET_CREATE, METHOD_TICKET_GET, METHOD_TICKET_LIST,
    METHOD_TICKET_REMOVE_BLOCKER, METHOD_TICKET_SEARCH, METHOD_TICKET_UPDATE,
    METHOD_TICKET_VALIDATE, PROTOCOL_VERSION, TicketBlockerParams, TicketBlockerResult,
    TicketCreateParams, TicketCreateResult, TicketGetParams, TicketGetResult, TicketListParams,
    TicketListResult, TicketSearchParams, TicketSearchResult, TicketUpdateParams,
    TicketUpdateResult, TicketValidateParams, TicketValidateResult, error_code_name,
};
use crate::tickets::{build_init_config, effective_tickets_config};

/// Shared deadline of a short-lived session: spawn plus `initialize` plus the operation, or only
/// spawn plus `initialize` for `ticket.list` (tickets.md §3.4).
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-call bound on the `ticket.list` RPC itself, separate from the handshake's
/// [`DEFAULT_RPC_TIMEOUT`]. A hang guard, not a budget: a listing is read-only, still
/// stop-aware, and bounded by the adapter's own page cap, but a very large repository can take
/// longer than 30s to page through (tickets.md §3.4).
pub const LIST_RPC_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) static TICKET_HOST: HostLabel = HostLabel {
    kind: "ticket adapter",
    thread_prefix: "ab-ticket",
    not_found_hint: "install the adapter binary or set `[tickets].command = [...]` in autobuild.toml",
    rpc_error: ticket_rpc_error,
};

fn ticket_rpc_error(adapter_name: &str, err: JsonRpcError) -> anyhow::Error {
    AdapterRpcError::from_rpc(adapter_name, err).into()
}

impl InitInfo for InitializeResult {
    fn protocol_version(&self) -> u32 {
        self.protocol_version
    }
    fn adapter_name(&self) -> &str {
        &self.name
    }
    fn supports_watch(&self) -> bool {
        self.capabilities.watch
    }
}

/// Resolves the out-of-process adapter executable and arguments for `[tickets]`.
///
/// Returns `Ok(None)` when `[tickets].source == "local"` (zero subprocesses).
pub fn resolve_adapter_command(cfg: &TicketsConfig) -> Result<Option<AdapterCommand>> {
    let current_exe = std::env::current_exe().ok();
    resolve_adapter_command_with_exe(cfg, current_exe.as_deref())
}

pub(crate) fn resolve_adapter_command_with_exe(
    cfg: &TicketsConfig,
    current_exe: Option<&Path>,
) -> Result<Option<AdapterCommand>> {
    match cfg.source.as_str() {
        "local" => Ok(None),
        "github" | "linear" => match &cfg.command {
            Some(cmd) => AdapterCommand::from_argv(cmd, "tickets.command").map(Some),
            // First-party companions: `ab-tickets-github` / `ab-tickets-linear`.
            None => Ok(Some(AdapterCommand::companion(
                &format!("ab-tickets-{}", cfg.source),
                current_exe,
            ))),
        },
        "command" => {
            let Some(cmd) = &cfg.command else {
                bail!(
                    "autobuild.toml: tickets.command is required when tickets.source = \"command\""
                );
            };
            AdapterCommand::from_argv(cmd, "tickets.command").map(Some)
        }
        other => bail!(
            "invalid tickets.source `{other}` (expected \"local\", \"github\", \"linear\", or \"command\")"
        ),
    }
}

/// Definitive JSON-RPC 2.0 error returned by an external ticket adapter.
#[derive(Debug, Clone)]
pub struct AdapterRpcError {
    pub adapter_name: String,
    pub code: i64,
    pub message: String,
    pub data: Option<serde_json::Value>,
}

impl AdapterRpcError {
    pub fn from_rpc(adapter_name: impl Into<String>, err: JsonRpcError) -> Self {
        Self {
            adapter_name: adapter_name.into(),
            code: err.code,
            message: err.message,
            data: err.data,
        }
    }

    pub fn retry_after_seconds(&self) -> Option<u64> {
        self.data
            .as_ref()
            .and_then(|d| d.get("retry_after_seconds"))
            .and_then(|v| v.as_u64())
    }
}

impl fmt::Display for AdapterRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ticket adapter `{}` returned error {} ({}): {}",
            self.adapter_name,
            self.code,
            error_code_name(self.code),
            self.message
        )?;
        if let Some(retry) = self.retry_after_seconds() {
            write!(f, " (retry after {retry}s)")?;
        }
        Ok(())
    }
}

impl std::error::Error for AdapterRpcError {}

/// Returned when starting streaming watch mode on an adapter that declares `capabilities.watch = false`.
#[derive(Debug, Clone)]
pub struct WatchUnsupportedError {
    pub adapter_name: String,
}

impl fmt::Display for WatchUnsupportedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ticket adapter `{}` does not support capability `watch`",
            self.adapter_name
        )
    }
}

impl std::error::Error for WatchUnsupportedError {}

/// Ticket-labelled [`adapter_host::spawn_adapter_process`] (kept for the process-hygiene tests).
#[cfg(test)]
fn spawn_adapter_process(cmd: &AdapterCommand, repo_root: &Path) -> Result<AdapterProcess> {
    adapter_host::spawn_adapter_process(&TICKET_HOST, cmd, repo_root)
}

fn enforce_capability(adapter_name: &str, cap_name: &str, supported: bool) -> Result<()> {
    if supported {
        Ok(())
    } else {
        bail!("ticket adapter `{adapter_name}` does not support capability `{cap_name}`")
    }
}

/// JSON-RPC `method not found`.
const RPC_METHOD_NOT_FOUND: i64 = -32601;

/// The actionable error for `ab ticket search` against an adapter without
/// `ticket.search`: `detail` says how that was detected.
fn search_unsupported(adapter_name: &str, detail: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "ticket adapter `{adapter_name}` does not support capability `search` ({detail}); upgrade the adapter, or use `ab ticket list --all` and filter"
    )
}

fn enforce_create_capabilities(
    adapter_name: &str,
    caps: &Capabilities,
    params: &TicketCreateParams,
) -> Result<()> {
    if params.priority.as_deref().is_some_and(|p| p != "normal") {
        enforce_capability(adapter_name, "priority", caps.priority)?;
    }
    if !params.assignees.is_empty() {
        enforce_capability(adapter_name, "assignees", caps.assignees)?;
    }
    if !params.blocked_by.is_empty() {
        enforce_capability(adapter_name, "blockers", caps.blockers)?;
    }
    if params.kind.as_deref().is_some_and(|k| k != "work") || params.parent_id.is_some() {
        enforce_capability(adapter_name, "integration_tree", caps.integration_tree)?;
    }
    Ok(())
}

fn enforce_update_capabilities(
    adapter_name: &str,
    caps: &Capabilities,
    params: &TicketUpdateParams,
) -> Result<()> {
    if params.priority.is_some() {
        enforce_capability(adapter_name, "priority", caps.priority)?;
    }
    if params.assignees.is_some() {
        enforce_capability(adapter_name, "assignees", caps.assignees)?;
    }
    if params.kind.is_some() || params.parent_id.is_some() {
        enforce_capability(adapter_name, "integration_tree", caps.integration_tree)?;
    }
    Ok(())
}

/// An operation result paired with the session's **effective** [`TicketsConfig`]
/// ([`effective_tickets_config`]): `ready_assignee = "me"` resolved from this session's
/// `initialize`. Callers that evaluate ready eligibility (mirror write-throughs) must use
/// `tickets`, never the raw `[tickets]` config.
#[derive(Debug, Clone)]
pub struct Resolved<T> {
    pub value: T,
    pub tickets: TicketsConfig,
}

/// Short-lived JSON-RPC 2.0 client for CLI / `Service` ticket operations.
///
/// Each RPC spawns an adapter child process (`initialize` -> capability check -> single RPC ->
/// `shutdown`), enforces bounded timeouts, drains `stderr`, and reaps the child cleanly.
pub struct TicketAdapterClient {
    repo_root: PathBuf,
    config: Config,
    cmd: AdapterCommand,
    timeout: Duration,
    list_timeout: Duration,
    stop: Option<Arc<AtomicBool>>,
}

impl TicketAdapterClient {
    pub fn for_config(repo_root: &Path, config: &Config) -> Result<Self> {
        let Some(cmd) = resolve_adapter_command(&config.tickets)? else {
            bail!("TicketAdapterClient cannot be constructed for `[tickets].source = \"local\"`");
        };
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            config: config.clone(),
            cmd,
            timeout: DEFAULT_RPC_TIMEOUT,
            list_timeout: LIST_RPC_TIMEOUT,
            stop: None,
        })
    }

    /// Session deadline (default [`DEFAULT_RPC_TIMEOUT`]): spawn plus `initialize` plus the
    /// operation for every method except `ticket.list`, where it bounds only spawn plus
    /// `initialize` (the list RPC itself is bounded by [`Self::with_list_timeout`]).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Bound on the `ticket.list` RPC alone (default [`LIST_RPC_TIMEOUT`]): one fresh deadline
    /// taken when the call starts, covering the request write and the response wait. It
    /// replaces the session deadline for that RPC only; `initialize` stays bounded by
    /// [`Self::with_timeout`].
    pub fn with_list_timeout(mut self, timeout: Duration) -> Self {
        self.list_timeout = timeout;
        self
    }

    /// The `ticket.list` RPC bound (see [`Self::with_list_timeout`]).
    pub fn list_timeout(&self) -> Duration {
        self.list_timeout
    }

    /// Makes every session stop-aware: once `stop` is set, the in-flight `initialize` / operation
    /// RPC (including a blocked stdin write) returns [`SessionStopped`] within ~100ms and the
    /// adapter process group is killed and reaped before the call returns.
    pub fn with_stop(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Runs one session. The effective config is computed from `initialize` **before** `op`, so
    /// an unresolved `ready_assignee = "me"` fails the session (and kills the adapter's process
    /// group) before any operation RPC — in particular before any write — is sent.
    fn execute_session<R, F>(&self, op: F) -> Result<(InitializeResult, Resolved<R>)>
    where
        F: FnOnce(&InitializeResult, &adapter_host::SessionIo<'_>) -> Result<R>,
    {
        let init_params = InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            repo_root: self.repo_root.display().to_string(),
            base_branch: self.config.base_branch.clone(),
            config: build_init_config(&self.config),
        };
        adapter_host::execute_session(
            SessionSpec {
                label: &TICKET_HOST,
                cmd: &self.cmd,
                repo_root: &self.repo_root,
                init_params: &init_params,
                protocol_version: PROTOCOL_VERSION,
                timeout: self.timeout,
                stop: self.stop.as_deref(),
            },
            |init, io| {
                let tickets = effective_tickets_config(&self.config.tickets, init)?;
                let value = op(init, io)?;
                Ok(Resolved { value, tickets })
            },
        )
    }

    pub fn list(
        &self,
        status: Option<&str>,
        include_closed: bool,
    ) -> Result<Resolved<TicketListResult>> {
        let params = TicketListParams {
            status: status.map(ToString::to_string),
            include_closed,
        };
        let (_, res) = self.execute_session(|init, io| {
            io.rpc_within(METHOD_TICKET_LIST, &params, &init.name, self.list_timeout)
        })?;
        Ok(res)
    }

    /// `ticket.search`. Refused before any RPC unless the adapter advertises
    /// `capabilities.search`; an adapter that advertises it but answers
    /// `-32601` gets the same actionable error instead of a raw
    /// method-not-found.
    pub fn search(
        &self,
        query: &str,
        status: Option<&str>,
        limit: u32,
    ) -> Result<Resolved<TicketSearchResult>> {
        let params = TicketSearchParams {
            query: query.to_string(),
            status: status.map(ToString::to_string),
            limit: Some(limit),
        };
        let (_, res) = self.execute_session(|init, io| {
            if !init.capabilities.search {
                return Err(search_unsupported(
                    &init.name,
                    "capabilities.search = false",
                ));
            }
            io.rpc(METHOD_TICKET_SEARCH, &params, &init.name)
                .map_err(|e| match e.downcast_ref::<AdapterRpcError>() {
                    Some(rpc) if rpc.code == RPC_METHOD_NOT_FOUND => {
                        search_unsupported(&init.name, "it does not implement `ticket.search`")
                    }
                    _ => e,
                })
        })?;
        Ok(res)
    }

    pub fn get(&self, id: &str) -> Result<Resolved<TicketGetResult>> {
        let params = TicketGetParams { id: id.to_string() };
        let (_, res) =
            self.execute_session(|init, io| io.rpc(METHOD_TICKET_GET, &params, &init.name))?;
        Ok(res)
    }

    pub fn create(&self, params: &TicketCreateParams) -> Result<Resolved<TicketCreateResult>> {
        let (_, res) = self.execute_session(|init, io| {
            enforce_create_capabilities(&init.name, &init.capabilities, params)?;
            io.rpc(METHOD_TICKET_CREATE, params, &init.name)
        })?;
        Ok(res)
    }

    pub fn update(&self, params: &TicketUpdateParams) -> Result<Resolved<TicketUpdateResult>> {
        self.update_guarded(params, || Ok(()))
    }

    /// Recheck ownership after the blocking initialize handshake, immediately
    /// before sending a terminal ticket mutation.
    pub(crate) fn update_guarded(
        &self,
        params: &TicketUpdateParams,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<Resolved<TicketUpdateResult>> {
        let (_, res) = self.execute_session(|init, io| {
            enforce_update_capabilities(&init.name, &init.capabilities, params)?;
            check()?;
            io.rpc(METHOD_TICKET_UPDATE, params, &init.name)
        })?;
        Ok(res)
    }

    pub fn add_blocker(&self, id: &str, blocker_id: &str) -> Result<Resolved<TicketBlockerResult>> {
        let params = TicketBlockerParams {
            id: id.to_string(),
            blocker_id: blocker_id.to_string(),
        };
        let (_, res) = self.execute_session(|init, io| {
            enforce_capability(&init.name, "blockers", init.capabilities.blockers)?;
            io.rpc(METHOD_TICKET_ADD_BLOCKER, &params, &init.name)
        })?;
        Ok(res)
    }

    pub fn remove_blocker(
        &self,
        id: &str,
        blocker_id: &str,
    ) -> Result<Resolved<TicketBlockerResult>> {
        let params = TicketBlockerParams {
            id: id.to_string(),
            blocker_id: blocker_id.to_string(),
        };
        let (_, res) = self.execute_session(|init, io| {
            enforce_capability(&init.name, "blockers", init.capabilities.blockers)?;
            io.rpc(METHOD_TICKET_REMOVE_BLOCKER, &params, &init.name)
        })?;
        Ok(res)
    }

    /// Runs `initialize` and (when `capabilities.validate` is true) `ticket.validate`.
    ///
    /// When an adapter declares `capabilities.validate = false`, degrades gracefully to
    /// `ok: true` with an actionable warning rather than failing with a capability error.
    /// An unresolved `ready_assignee = "me"` fails before `ticket.validate` (see
    /// [`effective_tickets_config`]).
    pub fn validate(&self) -> Result<(InitializeResult, TicketValidateResult)> {
        let (init, res) = self.execute_session(|init, io| {
            if !init.capabilities.validate {
                return Ok(TicketValidateResult {
                    ok: true,
                    errors: Vec::new(),
                    warnings: vec![format!(
                        "ticket adapter `{}` does not support deep validation (capabilities.validate = false); handshake succeeded",
                        init.name
                    )],
                });
            }
            io.rpc(METHOD_TICKET_VALIDATE, &TicketValidateParams {}, &init.name)
        })?;
        Ok((init, res.value))
    }
}

/// Items emitted by [`TicketAdapterWatchHandle::events`].
pub type WatchStreamItem = WatchItem<AdapterEvent>;

fn watch_unsupported(adapter_name: String) -> anyhow::Error {
    WatchUnsupportedError { adapter_name }.into()
}

/// Long-lived streaming watch handle for `ab up` Supervisor push-sync.
pub struct TicketAdapterWatchHandle {
    init: InitializeResult,
    effective_tickets: TicketsConfig,
    inner: WatchHandle<AdapterEvent>,
}

impl TicketAdapterWatchHandle {
    pub fn start(
        repo_root: &Path,
        config: &Config,
        rpc_timeout: Duration,
        stderr_cb: Option<StderrCallback>,
    ) -> Result<Self> {
        Self::start_with_stop(repo_root, config, rpc_timeout, stderr_cb, None)
    }

    /// Like [`Self::start`], but the `initialize` / `watch.start` handshake observes `stop`
    /// (100ms slices) so a Supervisor shutdown during startup returns promptly.
    pub fn start_with_stop(
        repo_root: &Path,
        config: &Config,
        rpc_timeout: Duration,
        stderr_cb: Option<StderrCallback>,
        stop: Option<&AtomicBool>,
    ) -> Result<Self> {
        let Some(cmd) = resolve_adapter_command(&config.tickets)? else {
            bail!("TicketAdapterWatchHandle cannot be started for `[tickets].source = \"local\"`");
        };
        let init_params = InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            repo_root: repo_root.display().to_string(),
            base_branch: config.base_branch.clone(),
            config: build_init_config(config),
        };
        // Resolve the effective config synchronously during startup, before `watch.start`, so
        // no poll (or read-triggered upstream heal) ever runs on an unresolved identity.
        let effective = std::cell::RefCell::new(None::<TicketsConfig>);
        let validate_init = |init: &InitializeResult| -> Result<()> {
            *effective.borrow_mut() = Some(effective_tickets_config(&config.tickets, init)?);
            Ok(())
        };
        let (inner, init) = WatchHandle::start(
            WatchSpec {
                cmd: &cmd,
                repo_root,
                init_params: &init_params,
                watch_start_params: &EmptyParams {},
                protocol_version: PROTOCOL_VERSION,
                rpc_timeout,
                stderr_cb,
                stop,
                unsupported: watch_unsupported,
                validate_init: Some(&validate_init),
            },
            &TICKET_HOST,
            AdapterEvent::from_notification,
        )?;
        let Some(effective_tickets) = effective.into_inner() else {
            bail!("ticket adapter watch started without resolving the effective [tickets] config");
        };
        Ok(Self {
            init,
            effective_tickets,
            inner,
        })
    }

    pub fn init_info(&self) -> &InitializeResult {
        &self.init
    }

    /// The effective [`TicketsConfig`] resolved from this watch session's `initialize`
    /// (`ready_assignee = "me"` substituted with the authenticated login).
    pub fn effective_tickets(&self) -> &TicketsConfig {
        &self.effective_tickets
    }

    pub fn events(&self) -> &mpsc::Receiver<WatchStreamItem> {
        self.inner.events()
    }

    pub fn stop(self) {
        self.inner.stop();
    }

    #[cfg(test)]
    fn leader_pid(&self) -> Option<u32> {
        self.inner.leader_pid()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;
    use tempfile::TempDir;

    #[test]
    fn resolve_adapter_command_matrix() {
        // 1. local -> None
        let local_cfg = TicketsConfig::default();
        assert_eq!(
            resolve_adapter_command_with_exe(&local_cfg, None).unwrap(),
            None
        );

        // 2. command without command list -> error
        let bad_cmd = TicketsConfig {
            source: "command".to_string(),
            command: None,
            ..TicketsConfig::default()
        };
        assert!(resolve_adapter_command_with_exe(&bad_cmd, None).is_err());

        // 3. command with args -> exact command
        let ok_cmd = TicketsConfig {
            source: "command".to_string(),
            command: Some(vec![
                "/usr/bin/python3".to_string(),
                "adapter.py".to_string(),
            ]),
            ..TicketsConfig::default()
        };
        assert_eq!(
            resolve_adapter_command_with_exe(&ok_cmd, None).unwrap(),
            Some(AdapterCommand {
                program: PathBuf::from("/usr/bin/python3"),
                args: vec!["adapter.py".to_string()],
            })
        );

        // 4. github with explicit command override -> uses override even if sibling exists
        let tmp = TempDir::new().unwrap();
        let fake_ab = tmp.path().join("ab");
        let fake_sibling = tmp
            .path()
            .join(format!("ab-tickets-github{}", std::env::consts::EXE_SUFFIX));
        fs::write(&fake_ab, "").unwrap();
        fs::write(&fake_sibling, "").unwrap();

        let gh_override = TicketsConfig {
            source: "github".to_string(),
            command: Some(vec!["custom-gh".to_string(), "--flag".to_string()]),
            ..TicketsConfig::default()
        };
        assert_eq!(
            resolve_adapter_command_with_exe(&gh_override, Some(&fake_ab)).unwrap(),
            Some(AdapterCommand {
                program: PathBuf::from("custom-gh"),
                args: vec!["--flag".to_string()],
            })
        );

        // 5. github without override + sibling present -> uses sibling
        let gh_default = TicketsConfig {
            source: "github".to_string(),
            command: None,
            ..TicketsConfig::default()
        };
        assert_eq!(
            resolve_adapter_command_with_exe(&gh_default, Some(&fake_ab)).unwrap(),
            Some(AdapterCommand {
                program: fake_sibling.clone(),
                args: Vec::new(),
            })
        );

        // 6. github without override + sibling absent -> falls back to PATH binary name
        fs::remove_file(&fake_sibling).unwrap();
        assert_eq!(
            resolve_adapter_command_with_exe(&gh_default, Some(&fake_ab)).unwrap(),
            Some(AdapterCommand {
                program: PathBuf::from(format!(
                    "ab-tickets-github{}",
                    std::env::consts::EXE_SUFFIX
                )),
                args: Vec::new(),
            })
        );

        // 7. linear with explicit command override -> uses override even if sibling exists
        let linear_sibling = tmp
            .path()
            .join(format!("ab-tickets-linear{}", std::env::consts::EXE_SUFFIX));
        fs::write(&linear_sibling, "").unwrap();
        let linear_override = TicketsConfig {
            source: "linear".to_string(),
            command: Some(vec!["env".to_string(), "custom-linear".to_string()]),
            ..TicketsConfig::default()
        };
        assert_eq!(
            resolve_adapter_command_with_exe(&linear_override, Some(&fake_ab)).unwrap(),
            Some(AdapterCommand {
                program: PathBuf::from("env"),
                args: vec!["custom-linear".to_string()],
            })
        );

        // 8. linear without override + sibling present -> uses the linear sibling
        let linear_default = TicketsConfig {
            source: "linear".to_string(),
            command: None,
            ..TicketsConfig::default()
        };
        assert_eq!(
            resolve_adapter_command_with_exe(&linear_default, Some(&fake_ab)).unwrap(),
            Some(AdapterCommand {
                program: linear_sibling.clone(),
                args: Vec::new(),
            })
        );

        // 9. linear without override + sibling absent -> falls back to PATH binary name
        fs::remove_file(&linear_sibling).unwrap();
        assert_eq!(
            resolve_adapter_command_with_exe(&linear_default, Some(&fake_ab)).unwrap(),
            Some(AdapterCommand {
                program: PathBuf::from(format!(
                    "ab-tickets-linear{}",
                    std::env::consts::EXE_SUFFIX
                )),
                args: Vec::new(),
            })
        );

        // 10. unknown source -> error naming every accepted value
        let unknown = TicketsConfig {
            source: "jira".to_string(),
            ..TicketsConfig::default()
        };
        let err = resolve_adapter_command_with_exe(&unknown, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("expected \"local\", \"github\", \"linear\", or \"command\""),
            "{err}"
        );
    }

    #[test]
    fn read_bounded_line_recovers_after_oversized_line() {
        let input = format!("{{\"ok\":1}}\n{}\n{{\"ok\":2}}\n", "x".repeat(200));
        let mut cursor = Cursor::new(input.into_bytes());
        assert_eq!(
            read_bounded_line(&mut cursor, 64),
            StdoutMsg::Line("{\"ok\":1}\n".to_string())
        );
        assert_eq!(read_bounded_line(&mut cursor, 64), StdoutMsg::TooLong(201));
        assert_eq!(
            read_bounded_line(&mut cursor, 64),
            StdoutMsg::Line("{\"ok\":2}\n".to_string())
        );
        assert_eq!(read_bounded_line(&mut cursor, 64), StdoutMsg::Eof);
    }

    #[test]
    fn capability_enforcement_matrix() {
        let minimal_caps = Capabilities::default();

        // Plain create (normal priority, work kind, no assignees/blockers/parent) passes!
        let plain_create = TicketCreateParams {
            title: "Plain".to_string(),
            body: String::new(),
            status: "ready".to_string(),
            target_branch: None,
            labels: vec!["bug".to_string()],
            priority: None,
            assignees: vec![],
            blocked_by: vec![],
            kind: None,
            parent_id: None,
        };
        enforce_create_capabilities("minimal", &minimal_caps, &plain_create).unwrap();

        // Explicit default values (`normal`, `work`) also pass without capability
        let default_vals_create = TicketCreateParams {
            priority: Some("normal".to_string()),
            kind: Some("work".to_string()),
            ..plain_create.clone()
        };
        enforce_create_capabilities("minimal", &minimal_caps, &default_vals_create).unwrap();

        // Non-normal priority fails naming adapter
        let prio_err = enforce_create_capabilities(
            "minimal",
            &minimal_caps,
            &TicketCreateParams {
                priority: Some("high".to_string()),
                ..plain_create.clone()
            },
        )
        .unwrap_err();
        assert!(prio_err.to_string().contains("minimal"));
        assert!(prio_err.to_string().contains("priority"));

        // Assignees fail naming adapter
        let assignee_err = enforce_create_capabilities(
            "minimal",
            &minimal_caps,
            &TicketCreateParams {
                assignees: vec!["alice".to_string()],
                ..plain_create.clone()
            },
        )
        .unwrap_err();
        assert!(assignee_err.to_string().contains("minimal"));
        assert!(assignee_err.to_string().contains("assignees"));

        // Blockers fail naming adapter
        let blocker_err = enforce_create_capabilities(
            "minimal",
            &minimal_caps,
            &TicketCreateParams {
                blocked_by: vec!["#1".to_string()],
                ..plain_create.clone()
            },
        )
        .unwrap_err();
        assert!(blocker_err.to_string().contains("blockers"));

        // Node kind or parent_id fail integration_tree
        assert!(
            enforce_create_capabilities(
                "minimal",
                &minimal_caps,
                &TicketCreateParams {
                    kind: Some("node".to_string()),
                    ..plain_create.clone()
                },
            )
            .unwrap_err()
            .to_string()
            .contains("integration_tree")
        );
        assert!(
            enforce_create_capabilities(
                "minimal",
                &minimal_caps,
                &TicketCreateParams {
                    parent_id: Some("#1".to_string()),
                    ..plain_create
                },
            )
            .unwrap_err()
            .to_string()
            .contains("integration_tree")
        );

        // Update capability checks
        let plain_update = TicketUpdateParams {
            id: "#1".to_string(),
            title: Some("New".to_string()),
            ..TicketUpdateParams::default()
        };
        enforce_update_capabilities("minimal", &minimal_caps, &plain_update).unwrap();
        assert!(
            enforce_update_capabilities(
                "minimal",
                &minimal_caps,
                &TicketUpdateParams {
                    priority: Some("normal".to_string()),
                    ..plain_update.clone()
                },
            )
            .is_err()
        );
        assert!(
            enforce_update_capabilities(
                "minimal",
                &minimal_caps,
                &TicketUpdateParams {
                    assignees: Some(vec![]),
                    ..plain_update.clone()
                },
            )
            .is_err()
        );
        assert!(
            enforce_update_capabilities(
                "minimal",
                &minimal_caps,
                &TicketUpdateParams {
                    parent_id: Some(None),
                    ..plain_update
                },
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn short_lived_client_handles_protocol_mismatch_timeout_stderr_and_crash() {
        let tmp = TempDir::new().unwrap();
        let make_cfg = |script: &str| {
            let mut cfg = Config::default();
            cfg.tickets.source = "command".to_string();
            cfg.tickets.command =
                Some(vec!["sh".to_string(), "-c".to_string(), script.to_string()]);
            cfg
        };

        // 1. Protocol version mismatch
        let mismatch_cfg = make_cfg(
            r#"read line; printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":99,"name":"bad","version":"0.1","capabilities":{},"warnings":[]}}\n'"#,
        );
        let err = TicketAdapterClient::for_config(tmp.path(), &mismatch_cfg)
            .unwrap()
            .list(None, false)
            .unwrap_err();
        assert!(err.to_string().contains("protocol_version 99"), "{err}");

        // 2. Hung adapter hits bounded timeout and is killed cleanly
        let hang_cfg = make_cfg("sleep 30");
        let started = Instant::now();
        let err = TicketAdapterClient::for_config(tmp.path(), &hang_cfg)
            .unwrap()
            .with_timeout(Duration::from_millis(250))
            .list(None, false)
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(3));

        // 3. Heavy stderr drainage (>64 KiB pipe buffer) does not deadlock + succeeds
        let heavy_stderr_cfg = make_cfg(
            r#"
read line
i=0
while [ "$i" -lt 400 ]; do
  echo "stderr diagnostic line $i padding padding padding padding padding padding padding padding" >&2
  i=$((i+1))
done
printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":1,"name":"noisy","version":"0.1","capabilities":{},"warnings":[]}}\n'
read line2
printf '{"jsonrpc":"2.0","id":2,"result":{"tickets":[],"diagnostics":[]}}\n'
read line3
printf '{"jsonrpc":"2.0","id":99,"result":{"ok":true}}\n'
"#,
        );
        let res = TicketAdapterClient::for_config(tmp.path(), &heavy_stderr_cfg)
            .unwrap()
            .with_timeout(Duration::from_secs(5))
            .list(None, false)
            .unwrap();
        assert!(res.value.tickets.is_empty());

        // 4. Crash after reading `initialize` and writing stderr reports the stderr tail. The
        //    fixture reads the request first so the failure is always the stdout-EOF path (the
        //    EPIPE-on-`initialize` path is covered by
        //    `short_lived_client_reports_stderr_when_initialize_write_gets_epipe`).
        let crash_cfg = make_cfg(r#"read line; echo "fatal auth error" >&2; exit 42"#);
        let err = TicketAdapterClient::for_config(tmp.path(), &crash_cfg)
            .unwrap()
            .list(None, false)
            .unwrap_err();
        assert!(err.to_string().contains("fatal auth error"), "{err}");
        assert!(err.to_string().contains("exited prematurely"), "{err}");

        // 5. Watch stop tolerates EPIPE when child already exited
        let epipe_watch_cfg = make_cfg(
            r#"
read line
printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":1,"name":"epipe","version":"0.1","capabilities":{"watch":true},"warnings":[]}}\n'
read line2
printf '{"jsonrpc":"2.0","id":2,"result":{"watching":true}}\n'
exit 0
"#,
        );
        let handle = TicketAdapterWatchHandle::start(
            tmp.path(),
            &epipe_watch_cfg,
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        // Wait for Disconnected so child is definitely gone, then stop() must not panic/hang.
        let item = handle
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(matches!(item, WatchStreamItem::Disconnected { .. }));
        handle.stop();
    }

    #[cfg(unix)]
    #[test]
    fn short_lived_client_reports_stderr_when_initialize_write_gets_epipe() {
        // The adapter crashes without ever reading stdin. A >1 MiB `initialize` request (via a
        // huge `create_labels` entry) exceeds the pipe capacity, so the write cannot complete
        // before the child exits and always fails with EPIPE, never racing to stdout EOF.
        let tmp = TempDir::new().unwrap();
        let mut cfg = sh_cfg(r#"echo "fatal auth error" >&2; exit 42"#);
        cfg.tickets.create_labels = vec!["x".repeat(1 << 20)];

        let started = Instant::now();
        let err = TicketAdapterClient::for_config(tmp.path(), &cfg)
            .unwrap()
            .with_timeout(Duration::from_secs(5))
            .list(None, false)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("closed its stdin before accepting JSON-RPC `initialize`"),
            "{msg}"
        );
        assert!(msg.contains("fatal auth error"), "{msg}");
        // Load-sensitive smoke check: failure must not wait out the 5s RPC deadline.
        assert!(started.elapsed() < Duration::from_secs(3), "{msg}");

        let err =
            match TicketAdapterWatchHandle::start(tmp.path(), &cfg, Duration::from_secs(5), None) {
                Ok(handle) => {
                    handle.stop();
                    panic!("watch start unexpectedly succeeded");
                }
                Err(err) => err,
            };
        let msg = err.to_string();
        assert!(
            msg.contains("closed its stdin before accepting JSON-RPC `initialize`"),
            "{msg}"
        );
        assert!(msg.contains("fatal auth error"), "{msg}");
    }

    /// T-63 Phase 0 regression net: the exact rendered text of the ticket adapter's user-facing
    /// errors must survive the extraction of the shared adapter host byte-for-byte.
    #[cfg(unix)]
    #[test]
    fn adapter_error_text_is_stable() {
        let tmp = TempDir::new().unwrap();

        // Not-found executable.
        let mut cfg = Config::default();
        cfg.tickets.source = "command".to_string();
        cfg.tickets.command = Some(vec!["/nonexistent/ab-ticket-adapter-xyz".to_string()]);
        let err = TicketAdapterClient::for_config(tmp.path(), &cfg)
            .unwrap()
            .list(None, false)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "ticket adapter executable `/nonexistent/ab-ticket-adapter-xyz` not found on PATH or beside `ab`; install the adapter binary or set `[tickets].command = [...]` in autobuild.toml"
        );

        // Protocol-version mismatch.
        let mismatch = sh_cfg(
            r#"read line; printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":99,"name":"bad","version":"0.1","capabilities":{},"warnings":[]}}\n'"#,
        );
        let err = TicketAdapterClient::for_config(tmp.path(), &mismatch)
            .unwrap()
            .list(None, false)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "ticket adapter `bad` reported unsupported protocol_version 99 (expected 1)"
        );

        // RPC timeout (no stderr output => no suffix).
        let err = TicketAdapterClient::for_config(tmp.path(), &sh_cfg("exec sleep 30"))
            .unwrap()
            .with_timeout(Duration::from_millis(200))
            .list(None, false)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "timed out waiting for ticket adapter `sh` response to `initialize`"
        );

        // RPC error returned by the adapter.
        let rpc_err = sh_cfg(&format!(
            r#"read l1; echo "diag line" >&2; {SH_INIT_OK}; read l2; printf '{{"jsonrpc":"2.0","id":2,"error":{{"code":-32005,"message":"slow down","data":{{"retry_after_seconds":7}}}}}}\n'; read l3"#
        ));
        let err = TicketAdapterClient::for_config(tmp.path(), &rpc_err)
            .unwrap()
            .with_timeout(Duration::from_secs(5))
            .list(None, false)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "ticket adapter `sh` returned error -32005 (rate_limited): slow down (retry after 7s)"
        );

        // Exit with stderr tail.
        let crash = sh_cfg(r#"read line; echo "fatal auth error" >&2; exit 42"#);
        let err = TicketAdapterClient::for_config(tmp.path(), &crash)
            .unwrap()
            .with_timeout(Duration::from_secs(5))
            .list(None, false)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "ticket adapter `sh` exited prematurely during `initialize`; adapter stderr:\nfatal auth error"
        );

        // Watch unsupported.
        let no_watch = sh_cfg(
            r#"read line; printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":1,"name":"nowatch","version":"0.1","capabilities":{},"warnings":[]}}\n'; read l2"#,
        );
        let err = match TicketAdapterWatchHandle::start(
            tmp.path(),
            &no_watch,
            Duration::from_secs(5),
            None,
        ) {
            Ok(handle) => {
                handle.stop();
                panic!("watch start unexpectedly succeeded");
            }
            Err(err) => err,
        };
        assert!(err.downcast_ref::<WatchUnsupportedError>().is_some());
        assert_eq!(
            err.to_string(),
            "ticket adapter `nowatch` does not support capability `watch`"
        );
    }

    #[test]
    fn strip_inherited_ab_env_removes_every_ab_prefixed_key() {
        let parent_keys = [
            "AB_REPO_ROOT",
            "AB_BUILD",
            "AB_ACTOR",
            "AB_ROLE",
            "AB_TURN_ID",
            "AB_BUILD_BRANCH",
            "AB_TARGET_BRANCH",
            "AB_SOME_FUTURE_VAR",
            "PATH",
            "HOME",
            "XAB_NOT_OURS",
        ];
        let mut cmd = Command::new("true");
        strip_inherited_ab_env(&mut cmd, parent_keys.iter().map(OsString::from));
        let mut removed: Vec<String> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        removed.sort();
        assert_eq!(
            removed,
            vec![
                "AB_ACTOR",
                "AB_BUILD",
                "AB_BUILD_BRANCH",
                "AB_REPO_ROOT",
                "AB_ROLE",
                "AB_SOME_FUTURE_VAR",
                "AB_TARGET_BRANCH",
                "AB_TURN_ID",
            ]
        );
        assert!(cmd.get_envs().all(|(_, v)| v.is_none()));
    }

    #[cfg(unix)]
    fn sh_cfg(script: &str) -> Config {
        let mut cfg = Config::default();
        cfg.tickets.source = "command".to_string();
        cfg.tickets.command = Some(vec!["sh".to_string(), "-c".to_string(), script.to_string()]);
        cfg
    }

    #[cfg(unix)]
    const SH_INIT_OK: &str = r#"printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":1,"name":"sh","version":"0.1","capabilities":{"watch":true},"warnings":[]}}\n'"#;

    /// Generic Python adapter for `ready_assignee = "me"` tests: records every method in
    /// `argv[1]`, answers `initialize` with `authenticated_user = argv[2]` when non-empty, and
    /// advertises `capabilities.scope` when `argv[3] == "scope"` (recording any received
    /// `config.scope_label` as a `scope_label=<x>` trace line).
    const PY_IDENTITY_ADAPTER: &str = r##"
import json, sys
trace, user = sys.argv[1], sys.argv[2]
scope = len(sys.argv) > 3 and sys.argv[3] == "scope"
def out(i, r):
    sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":i,"result":r}) + "\n"); sys.stdout.flush()
T = {"id":"#1","title":"t","status":"ready","assignees":["octocat"],
     "created_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-01T00:00:00Z"}
for line in sys.stdin:
    req = json.loads(line); m, i = req.get("method"), req.get("id")
    with open(trace, "a") as f: f.write(m + "\n")
    if m == "initialize":
        r = {"protocol_version":1,"name":"py","version":"0","warnings":["token lacks a user"],
             "capabilities":{"watch":True,"validate":True,"assignees":True,"scope":scope}}
        if user: r["authenticated_user"] = user
        sl = req.get("params", {}).get("config", {}).get("scope_label")
        if sl is not None:
            with open(trace, "a") as f: f.write("scope_label=" + sl + "\n")
        out(i, r)
    elif m == "ticket.list": out(i, {"tickets":[T],"diagnostics":[]})
    elif m == "ticket.get": out(i, {"ticket":T,"diagnostics":[]})
    elif m == "ticket.update": out(i, {"ticket":T,"diagnostics":[]})
    elif m == "ticket.validate": out(i, {"ok":True,"errors":[],"warnings":[]})
    elif m == "watch.start": out(i, {"watching":True})
    elif m == "watch.stop": out(i, {"watching":False})
    elif m == "shutdown":
        out(i, {"ok":True}); break
"##;

    /// A search adapter: records every method in `argv[1]`; `argv[2]` is `nocap` (no
    /// `capabilities.search`), `nomethod` (advertises it but answers `-32601`), or `ok`.
    const PY_SEARCH_ADAPTER: &str = r##"
import json, sys
trace, mode = sys.argv[1], sys.argv[2]
def send(m): sys.stdout.write(json.dumps(m) + "\n"); sys.stdout.flush()
def out(i, r): send({"jsonrpc":"2.0","id":i,"result":r})
T = {"id":"#7","title":"found","status":"done",
     "created_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-01T00:00:00Z"}
for line in sys.stdin:
    req = json.loads(line); m, i = req.get("method"), req.get("id")
    with open(trace, "a") as f: f.write(m + " " + json.dumps(req.get("params")) + "\n")
    if m == "initialize":
        out(i, {"protocol_version":1,"name":"py","version":"0","warnings":[],
                "capabilities":{"search": mode != "nocap"}})
    elif m == "ticket.search" and mode == "ok": out(i, {"tickets":[T],"diagnostics":["d"]})
    elif m == "shutdown":
        out(i, {"ok":True}); break
    else: send({"jsonrpc":"2.0","id":i,"error":{"code":-32601,"message":"method not found"}})
"##;

    #[test]
    fn search_capability_gate() {
        let tmp = TempDir::new().unwrap();
        let trace = tmp.path().join("trace");
        let client = |mode: &str| {
            let mut cfg = Config::default();
            cfg.tickets.source = "command".to_string();
            cfg.tickets.command = Some(vec![
                "python3".to_string(),
                "-c".to_string(),
                PY_SEARCH_ADAPTER.to_string(),
                trace.display().to_string(),
                mode.to_string(),
            ]);
            TicketAdapterClient::for_config(tmp.path(), &cfg)
                .unwrap()
                .with_timeout(Duration::from_secs(10))
        };
        let assert_actionable = |err: &anyhow::Error, detail: &str| {
            let msg = format!("{err:#}");
            assert!(
                msg.contains("ticket adapter `py` does not support capability `search`"),
                "{msg}"
            );
            assert!(msg.contains(detail), "{msg}");
            assert!(msg.contains("ab ticket list --all"), "{msg}");
            assert!(!msg.contains("method_not_found"), "{msg}");
        };

        // No capability: refused before any `ticket.search` is sent.
        let err = client("nocap").search("dup", None, 30).unwrap_err();
        assert_actionable(&err, "capabilities.search = false");
        let seen = traced(&trace);
        assert!(
            !seen.iter().any(|l| l.starts_with("ticket.search")),
            "{seen:?}"
        );
        fs::remove_file(&trace).unwrap();

        // Advertised but unimplemented: the -32601 is mapped.
        let err = client("nomethod").search("dup", None, 30).unwrap_err();
        assert_actionable(&err, "does not implement `ticket.search`");
        fs::remove_file(&trace).unwrap();

        // Supported: params reach the adapter and the result comes back.
        let res = client("ok").search("dup terms", Some("done"), 5).unwrap();
        assert_eq!(res.value.tickets.len(), 1);
        assert_eq!(res.value.tickets[0].id, "#7");
        assert_eq!(res.value.diagnostics, vec!["d"]);
        let seen = traced(&trace);
        let sent = seen
            .iter()
            .find_map(|l| l.strip_prefix("ticket.search "))
            .expect("ticket.search sent");
        let sent: serde_json::Value = serde_json::from_str(sent).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({"query": "dup terms", "status": "done", "limit": 5})
        );
    }

    fn identity_cfg(trace: &Path, user: &str, ready_assignee: Option<&str>) -> Config {
        let mut cfg = Config::default();
        cfg.tickets.source = "command".to_string();
        cfg.tickets.ready_assignee = ready_assignee.map(ToString::to_string);
        cfg.tickets.command = Some(vec![
            "python3".to_string(),
            "-c".to_string(),
            PY_IDENTITY_ADAPTER.to_string(),
            trace.display().to_string(),
            user.to_string(),
        ]);
        cfg
    }

    fn traced(trace: &Path) -> Vec<String> {
        fs::read_to_string(trace)
            .unwrap_or_default()
            .lines()
            .map(ToString::to_string)
            .collect()
    }

    fn assert_identity_error(err: &anyhow::Error) {
        let msg = format!("{err:#}");
        assert!(msg.contains("ticket adapter `py`"), "{msg}");
        assert!(msg.contains("ready_assignee"), "{msg}");
        assert!(msg.contains("literal login"), "{msg}");
        assert!(msg.contains("token lacks a user"), "{msg}");
    }

    #[test]
    fn unresolved_ready_assignee_me_fails_before_any_operation_rpc() {
        let tmp = TempDir::new().unwrap();
        let trace = tmp.path().join("trace");
        let client =
            TicketAdapterClient::for_config(tmp.path(), &identity_cfg(&trace, "", Some("me")))
                .unwrap()
                .with_timeout(Duration::from_secs(10));

        assert_identity_error(&client.list(Some("ready"), false).unwrap_err());
        assert_identity_error(&client.get("#1").unwrap_err());
        let update = TicketUpdateParams {
            id: "#1".to_string(),
            status: Some("in_progress".to_string()),
            ..TicketUpdateParams::default()
        };
        assert_identity_error(&client.update(&update).unwrap_err());
        assert_identity_error(&client.validate().unwrap_err());
        let seen = traced(&trace);
        assert!(
            seen.iter().all(|m| m == "initialize" || m == "shutdown"),
            "no operation RPC may be sent: {seen:?}"
        );
        assert_eq!(seen.iter().filter(|m| *m == "initialize").count(), 4);

        fs::remove_file(&trace).unwrap();
        let err = match TicketAdapterWatchHandle::start(
            tmp.path(),
            &identity_cfg(&trace, "", Some("me")),
            Duration::from_secs(10),
            None,
        ) {
            Ok(_) => panic!("watch must not start with an unresolved ready_assignee"),
            Err(err) => err,
        };
        assert_identity_error(&err);
        let seen = traced(&trace);
        assert!(!seen.iter().any(|m| m == "watch.start"), "{seen:?}");
    }

    #[test]
    fn scope_label_requires_adapter_scope_capability_before_any_operation_rpc() {
        let tmp = TempDir::new().unwrap();
        let trace = tmp.path().join("trace");
        let scoped = |caps: &str| {
            let mut cfg = identity_cfg(&trace, "", None);
            cfg.tickets.scope_label = Some("ab-managed".to_string());
            cfg.tickets.command.as_mut().unwrap().push(caps.to_string());
            cfg
        };
        let assert_scope_error = |err: &anyhow::Error| {
            let msg = format!("{err:#}");
            assert!(msg.contains("ticket adapter `py`"), "{msg}");
            assert!(msg.contains("capabilities.scope = false"), "{msg}");
        };

        // An adapter that does not advertise `scope` is refused for every operation.
        let client = TicketAdapterClient::for_config(tmp.path(), &scoped("noscope"))
            .unwrap()
            .with_timeout(Duration::from_secs(10));
        assert_scope_error(&client.list(None, false).unwrap_err());
        let create = TicketCreateParams {
            title: "t".to_string(),
            body: String::new(),
            status: "triage".to_string(),
            target_branch: None,
            labels: vec![],
            priority: None,
            assignees: vec![],
            blocked_by: vec![],
            kind: None,
            parent_id: None,
        };
        assert_scope_error(&client.create(&create).unwrap_err());
        assert_scope_error(&client.validate().unwrap_err());
        let seen = traced(&trace);
        assert!(
            seen.iter()
                .all(|m| m == "initialize" || m == "shutdown" || m == "scope_label=ab-managed"),
            "no operation RPC may be sent: {seen:?}"
        );
        assert_eq!(seen.iter().filter(|m| *m == "initialize").count(), 3);
        assert_eq!(
            seen.iter()
                .filter(|m| *m == "scope_label=ab-managed")
                .count(),
            3,
            "core passes scope_label in initialize.config: {seen:?}"
        );

        fs::remove_file(&trace).unwrap();
        let err = match TicketAdapterWatchHandle::start(
            tmp.path(),
            &scoped("noscope"),
            Duration::from_secs(10),
            None,
        ) {
            Ok(_) => panic!("watch must not start against an adapter without scope"),
            Err(err) => err,
        };
        assert_scope_error(&err);
        assert!(!traced(&trace).iter().any(|m| m == "watch.start"));

        // The same adapter advertising `scope` is accepted.
        fs::remove_file(&trace).unwrap();
        let client = TicketAdapterClient::for_config(tmp.path(), &scoped("scope"))
            .unwrap()
            .with_timeout(Duration::from_secs(10));
        let list = client.list(None, false).unwrap();
        assert_eq!(list.tickets.scope_label.as_deref(), Some("ab-managed"));
        assert!(traced(&trace).iter().any(|m| m == "ticket.list"));

        // Unset scope_label: an adapter without the capability is fine (and sees no key).
        fs::remove_file(&trace).unwrap();
        TicketAdapterClient::for_config(tmp.path(), &identity_cfg(&trace, "", None))
            .unwrap()
            .with_timeout(Duration::from_secs(10))
            .list(None, false)
            .unwrap();
        assert!(
            !traced(&trace).iter().any(|m| m.starts_with("scope_label=")),
            "unset scope_label must be omitted from initialize.config"
        );
    }

    #[test]
    fn resolved_ready_assignee_me_is_carried_with_each_result() {
        let tmp = TempDir::new().unwrap();
        let trace = tmp.path().join("trace");
        let cfg = identity_cfg(&trace, "octocat", Some("me"));
        let client = TicketAdapterClient::for_config(tmp.path(), &cfg)
            .unwrap()
            .with_timeout(Duration::from_secs(10));

        let list = client.list(Some("ready"), false).unwrap();
        assert_eq!(list.value.tickets.len(), 1);
        assert_eq!(list.tickets.ready_assignee.as_deref(), Some("octocat"));
        let mut expected = cfg.tickets.clone();
        expected.ready_assignee = Some("octocat".to_string());
        expected.ready_assignee_resolved = true;
        assert_eq!(list.tickets, expected);

        let got = client.get("#1").unwrap();
        assert_eq!(got.tickets, expected);
        let update = TicketUpdateParams {
            id: "#1".to_string(),
            ..TicketUpdateParams::default()
        };
        let updated = client.update(&update).unwrap();
        assert_eq!(updated.tickets, expected);
        let (init, validated) = client.validate().unwrap();
        assert_eq!(init.authenticated_user.as_deref(), Some("octocat"));
        assert!(validated.ok);

        let handle =
            TicketAdapterWatchHandle::start(tmp.path(), &cfg, Duration::from_secs(10), None)
                .unwrap();
        assert_eq!(handle.effective_tickets(), &expected);
        handle.stop();
        assert!(traced(&trace).iter().any(|m| m == "watch.start"));

        // A literal value ignores any authenticated_user.
        let literal = identity_cfg(&trace, "octocat", Some("alice"));
        let res = TicketAdapterClient::for_config(tmp.path(), &literal)
            .unwrap()
            .list(None, false)
            .unwrap();
        assert_eq!(res.tickets, literal.tickets);
    }

    #[test]
    fn list_timeout_defaults_to_list_rpc_timeout_and_is_separate_from_the_session() {
        let mut cfg = Config::default();
        cfg.tickets.source = "command".to_string();
        cfg.tickets.command = Some(vec!["true".to_string()]);
        let tmp = TempDir::new().unwrap();
        let client = TicketAdapterClient::for_config(tmp.path(), &cfg).unwrap();
        assert_eq!(client.list_timeout(), LIST_RPC_TIMEOUT);
        assert_eq!(client.timeout, DEFAULT_RPC_TIMEOUT);
        assert!(LIST_RPC_TIMEOUT > DEFAULT_RPC_TIMEOUT);
        // `with_timeout` bounds the session (initialize) only; it leaves the list bound alone.
        let client = client.with_timeout(Duration::from_millis(250));
        assert_eq!(client.list_timeout(), LIST_RPC_TIMEOUT);
        let client = client.with_list_timeout(Duration::from_secs(7));
        assert_eq!(client.list_timeout(), Duration::from_secs(7));
        assert_eq!(client.timeout, Duration::from_millis(250));
    }

    /// `ticket.list` runs past the session deadline under its own list deadline; `initialize`
    /// stays bounded by the session deadline.
    #[cfg(unix)]
    #[test]
    fn list_rpc_gets_its_own_deadline_after_a_session_bounded_initialize() {
        let tmp = TempDir::new().unwrap();
        // Answers `ticket.list` 800ms after reading it: past the 300ms session deadline.
        let slow = sh_cfg(&format!(
            r#"read l; {SH_INIT_OK}; read l; sleep 0.8; printf '{{"jsonrpc":"2.0","id":2,"result":{{"tickets":[],"diagnostics":[]}}}}
'; while read l; do :; done"#
        ));
        let res = TicketAdapterClient::for_config(tmp.path(), &slow)
            .unwrap()
            .with_timeout(Duration::from_millis(300))
            .with_list_timeout(Duration::from_secs(5))
            .list(None, false)
            .expect("the list deadline replaces the session deadline");
        assert!(res.value.tickets.is_empty());

        // The converse: a short list deadline still times the list out.
        let started = Instant::now();
        let err = TicketAdapterClient::for_config(tmp.path(), &slow)
            .unwrap()
            .with_timeout(Duration::from_secs(5))
            .with_list_timeout(Duration::from_millis(200))
            .list(None, false)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "timed out waiting for ticket adapter `sh` response to `ticket.list`"
        );
        assert!(started.elapsed() < Duration::from_secs(3));

        // A hang in `initialize` is bounded by the session deadline, not the list deadline.
        let started = Instant::now();
        let err = TicketAdapterClient::for_config(tmp.path(), &sh_cfg("exec sleep 30"))
            .unwrap()
            .with_timeout(Duration::from_millis(200))
            .list(None, false)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "timed out waiting for ticket adapter `sh` response to `initialize`"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn adapter_child_receives_no_inherited_ab_env() {
        // Whatever `AB_*` context the test process itself inherited (e.g. a specialist's live
        // AB_REPO_ROOT / AB_BUILD / AB_ACTOR / AB_TURN_ID), the adapter must see none of it.
        let tmp = TempDir::new().unwrap();
        let dump = tmp.path().join("env.txt");
        let script = format!(
            r#"read line; env > '{}'; {SH_INIT_OK}; read l2; printf '{{"jsonrpc":"2.0","id":2,"result":{{"tickets":[],"diagnostics":[]}}}}\n'; read l3"#,
            dump.display()
        );
        TicketAdapterClient::for_config(tmp.path(), &sh_cfg(&script))
            .unwrap()
            .with_timeout(Duration::from_secs(5))
            .list(None, false)
            .unwrap();
        let env_dump = fs::read_to_string(&dump).unwrap();
        let leaked: Vec<&str> = env_dump.lines().filter(|l| l.starts_with("AB_")).collect();
        assert!(leaked.is_empty(), "adapter inherited AB_* env: {leaked:?}");
        assert!(env_dump.lines().any(|l| l.starts_with("PATH=")));
    }

    #[cfg(unix)]
    #[test]
    fn rpc_write_to_non_reading_adapter_times_out_promptly() {
        // The adapter answers `initialize` without ever reading stdin, then sleeps. A request
        // far larger than the pipe buffer must hit the RPC deadline instead of blocking forever.
        let tmp = TempDir::new().unwrap();
        let cfg = sh_cfg(&format!("{SH_INIT_OK}; exec sleep 60"));
        let params = TicketCreateParams {
            title: "Huge".to_string(),
            body: "x".repeat(512 * 1024),
            status: "triage".to_string(),
            target_branch: None,
            labels: vec![],
            priority: None,
            assignees: vec![],
            blocked_by: vec![],
            kind: None,
            parent_id: None,
        };
        let started = Instant::now();
        let err = TicketAdapterClient::for_config(tmp.path(), &cfg)
            .unwrap()
            .with_timeout(Duration::from_millis(300))
            .create(&params)
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");

        // Watch teardown against a non-reading adapter is bounded too.
        let watch_script = format!(
            r#"read l1; {SH_INIT_OK}; read l2; printf '{{"jsonrpc":"2.0","id":2,"result":{{"watching":true}}}}\n'; exec sleep 60"#
        );
        let handle = TicketAdapterWatchHandle::start(
            tmp.path(),
            &sh_cfg(&watch_script),
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        let started = Instant::now();
        handle.stop();
        let elapsed = started.elapsed();
        assert!(
            elapsed < SHUTDOWN_GRACE * 2 + Duration::from_secs(2),
            "stop took {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn teardown_is_bounded_when_descendants_hold_adapter_pipes() {
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("descendant.pid");

        // 1. RPC: adapter reads initialize, starts `sleep 60` inheriting stdout/stderr, emits
        // invalid JSON and exits. The protocol error must surface promptly and the descendant
        // must be killed with the adapter's process group.
        let rpc_script = format!(
            "read line; sleep 60 & echo $! > '{}'; printf 'not json\\n'; exit 0",
            pid_file.display()
        );
        let started = Instant::now();
        let err = TicketAdapterClient::for_config(tmp.path(), &sh_cfg(&rpc_script))
            .unwrap()
            .with_timeout(Duration::from_secs(10))
            .validate()
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            err.to_string().contains("invalid protocol message"),
            "{err:#}"
        );
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
        assert_descendant_killed(&pid_file);

        // 2. Watch startup failure with a descendant holding the pipes.
        fs::remove_file(&pid_file).unwrap();
        let started = Instant::now();
        let err = TicketAdapterWatchHandle::start(
            tmp.path(),
            &sh_cfg(&rpc_script),
            Duration::from_secs(10),
            None,
        )
        .err()
        .expect("watch start must fail");
        let elapsed = started.elapsed();
        assert!(
            err.to_string().contains("invalid protocol message"),
            "{err:#}"
        );
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
        assert_descendant_killed(&pid_file);

        // 3. Watch stop after a healthy start: the adapter exits on stdin EOF but leaves a
        // descendant holding stdout/stderr. stop() must still return promptly.
        fs::remove_file(&pid_file).unwrap();
        let watch_script = format!(
            r#"read l1; {SH_INIT_OK}; read l2; sleep 60 & echo $! > '{}'; printf '{{"jsonrpc":"2.0","id":2,"result":{{"watching":true}}}}\n'; while read l; do :; done; exit 0"#,
            pid_file.display()
        );
        let handle = TicketAdapterWatchHandle::start(
            tmp.path(),
            &sh_cfg(&watch_script),
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        let started = Instant::now();
        handle.stop();
        let elapsed = started.elapsed();
        assert!(
            elapsed < SHUTDOWN_GRACE + Duration::from_secs(2),
            "stop took {elapsed:?}"
        );
        assert_descendant_killed(&pid_file);
    }

    /// `waitid(WNOWAIT)` probe from the test side: `Some(true)` = exited but still unreaped,
    /// `Some(false)` = still running (and ours), `None` = no longer our waitable child (reaped).
    #[cfg(unix)]
    fn probe_child(pid: u32) -> Option<bool> {
        // SAFETY: zeroed `siginfo_t` is valid; WNOWAIT leaves the child state untouched.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                libc::id_t::from(pid),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc != 0 {
            return None;
        }
        // SAFETY: `info` was filled (or left zeroed) by the kernel.
        Some(unsafe { info.si_pid() } != 0)
    }

    #[cfg(target_os = "linux")]
    fn proc_state(pid: u32) -> Option<char> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Format: `pid (comm) S ...`; comm may contain spaces, so split after the last ')'.
        stat.rsplit_once(')')?.1.trim_start().chars().next()
    }

    #[cfg(unix)]
    fn wait_for_pid_file(pid_file: &Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(raw) = fs::read_to_string(pid_file)
                && let Ok(pid) = raw.trim().parse()
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "pid file never written");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn pid_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only probes for existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(unix)]
    #[test]
    fn observing_exit_leaves_leader_unreaped_until_group_cleanup_and_never_signals_after_reap() {
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("descendant.pid");
        // Leader exits with 7 leaving a background descendant in its process group (stdio
        // detached so nothing blocks on pipes).
        let cmd = AdapterCommand {
            program: PathBuf::from("sh"),
            args: vec![
                "-c".to_string(),
                format!(
                    "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'; exit 7",
                    pid_file.display()
                ),
            ],
        };
        let mut process = spawn_adapter_process(&cmd, tmp.path()).unwrap();
        drop(process.child.stdin.take());
        let leader = process.pid();

        let deadline = Instant::now() + Duration::from_secs(3);
        while process.peek_exit() == LeaderState::Running {
            assert!(Instant::now() < deadline, "leader never exited");
            thread::sleep(Duration::from_millis(10));
        }
        let descendant = wait_for_pid_file(&pid_file);

        // Observing the exit did not reap: the leader is still a zombie we can wait on, so its
        // PID (= the group's PGID) cannot be recycled, and peeking is repeatable.
        assert_eq!(process.peek_exit(), LeaderState::Exited(Some(7)));
        assert_eq!(probe_child(leader), Some(true));
        #[cfg(target_os = "linux")]
        assert_eq!(proc_state(leader), Some('Z'));
        assert!(pid_alive(descendant), "peeking must not touch the group");
        assert_eq!(process.group_kills, 0);

        // Group cleanup kills the group while the leader is still unreaped, then reaps it.
        assert_eq!(process.terminate_and_reap(Duration::ZERO), Some(7));
        assert_eq!(process.group_kills, 1);
        assert_eq!(
            probe_child(leader),
            None,
            "leader must be reaped after cleanup"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while pid_alive(descendant) {
            assert!(
                Instant::now() < deadline,
                "descendant survived group cleanup"
            );
            thread::sleep(Duration::from_millis(20));
        }

        // Repeated / late cleanup returns the cached status and never signals the stale PGID.
        assert_eq!(process.terminate_and_reap(SHUTDOWN_GRACE), Some(7));
        assert_eq!(process.peek_exit(), LeaderState::Exited(Some(7)));
        drop(process); // Drop backstop must not signal either (debug_assert in kill_group).
    }

    #[cfg(unix)]
    #[test]
    fn group_cleanup_of_running_adapter_kills_then_reaps_exactly_once() {
        let tmp = TempDir::new().unwrap();
        let cmd = AdapterCommand {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_string(), "exec sleep 60".to_string()],
        };
        let mut process = spawn_adapter_process(&cmd, tmp.path()).unwrap();
        let leader = process.pid();
        assert_eq!(process.peek_exit(), LeaderState::Running);
        assert_eq!(probe_child(leader), Some(false));
        let started = Instant::now();
        assert_eq!(process.terminate_and_reap(Duration::from_millis(100)), None);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(process.group_kills, 1);
        assert_eq!(probe_child(leader), None);
        let _ = process.terminate_and_reap(Duration::ZERO);
        assert_eq!(process.group_kills, 1);
    }

    #[cfg(unix)]
    #[test]
    fn delayed_watch_stop_keeps_exited_leader_unreaped_until_group_cleanup() {
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("descendant.pid");
        // After a healthy start the adapter spawns a detached-stdio descendant and exits with 5,
        // so the dispatcher sees stdout EOF, observes the exit and reports `Disconnected`.
        let script = format!(
            r#"read l1; {SH_INIT_OK}; read l2; printf '{{"jsonrpc":"2.0","id":2,"result":{{"watching":true}}}}\n'; sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'; exit 5"#,
            pid_file.display()
        );
        let handle = TicketAdapterWatchHandle::start(
            tmp.path(),
            &sh_cfg(&script),
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        let leader = handle.leader_pid().expect("watch owns the adapter process");
        let item = handle
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        match item {
            WatchStreamItem::Disconnected { exit_code, .. } => assert_eq!(exit_code, Some(5)),
            other => panic!("expected Disconnected, got {other:?}"),
        }
        let descendant = wait_for_pid_file(&pid_file);

        // Simulate a slow event consumer: well after the dispatcher reported the exit, the leader
        // is still an unreaped zombie (PGID pinned) and the group has not been signalled.
        thread::sleep(Duration::from_millis(500));
        assert_eq!(probe_child(leader), Some(true));
        #[cfg(target_os = "linux")]
        assert_eq!(proc_state(leader), Some('Z'));
        assert!(pid_alive(descendant));
        assert_eq!(handle.leader_pid(), Some(leader));

        // The delayed stop is the single cleanup owner: kills the still-pinned group, then reaps.
        let started = Instant::now();
        handle.stop();
        assert!(started.elapsed() < SHUTDOWN_GRACE + Duration::from_secs(2));
        assert_eq!(probe_child(leader), None, "stop must reap the leader");
        let deadline = Instant::now() + Duration::from_secs(3);
        while pid_alive(descendant) {
            assert!(Instant::now() < deadline, "descendant survived watch stop");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// On panic, SIGKILLs the recorded adapter process group so a failed assertion never leaks
    /// the hung adapter (and unblocks a still-running handshake thread).
    #[cfg(unix)]
    struct KillGroupOnPanic<'a>(&'a Path);

    #[cfg(unix)]
    impl Drop for KillGroupOnPanic<'_> {
        fn drop(&mut self) {
            if !thread::panicking() {
                return;
            }
            if let Ok(raw) = fs::read_to_string(self.0)
                && let Ok(pid) = raw.trim().parse::<i32>()
                && pid > 0
            {
                // SAFETY: plain signal delivery to the adapter's own process group.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
    }

    /// T-49: a stop during a hung `initialize` returns `SessionStopped` promptly (not after the
    /// RPC timeout) and kills + reaps the adapter.
    #[cfg(unix)]
    #[test]
    fn start_with_stop_interrupts_hung_initialize() {
        use std::sync::atomic::Ordering;
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("adapter.pid");
        let _guard = KillGroupOnPanic(&pid_file);
        // Never answers `initialize`.
        let cfg = sh_cfg(&format!(
            "echo $$ > '{}'; exec sleep 60",
            pid_file.display()
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let root = tmp.path().to_path_buf();
        let start = thread::spawn(move || {
            TicketAdapterWatchHandle::start_with_stop(
                &root,
                &cfg,
                Duration::from_secs(30),
                None,
                Some(&thread_stop),
            )
            .map(|_| ())
        });
        let leader = wait_for_pid_file(&pid_file);
        thread::sleep(Duration::from_millis(200));
        assert!(
            pid_alive(leader),
            "adapter must still be hung in initialize"
        );

        let stopped_at = Instant::now();
        stop.store(true, Ordering::SeqCst);
        let err = start
            .join()
            .unwrap()
            .expect_err("a stopped handshake must not succeed");
        let elapsed = stopped_at.elapsed();
        assert!(
            err.downcast_ref::<SessionStopped>().is_some(),
            "expected SessionStopped, got {err:#}"
        );
        assert!(elapsed < Duration::from_secs(3), "stop took {elapsed:?}");
        assert_eq!(
            probe_child(leader as u32),
            None,
            "adapter leader must be reaped"
        );
        assert!(!pid_alive(leader), "adapter leader survived the stop");
    }

    #[cfg(unix)]
    fn assert_descendant_killed(pid_file: &Path) {
        let pid: i32 = fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            // SAFETY: signal 0 only probes for existence; no memory-safety preconditions.
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "descendant {pid} survived adapter teardown"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}
