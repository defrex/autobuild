use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::config::{Config, TicketsConfig};
use crate::tickets::build_init_config;
use crate::tickets::protocol::{
    AdapterEvent, Capabilities, EmptyParams, IncomingMessage, InitializeParams, InitializeResult,
    JsonRpcError, JsonRpcId, JsonRpcRequest, MAX_NDJSON_LINE_BYTES, METHOD_INITIALIZE,
    METHOD_SHUTDOWN, METHOD_TICKET_ADD_BLOCKER, METHOD_TICKET_CREATE, METHOD_TICKET_GET,
    METHOD_TICKET_LIST, METHOD_TICKET_REMOVE_BLOCKER, METHOD_TICKET_UPDATE, METHOD_TICKET_VALIDATE,
    METHOD_WATCH_START, METHOD_WATCH_STOP, PROTOCOL_VERSION, ShutdownResult, TicketBlockerParams,
    TicketBlockerResult, TicketCreateParams, TicketCreateResult, TicketGetParams, TicketGetResult,
    TicketListParams, TicketListResult, TicketUpdateParams, TicketUpdateResult,
    TicketValidateParams, TicketValidateResult, WatchStartResult, decode_incoming_line,
    encode_ndjson_line, error_code_name,
};

pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

const STDERR_RING_MAX_LINES: usize = 64;
const STDERR_RING_MAX_BYTES: usize = 16 * 1024;
const STDERR_LINE_MAX_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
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
        "github" => {
            if let Some(cmd) = &cfg.command {
                if cmd.is_empty() || cmd[0].trim().is_empty() {
                    bail!(
                        "autobuild.toml: tickets.command must contain a non-empty executable in element 0"
                    );
                }
                return Ok(Some(AdapterCommand {
                    program: PathBuf::from(&cmd[0]),
                    args: cmd[1..].to_vec(),
                }));
            }
            let bin_name = format!("ab-tickets-github{}", std::env::consts::EXE_SUFFIX);
            if let Some(exe_dir) = current_exe.and_then(|p| p.parent()) {
                let sibling = exe_dir.join(&bin_name);
                if sibling.is_file() {
                    return Ok(Some(AdapterCommand {
                        program: sibling,
                        args: Vec::new(),
                    }));
                }
            }
            Ok(Some(AdapterCommand {
                program: PathBuf::from(bin_name),
                args: Vec::new(),
            }))
        }
        "command" => {
            let Some(cmd) = &cfg.command else {
                bail!(
                    "autobuild.toml: tickets.command is required when tickets.source = \"command\""
                );
            };
            if cmd.is_empty() || cmd[0].trim().is_empty() {
                bail!(
                    "autobuild.toml: tickets.command must contain a non-empty executable in element 0"
                );
            }
            Ok(Some(AdapterCommand {
                program: PathBuf::from(&cmd[0]),
                args: cmd[1..].to_vec(),
            }))
        }
        other => bail!(
            "invalid tickets.source `{other}` (expected \"local\", \"github\", or \"command\")"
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

#[derive(Debug, Default)]
struct StderrRing {
    lines: VecDeque<String>,
    total_bytes: usize,
}

impl StderrRing {
    fn push(&mut self, line: String) {
        self.total_bytes += line.len();
        self.lines.push_back(line);
        while self.lines.len() > STDERR_RING_MAX_LINES || self.total_bytes > STDERR_RING_MAX_BYTES {
            if let Some(old) = self.lines.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.len());
            } else {
                break;
            }
        }
    }

    fn snapshot(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StdoutMsg {
    Line(String),
    TooLong(usize),
    Eof,
    IoError(String),
}

/// Reads a single `\n`-delimited line bounded at `max_bytes` without allocating unbounded memory.
///
/// If a line exceeds `max_bytes`, all remaining bytes up to and including the next `\n` (or EOF)
/// are drained and discarded, and [`StdoutMsg::TooLong`] is returned so the caller can log the
/// error and continue reading the next line on the same stream without tearing down the adapter.
pub(crate) fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> StdoutMsg {
    let mut buf: Vec<u8> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut overflow = false;

    loop {
        let available = match reader.fill_buf() {
            Ok(slice) => slice,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return StdoutMsg::IoError(err.to_string()),
        };
        if available.is_empty() {
            if overflow {
                return StdoutMsg::TooLong(total_bytes);
            }
            if buf.is_empty() {
                return StdoutMsg::Eof;
            }
            return match String::from_utf8(buf) {
                Ok(s) => StdoutMsg::Line(s),
                Err(err) => StdoutMsg::IoError(format!("non-UTF-8 adapter stdout line: {err}")),
            };
        }

        let newline_pos = available.iter().position(|&b| b == b'\n');
        let take = newline_pos.map_or(available.len(), |idx| idx + 1);
        total_bytes = total_bytes.saturating_add(take);

        if !overflow {
            if total_bytes > max_bytes {
                overflow = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(&available[..take]);
            }
        }

        reader.consume(take);

        if newline_pos.is_some() {
            if overflow {
                return StdoutMsg::TooLong(total_bytes);
            }
            return match String::from_utf8(buf) {
                Ok(s) => StdoutMsg::Line(s),
                Err(err) => StdoutMsg::IoError(format!("non-UTF-8 adapter stdout line: {err}")),
            };
        }
    }
}

fn spawn_stderr_drainer(
    stderr: std::process::ChildStderr,
    cb: Option<Arc<dyn Fn(String) + Send + Sync>>,
) -> (Arc<Mutex<StderrRing>>, JoinHandle<()>) {
    let ring = Arc::new(Mutex::new(StderrRing::default()));
    let ring_clone = Arc::clone(&ring);
    let handle = thread::Builder::new()
        .name("ab-ticket-stderr".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(stderr);
            loop {
                match read_bounded_line(&mut reader, STDERR_LINE_MAX_BYTES) {
                    StdoutMsg::Line(raw) => {
                        let line = raw.trim_end_matches(['\r', '\n']).to_string();
                        if let Ok(mut guard) = ring_clone.lock() {
                            guard.push(line.clone());
                        }
                        if let Some(callback) = &cb {
                            callback(line);
                        }
                    }
                    StdoutMsg::TooLong(len) => {
                        let note = format!("[stderr line truncated: {len} bytes]");
                        if let Ok(mut guard) = ring_clone.lock() {
                            guard.push(note.clone());
                        }
                        if let Some(callback) = &cb {
                            callback(note);
                        }
                    }
                    StdoutMsg::Eof | StdoutMsg::IoError(_) => break,
                }
            }
        })
        .expect("failed to spawn ab-ticket-stderr thread");
    (ring, handle)
}

fn spawn_stdout_reader(
    stdout: std::process::ChildStdout,
) -> (mpsc::Receiver<StdoutMsg>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("ab-ticket-stdout".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let msg = read_bounded_line(&mut reader, MAX_NDJSON_LINE_BYTES);
                let terminal = matches!(msg, StdoutMsg::Eof | StdoutMsg::IoError(_));
                if tx.send(msg).is_err() || terminal {
                    break;
                }
            }
        })
        .expect("failed to spawn ab-ticket-stdout thread");
    (rx, handle)
}

fn spawn_adapter_process(
    cmd: &AdapterCommand,
    repo_root: &Path,
    isolate_process_group: bool,
) -> Result<Child> {
    let mut proc_cmd = Command::new(&cmd.program);
    proc_cmd
        .args(&cmd.args)
        .current_dir(repo_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    if isolate_process_group {
        use std::os::unix::process::CommandExt;
        proc_cmd.process_group(0);
    }

    #[cfg(not(unix))]
    let _ = isolate_process_group;

    proc_cmd.spawn().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            anyhow!(
                "ticket adapter executable `{}` not found on PATH or beside `ab`; install the adapter binary or set `[tickets].command = [...]` in autobuild.toml",
                cmd.program.display()
            )
        } else {
            anyhow!(
                "failed to spawn ticket adapter `{}`: {err}",
                cmd.program.display()
            )
        }
    })
}

fn format_stderr_suffix(ring: &Arc<Mutex<StderrRing>>) -> String {
    let lines = ring.lock().map(|g| g.snapshot()).unwrap_or_default();
    if lines.is_empty() {
        String::new()
    } else {
        format!("; adapter stderr:\n{}", lines.join("\n"))
    }
}

fn send_request_line<P: Serialize>(
    stdin: &mut ChildStdin,
    id: i64,
    method: &str,
    params: &P,
    allow_broken_pipe: bool,
) -> Result<()> {
    let req = JsonRpcRequest::new(JsonRpcId::Number(id), method, params)
        .map_err(|e| anyhow!("failed to build JSON-RPC `{method}` request: {e}"))?;
    let line = encode_ndjson_line(&req)
        .map_err(|e| anyhow!("failed to encode JSON-RPC `{method}` request: {e}"))?;
    match stdin
        .write_all(line.as_bytes())
        .and_then(|()| stdin.flush())
    {
        Ok(()) => Ok(()),
        Err(err) if allow_broken_pipe && err.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(anyhow!(
            "failed to write JSON-RPC `{method}` request to adapter stdin: {err}"
        )),
    }
}

fn wait_for_rpc_response<R: DeserializeOwned>(
    rx: &mpsc::Receiver<StdoutMsg>,
    expected_id: i64,
    method: &str,
    adapter_label: &str,
    deadline: Instant,
    stderr_ring: &Arc<Mutex<StderrRing>>,
    mut on_notification: Option<&mut dyn FnMut(WatchStreamItem)>,
) -> Result<R> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            bail!(
                "timed out waiting for ticket adapter `{adapter_label}` response to `{method}`{}",
                format_stderr_suffix(stderr_ring)
            );
        }
        let remaining = deadline.saturating_duration_since(now);
        let msg = match rx.recv_timeout(remaining) {
            Ok(m) => m,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                bail!(
                    "timed out waiting for ticket adapter `{adapter_label}` response to `{method}`{}",
                    format_stderr_suffix(stderr_ring)
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!(
                    "ticket adapter `{adapter_label}` closed stdout unexpectedly during `{method}`{}",
                    format_stderr_suffix(stderr_ring)
                );
            }
        };

        match msg {
            StdoutMsg::Line(raw) => {
                let decoded = match decode_incoming_line(&raw) {
                    Ok(m) => m,
                    Err(err) => {
                        if let Some(cb) = on_notification.as_deref_mut() {
                            cb(WatchStreamItem::ProtocolError(format!(
                                "invalid adapter protocol line while waiting for `{method}`: {err}"
                            )));
                            continue;
                        }
                        bail!(
                            "ticket adapter `{adapter_label}` emitted invalid protocol message during `{method}`: {err}{}",
                            format_stderr_suffix(stderr_ring)
                        );
                    }
                };
                match decoded {
                    IncomingMessage::Notification(notif) => {
                        if let Some(cb) = on_notification.as_deref_mut() {
                            match AdapterEvent::from_notification(&notif) {
                                Ok(ev) => cb(WatchStreamItem::Event(ev)),
                                Err(err) => cb(WatchStreamItem::ProtocolError(err.to_string())),
                            }
                        }
                    }
                    IncomingMessage::Response(resp) => {
                        if resp.id != Some(JsonRpcId::Number(expected_id)) {
                            continue;
                        }
                        if let Some(err) = resp.error {
                            return Err(AdapterRpcError::from_rpc(adapter_label, err).into());
                        }
                        let val = resp.result.ok_or_else(|| {
                            anyhow!(
                                "ticket adapter `{adapter_label}` returned empty result for `{method}`"
                            )
                        })?;
                        let parsed: R = serde_json::from_value(val).with_context(|| {
                            format!(
                                "failed to decode `{method}` response from ticket adapter `{adapter_label}`"
                            )
                        })?;
                        return Ok(parsed);
                    }
                }
            }
            StdoutMsg::TooLong(len) => {
                if let Some(cb) = on_notification.as_deref_mut() {
                    cb(WatchStreamItem::ProtocolError(format!(
                        "adapter emitted oversized NDJSON line ({len} bytes > {MAX_NDJSON_LINE_BYTES} byte cap); line discarded"
                    )));
                    continue;
                }
                bail!(
                    "ticket adapter `{adapter_label}` emitted oversized NDJSON line ({len} bytes > {MAX_NDJSON_LINE_BYTES} byte cap) during `{method}`{}",
                    format_stderr_suffix(stderr_ring)
                );
            }
            StdoutMsg::Eof => {
                bail!(
                    "ticket adapter `{adapter_label}` exited prematurely during `{method}`{}",
                    format_stderr_suffix(stderr_ring)
                );
            }
            StdoutMsg::IoError(err) => {
                bail!(
                    "I/O error reading stdout from ticket adapter `{adapter_label}` during `{method}`: {err}{}",
                    format_stderr_suffix(stderr_ring)
                );
            }
        }
    }
}

fn reap_child_with_grace(child: &mut Child, grace: Duration) -> Option<i32> {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    return child.wait().ok().and_then(|s| s.code());
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

fn enforce_capability(adapter_name: &str, cap_name: &str, supported: bool) -> Result<()> {
    if supported {
        Ok(())
    } else {
        bail!("ticket adapter `{adapter_name}` does not support capability `{cap_name}`")
    }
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

/// Short-lived JSON-RPC 2.0 client for CLI / `Service` ticket operations.
///
/// Each RPC spawns an adapter child process (`initialize` -> capability check -> single RPC ->
/// `shutdown`), enforces bounded timeouts, drains `stderr`, and reaps the child cleanly.
pub struct TicketAdapterClient {
    repo_root: PathBuf,
    config: Config,
    cmd: AdapterCommand,
    timeout: Duration,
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
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn execute_session<R, F>(&self, op: F) -> Result<(InitializeResult, R)>
    where
        F: FnOnce(
            &InitializeResult,
            &mut ChildStdin,
            &mpsc::Receiver<StdoutMsg>,
            Instant,
            &Arc<Mutex<StderrRing>>,
        ) -> Result<R>,
    {
        let mut child = spawn_adapter_process(&self.cmd, &self.repo_root, false)?;
        let mut stdin = child
            .stdin
            .take()
            .context("adapter child stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("adapter child stdout unavailable")?;
        let stderr = child
            .stderr
            .take()
            .context("adapter child stderr unavailable")?;

        let (stderr_ring, stderr_thread) = spawn_stderr_drainer(stderr, None);
        let (stdout_rx, stdout_thread) = spawn_stdout_reader(stdout);

        let deadline = Instant::now() + self.timeout;
        let program_label = self.cmd.program.display().to_string();

        let init_params = InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            repo_root: self.repo_root.display().to_string(),
            base_branch: self.config.base_branch.clone(),
            config: build_init_config(&self.config),
        };

        let outcome: Result<(InitializeResult, R)> = (|| {
            send_request_line(&mut stdin, 1, METHOD_INITIALIZE, &init_params, false)?;
            let init: InitializeResult = wait_for_rpc_response(
                &stdout_rx,
                1,
                METHOD_INITIALIZE,
                &program_label,
                deadline,
                &stderr_ring,
                None,
            )?;
            if init.protocol_version != PROTOCOL_VERSION {
                bail!(
                    "ticket adapter `{}` reported unsupported protocol_version {} (expected {})",
                    init.name,
                    init.protocol_version,
                    PROTOCOL_VERSION
                );
            }
            let res = op(&init, &mut stdin, &stdout_rx, deadline, &stderr_ring)?;
            Ok((init, res))
        })();

        // Best-effort graceful shutdown before reaping the child.
        if outcome.is_ok() {
            let _ = send_request_line(&mut stdin, 99, METHOD_SHUTDOWN, &EmptyParams {}, true);
            drop(stdin);
            let shutdown_deadline = Instant::now() + SHUTDOWN_GRACE;
            let _ = wait_for_rpc_response::<ShutdownResult>(
                &stdout_rx,
                99,
                METHOD_SHUTDOWN,
                &program_label,
                shutdown_deadline,
                &stderr_ring,
                None,
            );
            let _ = reap_child_with_grace(&mut child, SHUTDOWN_GRACE);
        } else {
            let _ = send_request_line(&mut stdin, 99, METHOD_SHUTDOWN, &EmptyParams {}, true);
            drop(stdin);
            let _ = reap_child_with_grace(&mut child, Duration::from_millis(250));
        }

        let _ = stdout_thread.join();
        let _ = stderr_thread.join();

        outcome
    }

    pub fn list(&self, status: Option<&str>, include_closed: bool) -> Result<TicketListResult> {
        let params = TicketListParams {
            status: status.map(ToString::to_string),
            include_closed,
        };
        let (_, res) = self.execute_session(|init, stdin, rx, deadline, stderr_ring| {
            send_request_line(stdin, 2, METHOD_TICKET_LIST, &params, false)?;
            wait_for_rpc_response(
                rx,
                2,
                METHOD_TICKET_LIST,
                &init.name,
                deadline,
                stderr_ring,
                None,
            )
        })?;
        Ok(res)
    }

    pub fn get(&self, id: &str) -> Result<TicketGetResult> {
        let params = TicketGetParams { id: id.to_string() };
        let (_, res) = self.execute_session(|init, stdin, rx, deadline, stderr_ring| {
            send_request_line(stdin, 2, METHOD_TICKET_GET, &params, false)?;
            wait_for_rpc_response(
                rx,
                2,
                METHOD_TICKET_GET,
                &init.name,
                deadline,
                stderr_ring,
                None,
            )
        })?;
        Ok(res)
    }

    pub fn create(&self, params: &TicketCreateParams) -> Result<TicketCreateResult> {
        let (_, res) = self.execute_session(|init, stdin, rx, deadline, stderr_ring| {
            enforce_create_capabilities(&init.name, &init.capabilities, params)?;
            send_request_line(stdin, 2, METHOD_TICKET_CREATE, params, false)?;
            wait_for_rpc_response(
                rx,
                2,
                METHOD_TICKET_CREATE,
                &init.name,
                deadline,
                stderr_ring,
                None,
            )
        })?;
        Ok(res)
    }

    pub fn update(&self, params: &TicketUpdateParams) -> Result<TicketUpdateResult> {
        let (_, res) = self.execute_session(|init, stdin, rx, deadline, stderr_ring| {
            enforce_update_capabilities(&init.name, &init.capabilities, params)?;
            send_request_line(stdin, 2, METHOD_TICKET_UPDATE, params, false)?;
            wait_for_rpc_response(
                rx,
                2,
                METHOD_TICKET_UPDATE,
                &init.name,
                deadline,
                stderr_ring,
                None,
            )
        })?;
        Ok(res)
    }

    pub fn add_blocker(&self, id: &str, blocker_id: &str) -> Result<TicketBlockerResult> {
        let params = TicketBlockerParams {
            id: id.to_string(),
            blocker_id: blocker_id.to_string(),
        };
        let (_, res) = self.execute_session(|init, stdin, rx, deadline, stderr_ring| {
            enforce_capability(&init.name, "blockers", init.capabilities.blockers)?;
            send_request_line(stdin, 2, METHOD_TICKET_ADD_BLOCKER, &params, false)?;
            wait_for_rpc_response(
                rx,
                2,
                METHOD_TICKET_ADD_BLOCKER,
                &init.name,
                deadline,
                stderr_ring,
                None,
            )
        })?;
        Ok(res)
    }

    pub fn remove_blocker(&self, id: &str, blocker_id: &str) -> Result<TicketBlockerResult> {
        let params = TicketBlockerParams {
            id: id.to_string(),
            blocker_id: blocker_id.to_string(),
        };
        let (_, res) = self.execute_session(|init, stdin, rx, deadline, stderr_ring| {
            enforce_capability(&init.name, "blockers", init.capabilities.blockers)?;
            send_request_line(stdin, 2, METHOD_TICKET_REMOVE_BLOCKER, &params, false)?;
            wait_for_rpc_response(
                rx,
                2,
                METHOD_TICKET_REMOVE_BLOCKER,
                &init.name,
                deadline,
                stderr_ring,
                None,
            )
        })?;
        Ok(res)
    }

    /// Runs `initialize` and (when `capabilities.validate` is true) `ticket.validate`.
    ///
    /// When an adapter declares `capabilities.validate = false`, degrades gracefully to
    /// `ok: true` with an actionable warning rather than failing with a capability error.
    pub fn validate(&self) -> Result<(InitializeResult, TicketValidateResult)> {
        self.execute_session(|init, stdin, rx, deadline, stderr_ring| {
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
            send_request_line(
                stdin,
                2,
                METHOD_TICKET_VALIDATE,
                &TicketValidateParams {},
                false,
            )?;
            wait_for_rpc_response(
                rx,
                2,
                METHOD_TICKET_VALIDATE,
                &init.name,
                deadline,
                stderr_ring,
                None,
            )
        })
    }
}

/// Items emitted by [`TicketAdapterWatchHandle::events`].
#[derive(Debug, Clone)]
pub enum WatchStreamItem {
    Event(AdapterEvent),
    ProtocolError(String),
    Disconnected {
        exit_code: Option<i32>,
        stderr_tail: Vec<String>,
    },
}

/// Long-lived streaming watch handle for `ab up` Supervisor push-sync.
pub struct TicketAdapterWatchHandle {
    init: InitializeResult,
    events_rx: mpsc::Receiver<WatchStreamItem>,
    stdin: Option<ChildStdin>,
    child: Arc<Mutex<Option<Child>>>,
    stopping: Arc<AtomicBool>,
    dispatcher_thread: Option<JoinHandle<()>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl TicketAdapterWatchHandle {
    pub fn start(
        repo_root: &Path,
        config: &Config,
        rpc_timeout: Duration,
        stderr_cb: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Result<Self> {
        let Some(cmd) = resolve_adapter_command(&config.tickets)? else {
            bail!("TicketAdapterWatchHandle cannot be started for `[tickets].source = \"local\"`");
        };

        // Spawn in its own process group on Unix so terminal SIGINT does not kill the adapter
        // before Supervisor sends clean `watch.stop` + `shutdown`.
        let mut child = spawn_adapter_process(&cmd, repo_root, true)?;
        let mut stdin = child
            .stdin
            .take()
            .context("adapter watch child stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("adapter watch child stdout unavailable")?;
        let stderr = child
            .stderr
            .take()
            .context("adapter watch child stderr unavailable")?;

        let (stderr_ring, stderr_thread) = spawn_stderr_drainer(stderr, stderr_cb);
        let (stdout_rx, stdout_thread) = spawn_stdout_reader(stdout);

        let deadline = Instant::now() + rpc_timeout;
        let program_label = cmd.program.display().to_string();
        let mut buffered: Vec<WatchStreamItem> = Vec::new();

        let init_params = InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            repo_root: repo_root.display().to_string(),
            base_branch: config.base_branch.clone(),
            config: build_init_config(config),
        };

        let startup_res: Result<InitializeResult> = (|| {
            send_request_line(&mut stdin, 1, METHOD_INITIALIZE, &init_params, false)?;
            let init: InitializeResult = wait_for_rpc_response(
                &stdout_rx,
                1,
                METHOD_INITIALIZE,
                &program_label,
                deadline,
                &stderr_ring,
                None,
            )?;
            if init.protocol_version != PROTOCOL_VERSION {
                bail!(
                    "ticket adapter `{}` reported unsupported protocol_version {} (expected {})",
                    init.name,
                    init.protocol_version,
                    PROTOCOL_VERSION
                );
            }
            if !init.capabilities.watch {
                return Err(WatchUnsupportedError {
                    adapter_name: init.name.clone(),
                }
                .into());
            }

            send_request_line(&mut stdin, 2, METHOD_WATCH_START, &EmptyParams {}, false)?;
            let mut push_buffered = |item: WatchStreamItem| {
                buffered.push(item);
            };
            let watch_res: WatchStartResult = wait_for_rpc_response(
                &stdout_rx,
                2,
                METHOD_WATCH_START,
                &init.name,
                deadline,
                &stderr_ring,
                Some(&mut push_buffered),
            )?;
            if !watch_res.watching {
                bail!(
                    "ticket adapter `{}` replied `watching: false` to `watch.start`",
                    init.name
                );
            }
            Ok(init)
        })();

        let init = match startup_res {
            Ok(init) => init,
            Err(err) => {
                let _ = send_request_line(&mut stdin, 99, METHOD_SHUTDOWN, &EmptyParams {}, true);
                drop(stdin);
                let _ = reap_child_with_grace(&mut child, Duration::from_millis(500));
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(err);
            }
        };

        let child_arc = Arc::new(Mutex::new(Some(child)));
        let stopping = Arc::new(AtomicBool::new(false));
        let (event_tx, event_rx) = mpsc::channel();

        let dispatch_child = Arc::clone(&child_arc);
        let dispatch_stopping = Arc::clone(&stopping);
        let dispatch_stderr = Arc::clone(&stderr_ring);

        let dispatcher_thread = thread::Builder::new()
            .name("ab-ticket-dispatch".to_string())
            .spawn(move || {
                for item in buffered {
                    if event_tx.send(item).is_err() {
                        return;
                    }
                }
                loop {
                    match stdout_rx.recv() {
                        Ok(StdoutMsg::Line(raw)) => match decode_incoming_line(&raw) {
                            Ok(IncomingMessage::Notification(notif)) => {
                                let item = match AdapterEvent::from_notification(&notif) {
                                    Ok(ev) => WatchStreamItem::Event(ev),
                                    Err(err) => WatchStreamItem::ProtocolError(err.to_string()),
                                };
                                if event_tx.send(item).is_err() {
                                    break;
                                }
                            }
                            Ok(IncomingMessage::Response(_)) => {
                                // Ignore responses (e.g. watch.stop/shutdown acks during teardown).
                            }
                            Err(err) => {
                                if event_tx
                                    .send(WatchStreamItem::ProtocolError(format!(
                                        "invalid adapter NDJSON line: {err}"
                                    )))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        },
                        Ok(StdoutMsg::TooLong(len)) => {
                            if event_tx
                                .send(WatchStreamItem::ProtocolError(format!(
                                    "adapter emitted oversized NDJSON line ({len} bytes > {MAX_NDJSON_LINE_BYTES} byte cap); line discarded"
                                )))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(StdoutMsg::Eof) | Ok(StdoutMsg::IoError(_)) | Err(_) => {
                            if dispatch_stopping.load(Ordering::SeqCst) {
                                break;
                            }
                            let mut exit_code = None;
                            // Poll briefly to observe exit code if the child is finishing after closing stdout.
                            for _ in 0..10 {
                                if dispatch_stopping.load(Ordering::SeqCst) {
                                    return;
                                }
                                if let Ok(mut guard) = dispatch_child.lock()
                                    && let Some(c) = guard.as_mut()
                                    && let Ok(Some(status)) = c.try_wait()
                                {
                                    exit_code = status.code();
                                    break;
                                }
                                thread::sleep(Duration::from_millis(20));
                            }
                            let stderr_tail = dispatch_stderr
                                .lock()
                                .map(|g| g.snapshot())
                                .unwrap_or_default();
                            let _ = event_tx.send(WatchStreamItem::Disconnected {
                                exit_code,
                                stderr_tail,
                            });
                            break;
                        }
                    }
                }
            })
            .context("failed to spawn ab-ticket-dispatch thread")?;

        Ok(Self {
            init,
            events_rx: event_rx,
            stdin: Some(stdin),
            child: child_arc,
            stopping,
            dispatcher_thread: Some(dispatcher_thread),
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        })
    }

    pub fn init_info(&self) -> &InitializeResult {
        &self.init
    }

    pub fn events(&self) -> &mpsc::Receiver<WatchStreamItem> {
        &self.events_rx
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(mut stdin) = self.stdin.take() {
            // Tolerate BrokenPipe (EPIPE) if child already exited before teardown.
            let _ = send_request_line(&mut stdin, 98, METHOD_WATCH_STOP, &EmptyParams {}, true);
            let _ = send_request_line(&mut stdin, 99, METHOD_SHUTDOWN, &EmptyParams {}, true);
            drop(stdin);
        }
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = reap_child_with_grace(&mut child, SHUTDOWN_GRACE);
        }
        if let Some(h) = self.dispatcher_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stdout_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for TicketAdapterWatchHandle {
    fn drop(&mut self) {
        self.stop_inner();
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
        assert!(res.tickets.is_empty());

        // 4. Crash after writing stderr reports stderr tail cleanly
        let crash_cfg = make_cfg(r#"echo "fatal auth error" >&2; exit 42"#);
        let err = TicketAdapterClient::for_config(tmp.path(), &crash_cfg)
            .unwrap()
            .list(None, false)
            .unwrap_err();
        assert!(err.to_string().contains("fatal auth error"), "{err}");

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
}
