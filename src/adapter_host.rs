//! Shared stdio NDJSON JSON-RPC adapter host (T-24 ticket adapters, T-63 forge adapters).
//!
//! Everything here is protocol-agnostic process hygiene: spawning an adapter in its own process
//! group with inherited `AB_*` context stripped, bounded stdin writes on a dedicated writer
//! thread, bounded stdout line reads with oversized-line recovery, a bounded stderr ring, bounded
//! teardown (`shutdown` + process-group kill + bounded helper joins), short-lived
//! `initialize` → RPC → `shutdown` sessions, and the long-lived watch handle with id-correlated
//! in-watch RPCs ([`WatchHandle::call`]).
//!
//! User-facing error text is parameterized by a [`HostLabel`] so the ticket adapter's messages
//! stay byte-identical while the forge adapter reports `forge adapter ...`.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ab_ticket_protocol::{
    EmptyParams, IncomingMessage, JsonRpcError, JsonRpcId, JsonRpcNotification, JsonRpcRequest,
    MAX_NDJSON_LINE_BYTES, METHOD_INITIALIZE, METHOD_SHUTDOWN, METHOD_WATCH_START,
    METHOD_WATCH_STOP, ProtocolError, ShutdownResult, WatchStartResult, decode_incoming_line,
    encode_ndjson_line,
};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::proc_group::{GroupChild as AdapterProcess, LeaderState};

pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Upper bound on joining adapter I/O helper threads after the adapter process group has been
/// killed. A descendant that escaped the group (e.g. via `setsid`) could otherwise keep a pipe
/// open forever; past this bound the helper thread is detached instead of blocking teardown.
pub(crate) const THREAD_JOIN_GRACE: Duration = Duration::from_secs(1);
/// Poll slice used by every stop-aware wait (RPC responses, stdin write acks, `call` acks).
pub(crate) const STOP_POLL_SLICE: Duration = Duration::from_millis(100);
/// First request id used by [`WatchHandle::call`]. Ids below this are the fixed handshake /
/// teardown ids (1, 2, 98, 99), whose responses the dispatcher ignores exactly as before.
pub(crate) const CALL_ID_BASE: u64 = 1000;

const STDERR_RING_MAX_LINES: usize = 64;
const STDERR_RING_MAX_BYTES: usize = 16 * 1024;
const STDERR_LINE_MAX_BYTES: usize = 4 * 1024;

/// Adapter flavour used in error strings and helper-thread names.
pub(crate) struct HostLabel {
    /// `"ticket adapter"` / `"forge adapter"`.
    pub kind: &'static str,
    /// Helper thread name prefix (`"ab-ticket"` / `"ab-forge"`).
    pub thread_prefix: &'static str,
    /// Remediation appended to the not-found spawn error.
    pub not_found_hint: &'static str,
    /// Builds the typed error for a definitive JSON-RPC error response.
    pub rpc_error: fn(&str, JsonRpcError) -> anyhow::Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl AdapterCommand {
    /// A companion binary (`ab-forge-github`, `ab-tickets-github`, `ab-tickets-linear`):
    /// `<stem><EXE_SUFFIX>` beside `current_exe` when that is a file, else the bare name for a
    /// `PATH` lookup.
    pub(crate) fn companion(stem: &str, current_exe: Option<&Path>) -> Self {
        let bin_name = format!("{stem}{}", std::env::consts::EXE_SUFFIX);
        let program = current_exe
            .and_then(Path::parent)
            .map(|dir| dir.join(&bin_name))
            .filter(|sibling| sibling.is_file())
            .unwrap_or_else(|| PathBuf::from(bin_name));
        Self {
            program,
            args: Vec::new(),
        }
    }

    /// A `[<key>]` argv override from `autobuild.toml`; element 0 must be a non-blank program.
    pub(crate) fn from_argv(argv: &[String], key: &str) -> Result<Self> {
        match argv.split_first() {
            Some((program, args)) if !program.trim().is_empty() => Ok(Self {
                program: PathBuf::from(program),
                args: args.to_vec(),
            }),
            _ => bail!("autobuild.toml: {key} must contain a non-empty executable in element 0"),
        }
    }
}

/// Returned when a stop flag interrupts a short-lived session or a stop-aware wait.
///
/// Callers detect it with `err.downcast_ref::<SessionStopped>()` and treat the operation as
/// interrupted (not failed): by the time it is returned the adapter process group has been killed
/// and reaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStopped {
    pub method: String,
}

impl fmt::Display for SessionStopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "adapter session stopped during `{}`", self.method)
    }
}

impl std::error::Error for SessionStopped {}

/// Which half of a JSON-RPC exchange ran out of time (see [`RpcTimedOut`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RpcTimeoutPhase {
    /// Writing the request to the adapter's stdin did not complete before the deadline.
    Write,
    /// The request was written but no response arrived before the deadline.
    Response,
}

/// A request timed out before the host saw its outcome.
///
/// Neither phase proves the adapter did not act: [`StdinWriter::write`] waits for the writer
/// thread's acknowledgement, and `write_all`/`flush` can complete (and the adapter read and act
/// on the request) before the waiting thread observes it. Callers for which "maybe applied"
/// matters (`pr.merge`) detect it with `err.downcast_ref::<RpcTimedOut>()`; the Display text is
/// unchanged from the untyped errors it replaced.
#[derive(Debug)]
pub(crate) struct RpcTimedOut {
    pub method: String,
    /// Diagnostic only today: both phases are "maybe applied" for every caller.
    #[cfg_attr(not(test), allow(dead_code))]
    pub phase: RpcTimeoutPhase,
    message: String,
}

impl RpcTimedOut {
    pub(crate) fn new(
        method: impl Into<String>,
        phase: RpcTimeoutPhase,
        message: impl Into<String>,
    ) -> Self {
        Self {
            method: method.into(),
            phase,
            message: message.into(),
        }
    }
}

impl fmt::Display for RpcTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcTimedOut {}

/// Minimal view of an adapter's `initialize` result needed by the host.
pub(crate) trait InitInfo {
    fn protocol_version(&self) -> u32;
    fn adapter_name(&self) -> &str;
    fn supports_watch(&self) -> bool;
}

#[derive(Debug, Default)]
pub(crate) struct StderrRing {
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

    pub(crate) fn snapshot(&self) -> Vec<String> {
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

pub(crate) type StderrCallback = Arc<dyn Fn(String) + Send + Sync>;

fn spawn_stderr_drainer(
    label: &HostLabel,
    stderr: std::process::ChildStderr,
    cb: Option<StderrCallback>,
) -> (Arc<Mutex<StderrRing>>, JoinHandle<()>) {
    let ring = Arc::new(Mutex::new(StderrRing::default()));
    let ring_clone = Arc::clone(&ring);
    let handle = thread::Builder::new()
        .name(format!("{}-stderr", label.thread_prefix))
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
        .expect("failed to spawn adapter stderr thread");
    (ring, handle)
}

fn spawn_stdout_reader(
    label: &HostLabel,
    stdout: std::process::ChildStdout,
) -> (mpsc::Receiver<StdoutMsg>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name(format!("{}-stdout", label.thread_prefix))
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
        .expect("failed to spawn adapter stdout thread");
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
pub(crate) fn spawn_adapter_process(
    label: &HostLabel,
    cmd: &AdapterCommand,
    repo_root: &Path,
) -> Result<AdapterProcess> {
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
                "{} executable `{}` not found on PATH or beside `ab`; {}",
                label.kind,
                cmd.program.display(),
                label.not_found_hint
            )
        } else {
            anyhow!(
                "failed to spawn {} `{}`: {err}",
                label.kind,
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
/// A write that times out (or is stopped) leaves the writer thread blocked in `write`; it
/// unblocks with `EPIPE` once teardown kills the adapter process group, and is otherwise detached
/// after [`THREAD_JOIN_GRACE`].
pub(crate) struct StdinWriter {
    tx: Option<mpsc::Sender<StdinWriteJob>>,
    handle: Option<JoinHandle<()>>,
}

pub(crate) enum StdinWriteError {
    TimedOut,
    Stopped,
    Closed,
    Io(std::io::Error),
}

impl StdinWriter {
    fn spawn(label: &HostLabel, mut stdin: ChildStdin) -> Self {
        let (tx, rx) = mpsc::channel::<StdinWriteJob>();
        let handle = thread::Builder::new()
            .name(format!("{}-stdin", label.thread_prefix))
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
            .expect("failed to spawn adapter stdin thread");
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    /// Queues `bytes` and waits for the writer thread's ack until `deadline`. With `stop`, the
    /// wait proceeds in [`STOP_POLL_SLICE`] slices and returns [`StdinWriteError::Stopped`] as
    /// soon as the flag is set (the in-flight write is abandoned to teardown, which closes the
    /// pipe's read end so it fails with `EPIPE`).
    pub(crate) fn write(
        &self,
        bytes: Vec<u8>,
        deadline: Instant,
        stop: Option<&AtomicBool>,
    ) -> std::result::Result<(), StdinWriteError> {
        let Some(tx) = &self.tx else {
            return Err(StdinWriteError::Closed);
        };
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if tx.send(StdinWriteJob { bytes, ack: ack_tx }).is_err() {
            return Err(StdinWriteError::Closed);
        }
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let slice = match stop {
                Some(_) => remaining.min(STOP_POLL_SLICE),
                None => remaining,
            };
            match ack_rx.recv_timeout(slice) {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(err)) => return Err(StdinWriteError::Io(err)),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if stop.is_some_and(|s| s.load(Ordering::SeqCst)) {
                        return Err(StdinWriteError::Stopped);
                    }
                    if Instant::now() >= deadline {
                        return Err(StdinWriteError::TimedOut);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(StdinWriteError::Closed),
            }
        }
    }

    /// Closes the adapter's `stdin` (EOF) as soon as any in-flight write completes or fails.
    pub(crate) fn close(&mut self) {
        self.tx = None;
    }

    pub(crate) fn take_thread(&mut self) -> Option<JoinHandle<()>> {
        self.handle.take()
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

pub(crate) fn join_all_with_deadline(handles: impl IntoIterator<Item = Option<JoinHandle<()>>>) {
    let deadline = Instant::now() + THREAD_JOIN_GRACE;
    for handle in handles.into_iter().flatten() {
        join_with_deadline(handle, deadline);
    }
}

/// Marks an "the adapter went away" failure (stdout EOF/disconnect, or a request write hitting
/// EPIPE) whose message still needs the adapter's stderr tail.
///
/// The tail is attached by [`attach_stderr_tail`] only after teardown has killed and reaped the
/// adapter process group and the bounded helper-thread joins ran, so the stderr drainer has had
/// its chance to read the adapter's final lines. Snapshotting at the moment of EOF/EPIPE would
/// race that drainer. The joins are bounded ([`THREAD_JOIN_GRACE`]), so a drainer detached by
/// [`join_with_deadline`] can still leave the tail incomplete; no extra wait is added for it.
#[derive(Debug)]
struct AdapterExited(String);

impl std::fmt::Display for AdapterExited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AdapterExited {}

/// Appends the stderr tail to an [`AdapterExited`] error; other errors pass through unchanged
/// (they already carry the suffix inline). Call only after teardown and the bounded joins.
fn attach_stderr_tail(err: anyhow::Error, ring: &Arc<Mutex<StderrRing>>) -> anyhow::Error {
    match err.downcast::<AdapterExited>() {
        Ok(exited) => anyhow!("{}{}", exited.0, format_stderr_suffix(ring)),
        Err(err) => err,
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

fn encode_request<P: Serialize>(id: u64, method: &str, params: &P) -> Result<Vec<u8>> {
    let req = JsonRpcRequest::new(JsonRpcId::Number(id as i64), method, params)
        .map_err(|e| anyhow!("failed to build JSON-RPC `{method}` request: {e}"))?;
    let line = encode_ndjson_line(&req)
        .map_err(|e| anyhow!("failed to encode JSON-RPC `{method}` request: {e}"))?;
    Ok(line.into_bytes())
}

#[allow(clippy::too_many_arguments)]
fn send_request_line<P: Serialize>(
    label: &HostLabel,
    stdin: &StdinWriter,
    id: u64,
    method: &str,
    params: &P,
    allow_broken_pipe: bool,
    deadline: Instant,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    let bytes = encode_request(id, method, params)?;
    match stdin.write(bytes, deadline, stop) {
        Ok(()) => Ok(()),
        // Typed so `pr.merge` callers can tell "maybe delivered" apart (see [`RpcTimedOut`]).
        Err(StdinWriteError::TimedOut) => Err(RpcTimedOut::new(
            method,
            RpcTimeoutPhase::Write,
            format!(
                "timed out writing JSON-RPC `{method}` request to {} stdin (adapter is not reading its input)",
                label.kind
            ),
        )
        .into()),
        Err(StdinWriteError::Stopped) => Err(SessionStopped {
            method: method.to_string(),
        }
        .into()),
        Err(StdinWriteError::Closed) if allow_broken_pipe => Ok(()),
        Err(StdinWriteError::Closed) => Err(adapter_closed_stdin(label, method, "pipe closed")),
        Err(StdinWriteError::Io(err))
            if allow_broken_pipe && err.kind() == ErrorKind::BrokenPipe =>
        {
            Ok(())
        }
        Err(StdinWriteError::Io(err)) if err.kind() == ErrorKind::BrokenPipe => {
            Err(adapter_closed_stdin(label, method, &err.to_string()))
        }
        Err(StdinWriteError::Io(err)) => Err(anyhow!(
            "failed to write JSON-RPC `{method}` request to adapter stdin: {err}"
        )),
    }
}

fn adapter_closed_stdin(label: &HostLabel, method: &str, detail: &str) -> anyhow::Error {
    AdapterExited(format!(
        "{} closed its stdin before accepting JSON-RPC `{method}` request (adapter exited?): {detail}",
        label.kind
    ))
    .into()
}

/// Items emitted by a [`WatchHandle`]'s event stream.
#[derive(Debug, Clone)]
pub enum WatchItem<E> {
    Event(E),
    ProtocolError(String),
    Disconnected {
        exit_code: Option<i32>,
        stderr_tail: Vec<String>,
    },
}

/// Decodes a notification into the adapter-specific event type.
pub(crate) type EventDecoder<E> = fn(&JsonRpcNotification) -> Result<E, ProtocolError>;

/// Receives notifications that arrive while a handshake RPC is pending, with their decoder.
type NotificationSink<'a, E> = (&'a mut dyn FnMut(WatchItem<E>), EventDecoder<E>);

struct WaitCtx<'a> {
    label: &'a HostLabel,
    rx: &'a mpsc::Receiver<StdoutMsg>,
    adapter_label: &'a str,
    deadline: Instant,
    stderr_ring: &'a Arc<Mutex<StderrRing>>,
    stop: Option<&'a AtomicBool>,
}

fn response_timed_out(ctx: &WaitCtx<'_>, method: &str) -> anyhow::Error {
    RpcTimedOut::new(
        method,
        RpcTimeoutPhase::Response,
        format!(
            "timed out waiting for {} `{}` response to `{method}`{}",
            ctx.label.kind,
            ctx.adapter_label,
            format_stderr_suffix(ctx.stderr_ring)
        ),
    )
    .into()
}

fn wait_for_rpc_response<R: DeserializeOwned, E>(
    ctx: &WaitCtx<'_>,
    expected_id: u64,
    method: &str,
    mut on_notification: Option<NotificationSink<'_, E>>,
) -> Result<R> {
    let kind = ctx.label.kind;
    let adapter_label = ctx.adapter_label;
    loop {
        let now = Instant::now();
        if now >= ctx.deadline {
            return Err(response_timed_out(ctx, method));
        }
        let remaining = ctx.deadline.saturating_duration_since(now);
        let slice = match ctx.stop {
            Some(_) => remaining.min(STOP_POLL_SLICE),
            None => remaining,
        };
        let msg = match ctx.rx.recv_timeout(slice) {
            Ok(m) => m,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if ctx.stop.is_some_and(|s| s.load(Ordering::SeqCst)) {
                    return Err(SessionStopped {
                        method: method.to_string(),
                    }
                    .into());
                }
                if Instant::now() < ctx.deadline {
                    continue;
                }
                return Err(response_timed_out(ctx, method));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(AdapterExited(format!(
                    "{kind} `{adapter_label}` closed stdout unexpectedly during `{method}`"
                ))
                .into());
            }
        };

        match msg {
            StdoutMsg::Line(raw) => {
                let decoded = match decode_incoming_line(&raw) {
                    Ok(m) => m,
                    Err(err) => {
                        if let Some((cb, _)) = on_notification.as_mut() {
                            cb(WatchItem::ProtocolError(format!(
                                "invalid adapter protocol line while waiting for `{method}`: {err}"
                            )));
                            continue;
                        }
                        bail!(
                            "{kind} `{adapter_label}` emitted invalid protocol message during `{method}`: {err}{}",
                            format_stderr_suffix(ctx.stderr_ring)
                        );
                    }
                };
                match decoded {
                    IncomingMessage::Notification(notif) => {
                        if let Some((cb, decode)) = on_notification.as_mut() {
                            match decode(&notif) {
                                Ok(ev) => cb(WatchItem::Event(ev)),
                                Err(err) => cb(WatchItem::ProtocolError(err.to_string())),
                            }
                        }
                    }
                    IncomingMessage::Response(resp) => {
                        if resp.id != Some(JsonRpcId::Number(expected_id as i64)) {
                            continue;
                        }
                        if let Some(err) = resp.error {
                            return Err((ctx.label.rpc_error)(adapter_label, err));
                        }
                        let val = resp.result.ok_or_else(|| {
                            anyhow!("{kind} `{adapter_label}` returned empty result for `{method}`")
                        })?;
                        let parsed: R = serde_json::from_value(val).with_context(|| {
                            format!(
                                "failed to decode `{method}` response from {kind} `{adapter_label}`"
                            )
                        })?;
                        return Ok(parsed);
                    }
                }
            }
            StdoutMsg::TooLong(len) => {
                if let Some((cb, _)) = on_notification.as_mut() {
                    cb(WatchItem::ProtocolError(format!(
                        "adapter emitted oversized NDJSON line ({len} bytes > {MAX_NDJSON_LINE_BYTES} byte cap); line discarded"
                    )));
                    continue;
                }
                bail!(
                    "{kind} `{adapter_label}` emitted oversized NDJSON line ({len} bytes > {MAX_NDJSON_LINE_BYTES} byte cap) during `{method}`{}",
                    format_stderr_suffix(ctx.stderr_ring)
                );
            }
            StdoutMsg::Eof => {
                return Err(AdapterExited(format!(
                    "{kind} `{adapter_label}` exited prematurely during `{method}`"
                ))
                .into());
            }
            StdoutMsg::IoError(err) => {
                bail!(
                    "I/O error reading stdout from {kind} `{adapter_label}` during `{method}`: {err}{}",
                    format_stderr_suffix(ctx.stderr_ring)
                );
            }
        }
    }
}

/// I/O handle passed to a short-lived session's operation closure.
pub(crate) struct SessionIo<'a> {
    label: &'a HostLabel,
    stdin: &'a StdinWriter,
    rx: &'a mpsc::Receiver<StdoutMsg>,
    deadline: Instant,
    stderr_ring: &'a Arc<Mutex<StderrRing>>,
    stop: Option<&'a AtomicBool>,
}

impl SessionIo<'_> {
    /// Sends one request (id 2) and waits for its response, bounded by the session deadline and
    /// the session's stop flag.
    pub(crate) fn rpc<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        adapter_name: &str,
    ) -> Result<R> {
        self.rpc_until(method, params, adapter_name, self.deadline)
    }

    /// Like [`Self::rpc`], but bounded by its own deadline instead of the session's: one fresh
    /// `Instant::now() + timeout`, taken when this is called (so it covers request serialization
    /// and write as well as the response wait). Stop-awareness is unchanged.
    pub(crate) fn rpc_within<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        adapter_name: &str,
        timeout: Duration,
    ) -> Result<R> {
        self.rpc_until(method, params, adapter_name, Instant::now() + timeout)
    }

    fn rpc_until<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        adapter_name: &str,
        deadline: Instant,
    ) -> Result<R> {
        send_request_line(
            self.label, self.stdin, 2, method, params, false, deadline, self.stop,
        )?;
        wait_for_rpc_response::<R, ()>(
            &WaitCtx {
                label: self.label,
                rx: self.rx,
                adapter_label: adapter_name,
                deadline,
                stderr_ring: self.stderr_ring,
                stop: self.stop,
            },
            2,
            method,
            None,
        )
    }
}

/// Parameters of a short-lived `initialize` → op → `shutdown` session.
pub(crate) struct SessionSpec<'a, P> {
    pub label: &'a HostLabel,
    pub cmd: &'a AdapterCommand,
    pub repo_root: &'a Path,
    pub init_params: &'a P,
    pub protocol_version: u32,
    pub timeout: Duration,
    pub stop: Option<&'a AtomicBool>,
}

/// Runs a short-lived adapter session: spawn → `initialize` (protocol-version check) → `op` →
/// `shutdown`, then reaps the process group.
///
/// Every step is deadline-bound. `spec.timeout` is one shared deadline that starts once the
/// adapter is spawned and its I/O threads are set up, and covers `initialize` plus every
/// [`SessionIo::rpc`] (not a fresh budget per RPC); [`SessionIo::rpc_within`] replaces it with a
/// per-call deadline. With `spec.stop`, both RPC waits and every stdin write are
/// stop-aware (100ms slices): a stop returns [`SessionStopped`] after taking the bounded failure
/// teardown (250ms `shutdown` write, `stdin` close, group kill + reap, 1s joins).
pub(crate) fn execute_session<P, I, R, F>(spec: SessionSpec<'_, P>, op: F) -> Result<(I, R)>
where
    P: Serialize,
    I: DeserializeOwned + InitInfo,
    F: FnOnce(&I, &SessionIo<'_>) -> Result<R>,
{
    let label = spec.label;
    let mut process = spawn_adapter_process(label, spec.cmd, spec.repo_root)?;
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

    let mut stdin = StdinWriter::spawn(label, stdin);
    let (stderr_ring, stderr_thread) = spawn_stderr_drainer(label, stderr, None);
    let (stdout_rx, stdout_thread) = spawn_stdout_reader(label, stdout);

    let deadline = Instant::now() + spec.timeout;
    let program_label = spec.cmd.program.display().to_string();

    let outcome: Result<(I, R)> = (|| {
        send_request_line(
            label,
            &stdin,
            1,
            METHOD_INITIALIZE,
            spec.init_params,
            false,
            deadline,
            spec.stop,
        )?;
        let init: I = wait_for_rpc_response::<I, ()>(
            &WaitCtx {
                label,
                rx: &stdout_rx,
                adapter_label: &program_label,
                deadline,
                stderr_ring: &stderr_ring,
                stop: spec.stop,
            },
            1,
            METHOD_INITIALIZE,
            None,
        )?;
        if init.protocol_version() != spec.protocol_version {
            bail!(
                "{} `{}` reported unsupported protocol_version {} (expected {})",
                label.kind,
                init.adapter_name(),
                init.protocol_version(),
                spec.protocol_version
            );
        }
        let io = SessionIo {
            label,
            stdin: &stdin,
            rx: &stdout_rx,
            deadline,
            stderr_ring: &stderr_ring,
            stop: spec.stop,
        };
        let res = op(&init, &io)?;
        Ok((init, res))
    })();

    // Best-effort graceful shutdown before reaping the child. Every step is deadline-bound:
    // the `shutdown` write cannot block on a non-reading adapter, the process group is killed
    // after the grace period, and helper-thread joins are bounded.
    if outcome.is_ok() {
        let shutdown_deadline = Instant::now() + SHUTDOWN_GRACE;
        let _ = send_request_line(
            label,
            &stdin,
            99,
            METHOD_SHUTDOWN,
            &EmptyParams {},
            true,
            shutdown_deadline,
            spec.stop,
        );
        stdin.close();
        let _ = wait_for_rpc_response::<ShutdownResult, ()>(
            &WaitCtx {
                label,
                rx: &stdout_rx,
                adapter_label: &program_label,
                deadline: shutdown_deadline,
                stderr_ring: &stderr_ring,
                stop: spec.stop,
            },
            99,
            METHOD_SHUTDOWN,
            None,
        );
        let _ = process.terminate_and_reap(SHUTDOWN_GRACE);
    } else {
        let failure_grace = Duration::from_millis(250);
        let _ = send_request_line(
            label,
            &stdin,
            99,
            METHOD_SHUTDOWN,
            &EmptyParams {},
            true,
            Instant::now() + failure_grace,
            None,
        );
        stdin.close();
        let _ = process.terminate_and_reap(failure_grace);
    }

    join_all_with_deadline([
        stdin.take_thread(),
        Some(stdout_thread),
        Some(stderr_thread),
    ]);

    // The process group is reaped and the stderr drainer joined (bounded), so the tail
    // available now is the best we will get for EOF/EPIPE failures.
    outcome.map_err(|err| attach_stderr_tail(err, &stderr_ring))
}

/// Error from [`WatchHandle::call`].
#[derive(Debug, Clone)]
pub enum WatchCallError {
    /// The adapter answered with a JSON-RPC error.
    Rpc(JsonRpcError),
    /// No answer within the ack timeout.
    Timeout { method: String, id: u64 },
    /// The request could not be written within its deadline.
    WriteTimeout,
    /// The adapter went away (EOF / crash / closed stdin).
    Disconnected,
    /// The caller's stop flag (or the handle's teardown) interrupted the wait.
    Stopped,
}

impl fmt::Display for WatchCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc(err) => write!(f, "adapter returned error {}: {}", err.code, err.message),
            Self::Timeout { method, id } => {
                write!(
                    f,
                    "timed out waiting for `{method}` acknowledgement (id={id})"
                )
            }
            Self::WriteTimeout => f.write_str("timed out writing request to adapter stdin"),
            Self::Disconnected => f.write_str("adapter disconnected"),
            Self::Stopped => f.write_str("stopped"),
        }
    }
}

impl std::error::Error for WatchCallError {}

struct PendingCall {
    tx: mpsc::SyncSender<std::result::Result<serde_json::Value, WatchCallError>>,
}

type PendingMap = Arc<Mutex<HashMap<u64, PendingCall>>>;

fn fail_all_pending(pending: &PendingMap, err: WatchCallError) {
    let drained: Vec<PendingCall> = match pending.lock() {
        Ok(mut guard) => guard.drain().map(|(_, v)| v).collect(),
        Err(poisoned) => poisoned.into_inner().drain().map(|(_, v)| v).collect(),
    };
    for call in drained {
        let _ = call.tx.try_send(Err(err.clone()));
    }
}

/// Synchronous startup check of an adapter's `initialize` result (see [`WatchSpec::validate_init`]).
pub(crate) type InitValidator<'a, I> = dyn Fn(&I) -> Result<()> + 'a;

/// Startup parameters for [`WatchHandle::start`].
pub(crate) struct WatchSpec<'a, P, S, I> {
    pub cmd: &'a AdapterCommand,
    pub repo_root: &'a Path,
    pub init_params: &'a P,
    pub watch_start_params: &'a S,
    pub protocol_version: u32,
    pub rpc_timeout: Duration,
    pub stderr_cb: Option<StderrCallback>,
    /// Stop flag observed (100ms slices) during the `initialize` / `watch.start` handshake.
    pub stop: Option<&'a AtomicBool>,
    /// Builds the error returned when the adapter does not declare `capabilities.watch`.
    pub unsupported: fn(String) -> anyhow::Error,
    /// Optional synchronous check of the `initialize` result, run right after the protocol
    /// version check and before the watch capability check / `watch.start`. An error takes the
    /// ordinary startup-failure teardown (process group killed and reaped), so no watch ever
    /// starts on a session the caller rejected.
    pub validate_init: Option<&'a InitValidator<'a, I>>,
}

/// Long-lived streaming watch handle (Supervisor push-sync), generic over the event type.
pub(crate) struct WatchHandle<E> {
    label: &'static HostLabel,
    events_rx: mpsc::Receiver<WatchItem<E>>,
    stdin: Option<StdinWriter>,
    child: Arc<Mutex<Option<AdapterProcess>>>,
    stopping: Arc<AtomicBool>,
    pending: PendingMap,
    next_id: AtomicU64,
    dispatcher_thread: Option<JoinHandle<()>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl<E: Send + 'static> WatchHandle<E> {
    pub(crate) fn start<P, S, I>(
        spec: WatchSpec<'_, P, S, I>,
        label: &'static HostLabel,
        decode: EventDecoder<E>,
    ) -> Result<(Self, I)>
    where
        P: Serialize,
        S: Serialize,
        I: DeserializeOwned + InitInfo,
    {
        // Spawned in its own process group on Unix so terminal SIGINT does not kill the adapter
        // before Supervisor sends clean `watch.stop` + `shutdown`, and so teardown can kill any
        // descendants holding our pipes.
        let mut process = spawn_adapter_process(label, spec.cmd, spec.repo_root)?;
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

        let mut stdin = StdinWriter::spawn(label, stdin);
        let (stderr_ring, stderr_thread) = spawn_stderr_drainer(label, stderr, spec.stderr_cb);
        let (stdout_rx, stdout_thread) = spawn_stdout_reader(label, stdout);

        let deadline = Instant::now() + spec.rpc_timeout;
        let program_label = spec.cmd.program.display().to_string();
        let mut buffered: Vec<WatchItem<E>> = Vec::new();

        let startup_res: Result<I> = (|| {
            send_request_line(
                label,
                &stdin,
                1,
                METHOD_INITIALIZE,
                spec.init_params,
                false,
                deadline,
                spec.stop,
            )?;
            let init: I = wait_for_rpc_response::<I, E>(
                &WaitCtx {
                    label,
                    rx: &stdout_rx,
                    adapter_label: &program_label,
                    deadline,
                    stderr_ring: &stderr_ring,
                    stop: spec.stop,
                },
                1,
                METHOD_INITIALIZE,
                None,
            )?;
            if init.protocol_version() != spec.protocol_version {
                bail!(
                    "{} `{}` reported unsupported protocol_version {} (expected {})",
                    label.kind,
                    init.adapter_name(),
                    init.protocol_version(),
                    spec.protocol_version
                );
            }
            if let Some(validate_init) = spec.validate_init {
                validate_init(&init)?;
            }
            if !init.supports_watch() {
                return Err((spec.unsupported)(init.adapter_name().to_string()));
            }

            send_request_line(
                label,
                &stdin,
                2,
                METHOD_WATCH_START,
                spec.watch_start_params,
                false,
                deadline,
                spec.stop,
            )?;
            let mut push_buffered = |item: WatchItem<E>| {
                buffered.push(item);
            };
            let watch_res: WatchStartResult = wait_for_rpc_response(
                &WaitCtx {
                    label,
                    rx: &stdout_rx,
                    adapter_label: init.adapter_name(),
                    deadline,
                    stderr_ring: &stderr_ring,
                    stop: spec.stop,
                },
                2,
                METHOD_WATCH_START,
                Some((&mut push_buffered, decode)),
            )?;
            if !watch_res.watching {
                bail!(
                    "{} `{}` replied `watching: false` to `watch.start`",
                    label.kind,
                    init.adapter_name()
                );
            }
            Ok(init)
        })();

        let init = match startup_res {
            Ok(init) => init,
            Err(err) => {
                let failure_grace = Duration::from_millis(500);
                let _ = send_request_line(
                    label,
                    &stdin,
                    99,
                    METHOD_SHUTDOWN,
                    &EmptyParams {},
                    true,
                    Instant::now() + failure_grace,
                    None,
                );
                stdin.close();
                let _ = process.terminate_and_reap(failure_grace);
                join_all_with_deadline([
                    stdin.take_thread(),
                    Some(stdout_thread),
                    Some(stderr_thread),
                ]);
                return Err(attach_stderr_tail(err, &stderr_ring));
            }
        };

        // The watch handle's `stop_inner` is the single cleanup owner: it takes the process out of
        // this slot and is the only caller of `terminate_and_reap`. The dispatcher only peeks.
        let child_arc = Arc::new(Mutex::new(Some(process)));
        let stopping = Arc::new(AtomicBool::new(false));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, event_rx) = mpsc::channel();

        let dispatch_child = Arc::clone(&child_arc);
        let dispatch_stopping = Arc::clone(&stopping);
        let dispatch_stderr = Arc::clone(&stderr_ring);
        let dispatch_pending = Arc::clone(&pending);

        let dispatcher_thread = thread::Builder::new()
            .name(format!("{}-dispatch", label.thread_prefix))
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
                                let item = match decode(&notif) {
                                    Ok(ev) => WatchItem::Event(ev),
                                    Err(err) => WatchItem::ProtocolError(err.to_string()),
                                };
                                if event_tx.send(item).is_err() {
                                    break;
                                }
                            }
                            Ok(IncomingMessage::Response(resp)) => {
                                // Responses to the fixed handshake/teardown ids (e.g. the
                                // watch.stop/shutdown acks) are ignored; ids in the `call` id
                                // space are routed to their waiting caller.
                                let Some(JsonRpcId::Number(raw_id)) = resp.id.clone() else {
                                    continue;
                                };
                                let Ok(id) = u64::try_from(raw_id) else {
                                    continue;
                                };
                                if id < CALL_ID_BASE {
                                    continue;
                                }
                                let waiter = match dispatch_pending.lock() {
                                    Ok(mut guard) => guard.remove(&id),
                                    Err(poisoned) => poisoned.into_inner().remove(&id),
                                };
                                match waiter {
                                    Some(call) => {
                                        let result = match (resp.error, resp.result) {
                                            (Some(err), _) => Err(WatchCallError::Rpc(err)),
                                            (None, Some(val)) => Ok(val),
                                            (None, None) => Ok(serde_json::Value::Null),
                                        };
                                        let _ = call.tx.try_send(result);
                                    }
                                    None => {
                                        if event_tx
                                            .send(WatchItem::ProtocolError(format!(
                                                "unexpected response id={id}"
                                            )))
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                if event_tx
                                    .send(WatchItem::ProtocolError(format!(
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
                                .send(WatchItem::ProtocolError(format!(
                                    "adapter emitted oversized NDJSON line ({len} bytes > {MAX_NDJSON_LINE_BYTES} byte cap); line discarded"
                                )))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(StdoutMsg::Eof) | Ok(StdoutMsg::IoError(_)) | Err(_) => {
                            fail_all_pending(&dispatch_pending, WatchCallError::Disconnected);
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
                            let _ = event_tx.send(WatchItem::Disconnected {
                                exit_code,
                                stderr_tail,
                            });
                            break;
                        }
                    }
                }
            })
            .context("failed to spawn adapter dispatch thread")?;

        Ok((
            Self {
                label,
                events_rx: event_rx,
                stdin: Some(stdin),
                child: child_arc,
                stopping,
                pending,
                next_id: AtomicU64::new(CALL_ID_BASE),
                dispatcher_thread: Some(dispatcher_thread),
                stdout_thread: Some(stdout_thread),
                stderr_thread: Some(stderr_thread),
            },
            init,
        ))
    }

    pub(crate) fn events(&self) -> &mpsc::Receiver<WatchItem<E>> {
        &self.events_rx
    }

    /// Sends an id-correlated in-watch request and waits for its own response.
    ///
    /// The write is bounded by a 2s deadline; the ack wait proceeds in 100ms slices up to
    /// `ack_timeout`, checking `stop` (and the handle's own teardown) every slice. Notifications
    /// keep flowing to [`Self::events`] while the call is pending. A timed-out / stopped call
    /// removes its pending entry, so a late answer surfaces as an `unexpected response id=N`
    /// protocol error instead of being mistaken for a later call's result.
    pub(crate) fn call<P: Serialize>(
        &self,
        method: &str,
        params: &P,
        ack_timeout: Duration,
        stop: &AtomicBool,
    ) -> std::result::Result<serde_json::Value, WatchCallError> {
        let Some(stdin) = self.stdin.as_ref() else {
            return Err(WatchCallError::Disconnected);
        };
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let bytes = encode_request(id, method, params).map_err(|_| WatchCallError::WriteTimeout)?;
        let (tx, rx) = mpsc::sync_channel(1);
        if let Ok(mut guard) = self.pending.lock() {
            guard.insert(id, PendingCall { tx });
        }
        let remove_pending = || {
            if let Ok(mut guard) = self.pending.lock() {
                guard.remove(&id);
            }
        };
        match stdin.write(bytes, Instant::now() + Duration::from_secs(2), Some(stop)) {
            Ok(()) => {}
            Err(StdinWriteError::TimedOut) => {
                remove_pending();
                return Err(WatchCallError::WriteTimeout);
            }
            Err(StdinWriteError::Stopped) => {
                remove_pending();
                return Err(WatchCallError::Stopped);
            }
            Err(StdinWriteError::Closed) | Err(StdinWriteError::Io(_)) => {
                remove_pending();
                return Err(WatchCallError::Disconnected);
            }
        }
        let deadline = Instant::now() + ack_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining.min(STOP_POLL_SLICE)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if stop.load(Ordering::SeqCst) || self.stopping.load(Ordering::SeqCst) {
                        remove_pending();
                        return Err(WatchCallError::Stopped);
                    }
                    if Instant::now() >= deadline {
                        remove_pending();
                        return Err(WatchCallError::Timeout {
                            method: method.to_string(),
                            id,
                        });
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    remove_pending();
                    return Err(WatchCallError::Disconnected);
                }
            }
        }
    }
}

impl<E> WatchHandle<E> {
    #[cfg(test)]
    pub(crate) fn leader_pid(&self) -> Option<u32> {
        self.child.lock().ok()?.as_ref().map(AdapterProcess::pid)
    }

    pub(crate) fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        fail_all_pending(&self.pending, WatchCallError::Stopped);
        let mut stdin_thread = None;
        if let Some(mut stdin) = self.stdin.take() {
            // Tolerate BrokenPipe (EPIPE) if child already exited before teardown; both writes
            // share one deadline so a non-reading adapter cannot stall teardown.
            let write_deadline = Instant::now() + SHUTDOWN_GRACE;
            let _ = send_request_line(
                self.label,
                &stdin,
                98,
                METHOD_WATCH_STOP,
                &EmptyParams {},
                true,
                write_deadline,
                None,
            );
            let _ = send_request_line(
                self.label,
                &stdin,
                99,
                METHOD_SHUTDOWN,
                &EmptyParams {},
                true,
                write_deadline,
                None,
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

impl<E> Drop for WatchHandle<E> {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ab_ticket_protocol::InitializeResult;
    use tempfile::TempDir;

    #[test]
    fn companion_prefers_sibling_then_path() {
        let tmp = TempDir::new().unwrap();
        let exe = tmp.path().join("ab");
        let bin = format!("ab-thing{}", std::env::consts::EXE_SUFFIX);
        // No sibling yet: bare name for a PATH lookup.
        assert_eq!(
            AdapterCommand::companion("ab-thing", Some(&exe)),
            AdapterCommand {
                program: PathBuf::from(&bin),
                args: Vec::new()
            }
        );
        assert_eq!(
            AdapterCommand::companion("ab-thing", None).program,
            PathBuf::from(&bin)
        );
        // A directory with the companion's name is not a file.
        std::fs::create_dir(tmp.path().join(&bin)).unwrap();
        assert_eq!(
            AdapterCommand::companion("ab-thing", Some(&exe)).program,
            PathBuf::from(&bin)
        );
        std::fs::remove_dir(tmp.path().join(&bin)).unwrap();
        std::fs::write(tmp.path().join(&bin), b"").unwrap();
        assert_eq!(
            AdapterCommand::companion("ab-thing", Some(&exe)).program,
            tmp.path().join(&bin)
        );
    }

    #[test]
    fn from_argv_rejects_blank_program() {
        for argv in [
            vec![],
            vec!["".to_string()],
            vec!["  ".to_string(), "x".to_string()],
        ] {
            let err = AdapterCommand::from_argv(&argv, "forge.command").unwrap_err();
            assert_eq!(
                err.to_string(),
                "autobuild.toml: forge.command must contain a non-empty executable in element 0"
            );
        }
        let ok =
            AdapterCommand::from_argv(&["py".into(), "a.py".into()], "tickets.command").unwrap();
        assert_eq!(ok.program, PathBuf::from("py"));
        assert_eq!(ok.args, vec!["a.py".to_string()]);
    }

    static TEST_HOST: HostLabel = HostLabel {
        kind: "test adapter",
        thread_prefix: "ab-test-adapter",
        not_found_hint: "fix the test",
        rpc_error: |name, err| anyhow!("test adapter `{name}` error {}", err.code),
    };

    fn decode_method(n: &JsonRpcNotification) -> Result<String, ProtocolError> {
        Ok(n.method.clone())
    }

    /// Python watch adapter whose in-watch behaviour is chosen by request method name.
    const PY: &str = r#"
import json, sys, time
def out(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    req = json.loads(line)
    m, i = req.get("method"), req.get("id")
    if m == "initialize":
        out({"jsonrpc":"2.0","id":i,"result":{"protocol_version":1,"name":"py","version":"0","capabilities":{"watch":True},"warnings":[]}})
    elif m == "watch.start":
        out({"jsonrpc":"2.0","id":i,"result":{"watching":True}})
    elif m == "t.ok":
        out({"jsonrpc":"2.0","id":i,"result":{"echo":req["params"]["x"]}})
    elif m == "t.err":
        out({"jsonrpc":"2.0","id":i,"error":{"code":-32002,"message":"nope"}})
    elif m == "t.late":
        time.sleep(0.6)
        out({"jsonrpc":"2.0","id":i,"result":{"late":True}})
    elif m == "t.notify_first":
        out({"jsonrpc":"2.0","method":"event.before","params":{}})
        out({"jsonrpc":"2.0","id":i,"result":{"ok":True}})
    elif m == "t.oversized":
        sys.stdout.write("x" * (64 * 1024 * 1024 + 16) + "\n"); sys.stdout.flush()
        out({"jsonrpc":"2.0","method":"event.after_oversized","params":{}})
        out({"jsonrpc":"2.0","id":i,"result":{"ok":True}})
    elif m == "t.exit":
        sys.exit(3)
    elif m == "shutdown":
        out({"jsonrpc":"2.0","id":i,"result":{"ok":True}}); break
"#;

    fn start(tmp: &TempDir) -> WatchHandle<String> {
        let cmd = AdapterCommand {
            program: PathBuf::from("python3"),
            args: vec!["-c".to_string(), PY.to_string()],
        };
        let (handle, init): (WatchHandle<String>, InitializeResult) = WatchHandle::start(
            WatchSpec {
                cmd: &cmd,
                repo_root: tmp.path(),
                init_params: &serde_json::json!({"protocol_version": 1}),
                watch_start_params: &serde_json::json!({}),
                protocol_version: 1,
                rpc_timeout: Duration::from_secs(10),
                stderr_cb: None,
                stop: None,
                unsupported: |name| anyhow!("{name} unsupported"),
                validate_init: None,
            },
            &TEST_HOST,
            decode_method,
        )
        .expect("watch start");
        assert_eq!(init.name, "py");
        handle
    }

    fn next_item(handle: &WatchHandle<String>) -> WatchItem<String> {
        handle
            .events()
            .recv_timeout(Duration::from_secs(10))
            .expect("event item")
    }

    #[test]
    fn call_ok_error_and_interleaved_notification() {
        let tmp = TempDir::new().unwrap();
        let handle = start(&tmp);
        let stop = AtomicBool::new(false);

        let val = handle
            .call(
                "t.ok",
                &serde_json::json!({"x": 7}),
                Duration::from_secs(5),
                &stop,
            )
            .unwrap();
        assert_eq!(val, serde_json::json!({"echo": 7}));

        match handle.call(
            "t.err",
            &serde_json::json!({}),
            Duration::from_secs(5),
            &stop,
        ) {
            Err(WatchCallError::Rpc(err)) => {
                assert_eq!(err.code, -32002);
                assert_eq!(err.message, "nope");
            }
            other => panic!("expected Rpc error, got {other:?}"),
        }

        let val = handle
            .call(
                "t.notify_first",
                &serde_json::json!({}),
                Duration::from_secs(5),
                &stop,
            )
            .unwrap();
        assert_eq!(val, serde_json::json!({"ok": true}));
        match next_item(&handle) {
            WatchItem::Event(method) => assert_eq!(method, "event.before"),
            other => panic!("expected the interleaved notification, got {other:?}"),
        }
        handle.stop();
    }

    #[test]
    fn call_timeout_then_late_answer_is_reported_as_unexpected_id() {
        let tmp = TempDir::new().unwrap();
        let handle = start(&tmp);
        let stop = AtomicBool::new(false);
        let err = handle
            .call(
                "t.late",
                &serde_json::json!({}),
                Duration::from_millis(150),
                &stop,
            )
            .unwrap_err();
        let WatchCallError::Timeout { method, id } = err else {
            panic!("expected timeout, got {err:?}");
        };
        assert_eq!(method, "t.late");
        assert!(id >= CALL_ID_BASE);
        match next_item(&handle) {
            WatchItem::ProtocolError(msg) => {
                assert_eq!(msg, format!("unexpected response id={id}"))
            }
            other => panic!("expected unexpected-id protocol error, got {other:?}"),
        }
        // A later call still resolves with its own answer.
        let val = handle
            .call(
                "t.ok",
                &serde_json::json!({"x": 1}),
                Duration::from_secs(5),
                &stop,
            )
            .unwrap();
        assert_eq!(val, serde_json::json!({"echo": 1}));
        handle.stop();
    }

    #[test]
    fn call_is_stop_aware() {
        let tmp = TempDir::new().unwrap();
        let handle = start(&tmp);
        let stop = Arc::new(AtomicBool::new(false));
        let setter = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                stop.store(true, Ordering::SeqCst);
            })
        };
        let started = Instant::now();
        let err = handle
            .call(
                "t.late",
                &serde_json::json!({}),
                Duration::from_secs(10),
                &stop,
            )
            .unwrap_err();
        assert!(matches!(err, WatchCallError::Stopped), "{err:?}");
        assert!(started.elapsed() < Duration::from_millis(500));
        setter.join().unwrap();
        handle.stop();
    }

    #[test]
    fn call_fails_with_disconnected_when_adapter_exits() {
        let tmp = TempDir::new().unwrap();
        let handle = start(&tmp);
        let stop = AtomicBool::new(false);
        let err = handle
            .call(
                "t.exit",
                &serde_json::json!({}),
                Duration::from_secs(10),
                &stop,
            )
            .unwrap_err();
        assert!(matches!(err, WatchCallError::Disconnected), "{err:?}");
        match next_item(&handle) {
            WatchItem::Disconnected { exit_code, .. } => assert_eq!(exit_code, Some(3)),
            other => panic!("expected Disconnected, got {other:?}"),
        }
        handle.stop();
    }

    #[test]
    fn oversized_line_while_call_pending_does_not_fail_the_call() {
        let tmp = TempDir::new().unwrap();
        let handle = start(&tmp);
        let stop = AtomicBool::new(false);
        let val = handle
            .call(
                "t.oversized",
                &serde_json::json!({}),
                Duration::from_secs(20),
                &stop,
            )
            .unwrap();
        assert_eq!(val, serde_json::json!({"ok": true}));
        match next_item(&handle) {
            WatchItem::ProtocolError(msg) => assert!(msg.contains("oversized"), "{msg}"),
            other => panic!("expected oversized protocol error, got {other:?}"),
        }
        match next_item(&handle) {
            WatchItem::Event(method) => assert_eq!(method, "event.after_oversized"),
            other => panic!("expected event after oversized line, got {other:?}"),
        }
        handle.stop();
    }

    #[test]
    fn watch_validate_init_failure_tears_down_group_before_watch_start() {
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("pids");
        let trace = tmp.path().join("trace");
        // Answers `initialize`, keeps a background descendant in its group, and records every
        // later request line.
        let cmd = AdapterCommand {
            program: PathBuf::from("sh"),
            args: vec![
                "-c".to_string(),
                format!(
                    r#"sleep 300 </dev/null >/dev/null 2>&1 & echo "$$ $!" > '{pids}'; read l; printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocol_version":1,"name":"sh","version":"0","capabilities":{{"watch":true}},"warnings":[]}}}}\n'; while read l; do echo "$l" >> '{trace}'; done; sleep 300"#,
                    pids = pid_file.display(),
                    trace = trace.display()
                ),
            ],
        };
        let seen = std::sync::Mutex::new(None::<String>);
        let validate = |init: &InitializeResult| -> Result<()> {
            *seen.lock().unwrap() = Some(init.name.clone());
            Err(anyhow!("identity unresolved"))
        };
        let res = WatchHandle::<String>::start::<_, _, InitializeResult>(
            WatchSpec {
                cmd: &cmd,
                repo_root: tmp.path(),
                init_params: &serde_json::json!({"protocol_version": 1}),
                watch_start_params: &serde_json::json!({}),
                protocol_version: 1,
                rpc_timeout: Duration::from_secs(10),
                stderr_cb: None,
                stop: None,
                unsupported: |name| anyhow!("{name} unsupported"),
                validate_init: Some(&validate),
            },
            &TEST_HOST,
            decode_method,
        );
        let err = match res {
            Ok(_) => panic!("validate_init failure must fail startup"),
            Err(err) => err,
        };
        assert!(
            format!("{err:#}").contains("identity unresolved"),
            "{err:#}"
        );
        assert_eq!(seen.lock().unwrap().as_deref(), Some("sh"));
        let raw = std::fs::read_to_string(&pid_file).unwrap();
        for pid in raw.split_whitespace() {
            let pid: i32 = pid.parse().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            // SAFETY: signal 0 only probes for existence.
            while unsafe { libc::kill(pid, 0) } == 0 {
                assert!(Instant::now() < deadline, "pid {pid} survived teardown");
                thread::sleep(Duration::from_millis(20));
            }
        }
        let traced = std::fs::read_to_string(&trace).unwrap_or_default();
        assert!(!traced.contains("watch.start"), "{traced}");
    }

    #[test]
    fn stopped_short_lived_session_returns_session_stopped_and_kills_group() {
        let tmp = TempDir::new().unwrap();
        let pid_file = tmp.path().join("pids");
        // Never answers `initialize`; a background descendant shares the group.
        let cmd = AdapterCommand {
            program: PathBuf::from("sh"),
            args: vec![
                "-c".to_string(),
                format!(
                    "sleep 300 & echo \"$$ $!\" > '{}'; while read l; do :; done; sleep 300",
                    pid_file.display()
                ),
            ],
        };
        let stop = Arc::new(AtomicBool::new(false));
        let setter = {
            let stop = Arc::clone(&stop);
            let pid_file = pid_file.clone();
            thread::spawn(move || {
                while !pid_file.exists() {
                    thread::sleep(Duration::from_millis(10));
                }
                thread::sleep(Duration::from_millis(50));
                stop.store(true, Ordering::SeqCst);
            })
        };
        let started = Instant::now();
        let err = execute_session::<_, InitializeResult, (), _>(
            SessionSpec {
                label: &TEST_HOST,
                cmd: &cmd,
                repo_root: tmp.path(),
                init_params: &serde_json::json!({}),
                protocol_version: 1,
                timeout: Duration::from_secs(30),
                stop: Some(&stop),
            },
            |_, _| Ok(()),
        )
        .unwrap_err();
        setter.join().unwrap();
        assert!(err.downcast_ref::<SessionStopped>().is_some(), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(3));
        let raw = std::fs::read_to_string(&pid_file).unwrap();
        for pid in raw.split_whitespace() {
            let pid: i32 = pid.parse().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            // SAFETY: signal 0 only probes for existence.
            while unsafe { libc::kill(pid, 0) } == 0 {
                assert!(Instant::now() < deadline, "pid {pid} survived stop");
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn stop_interrupts_a_blocked_stdin_write() {
        let tmp = TempDir::new().unwrap();
        // Answers `initialize` without reading anything else, then never reads stdin again.
        let cmd = AdapterCommand {
            program: PathBuf::from("sh"),
            args: vec![
                "-c".to_string(),
                r#"read l; printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":1,"name":"sh","version":"0","capabilities":{},"warnings":[]}}\n'; exec sleep 300"#.to_string(),
            ],
        };
        let stop = Arc::new(AtomicBool::new(false));
        let setter = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                stop.store(true, Ordering::SeqCst);
            })
        };
        let huge = serde_json::json!({"blob": "x".repeat(4 * 1024 * 1024)});
        let started = Instant::now();
        let err = execute_session::<_, InitializeResult, serde_json::Value, _>(
            SessionSpec {
                label: &TEST_HOST,
                cmd: &cmd,
                repo_root: tmp.path(),
                init_params: &serde_json::json!({}),
                protocol_version: 1,
                timeout: Duration::from_secs(30),
                stop: Some(&stop),
            },
            |init, io| io.rpc("t.big", &huge, &init.name),
        )
        .unwrap_err();
        setter.join().unwrap();
        let stopped = err
            .downcast_ref::<SessionStopped>()
            .expect("SessionStopped");
        assert_eq!(stopped.method, "t.big");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    const SH_INIT_REPLY: &str = r#"printf '{"jsonrpc":"2.0","id":1,"result":{"protocol_version":1,"name":"sh","version":"0","capabilities":{},"warnings":[]}}\n'"#;

    fn sh_session<R>(
        tmp: &TempDir,
        script: String,
        timeout: Duration,
        op: impl FnOnce(&InitializeResult, &SessionIo<'_>) -> Result<R>,
    ) -> Result<R> {
        let cmd = AdapterCommand {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_string(), script],
        };
        execute_session::<_, InitializeResult, R, _>(
            SessionSpec {
                label: &TEST_HOST,
                cmd: &cmd,
                repo_root: tmp.path(),
                init_params: &serde_json::json!({}),
                protocol_version: 1,
                timeout,
                stop: None,
            },
            op,
        )
        .map(|(_, r)| r)
    }

    #[test]
    fn rpc_response_timeout_is_typed_and_message_unchanged() {
        let tmp = TempDir::new().unwrap();
        // Answers `initialize`, then keeps reading but never replies.
        let script = format!("read l; {SH_INIT_REPLY}; while read l; do :; done");
        let err = sh_session(&tmp, script, Duration::from_secs(10), |init, io| {
            io.rpc_within::<_, serde_json::Value>(
                "pr.merge",
                &serde_json::json!({}),
                &init.name,
                Duration::from_millis(300),
            )
        })
        .unwrap_err();
        let timed_out = err.downcast_ref::<RpcTimedOut>().expect("RpcTimedOut");
        assert_eq!(timed_out.method, "pr.merge");
        assert_eq!(timed_out.phase, RpcTimeoutPhase::Response);
        assert!(
            err.to_string()
                .starts_with("timed out waiting for test adapter `sh` response to `pr.merge`"),
            "{err:#}"
        );
    }

    #[test]
    fn rpc_write_timeout_is_typed_and_message_unchanged() {
        let tmp = TempDir::new().unwrap();
        // Answers `initialize`, then never reads stdin again: a 4 MiB request fills the pipe.
        let script = format!("read l; {SH_INIT_REPLY}; exec sleep 300");
        let huge = serde_json::json!({"blob": "x".repeat(4 * 1024 * 1024)});
        let started = Instant::now();
        let err = sh_session(&tmp, script, Duration::from_secs(30), |init, io| {
            io.rpc_within::<_, serde_json::Value>(
                "pr.merge",
                &huge,
                &init.name,
                Duration::from_millis(300),
            )
        })
        .unwrap_err();
        let timed_out = err.downcast_ref::<RpcTimedOut>().expect("RpcTimedOut");
        assert_eq!(timed_out.method, "pr.merge");
        assert_eq!(timed_out.phase, RpcTimeoutPhase::Write);
        assert!(
            err.to_string()
                .starts_with("timed out writing JSON-RPC `pr.merge` request"),
            "{err:#}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn rpc_within_ignores_session_deadline() {
        let tmp = TempDir::new().unwrap();
        // Answers the op 800ms after reading it: past the 300ms session deadline.
        let script = format!(
            r#"read l; {SH_INIT_REPLY}; read l; sleep 0.8; printf '{{"jsonrpc":"2.0","id":2,"result":{{"ok":true}}}}\n'; while read l; do :; done"#
        );
        let got = sh_session(&tmp, script, Duration::from_millis(300), |init, io| {
            io.rpc_within::<_, serde_json::Value>(
                "t.slow",
                &serde_json::json!({}),
                &init.name,
                Duration::from_secs(5),
            )
        })
        .expect("per-call deadline replaces the session deadline");
        assert_eq!(got, serde_json::json!({"ok": true}));
    }
}
