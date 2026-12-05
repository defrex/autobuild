use std::collections::VecDeque;
use std::ffi::OsString;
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
/// Upper bound on joining adapter I/O helper threads after the adapter process group has been
/// killed. A descendant that escaped the group (e.g. via `setsid`) could otherwise keep a pipe
/// open forever; past this bound the helper thread is detached instead of blocking teardown.
const THREAD_JOIN_GRACE: Duration = Duration::from_secs(1);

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

/// Removes every inherited `AB_*` variable from `cmd`.
///
/// Adapter children are repository-scoped integrations: per `docs/design/tickets.md` they
/// receive the repository root and configuration exclusively through `initialize`, never via
/// environment. Inheriting the host's `AB_REPO_ROOT` / `AB_BUILD` / `AB_ACTOR` / `AB_TURN_ID`
/// (etc.) context would let an adapter -- or any `ab` invocation it makes -- resolve and write to
/// a different board than the one the host was pointed at.
pub(crate) fn strip_inherited_ab_env<I>(cmd: &mut Command, parent_keys: I)
where
    I: IntoIterator<Item = OsString>,
{
    for key in parent_keys {
        if key.to_string_lossy().starts_with("AB_") {
            cmd.env_remove(&key);
        }
    }
}

/// Spawns the adapter in its own process group (Unix) with all inherited `AB_*` context removed.
///
/// The dedicated process group serves two purposes: terminal `SIGINT`/`SIGHUP` does not reach the
/// adapter before the host sends a clean `shutdown`, and teardown can terminate the adapter *and*
/// every descendant it spawned (which may hold the stdout/stderr pipes open) with one `killpg`.
fn spawn_adapter_process(cmd: &AdapterCommand, repo_root: &Path) -> Result<AdapterProcess> {
    let mut proc_cmd = Command::new(&cmd.program);
    proc_cmd
        .args(&cmd.args)
        .current_dir(repo_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    strip_inherited_ab_env(&mut proc_cmd, std::env::vars_os().map(|(k, _)| k));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        proc_cmd.process_group(0);
    }

    proc_cmd.spawn().map(AdapterProcess::new).map_err(|err| {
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

struct StdinWriteJob {
    bytes: Vec<u8>,
    ack: mpsc::SyncSender<std::io::Result<()>>,
}

/// Owns the adapter's `stdin` on a dedicated writer thread so every write is bounded by a
/// deadline: an adapter that stops reading (filling the pipe buffer) can never block the caller.
///
/// A write that times out leaves the writer thread blocked in `write`; it unblocks with `EPIPE`
/// once teardown kills the adapter process group, and is otherwise detached after
/// [`THREAD_JOIN_GRACE`].
struct StdinWriter {
    tx: Option<mpsc::Sender<StdinWriteJob>>,
    handle: Option<JoinHandle<()>>,
}

enum StdinWriteError {
    TimedOut,
    Closed,
    Io(std::io::Error),
}

impl StdinWriter {
    fn spawn(mut stdin: ChildStdin) -> Self {
        let (tx, rx) = mpsc::channel::<StdinWriteJob>();
        let handle = thread::Builder::new()
            .name("ab-ticket-stdin".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let res = stdin.write_all(&job.bytes).and_then(|()| stdin.flush());
                    let failed = res.is_err();
                    let _ = job.ack.send(res);
                    if failed {
                        break;
                    }
                }
                // Dropping `stdin` here closes the pipe so the adapter observes EOF.
            })
            .expect("failed to spawn ab-ticket-stdin thread");
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    fn write(&self, bytes: Vec<u8>, deadline: Instant) -> std::result::Result<(), StdinWriteError> {
        let Some(tx) = &self.tx else {
            return Err(StdinWriteError::Closed);
        };
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if tx.send(StdinWriteJob { bytes, ack: ack_tx }).is_err() {
            return Err(StdinWriteError::Closed);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match ack_rx.recv_timeout(remaining) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(StdinWriteError::Io(err)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(StdinWriteError::TimedOut),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(StdinWriteError::Closed),
        }
    }

    /// Closes the adapter's `stdin` (EOF) as soon as any in-flight write completes or fails.
    fn close(&mut self) {
        self.tx = None;
    }

    fn take_thread(&mut self) -> Option<JoinHandle<()>> {
        self.handle.take()
    }
}

/// Exit observation result from [`AdapterProcess::peek_exit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaderState {
    /// The leader has not exited yet.
    Running,
    /// The leader has exited (exit code, `None` when killed by a signal). On Unix it is still an
    /// unreaped zombie unless [`AdapterProcess::terminate_and_reap`] already ran.
    Exited(Option<i32>),
}

/// Sole owner of an adapter child process and of its process group.
///
/// **Cleanup-ownership invariant.** The leader is reaped in exactly one place,
/// [`AdapterProcess::terminate_and_reap`], and only *after* its process group has been killed.
/// Anything that merely wants to know whether the adapter exited (e.g. the watch dispatcher
/// reporting `Disconnected`) uses [`AdapterProcess::peek_exit`], which on Unix calls
/// `waitid(..., WEXITED | WNOHANG | WNOWAIT)` and therefore leaves the leader a zombie. An
/// unreaped zombie keeps its PID allocated, and the adapter's PGID equals that PID, so no
/// unrelated process or group can be assigned the ID while we may still `killpg` it. Once the
/// leader is reaped (or found to have been reaped by someone else), the cached PID is never
/// signalled again — repeated or late cleanup is a no-op.
struct AdapterProcess {
    child: Child,
    /// `Some(code)` once the leader has been reaped; never signal the PID/PGID after that.
    reaped: Option<Option<i32>>,
    /// Number of `killpg` calls issued (test observability of the "never signal after reap" rule).
    #[cfg(test)]
    group_kills: usize,
}

impl AdapterProcess {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: None,
            #[cfg(test)]
            group_kills: 0,
        }
    }

    #[cfg(test)]
    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Reports whether the leader has exited **without reaping it** (Unix), so the PID/PGID stays
    /// pinned until [`Self::terminate_and_reap`] has killed the group.
    fn peek_exit(&mut self) -> LeaderState {
        if let Some(code) = self.reaped {
            return LeaderState::Exited(code);
        }
        self.peek_exit_platform()
    }

    #[cfg(unix)]
    fn peek_exit_platform(&mut self) -> LeaderState {
        let pid = libc::id_t::from(self.child.id());
        loop {
            // SAFETY: `siginfo_t` is plain old data; all-zero is a valid initial value, and with
            // `WNOHANG` a zero `si_pid` afterwards means "no state change".
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is a valid, writable `siginfo_t`; `WNOWAIT` leaves the child
            // waitable (unreaped).
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                // SAFETY: the kernel filled `info` for a child state change (or left it zeroed).
                let (si_pid, si_status) = unsafe { (info.si_pid(), info.si_status()) };
                if si_pid == 0 {
                    return LeaderState::Running;
                }
                let code = (info.si_code == libc::CLD_EXITED).then_some(si_status);
                return LeaderState::Exited(code);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            // `ECHILD`: the leader is no longer our waitable child (e.g. reaped elsewhere because
            // `SIGCHLD` is ignored). Its PID may already be recycled, so record it as reaped and
            // never signal it again.
            self.reaped = Some(None);
            return LeaderState::Exited(None);
        }
    }

    #[cfg(not(unix))]
    fn peek_exit_platform(&mut self) -> LeaderState {
        // Non-Unix has no process-group kill and `Child::kill` uses a process handle, so reaping
        // here cannot misdirect a later signal.
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.reaped = Some(status.code());
                LeaderState::Exited(status.code())
            }
            Ok(None) => LeaderState::Running,
            Err(_) => {
                self.reaped = Some(None);
                LeaderState::Exited(None)
            }
        }
    }

    /// Waits up to `grace` for the adapter to exit, then kills its whole process group (Unix) and
    /// reaps the leader. Idempotent: after the first reap it returns the cached exit code and
    /// sends no signal.
    ///
    /// The group is killed even when the leader exits on its own: a descendant that inherited the
    /// adapter's stdout/stderr would otherwise keep the reader threads (and therefore teardown)
    /// blocked indefinitely. The kill always happens while the leader is still unreaped (alive or
    /// zombie), which pins the PGID.
    fn terminate_and_reap(&mut self, grace: Duration) -> Option<i32> {
        if let Some(code) = self.reaped {
            return code;
        }
        let deadline = Instant::now() + grace;
        while self.peek_exit_platform() == LeaderState::Running && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if let Some(code) = self.reaped {
            // The leader vanished from under us (`ECHILD`); its PID is not ours to signal.
            return code;
        }
        self.kill_group();
        let code = self.child.wait().ok().and_then(|s| s.code());
        self.reaped = Some(code);
        code
    }

    /// Kills the adapter's whole process group (Unix) so descendants holding our pipes exit too.
    /// Must only be called while the leader is unreaped (see the type-level invariant).
    #[cfg(unix)]
    fn kill_group(&mut self) {
        debug_assert!(self.reaped.is_none(), "never signal a reaped leader's PGID");
        #[cfg(test)]
        {
            self.group_kills += 1;
        }
        let Ok(pgid) = libc::pid_t::try_from(self.child.id()) else {
            return;
        };
        if pgid <= 1 {
            return;
        }
        // SAFETY: `killpg` takes plain integer arguments and has no memory-safety preconditions.
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }

    #[cfg(not(unix))]
    fn kill_group(&mut self) {
        let _ = self.child.kill();
    }
}

impl Drop for AdapterProcess {
    /// Backstop so an early return or panic never leaks an unreaped leader or its group.
    fn drop(&mut self) {
        let _ = self.terminate_and_reap(Duration::ZERO);
    }
}

/// Joins `handle` if it finishes before `deadline`; otherwise detaches it.
fn join_with_deadline(handle: JoinHandle<()>, deadline: Instant) {
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = handle.join();
}

fn join_all_with_deadline(handles: impl IntoIterator<Item = Option<JoinHandle<()>>>) {
    let deadline = Instant::now() + THREAD_JOIN_GRACE;
    for handle in handles.into_iter().flatten() {
        join_with_deadline(handle, deadline);
    }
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
    stdin: &StdinWriter,
    id: i64,
    method: &str,
    params: &P,
    allow_broken_pipe: bool,
    deadline: Instant,
) -> Result<()> {
    let req = JsonRpcRequest::new(JsonRpcId::Number(id), method, params)
        .map_err(|e| anyhow!("failed to build JSON-RPC `{method}` request: {e}"))?;
    let line = encode_ndjson_line(&req)
        .map_err(|e| anyhow!("failed to encode JSON-RPC `{method}` request: {e}"))?;
    match stdin.write(line.into_bytes(), deadline) {
        Ok(()) => Ok(()),
        Err(StdinWriteError::TimedOut) => Err(anyhow!(
            "timed out writing JSON-RPC `{method}` request to ticket adapter stdin (adapter is not reading its input)"
        )),
        Err(StdinWriteError::Closed) if allow_broken_pipe => Ok(()),
        Err(StdinWriteError::Closed) => Err(anyhow!(
            "failed to write JSON-RPC `{method}` request to adapter stdin: pipe closed"
        )),
        Err(StdinWriteError::Io(err))
            if allow_broken_pipe && err.kind() == ErrorKind::BrokenPipe =>
        {
            Ok(())
        }
        Err(StdinWriteError::Io(err)) => Err(anyhow!(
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
            &StdinWriter,
            &mpsc::Receiver<StdoutMsg>,
            Instant,
            &Arc<Mutex<StderrRing>>,
        ) -> Result<R>,
    {
        let mut process = spawn_adapter_process(&self.cmd, &self.repo_root)?;
        let stdin = process
            .child
            .stdin
            .take()
            .context("adapter child stdin unavailable")?;
        let stdout = process
            .child
            .stdout
            .take()
            .context("adapter child stdout unavailable")?;
        let stderr = process
            .child
            .stderr
            .take()
            .context("adapter child stderr unavailable")?;

        let mut stdin = StdinWriter::spawn(stdin);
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
            send_request_line(&stdin, 1, METHOD_INITIALIZE, &init_params, false, deadline)?;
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
            let res = op(&init, &stdin, &stdout_rx, deadline, &stderr_ring)?;
            Ok((init, res))
        })();

        // Best-effort graceful shutdown before reaping the child. Every step is deadline-bound:
        // the `shutdown` write cannot block on a non-reading adapter, the process group is killed
        // after the grace period, and helper-thread joins are bounded.
        if outcome.is_ok() {
            let shutdown_deadline = Instant::now() + SHUTDOWN_GRACE;
            let _ = send_request_line(
                &stdin,
                99,
                METHOD_SHUTDOWN,
                &EmptyParams {},
                true,
                shutdown_deadline,
            );
            stdin.close();
            let _ = wait_for_rpc_response::<ShutdownResult>(
                &stdout_rx,
                99,
                METHOD_SHUTDOWN,
                &program_label,
                shutdown_deadline,
                &stderr_ring,
                None,
            );
            let _ = process.terminate_and_reap(SHUTDOWN_GRACE);
        } else {
            let failure_grace = Duration::from_millis(250);
            let _ = send_request_line(
                &stdin,
                99,
                METHOD_SHUTDOWN,
                &EmptyParams {},
                true,
                Instant::now() + failure_grace,
            );
            stdin.close();
            let _ = process.terminate_and_reap(failure_grace);
        }

        join_all_with_deadline([
            stdin.take_thread(),
            Some(stdout_thread),
            Some(stderr_thread),
        ]);

        outcome
    }

    pub fn list(&self, status: Option<&str>, include_closed: bool) -> Result<TicketListResult> {
        let params = TicketListParams {
            status: status.map(ToString::to_string),
            include_closed,
        };
        let (_, res) = self.execute_session(|init, stdin, rx, deadline, stderr_ring| {
            send_request_line(stdin, 2, METHOD_TICKET_LIST, &params, false, deadline)?;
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
            send_request_line(stdin, 2, METHOD_TICKET_GET, &params, false, deadline)?;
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
            send_request_line(stdin, 2, METHOD_TICKET_CREATE, params, false, deadline)?;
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
            send_request_line(stdin, 2, METHOD_TICKET_UPDATE, params, false, deadline)?;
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
            send_request_line(
                stdin,
                2,
                METHOD_TICKET_ADD_BLOCKER,
                &params,
                false,
                deadline,
            )?;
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
            send_request_line(
                stdin,
                2,
                METHOD_TICKET_REMOVE_BLOCKER,
                &params,
                false,
                deadline,
            )?;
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
                deadline,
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
    stdin: Option<StdinWriter>,
    child: Arc<Mutex<Option<AdapterProcess>>>,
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

        // Spawned in its own process group on Unix so terminal SIGINT does not kill the adapter
        // before Supervisor sends clean `watch.stop` + `shutdown`, and so teardown can kill any
        // descendants holding our pipes.
        let mut process = spawn_adapter_process(&cmd, repo_root)?;
        let stdin = process
            .child
            .stdin
            .take()
            .context("adapter watch child stdin unavailable")?;
        let stdout = process
            .child
            .stdout
            .take()
            .context("adapter watch child stdout unavailable")?;
        let stderr = process
            .child
            .stderr
            .take()
            .context("adapter watch child stderr unavailable")?;

        let mut stdin = StdinWriter::spawn(stdin);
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
            send_request_line(&stdin, 1, METHOD_INITIALIZE, &init_params, false, deadline)?;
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

            send_request_line(
                &stdin,
                2,
                METHOD_WATCH_START,
                &EmptyParams {},
                false,
                deadline,
            )?;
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
                let failure_grace = Duration::from_millis(500);
                let _ = send_request_line(
                    &stdin,
                    99,
                    METHOD_SHUTDOWN,
                    &EmptyParams {},
                    true,
                    Instant::now() + failure_grace,
                );
                stdin.close();
                let _ = process.terminate_and_reap(failure_grace);
                join_all_with_deadline([
                    stdin.take_thread(),
                    Some(stdout_thread),
                    Some(stderr_thread),
                ]);
                return Err(err);
            }
        };

        // The watch handle's `stop_inner` is the single cleanup owner: it takes the process out of
        // this slot and is the only caller of `terminate_and_reap`. The dispatcher only peeks.
        let child_arc = Arc::new(Mutex::new(Some(process)));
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
                            // Poll briefly to observe the exit code if the child is finishing after
                            // closing stdout. `peek_exit` never reaps: the leader stays a zombie
                            // (pinning its PGID) until `stop_inner` kills the group and reaps it,
                            // however long the event consumer takes to call `stop()`.
                            for _ in 0..10 {
                                if dispatch_stopping.load(Ordering::SeqCst) {
                                    return;
                                }
                                if let Ok(mut guard) = dispatch_child.lock()
                                    && let Some(p) = guard.as_mut()
                                    && let LeaderState::Exited(code) = p.peek_exit()
                                {
                                    exit_code = code;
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

    #[cfg(test)]
    fn leader_pid(&self) -> Option<u32> {
        self.child.lock().ok()?.as_ref().map(AdapterProcess::pid)
    }

    fn stop_inner(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        let mut stdin_thread = None;
        if let Some(mut stdin) = self.stdin.take() {
            // Tolerate BrokenPipe (EPIPE) if child already exited before teardown; both writes
            // share one deadline so a non-reading adapter cannot stall teardown.
            let write_deadline = Instant::now() + SHUTDOWN_GRACE;
            let _ = send_request_line(
                &stdin,
                98,
                METHOD_WATCH_STOP,
                &EmptyParams {},
                true,
                write_deadline,
            );
            let _ = send_request_line(
                &stdin,
                99,
                METHOD_SHUTDOWN,
                &EmptyParams {},
                true,
                write_deadline,
            );
            stdin.close();
            stdin_thread = stdin.take_thread();
        }
        // Take the process out of the shared slot (the dispatcher can no longer peek at it) and
        // terminate + reap it here — the single cleanup owner. A poisoned lock still yields the
        // process so the group is never left behind.
        let process = match self.child.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(mut process) = process {
            let _ = process.terminate_and_reap(SHUTDOWN_GRACE);
        }
        join_all_with_deadline([
            stdin_thread,
            self.dispatcher_thread.take(),
            self.stdout_thread.take(),
            self.stderr_thread.take(),
        ]);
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
