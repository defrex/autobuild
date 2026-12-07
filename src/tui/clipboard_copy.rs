//! Copy-on-select clipboard writes for the native TUI.
//!
//! - **OSC 52** ([`osc52_sequence`]) is written to the terminal for every copy under
//!   [`OSC52_MAX_TEXT`] bytes. The terminal never acknowledges it, so it counts as best-effort
//!   success (tmux needs `set-clipboard on`; there is no DCS passthrough).
//! - **Local tool** ([`copy_backends`]): `pbcopy` (macOS), `wl-copy --foreground` (Wayland),
//!   `xclip -in -quiet` or `xsel --input --nodetach` (X11). Every tool runs in a
//!   non-forking, non-daemonizing mode, in its own process group, so the process that owns
//!   the selection is our direct child and the group leader:
//!   - xsel calls `become_daemon()` (fork, `setsid()`, fork) *before* `own_selection()`;
//!   - xclip's default mode forks after `XSetSelectionOwner`;
//!   - wl-copy forks in `did_set_selection_callback` unless `--foreground`.
//!
//!   wl-copy still forks an in-group child per paste request; it inherits descriptors until
//!   it execs (the Wayland socket is close-on-exec) and never owns the selection. Ordering
//!   relies only on ownership living in the leader's display connection and on every process
//!   that could act staying in our process group.
//! - **Readiness is proved, not assumed** ([`run_copy_job`]): closing the tool's stdin is
//!   silent; only a read-back of byte-exact text (or a oneshot's exit 0) is `Ready`, within
//!   one absolute startup deadline ([`super::clipboard::REQUEST_BUDGET`]). Another app
//!   writing the clipboard during that window can make a copy report a rare false failure.
//! - **Strict ordering** ([`CopySequencer`]): request N has no side effect (no OSC 52 bytes,
//!   no spawn) until request N−1's job reports `Settled`, which happens only after its group
//!   was SIGKILLed (confirmed) and its leader reaped. Later requests replace a pending one
//!   (latest wins); a stuck previous write delays copies with a toast and is never skipped.
//! - **Holder lifetime**: a `Ready` holder outlives `ab ui` ([`CopyWorker::shutdown`] releases
//!   it) and exits on its own once another app copies.
//!
//! Headless rendering never builds a [`CopyWorker`] or [`CopySequencer`]: copying there is
//! simulated (see `App::note_copy_simulated`).

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::app::ToastKind;
use super::clipboard::{
    Backend, EnvSnapshot, GroupRegistry, MAX_TEXT_BYTES, REQUEST_BUDGET, Step, WATCHDOG_GRACE,
};

/// Texts over this many bytes skip OSC 52 (terminals cap the sequence length).
pub const OSC52_MAX_TEXT: usize = 74_000;
/// Read-back poll interval while proving readiness.
const MIN_STEP: Duration = Duration::from_millis(50);
/// How often a `Ready` holder checks whether its leader exited.
const HOLD_POLL: Duration = Duration::from_millis(250);
/// Stdin write chunk.
const WRITE_CHUNK: usize = 16 * 1024;

pub const DELAYED: &str = "Copy delayed: previous clipboard write still running";
pub const NO_CLIPBOARD: &str = "Copy failed: no clipboard available";
pub const TOO_LARGE: &str = "Copy failed: selection too large";
/// Tool name used when the job never reported which tool failed.
pub const UNKNOWN_TOOL: &str = "clipboard tool";

// --- OSC 52 ------------------------------------------------------------------------------

/// RFC 4648 base64 (standard alphabet, padded).
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// `ESC ] 52 ; c ; <base64> BEL`, or `None` when `text` is over [`OSC52_MAX_TEXT`].
pub fn osc52_sequence(text: &str) -> Option<Vec<u8>> {
    if text.len() > OSC52_MAX_TEXT {
        return None;
    }
    let mut seq = b"\x1b]52;c;".to_vec();
    seq.extend_from_slice(base64_encode(text.as_bytes()).as_bytes());
    seq.push(0x07);
    Some(seq)
}

// --- Backends ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    /// Exits once the clipboard holds the text (`pbcopy`): exit 0 is `Ready`.
    Oneshot,
    /// Stays alive owning the selection; readiness is proved by read-back.
    Holder,
}

/// One clipboard copy tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyBackend {
    pub tool: &'static str,
    /// Program path, then arguments.
    pub argv: Vec<OsString>,
    pub kind: CopyKind,
    /// The paste backend of the same tool family used to read the text back.
    pub readback: Option<Backend>,
}

/// Chooses copy backends for `env`. Pure: all lookups go through `which`. A holder whose
/// read-back binary is missing is skipped, because its readiness could never be proved.
pub fn copy_backends(
    env: &EnvSnapshot,
    which: impl Fn(&str) -> Option<PathBuf>,
) -> Vec<CopyBackend> {
    let argv = |bin: PathBuf, args: &[&str]| -> Vec<OsString> {
        std::iter::once(bin.into_os_string())
            .chain(args.iter().map(OsString::from))
            .collect()
    };
    let mut out = Vec::new();
    if env.macos {
        if let Some(p) = which("pbcopy") {
            out.push(CopyBackend {
                tool: "pbcopy",
                argv: argv(p, &[]),
                kind: CopyKind::Oneshot,
                readback: None,
            });
        }
        return out;
    }
    if env.wayland_display
        && let (Some(copy), Some(paste)) = (which("wl-copy"), which("wl-paste"))
    {
        out.push(CopyBackend {
            tool: "wl-copy",
            argv: argv(
                copy,
                &["--foreground", "--type", "text/plain;charset=utf-8"],
            ),
            kind: CopyKind::Holder,
            readback: Some(Backend::WlPaste(paste)),
        });
    }
    if env.display {
        if let Some(p) = which("xclip") {
            out.push(CopyBackend {
                tool: "xclip",
                argv: argv(p.clone(), &["-selection", "clipboard", "-in", "-quiet"]),
                kind: CopyKind::Holder,
                readback: Some(Backend::Xclip(p)),
            });
        } else if let Some(p) = which("xsel") {
            out.push(CopyBackend {
                tool: "xsel",
                argv: argv(p.clone(), &["--clipboard", "--input", "--nodetach"]),
                kind: CopyKind::Holder,
                readback: Some(Backend::Xsel(p)),
            });
        }
    }
    out
}

// --- Sequencer ---------------------------------------------------------------------------

/// A side effect or UI update requested by the [`CopySequencer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyCmd {
    WriteOsc52(Arc<str>),
    StartLocal { id: u64, text: Arc<str> },
    TerminateLocal { id: u64 },
    Toast(ToastKind),
}

/// What a copy job reports for its request id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEvent {
    /// Stdin was closed. Not readiness; never toasts.
    InputDelivered,
    /// Read-back matched (or a oneshot exited 0): the local clipboard holds the text.
    Ready,
    /// Every backend failed before `Ready`; the last tool tried.
    Failed(String),
    /// No usable backend exists.
    NoTool,
    /// A `Ready` holder exited (`ok` = exit 0, i.e. another app took the clipboard).
    HolderExited { ok: bool, tool: String },
    /// The job's groups are confirmed killed and reaped: the next request may start.
    Settled,
    /// A `killpg` failed with this error: termination is unconfirmed, the queue stays held.
    Stuck(String),
}

#[derive(Debug)]
struct Current {
    id: u64,
    success: ToastKind,
    osc_written: bool,
    /// A startup outcome (Ready, Failed, NoTool or the watchdog) was taken for this id.
    outcome: bool,
    ready: bool,
    /// The last event was `Ready` (no holder exit since).
    holding: bool,
    holder_failure_toasted: bool,
    terminate_at: Option<Instant>,
    outcome_due: Instant,
}

/// Pure UI-thread state machine ordering copy requests (injected `now`, no I/O).
#[derive(Debug, Default)]
pub struct CopySequencer {
    next_id: u64,
    current: Option<Current>,
    pending: Option<(u64, Arc<str>)>,
    /// Pending id that already got its "delayed" toast.
    delayed_toasted: Option<u64>,
}

impl CopySequencer {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while a request is in flight or waiting.
    pub fn is_active(&self) -> bool {
        self.current.is_some() || self.pending.is_some()
    }

    /// The request id currently in flight.
    pub fn current_id(&self) -> Option<u64> {
        self.current.as_ref().map(|c| c.id)
    }

    /// The pending (latest, not yet dispatched) request id.
    pub fn pending_id(&self) -> Option<u64> {
        self.pending.as_ref().map(|(id, _)| *id)
    }

    /// A new copy request: dispatched at once when idle, otherwise it replaces any pending
    /// request (which then never writes anything) and the current job is asked to stop.
    pub fn request(&mut self, text: String, now: Instant) -> Vec<CopyCmd> {
        if text.len() > MAX_TEXT_BYTES {
            return vec![CopyCmd::Toast(ToastKind::Warn(TOO_LARGE.to_string()))];
        }
        self.next_id += 1;
        let id = self.next_id;
        let text: Arc<str> = Arc::from(text);
        let Some(cur) = self.current.as_mut() else {
            return self.dispatch(id, text, now);
        };
        self.pending = Some((id, text));
        if cur.terminate_at.is_none() {
            cur.terminate_at = Some(now);
            return vec![CopyCmd::TerminateLocal { id: cur.id }];
        }
        Vec::new()
    }

    fn dispatch(&mut self, id: u64, text: Arc<str>, now: Instant) -> Vec<CopyCmd> {
        let mut cmds = Vec::new();
        let success = ToastKind::copied(&text);
        let osc_written = text.len() <= OSC52_MAX_TEXT;
        if osc_written {
            cmds.push(CopyCmd::WriteOsc52(text.clone()));
            // OSC 52 is never acknowledged: it counts as best-effort success at once.
            cmds.push(CopyCmd::Toast(success.clone()));
        }
        cmds.push(CopyCmd::StartLocal { id, text });
        self.current = Some(Current {
            id,
            success,
            osc_written,
            outcome: false,
            ready: false,
            holding: false,
            holder_failure_toasted: false,
            terminate_at: None,
            outcome_due: now + REQUEST_BUDGET + WATCHDOG_GRACE,
        });
        cmds
    }

    fn failure_toast(osc_written: bool, tool: &str) -> ToastKind {
        ToastKind::Warn(if osc_written {
            format!("Copied via OSC 52 only ({tool} failed)")
        } else {
            format!("Copy failed: {tool} failed")
        })
    }

    /// Applies a job event for request `id`.
    pub fn local_event(&mut self, id: u64, ev: LocalEvent, now: Instant) -> Vec<CopyCmd> {
        let _ = now;
        let Some(cur) = self.current.as_mut().filter(|c| c.id == id) else {
            return Vec::new();
        };
        // Superseded requests never toast; their Settled still releases the queue.
        let superseded = cur.terminate_at.is_some();
        let mut cmds = Vec::new();
        match ev {
            LocalEvent::InputDelivered => {}
            LocalEvent::Ready => {
                if !cur.outcome {
                    cur.outcome = true;
                    cur.ready = true;
                    cur.holding = true;
                    if !superseded && !cur.osc_written {
                        cmds.push(CopyCmd::Toast(cur.success.clone()));
                    }
                }
            }
            LocalEvent::Failed(tool) => {
                if !cur.outcome {
                    cur.outcome = true;
                    if !superseded {
                        cmds.push(CopyCmd::Toast(Self::failure_toast(cur.osc_written, &tool)));
                    }
                }
            }
            LocalEvent::NoTool => {
                if !cur.outcome {
                    cur.outcome = true;
                    if !superseded && !cur.osc_written {
                        cmds.push(CopyCmd::Toast(ToastKind::Warn(NO_CLIPBOARD.to_string())));
                    }
                }
            }
            LocalEvent::HolderExited { ok, tool } => {
                cur.holding = false;
                if !ok && cur.ready && !superseded && !cur.holder_failure_toasted {
                    cur.holder_failure_toasted = true;
                    cmds.push(CopyCmd::Toast(ToastKind::Warn(format!(
                        "Copy failed: {tool} failed"
                    ))));
                }
            }
            LocalEvent::Settled => {
                if !cur.outcome && !superseded {
                    // The job ended without a startup outcome (e.g. it panicked).
                    cmds.push(CopyCmd::Toast(Self::failure_toast(
                        cur.osc_written,
                        UNKNOWN_TOOL,
                    )));
                }
                self.current = None;
                if let Some((next, text)) = self.pending.take() {
                    if self.delayed_toasted == Some(next) {
                        self.delayed_toasted = None;
                    }
                    cmds.extend(self.dispatch(next, text, now));
                }
            }
            LocalEvent::Stuck(_) => {
                // Termination unconfirmed: keep holding the queue (like no Settled).
                cur.holding = false;
            }
        }
        cmds
    }

    /// Watchdogs. Never dispatches.
    pub fn tick(&mut self, now: Instant) -> Vec<CopyCmd> {
        let mut cmds = Vec::new();
        let Some(cur) = self.current.as_mut() else {
            return cmds;
        };
        if !cur.outcome && now >= cur.outcome_due {
            cur.outcome = true;
            if cur.terminate_at.is_none() {
                cmds.push(CopyCmd::Toast(Self::failure_toast(
                    cur.osc_written,
                    UNKNOWN_TOOL,
                )));
            }
        }
        if let (Some((pending, _)), Some(t)) = (&self.pending, cur.terminate_at)
            && now >= t + WATCHDOG_GRACE
            && self.delayed_toasted != Some(*pending)
        {
            self.delayed_toasted = Some(*pending);
            cmds.push(CopyCmd::Toast(ToastKind::Warn(DELAYED.to_string())));
        }
        cmds
    }

    /// Earliest time `tick` could act, while active.
    pub fn next_deadline(&self) -> Option<Instant> {
        let cur = self.current.as_ref()?;
        let mut due = (!cur.outcome).then_some(cur.outcome_due);
        if self.pending.is_some()
            && let Some(t) = cur.terminate_at
        {
            let d = t + WATCHDOG_GRACE;
            due = Some(due.map_or(d, |x| x.min(d)));
        }
        due
    }

    /// The request whose holder may outlive `ab ui`: the current one, only while its last
    /// event is `Ready`, it was never asked to terminate, and nothing is pending.
    pub fn release_candidate(&self) -> Option<u64> {
        let cur = self.current.as_ref()?;
        (cur.holding && cur.terminate_at.is_none() && self.pending.is_none()).then_some(cur.id)
    }
}

// --- Job lifecycle -----------------------------------------------------------------------

/// Wake-up cell for one copy job (state transitions live in the registry, under its lock).
#[derive(Debug, Default)]
pub struct JobLife {
    terminate: Mutex<bool>,
    cv: Condvar,
}

impl JobLife {
    pub fn request_terminate(&self) {
        *self
            .terminate
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.cv.notify_all();
    }

    pub fn terminate_requested(&self) -> bool {
        *self
            .terminate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits up to `timeout` for a terminate request; true when one arrived.
    pub fn wait_terminate(&self, timeout: Duration) -> bool {
        let guard = self
            .terminate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |t| !*t)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }
}

/// Reads the clipboard text back through a paste backend.
pub(crate) trait ReadBack: Send + Sync {
    fn read(&self, backend: &Backend, deadline: Instant, groups: &GroupRegistry) -> Step;
}

/// The real read-back: `wl-paste` / `xclip -o` / `xsel -ob`, text only.
pub(crate) struct ToolReadBack;

impl ReadBack for ToolReadBack {
    fn read(&self, backend: &Backend, deadline: Instant, groups: &GroupRegistry) -> Step {
        #[cfg(unix)]
        {
            super::clipboard::read_text_backend(backend, deadline, Some(groups))
        }
        #[cfg(not(unix))]
        {
            let _ = (backend, deadline, groups);
            Step::Failed("unsupported".to_string())
        }
    }
}

type IdHook = Arc<dyn Fn(u64) + Send + Sync>;
type ReapHook = Arc<dyn Fn(u64, &str, i32) + Send + Sync>;
type SpawnHook = Arc<dyn Fn(u64, &str) + Send + Sync>;

/// Test seams inside a copy job. Production jobs leave them all `None`.
#[derive(Clone, Default)]
pub(crate) struct CopyHooks {
    /// After the last cancel check, immediately before stdin is closed.
    pub before_eof: Option<IdHook>,
    /// After a confirmed group kill, before the blocking `wait()`.
    pub before_kill_wait: Option<IdHook>,
    /// Inside finish, just before it takes the registry lock.
    pub before_finish_lock: Option<IdHook>,
    /// Right after a leader was reaped: `(id, tool, pgid)`.
    pub after_reap: Option<ReapHook>,
    /// Right before `Settled` is emitted.
    pub at_settled: Option<IdHook>,
    /// Before each spawn: `(id, tool)`.
    pub before_spawn: Option<SpawnHook>,
    /// Replaces the group kill's result (the real kill is skipped when this returns an
    /// error).
    pub kill: Option<Arc<dyn Fn(i32) -> Option<io::Error> + Send + Sync>>,
    /// Called when the group kill runs at all (released holders never call it).
    pub on_kill: Option<Arc<dyn Fn(i32) + Send + Sync>>,
}

impl CopyHooks {
    fn id(h: &Option<IdHook>, id: u64) {
        if let Some(h) = h {
            h(id);
        }
    }
}

/// Where a job's backends come from.
#[derive(Clone)]
pub(crate) enum BackendSource {
    /// Resolved lazily on the first copy, on the job thread (PATH lookups never run on the
    /// UI thread), then cached.
    Lazy {
        env: EnvSnapshot,
        cache: Arc<Mutex<Option<Vec<CopyBackend>>>>,
    },
    #[cfg(test)]
    Fixed(Vec<CopyBackend>),
}

impl BackendSource {
    fn resolve(&self, deadline: Instant) -> Vec<CopyBackend> {
        match self {
            #[cfg(test)]
            Self::Fixed(b) => b.clone(),
            Self::Lazy { env, cache } => {
                let mut c = cache.lock().unwrap_or_else(PoisonError::into_inner);
                c.get_or_insert_with(|| {
                    copy_backends(env, |name| {
                        super::clipboard::find_in_path(name, env.path.as_deref(), deadline)
                    })
                })
                .clone()
            }
        }
    }
}

/// Everything a copy job needs, injectable for tests.
#[derive(Clone)]
pub(crate) struct CopyJobDeps {
    pub backends: BackendSource,
    pub readback: Arc<dyn ReadBack>,
    pub budget: Duration,
    pub hooks: CopyHooks,
}

#[cfg(unix)]
mod job {
    use std::io::{self, ErrorKind, Write};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::mpsc::Sender;
    use std::time::Instant;

    use super::super::clipboard::{
        CmdError, FinishBegin, GroupRegistry, Step, kill_group_checked, leader_exited,
        set_nonblocking,
    };
    use super::{
        CopyBackend, CopyHooks, CopyJobDeps, CopyKind, HOLD_POLL, JobLife, LocalEvent, MIN_STEP,
        WRITE_CHUNK,
    };

    /// The tool group a job currently owns.
    struct Held {
        pgid: i32,
        child: Child,
        tool: &'static str,
    }

    enum Finish {
        /// Killed (confirmed) and reaped, with the leader's exit status.
        Reaped(Option<ExitStatus>),
        /// Released at shutdown: neither killed nor waited.
        Released,
        /// `killpg` failed: termination unconfirmed.
        Stuck(io::Error),
    }

    /// Kills (under the registry lock) and then reaps (outside it, blocking) a job's group,
    /// unless it was released at shutdown.
    fn finish(reg: &GroupRegistry, id: u64, held: Held, hooks: &CopyHooks) -> Finish {
        CopyHooks::id(&hooks.before_finish_lock, id);
        let Held {
            pgid,
            mut child,
            tool,
        } = held;
        let decision = reg.job_finish_begin(id, pgid, |pgid| {
            if let Some(h) = &hooks.on_kill {
                h(pgid);
            }
            if let Some(h) = &hooks.kill
                && let Some(err) = h(pgid)
            {
                return Err(err);
            }
            kill_group_checked(pgid)
        });
        match decision {
            // The leader is dropped un-waited; init reaps it after `ab ui` exits.
            FinishBegin::Released => Finish::Released,
            FinishBegin::Killed(Err(e)) => Finish::Stuck(e),
            FinishBegin::Killed(Ok(())) => {
                CopyHooks::id(&hooks.before_kill_wait, id);
                // A blocking wait, outside the lock, with no hand-off to a detached reaper:
                // `Settled` must mean the leader is gone.
                let status = child.wait().ok();
                if let Some(h) = &hooks.after_reap {
                    h(id, tool, pgid);
                }
                Finish::Reaped(status)
            }
        }
    }

    /// Emits `Settled` exactly once, on every path (including a panic unwinding the job),
    /// after finishing any group still held. A failed kill emits `Stuck` instead.
    struct JobGuard<'a> {
        id: u64,
        reg: &'a GroupRegistry,
        hooks: &'a CopyHooks,
        tx: &'a Sender<(u64, LocalEvent)>,
        held: Option<Held>,
        stuck: Option<String>,
        released: bool,
    }

    impl JobGuard<'_> {
        fn send(&self, ev: LocalEvent) {
            let _ = self.tx.send((self.id, ev));
        }

        /// Finishes the held group (if any). False when the kill was not confirmed.
        fn finish_held(&mut self) -> Option<Option<ExitStatus>> {
            let held = self.held.take()?;
            match finish(self.reg, self.id, held, self.hooks) {
                Finish::Reaped(status) => Some(status),
                Finish::Released => {
                    self.released = true;
                    None
                }
                Finish::Stuck(e) => {
                    self.stuck = Some(e.to_string());
                    None
                }
            }
        }
    }

    impl Drop for JobGuard<'_> {
        fn drop(&mut self) {
            if self.held.is_some() {
                let _ = self.finish_held();
            }
            self.reg.job_end(self.id);
            if let Some(err) = self.stuck.take() {
                self.send(LocalEvent::Stuck(err));
                return;
            }
            CopyHooks::id(&self.hooks.at_settled, self.id);
            self.send(LocalEvent::Settled);
        }
    }

    enum Attempt {
        Ready,
        Failed,
        Terminated,
    }

    fn spawn(reg: &GroupRegistry, id: u64, b: &CopyBackend) -> Result<Child, CmdError> {
        let mut cmd = Command::new(&b.argv[0]);
        cmd.args(&b.argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        reg.spawn_for(&mut cmd, Some(id))
    }

    fn exited(pgid: i32) -> bool {
        !matches!(leader_exited(pgid), Ok(false))
    }

    /// Writes `text` to the tool's stdin (non-blocking, chunked, cancel-checked before each
    /// chunk) and closes it. `Failed` on EPIPE, a leader exit before EOF, or the deadline.
    fn deliver(
        child: &mut Child,
        pgid: i32,
        text: &[u8],
        deadline: Instant,
        life: &JobLife,
        hooks: &CopyHooks,
        id: u64,
    ) -> Option<Attempt> {
        let Some(mut stdin) = child.stdin.take() else {
            return Some(Attempt::Failed);
        };
        if set_nonblocking(stdin.as_raw_fd()).is_err() {
            return Some(Attempt::Failed);
        }
        let mut off = 0usize;
        while off < text.len() {
            if life.terminate_requested() {
                return Some(Attempt::Terminated);
            }
            if Instant::now() >= deadline {
                return Some(Attempt::Failed);
            }
            let end = (off + WRITE_CHUNK).min(text.len());
            match stdin.write(&text[off..end]) {
                Ok(0) => return Some(Attempt::Failed),
                Ok(n) => off += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if exited(pgid) {
                        return Some(Attempt::Failed);
                    }
                    let mut pfd = libc::pollfd {
                        fd: stdin.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    unsafe {
                        libc::poll(&mut pfd, 1, 10);
                    }
                }
                Err(_) => return Some(Attempt::Failed),
            }
        }
        // The last cancel check, immediately before EOF.
        if life.terminate_requested() {
            return Some(Attempt::Terminated);
        }
        CopyHooks::id(&hooks.before_eof, id);
        drop(stdin);
        None
    }

    /// Proves a holder owns the clipboard: polls the read-back until it returns `text`
    /// byte-exact, the leader exits, a read-back tool fails, or the deadline passes.
    fn await_holder(
        deps: &CopyJobDeps,
        reg: &GroupRegistry,
        b: &CopyBackend,
        pgid: i32,
        text: &str,
        deadline: Instant,
        life: &JobLife,
    ) -> Attempt {
        let Some(rb) = &b.readback else {
            return Attempt::Failed;
        };
        loop {
            if life.terminate_requested() {
                return Attempt::Terminated;
            }
            if exited(pgid) || Instant::now() >= deadline {
                return Attempt::Failed;
            }
            let started = Instant::now();
            match deps.readback.read(rb, deadline, reg) {
                Step::Text(t) if t == text => {
                    return if exited(pgid) {
                        Attempt::Failed
                    } else {
                        Attempt::Ready
                    };
                }
                // A mismatch is normal while the previous owner still holds the selection.
                Step::Text(_) | Step::Empty | Step::NoImage | Step::Image(..) => {}
                // TooLarge and Timeout are startup failures, never readiness.
                Step::Failed(_) | Step::TooLarge | Step::Timeout => return Attempt::Failed,
            }
            let next = (started + MIN_STEP).min(deadline);
            let wait = next.saturating_duration_since(Instant::now());
            if !wait.is_zero() && life.wait_terminate(wait) {
                return Attempt::Terminated;
            }
        }
    }

    /// A oneshot is ready when its leader exits 0 before the deadline.
    fn await_oneshot(pgid: i32, deadline: Instant, life: &JobLife) -> Attempt {
        loop {
            if life.terminate_requested() {
                return Attempt::Terminated;
            }
            if exited(pgid) {
                return Attempt::Ready;
            }
            let now = Instant::now();
            if now >= deadline {
                return Attempt::Failed;
            }
            if life.wait_terminate(MIN_STEP.min(deadline - now)) {
                return Attempt::Terminated;
            }
        }
    }

    pub(super) fn run(
        id: u64,
        text: &str,
        deps: &CopyJobDeps,
        reg: &GroupRegistry,
        life: &JobLife,
        tx: &Sender<(u64, LocalEvent)>,
    ) {
        let deadline = Instant::now() + deps.budget;
        let hooks = &deps.hooks;
        let mut guard = JobGuard {
            id,
            reg,
            hooks,
            tx,
            held: None,
            stuck: None,
            released: false,
        };
        let backends = deps.backends.resolve(deadline);
        let mut last_tool: Option<&'static str> = None;
        let mut outcome = false;
        for b in &backends {
            if b.kind == CopyKind::Holder && b.readback.is_none() {
                continue;
            }
            if life.terminate_requested() || Instant::now() >= deadline {
                break;
            }
            if let Some(h) = &hooks.before_spawn {
                h(id, b.tool);
            }
            let child = match spawn(reg, id, b) {
                Ok(c) => c,
                Err(CmdError::Io(msg)) if msg == super::super::clipboard::shutting_down() => {
                    break;
                }
                // Not installed, not executable, or exec failed: try the next backend.
                Err(_) => continue,
            };
            last_tool = Some(b.tool);
            let pgid = child.id() as i32;
            // Owned by the guard before anything can unwind, so a panic still kills and reaps.
            let held = guard.held.insert(Held {
                pgid,
                child,
                tool: b.tool,
            });
            let delivered = deliver(
                &mut held.child,
                pgid,
                text.as_bytes(),
                deadline,
                life,
                hooks,
                id,
            );
            let attempt = match delivered {
                Some(a) => a,
                None => {
                    guard.send(LocalEvent::InputDelivered);
                    match b.kind {
                        CopyKind::Holder => await_holder(deps, reg, b, pgid, text, deadline, life),
                        CopyKind::Oneshot => await_oneshot(pgid, deadline, life),
                    }
                }
            };
            match attempt {
                Attempt::Ready if b.kind == CopyKind::Oneshot => {
                    // The oneshot already exited: reap it and judge its status.
                    match guard.finish_held() {
                        Some(Some(st)) if st.success() => {
                            outcome = true;
                            guard.send(LocalEvent::Ready);
                            break;
                        }
                        Some(_) => continue,
                        None => break,
                    }
                }
                Attempt::Ready => {
                    if !reg.job_set_ready(id) {
                        break;
                    }
                    outcome = true;
                    guard.send(LocalEvent::Ready);
                    // Post-Ready, the holder is exempt from the budget.
                    loop {
                        if life.wait_terminate(HOLD_POLL) {
                            break;
                        }
                        if exited(pgid) {
                            if let Some(status) = guard.finish_held() {
                                guard.send(LocalEvent::HolderExited {
                                    ok: status.is_some_and(|s| s.success()),
                                    tool: b.tool.to_string(),
                                });
                            }
                            break;
                        }
                    }
                    break;
                }
                Attempt::Terminated => break,
                Attempt::Failed => {
                    // Kill and reap before trying the next backend, so it can never race
                    // this one for the clipboard.
                    if guard.finish_held().is_none() {
                        break;
                    }
                }
            }
        }
        if guard.held.is_some() {
            let _ = guard.finish_held();
        }
        if !outcome && !life.terminate_requested() && !guard.released {
            guard.send(match last_tool {
                Some(tool) => LocalEvent::Failed(tool.to_string()),
                None => LocalEvent::NoTool,
            });
        }
        // `guard` drops here: Settled (or Stuck).
    }
}

/// Runs one copy request on the current (job) thread, reporting [`LocalEvent`]s on `tx`.
pub(crate) fn run_copy_job(
    id: u64,
    text: &str,
    deps: &CopyJobDeps,
    reg: &GroupRegistry,
    life: &JobLife,
    tx: &Sender<(u64, LocalEvent)>,
) {
    #[cfg(unix)]
    job::run(id, text, deps, reg, life, tx);
    #[cfg(not(unix))]
    {
        let _ = (text, deps, reg, life);
        let _ = tx.send((id, LocalEvent::NoTool));
        let _ = tx.send((id, LocalEvent::Settled));
    }
}

// --- Worker ------------------------------------------------------------------------------

/// Owns the copy jobs of one live TUI session (never created headlessly).
pub struct CopyWorker {
    reg: GroupRegistry,
    tx: Sender<(u64, LocalEvent)>,
    rx: Receiver<(u64, LocalEvent)>,
    lives: HashMap<u64, Arc<JobLife>>,
    deps: CopyJobDeps,
    shut_down: bool,
}

impl CopyWorker {
    /// The live worker: backends resolved lazily from the environment on the first copy.
    pub fn new() -> Self {
        Self::with_deps(CopyJobDeps {
            backends: BackendSource::Lazy {
                env: EnvSnapshot::capture(),
                cache: Arc::new(Mutex::new(None)),
            },
            readback: Arc::new(ToolReadBack),
            budget: REQUEST_BUDGET,
            hooks: CopyHooks::default(),
        })
    }

    pub(crate) fn with_deps(deps: CopyJobDeps) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            reg: GroupRegistry::default(),
            tx,
            rx,
            lives: HashMap::new(),
            deps,
            shut_down: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn registry(&self) -> &GroupRegistry {
        &self.reg
    }

    /// Starts request `id` on its own (detached, never joined) job thread.
    pub fn start(&mut self, id: u64, text: Arc<str>) {
        let life = Arc::new(JobLife::default());
        self.reg.job_begin(id);
        self.lives.insert(id, life.clone());
        let (deps, reg, tx) = (self.deps.clone(), self.reg.clone(), self.tx.clone());
        let spawned = std::thread::Builder::new()
            .name("ab-clipboard-copy".to_string())
            .spawn(move || run_copy_job(id, &text, &deps, &reg, &life, &tx));
        if spawned.is_err() {
            self.reg.job_end(id);
            let _ = self
                .tx
                .send((id, LocalEvent::Failed(UNKNOWN_TOOL.to_string())));
            let _ = self.tx.send((id, LocalEvent::Settled));
        }
    }

    /// Wakes job `id` as shutdown does, without a registry transition (race tests).
    #[cfg(test)]
    pub(crate) fn wake(&self, id: u64) {
        if let Some(life) = self.lives.get(&id) {
            life.request_terminate();
        }
    }

    /// Asks job `id` to stop (a no-op once its holder was released).
    pub fn terminate(&mut self, id: u64) {
        if self.reg.job_terminate(id)
            && let Some(life) = self.lives.get(&id)
        {
            life.request_terminate();
        }
    }

    /// Job events received since the last call.
    pub fn drain(&mut self) -> Vec<(u64, LocalEvent)> {
        let mut out = Vec::new();
        while let Ok((id, ev)) = self.rx.try_recv() {
            if ev == LocalEvent::Settled {
                self.lives.remove(&id);
            }
            out.push((id, ev));
        }
        out
    }

    /// On `ab ui` exit: releases `release` (the sequencer's release candidate, so its holder
    /// keeps the clipboard alive), kills every other group, refuses later spawns, and wakes
    /// every job. Job threads are never joined.
    pub fn shutdown(&mut self, release: Option<u64>) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        if let Some(id) = release {
            self.reg.job_release(id);
        }
        self.reg.close_and_kill();
        for life in self.lives.values() {
            life.request_terminate();
        }
    }
}

impl Default for CopyWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CopyWorker {
    fn drop(&mut self) {
        self.shutdown(None);
    }
}

#[cfg(test)]
#[path = "clipboard_copy_tests.rs"]
mod tests;
