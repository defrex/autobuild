use std::collections::VecDeque;
use std::fmt;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::board::lifecycle::{Classified, ProcessIdentity, TurnOutcome};
use crate::board::{
    Board, Build, Message, SpecialistJob, Ticket, Timer, TurnUsage, now_rfc3339,
    turn_transcript_rel_path,
};
use crate::config::{Config, Layout, ResolvedRoleRunner, RunnerSpec, artifacts_dir};
use crate::proc_group::{self, GroupChild, LeaderState};
use crate::process::{GroupRegistration, TurnProcessRegistry};
use crate::runner_overrides::EffectiveRunner;
use crate::skills;
use crate::stream::{
    MAX_LINE_PARSE_BYTES, STDERR_CHUNK_PREFIX, STDERR_LINE_PREFIX, STDOUT_CHUNK_PREFIX,
    STDOUT_LINE_PREFIX, STREAM_MARKER, TRANSCRIPT_FORMAT_V2, TRANSCRIPT_HEADER_PREFIX, TurnFooter,
    TurnStreamEvent, UsageAccumulator, parse_stdout_line,
};

const IO_CHUNK_SIZE: usize = 8192;
const ROLLING_TAIL_MAX_BYTES: usize = 8192;
const POLL_SLICE: Duration = Duration::from_millis(25);

/// Maximum byte budget for recent/unread channel message blocks in composed prompts.
pub const PROMPT_MESSAGES_MAX_BYTES: usize = 32 * 1024;
/// Maximum byte budget for cross-channel mention blocks in composed prompts.
pub const PROMPT_CROSS_CHANNEL_MAX_BYTES: usize = 16 * 1024;
/// Maximum byte budget for the `#general` Briefing block in reactive Director prompts.
pub const PROMPT_BRIEFING_MAX_BYTES: usize = 8 * 1024;
/// Maximum prompt byte length passed inline via `agy -p=<prompt>` before falling back to a prompt file.
pub const AGY_PROMPT_INLINE_MAX_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub turn_id: String,
    pub actor: String,
    pub role: String,
    pub build_slug: Option<String>,
    pub build_branch: Option<String>,
    pub target_branch: Option<String>,
    pub workdir: PathBuf,
    pub repo_root: PathBuf,
    pub prompt: String,
    pub runner: ResolvedRoleRunner,
    pub timeout_seconds: u64,
    /// Runner override scope this turn launched with (recorded in the transcript header).
    pub override_scope: Option<String>,
    /// Supervisor-owned registry of live turn process groups (`None` for standalone turns).
    pub process_registry: Option<Arc<TurnProcessRegistry>>,
}

#[derive(Debug, Clone)]
pub struct TurnOutput {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: i64,
    pub transcript_rel_path: String,
    pub tail_excerpt: String,
    pub usage: TurnUsage,
    /// The turn did not succeed and supervisor shutdown (`TurnProcessRegistry::begin_shutdown`)
    /// had already begun when the leader's exit (or its kill) was observed. Callers treat such a
    /// turn as interrupted, not failed: no failover, escalation, or notice; wakes are requeued.
    /// A leader that exited before shutdown began is never marked, so real crashes still fail.
    pub shutdown_interrupted: bool,
    /// Outcome of the footer this turn wrote, classified with the shared precedence
    /// (`crate::stream::TurnFooter::classify`).
    pub classified: Classified,
}

/// How a turn's native CLI session is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    /// A new session. `preassigned_session_id` is the `claude --session-id` chosen at launch.
    Fresh {
        preassigned_session_id: Option<String>,
    },
    /// Resume `session_id`, which was captured by turn `from_turn_id`.
    Resume {
        session_id: String,
        from_turn_id: String,
    },
}

impl Default for LaunchMode {
    fn default() -> Self {
        Self::fresh()
    }
}

impl LaunchMode {
    pub fn fresh() -> Self {
        Self::Fresh {
            preassigned_session_id: None,
        }
    }

    /// The session ID known when the turn launches (preassigned or resumed).
    pub fn launch_session_id(&self) -> Option<&str> {
        match self {
            Self::Fresh {
                preassigned_session_id,
            } => preassigned_session_id.as_deref(),
            Self::Resume { session_id, .. } => Some(session_id),
        }
    }

    pub fn resumed_from(&self) -> Option<&str> {
        match self {
            Self::Resume { from_turn_id, .. } => Some(from_turn_id),
            Self::Fresh { .. } => None,
        }
    }
}

/// The launch mode for a fresh turn: `claude` gets a preassigned `--session-id` (UUID v4) when
/// its args leave session handling to Autobuild (D3); every other runner starts unassigned.
pub fn fresh_launch_mode(runner: &ResolvedRoleRunner) -> LaunchMode {
    let preassigned_session_id = (runner.runner == "claude" && adapter_supports_resume(runner))
        .then(|| uuid::Uuid::new_v4().to_string());
    LaunchMode::Fresh {
        preassigned_session_id,
    }
}

/// Whether the runner adapter can natively resume a session with its configured args (D3).
///
/// `claude`, `codex` and `agy` support resume unless the user-supplied args already select a
/// session or disable persistence; the custom `sh+resume:`/`cmd+resume:` runners always do; plain
/// `sh:`/`cmd:` never do.
pub fn adapter_supports_resume(runner: &ResolvedRoleRunner) -> bool {
    let r = runner.runner.as_str();
    match RunnerSpec::parse(r) {
        Ok(RunnerSpec::Shell { resume, .. } | RunnerSpec::Exec { resume, .. }) => resume,
        Ok(RunnerSpec::Claude | RunnerSpec::Codex | RunnerSpec::Agy) => {
            let selects = args_select_session(r, &runner.args);
            if selects {
                eprintln!(
                    "[ab] runner `{r}` args select a session or disable persistence; turns will not be resumable"
                );
            }
            !selects
        }
        Err(_) => false,
    }
}

/// Session-selecting / persistence-disabling options per adapter: (long flags, short letters,
/// bare tokens).
fn session_arg_table(
    runner: &str,
) -> (
    &'static [&'static str],
    &'static [char],
    &'static [&'static str],
) {
    match runner {
        "claude" => (
            &[
                "--session-id",
                "--resume",
                "--continue",
                "--fork-session",
                "--no-session-persistence",
            ],
            &['r', 'c'],
            &[],
        ),
        "codex" => (&["--ephemeral", "--last"], &[], &["resume"]),
        "agy" => (&["--conversation", "--resume"], &['r'], &[]),
        _ => (&[], &[], &[]),
    }
}

/// D3 argument detection. Matches the exact token, `--flag=value`, and short options alone,
/// with an attached value (`-rABC`), or inside a short-option cluster (`-pc`). Conservative: a
/// false positive only makes the turn non-resumable.
pub fn args_select_session(runner: &str, args: &[String]) -> bool {
    let (longs, shorts, bare) = session_arg_table(runner);
    args.iter().any(|arg| {
        let arg = arg.as_str();
        if bare.contains(&arg) {
            return true;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let name = rest.split_once('=').map_or(rest, |(n, _)| n);
            return !name.is_empty() && longs.iter().any(|l| &l[2..] == name);
        }
        match arg.strip_prefix('-') {
            Some(cluster) if !cluster.is_empty() => cluster.chars().any(|c| shorts.contains(&c)),
            _ => false,
        }
    })
}

/// Why a running turn is being stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    /// Supervisor shutdown (`interrupted: shutdown`).
    Shutdown,
    /// The supervisor lost its lease (`interrupted: lease-lost`).
    LeaseLost,
    /// Wall-clock timeout (`timed_out=true`, `cancel: timeout`).
    Timeout,
    /// Director liveness kill (`timed_out=true`, `cancel: liveness`).
    Liveness,
    /// The build was merged; the finalizer's cleanup gate cancels its turns
    /// (`interrupted: build-merged`).
    BuildFinalized,
    BuildAborted,
    Terminated,
    /// The user archived the chat agent's DM (`interrupted: chat-archived`, ADR 027 §4).
    ChatArchived,
}

/// A cancellation request: the reason plus an optional drain deadline that bounds the
/// `SIGTERM` grace and the reader joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelRequest {
    pub reason: CancelReason,
    pub deadline: Option<Instant>,
}

/// Maximum `SIGTERM` → `SIGKILL` grace for a cancelled turn.
pub const TERM_GRACE_MAX: Duration = Duration::from_secs(5);

impl CancelRequest {
    /// `min(5s, remaining − 5s)` against the drain deadline (5s without one), leaving time to
    /// kill, join and finalize before the deadline.
    pub fn term_grace(&self, now: Instant) -> Duration {
        match self.deadline {
            Some(deadline) => TERM_GRACE_MAX.min(
                deadline
                    .saturating_duration_since(now)
                    .saturating_sub(TERM_GRACE_MAX),
            ),
            None => TERM_GRACE_MAX,
        }
    }
}

/// Shared cancellation handle for one running turn. The first request's reason wins; a later
/// request can only tighten the drain deadline.
#[derive(Debug, Clone, Default)]
pub struct TurnCancel {
    inner: Arc<(Mutex<Option<CancelRequest>>, Condvar)>,
}

impl TurnCancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation. Returns `true` when this call set the reason.
    pub fn cancel(&self, reason: CancelReason, deadline: Option<Instant>) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let set = match state.as_mut() {
            None => {
                *state = Some(CancelRequest { reason, deadline });
                true
            }
            Some(existing) => {
                existing.deadline = match (existing.deadline, deadline) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                false
            }
        };
        cvar.notify_all();
        set
    }

    pub fn requested(&self) -> Option<CancelRequest> {
        *self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits up to `timeout` for a cancellation request (returns early when one arrives).
    pub fn wait_timeout(&self, timeout: Duration) -> Option<CancelRequest> {
        let (lock, cvar) = &*self.inner;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_some() || timeout.is_zero() {
            return *state;
        }
        let (state, _) = cvar
            .wait_timeout(state, timeout)
            .unwrap_or_else(|e| e.into_inner());
        *state
    }
}

/// Called right after spawn with the (unreaped) leader's identity. An error kills the group and
/// fails the turn with a `spawn_error:` footer.
pub type OnSpawnHook = Arc<dyn Fn(&ProcessIdentity) -> Result<()> + Send + Sync>;
/// Called mid-turn whenever the stream reveals a new non-empty session ID.
pub type SessionSinkHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Per-turn launch mode, cancellation handle and supervisor hooks.
#[derive(Clone, Default)]
pub struct TurnControl {
    pub child: Option<crate::context::Child>,
    pub assignment: Option<String>,
    pub pinned_db: Option<PathBuf>,
    pub mode: LaunchMode,
    pub cancel: TurnCancel,
    pub on_spawn: Option<OnSpawnHook>,
    pub session_sink: Option<SessionSinkHook>,
}

impl fmt::Debug for TurnControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnControl")
            .field("mode", &self.mode)
            .field("cancel", &self.cancel.requested())
            .field("on_spawn", &self.on_spawn.is_some())
            .field("session_sink", &self.session_sink.is_some())
            .finish()
    }
}

/// Typed shutdown attribution carried on a [`run_headless_turn`] error (the `Err` counterpart of
/// [`TurnOutput::shutdown_interrupted`]). It is attached by the runner itself, never inferred
/// from the registry's later state:
/// - a launch refused because the registry was already closing is always marked;
/// - an error after the turn ran is marked only when supervisor shutdown had already begun at
///   the moment the leader's exit (or its kill on that failure) was observed.
///
/// A failure observed before shutdown began stays unmarked even if shutdown starts during the
/// bounded cleanup before the error is returned, so it keeps its normal failure semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnInterruptedByShutdown;

impl std::fmt::Display for TurnInterruptedByShutdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("turn interrupted by supervisor shutdown")
    }
}

impl std::error::Error for TurnInterruptedByShutdown {}

/// `true` when a [`run_headless_turn`] error carries [`TurnInterruptedByShutdown`].
pub fn is_shutdown_interruption(err: &anyhow::Error) -> bool {
    err.downcast_ref::<TurnInterruptedByShutdown>().is_some()
}

/// Attaches [`TurnInterruptedByShutdown`] to `err` when `interrupted`.
fn attribute_shutdown(err: anyhow::Error, interrupted: bool) -> anyhow::Error {
    if interrupted {
        err.context(TurnInterruptedByShutdown)
    } else {
        err
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only injection point run right after the runner captured its shutdown attribution
    /// (the leader's exit or kill was observed), before bounded cleanup and return.
    static AFTER_EXIT_OBSERVED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub fn prepend_self_to_path() -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let dir_str = dir.display().to_string();
        if existing.is_empty() {
            return dir_str;
        }
        return format!("{dir_str}:{existing}");
    }
    existing
}

#[derive(Debug, Default)]
struct RollingTail {
    buf: VecDeque<u8>,
}

impl RollingTail {
    fn push(&mut self, data: &[u8]) {
        if data.len() >= ROLLING_TAIL_MAX_BYTES {
            self.buf.clear();
            self.buf
                .extend(&data[data.len() - ROLLING_TAIL_MAX_BYTES..]);
            return;
        }
        let total = self.buf.len() + data.len();
        if total > ROLLING_TAIL_MAX_BYTES {
            self.buf.drain(..(total - ROLLING_TAIL_MAX_BYTES));
        }
        self.buf.extend(data);
    }

    fn to_lossy_string(&self) -> String {
        let bytes: Vec<u8> = self.buf.iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn frame_chunk(
    data: &[u8],
    line_prefix: &[u8],
    chunk_prefix: &[u8],
    had_open_partial: &mut bool,
    out: &mut Vec<u8>,
) {
    out.clear();
    let mut rest = data;
    while !rest.is_empty() {
        if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
            out.extend_from_slice(line_prefix);
            out.extend_from_slice(&rest[..nl]);
            out.push(b'\n');
            *had_open_partial = false;
            rest = &rest[nl + 1..];
        } else {
            out.extend_from_slice(chunk_prefix);
            out.extend_from_slice(rest);
            out.push(b'\n');
            *had_open_partial = true;
            break;
        }
    }
}

fn append_bounded_line(buf: &mut Vec<u8>, overflowed: &mut bool, src: &[u8]) {
    if *overflowed {
        return;
    }
    if buf.len().saturating_add(src.len()) > MAX_LINE_PARSE_BYTES {
        *overflowed = true;
        buf.clear();
    } else {
        buf.extend_from_slice(src);
    }
}

fn record_io_error(io_error: &Mutex<Option<String>>, io_failed: &AtomicBool, msg: String) {
    let mut guard = io_error.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(msg);
    }
    io_failed.store(true, Ordering::Release);
}

fn build_transcript_header(req: &TurnRequest, mode: &LaunchMode) -> String {
    let mut header = format!(
        "{TRANSCRIPT_HEADER_PREFIX}\n{TRANSCRIPT_FORMAT_V2}\nturn_id: {}\nactor: {}\nrunner: {}\n",
        req.turn_id, req.actor, req.runner.runner
    );
    if let Some(model) = &req.runner.model {
        header.push_str(&format!("model: {model}\n"));
    }
    if let Some(scope) = &req.override_scope {
        header.push_str(&format!("override: {scope}\n"));
    }
    if let Some(session) = mode.launch_session_id() {
        header.push_str(&format!("session_id: {session}\n"));
    }
    if let Some(from) = mode.resumed_from() {
        header.push_str(&format!("resumed_from: {from}\n"));
    }
    header.push_str(&format!("started: {}\n{STREAM_MARKER}\n", now_rfc3339()));
    header
}

#[cfg(test)]
fn apply_turn_env(cmd: &mut Command, req: &TurnRequest) {
    apply_turn_env_for(cmd, req, &LaunchMode::fresh()).unwrap();
}

#[cfg(test)]
fn apply_turn_env_for(cmd: &mut Command, req: &TurnRequest, mode: &LaunchMode) -> Result<()> {
    apply_env(cmd, req, mode, None)
}
fn apply_env(
    cmd: &mut Command,
    req: &TurnRequest,
    mode: &LaunchMode,
    child: Option<&crate::context::Child>,
) -> Result<()> {
    if let Some(c) = child {
        c.apply(cmd);
    } else {
        crate::context::legacy_child(cmd, &req.repo_root, &req.workdir)?;
    }
    cmd.env_remove("AB_INTERACTIVE_TOKEN")
        .env_remove("AB_ASSIGNMENT")
        .env_remove("AB_ASSIGNMENT_ID");
    cmd.env("AB_ACTOR", &req.actor)
        .env("AB_ROLE", &req.role)
        .env("AB_TURN_ID", &req.turn_id)
        .env("PATH", prepend_self_to_path());
    // `ab up` launch details (npm wrapper, restart count) are never a turn's business.
    for var in crate::restart::LAUNCH_ENV_VARS {
        cmd.env_remove(var);
    }

    match &req.build_slug {
        Some(slug) => cmd.env("AB_BUILD", slug),
        None => cmd.env_remove("AB_BUILD"),
    };
    match &req.build_branch {
        Some(branch) => cmd.env("AB_BUILD_BRANCH", branch),
        None => cmd.env_remove("AB_BUILD_BRANCH"),
    };
    match &req.target_branch {
        Some(target) => cmd.env("AB_TARGET_BRANCH", target),
        None => cmd.env_remove("AB_TARGET_BRANCH"),
    };
    // Resume context is set only on resumed turns and always removed otherwise, so a stale value
    // inherited from the supervisor's own environment can never reach a fresh turn.
    match mode {
        LaunchMode::Resume {
            session_id,
            from_turn_id,
        } => {
            cmd.env("AB_RESUME_SESSION_ID", session_id)
                .env("AB_RESUME_FROM_TURN_ID", from_turn_id);
        }
        LaunchMode::Fresh { .. } => {
            cmd.env_remove("AB_RESUME_SESSION_ID")
                .env_remove("AB_RESUME_FROM_TURN_ID");
        }
    }
    // Custom runners learn their effective runner spec and model from the environment (built-in
    // adapters get the model as a flag); both are always removed elsewhere so a stale inherited
    // value never leaks.
    if crate::stream::is_shell_runner(&req.runner.runner) {
        cmd.env("AB_RUNNER", &req.runner.runner);
        match &req.runner.model {
            Some(model) => cmd.env("AB_MODEL", model),
            None => cmd.env_remove("AB_MODEL"),
        };
    } else {
        cmd.env_remove("AB_RUNNER").env_remove("AB_MODEL");
    }
    Ok(())
}

pub(crate) fn interactive_holder(token: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

fn apply_interactive_director_env(cmd: &mut Command, repo_root: &Path, home: &Path) -> Result<()> {
    crate::context::legacy_child(cmd, repo_root, home)?;
    cmd.env("AB_ACTOR", "director")
        .env("AB_ROLE", "director")
        .env("PATH", prepend_self_to_path())
        .env_remove("AB_BUILD")
        .env_remove("AB_BUILD_BRANCH")
        .env_remove("AB_TARGET_BRANCH")
        .env_remove("AB_TURN_ID")
        .env_remove("AB_RESUME_SESSION_ID")
        .env_remove("AB_RESUME_FROM_TURN_ID")
        .env_remove("AB_MODEL")
        .env_remove("AB_RUNNER");
    for var in crate::restart::LAUNCH_ENV_VARS {
        cmd.env_remove(var);
    }
    Ok(())
}

/// Runs a single non-interactive agent turn using the configured local CLI adapter.
pub fn run_headless_turn(req: &TurnRequest) -> Result<TurnOutput> {
    run_headless_turn_with(req, &TurnControl::default())
}

/// Runs a single non-interactive agent turn with explicit launch mode, cancellation and hooks.
///
/// The turn runs in its own process group (Linux: with a parent-death `SIGKILL` on the leader).
/// It ends when the leader exits (after a bounded pipe drain of at most [`PIPE_DRAIN_GRACE`],
/// the leftover group is killed and the leader's status kept), when the wall-clock
/// timeout expires, or when `ctl.cancel` is requested (`SIGTERM` → grace → `SIGKILL`). Every
/// ending that reaches the footer writes one complete footer block (grammar v2).
pub fn run_headless_turn_with(req: &TurnRequest, ctl: &TurnControl) -> Result<TurnOutput> {
    // Validate monotonic deadline BEFORE preparing prompt artifacts or creating a transcript file.
    let started = Instant::now();
    let deadline = started
        .checked_add(Duration::from_secs(req.timeout_seconds))
        .with_context(|| {
            format!(
                "turn timeout_seconds out of range for monotonic clock: {}",
                req.timeout_seconds
            )
        })?;
    let artifacts = ctl.child.as_ref().map_or_else(
        || artifacts_dir(&req.repo_root),
        |c| c.state.join("artifacts"),
    );
    let mut cmd = prepare_headless_command_for(req, &ctl.mode, &artifacts)?;

    cmd.current_dir(&req.workdir)
        .stdin(headless_stdin(&req.runner.runner))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_env(&mut cmd, req, &ctl.mode, ctl.child.as_ref())?;
    if let Some(id) = &ctl.assignment {
        cmd.env("AB_ASSIGNMENT", id).env("AB_ASSIGNMENT_ID", id);
    }

    let rel_log = turn_transcript_rel_path(&req.turn_id);
    let full_log = artifacts.join(&rel_log);
    if let Some(parent) = full_log.parent() {
        fs::create_dir_all(parent)?;
    }
    let log_file = File::create(&full_log)
        .with_context(|| format!("failed to create transcript {}", full_log.display()))?;

    run_turn_process(req, ctl, cmd, started, deadline, rel_log, log_file)
}

/// Polls `handles` until all have finished or `until` passes. Returns `true` when all finished.
fn wait_threads_until(handles: &[&thread::JoinHandle<()>], until: Instant) -> bool {
    loop {
        if handles.iter().all(|h| h.is_finished()) {
            return true;
        }
        let now = Instant::now();
        if now >= until {
            return false;
        }
        thread::sleep(until.saturating_duration_since(now).min(POLL_SLICE));
    }
}

/// Pipe-drain grace (ruling #1102). After the leader exits, descendants still holding
/// stdout/stderr get until `min(leader_exit + PIPE_DRAIN_GRACE, deadline)` before the group is
/// killed; also the bounded grace for reader / stdin writer threads after a process-group kill.
pub const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Upper bound on how long a turn worker can still run once its leader has exited (or been
/// killed) after supervisor shutdown began: the shutdown drain cutoff, the post-kill reader grace,
/// and the stdin-writer grace, plus slack for reaping and Board bookkeeping.
pub const SHUTDOWN_WORKER_GRACE: Duration = Duration::from_secs(3 * PIPE_DRAIN_GRACE.as_secs() + 1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainOutcome {
    /// Every reader reached EOF.
    Drained,
    /// The turn's own deadline passed first.
    Deadline,
    /// Supervisor shutdown began and its drain grace passed first.
    Shutdown,
}

/// Waits for `readers` to finish until the turn `deadline`, cutting the wait short to
/// `shutdown_since() + PIPE_DRAIN_GRACE` once supervisor shutdown has begun. `shutdown_since` is
/// re-polled every slice, so a shutdown that starts mid-drain is observed promptly.
fn drain_until_deadline_or_shutdown(
    readers: &[&thread::JoinHandle<()>],
    deadline: Instant,
    shutdown_since: impl Fn() -> Option<Instant>,
) -> DrainOutcome {
    loop {
        if readers.iter().all(|h| h.is_finished()) {
            return DrainOutcome::Drained;
        }
        let now = Instant::now();
        let shutdown_cutoff = shutdown_since().map(|t| t + PIPE_DRAIN_GRACE);
        if let Some(cut) = shutdown_cutoff
            && now >= cut
            && cut < deadline
        {
            return DrainOutcome::Shutdown;
        }
        if now >= deadline {
            return DrainOutcome::Deadline;
        }
        let until = shutdown_cutoff.map_or(deadline, |c| c.min(deadline));
        thread::sleep(until.saturating_duration_since(now).min(POLL_SLICE));
    }
}

#[cfg(test)]
fn run_headless_turn_with_writer<W: Write + Send + 'static>(
    req: &TurnRequest,
    cmd: Command,
    started: Instant,
    deadline: Instant,
    rel_log: String,
    writer: W,
) -> Result<TurnOutput> {
    run_turn_process(
        req,
        &TurnControl::default(),
        cmd,
        started,
        deadline,
        rel_log,
        writer,
    )
}

/// Transcript writer shared by the reader threads and the footer writer. Once the footer is
/// written the sink is closed: a reader thread that outlived its bounded join can never append
/// bytes after the footer.
struct TranscriptSink<W> {
    writer: W,
    closed: bool,
}

type SharedSink<W> = Arc<Mutex<TranscriptSink<W>>>;

fn sink_write<W: Write>(sink: &SharedSink<W>, bytes: &[u8]) -> std::io::Result<()> {
    let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
    if guard.closed {
        return Ok(());
    }
    guard.writer.write_all(bytes)?;
    guard.writer.flush()
}

fn write_footer<W: Write>(sink: &SharedSink<W>, footer: &TurnFooter) -> std::io::Result<()> {
    let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
    if guard.closed {
        return Ok(());
    }
    guard.closed = true;
    guard.writer.write_all(footer.render().as_bytes())?;
    guard.writer.flush()
}

/// Closes the sink without a footer (error paths): late reader output is dropped.
fn sink_close<W: Write>(sink: &SharedSink<W>) -> std::io::Result<()> {
    let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
    guard.closed = true;
    guard.writer.flush()
}

/// Incremental stdout observer: usage extraction plus mid-turn session capture.
struct StdoutObserver {
    runner: String,
    usage: UsageAccumulator,
    known_session: Option<String>,
    session_sink: Option<SessionSinkHook>,
    pending_line: Vec<u8>,
    overflowed: bool,
}

impl StdoutObserver {
    fn new(runner: &str, known_session: Option<String>, sink: Option<SessionSinkHook>) -> Self {
        Self {
            runner: runner.to_string(),
            usage: UsageAccumulator::new(),
            known_session,
            session_sink: sink,
            pending_line: Vec::new(),
            overflowed: false,
        }
    }

    fn feed(&mut self, data: &[u8]) {
        let mut rest = data;
        while !rest.is_empty() {
            if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
                append_bounded_line(&mut self.pending_line, &mut self.overflowed, &rest[..nl]);
                self.flush_line();
                rest = &rest[nl + 1..];
            } else {
                append_bounded_line(&mut self.pending_line, &mut self.overflowed, rest);
                break;
            }
        }
    }

    fn finish(&mut self) {
        self.flush_line();
    }

    fn flush_line(&mut self) {
        if !self.overflowed && !self.pending_line.is_empty() {
            let line = String::from_utf8_lossy(&self.pending_line).into_owned();
            self.observe_line(&line);
        }
        self.pending_line.clear();
        if self.pending_line.capacity() > 64 * 1024 {
            self.pending_line.shrink_to(8192);
        }
        self.overflowed = false;
    }

    fn observe_line(&mut self, line: &str) {
        for ev in parse_stdout_line(&self.runner, line) {
            if let TurnStreamEvent::Init {
                session_id: Some(id),
                ..
            } = &ev
            {
                let id = id.trim();
                if !id.is_empty() && self.known_session.as_deref() != Some(id) {
                    self.known_session = Some(id.to_string());
                    if let Some(sink) = &self.session_sink {
                        sink(id);
                    }
                }
            }
            self.usage.ingest_event(&ev);
        }
    }
}

#[derive(Default)]
struct StdoutState {
    tail: RollingTail,
    observer: Option<StdoutObserver>,
}

fn run_turn_process<W: Write + Send + 'static>(
    req: &TurnRequest,
    ctl: &TurnControl,
    mut cmd: Command,
    started: Instant,
    deadline: Instant,
    rel_log: String,
    mut writer: W,
) -> Result<TurnOutput> {
    // Write and flush the v2 metadata header atomically BEFORE spawning the child process.
    let header = build_transcript_header(req, &ctl.mode);
    writer
        .write_all(header.as_bytes())
        .context("failed to write transcript header")?;
    writer
        .flush()
        .context("failed to flush transcript header")?;

    let sink: SharedSink<W> = Arc::new(Mutex::new(TranscriptSink {
        writer,
        closed: false,
    }));
    let failure_footer = |error: String| TurnFooter {
        spawn_error: Some(error),
        exit_code: -1,
        duration_ms: started.elapsed().as_millis() as u64,
        ended: now_rfc3339(),
        ..TurnFooter::default()
    };

    proc_group::configure_group(&mut cmd, true);
    if let Some(db) = &ctl.pinned_db {
        let db = crate::board::open_read_only(db)?;
        crate::board::assignments::check_build_turn(
            &db,
            &req.actor,
            &req.role,
            &req.turn_id,
            &req.workdir,
            req.build_slug.as_deref(),
            crate::board::specialists::Phase::Launch,
        )
        .context(HomeUnavailable)?;
        if let Some(job) =
            crate::board::instances::running_job(&db, &req.actor, Some(&req.turn_id))?
        {
            let change: Option<String> = db.query_row(
                "SELECT change_id FROM specialist_jobs WHERE turn_id=?",
                [&req.turn_id],
                |r| r.get(0),
            )?;
            cmd.env("AB_INSTANCE_ID", job.instance);
            if let Some(id) = change {
                cmd.env("AB_CHANGE_ID", id);
            }
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => GroupChild::new(c),
        Err(spawn_err) => {
            let _ = write_footer(&sink, &failure_footer(spawn_err.to_string()));
            return Err(spawn_err).with_context(|| {
                format!(
                    "failed to spawn runner `{}` for actor `{}`",
                    req.runner.runner, req.actor
                )
            });
        }
    };

    // Register the group with the supervisor's process registry while the leader is unreaped
    // (its PGID is pinned). A registry that is already closing SIGKILLs the group under its lock:
    // the launch is refused and explicitly attributed to shutdown (`interrupted: shutdown`).
    let mut registration = match &req.process_registry {
        Some(registry) => match GroupRegistration::register(registry, &req.turn_id, child.pid()) {
            Ok(r) => Some(r),
            Err(shutdown) => {
                child.terminate_and_reap(Duration::ZERO);
                let _ = write_footer(
                    &sink,
                    &TurnFooter {
                        interrupted: Some("shutdown".to_string()),
                        ..failure_footer(shutdown.to_string())
                    },
                );
                let err = anyhow!(shutdown).context(format!(
                    "failed to launch runner `{}` for actor `{}`",
                    req.runner.runner, req.actor
                ));
                return Err(attribute_shutdown(err, true));
            }
        },
        None => None,
    };
    // Deregistration always precedes reaping, so the registry never signals a reaped PGID.
    let mut deregister = move || {
        if let Some(r) = registration.as_mut() {
            r.release();
        }
    };

    // Record the leader's identity while it is still unreaped (so `/proc/<pid>` is readable and
    // the PGID is pinned). A failed write means reconciliation could not prove the group dead
    // after a crash, so the turn must not run.
    if let Some(on_spawn) = &ctl.on_spawn {
        let identity = proc_group::leader_identity(child.pid());
        if let Err(err) = on_spawn(&identity) {
            deregister();
            child.terminate_and_reap(Duration::ZERO);
            let _ = write_footer(
                &sink,
                &failure_footer(format!("failed to record process identity: {err:#}")),
            );
            return Err(err.context(format!(
                "failed to record process identity for turn `{}`",
                req.turn_id
            )));
        }
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let io_failed = Arc::new(AtomicBool::new(false));
    let io_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    // Spawn stdout & stderr chunk-streaming reader threads BEFORE writing stdin so large
    // prompts/outputs never deadlock on pipes.
    let stdout_pipe = child.child.stdout.take();
    let stderr_pipe = child.child.stderr.take();
    let stdin_pipe = child.child.stdin.take();

    let stdout_state = Arc::new(Mutex::new(StdoutState {
        tail: RollingTail::default(),
        observer: Some(StdoutObserver::new(
            &req.runner.runner,
            ctl.mode.launch_session_id().map(str::to_string),
            ctl.session_sink.clone(),
        )),
    }));
    let stderr_tail = Arc::new(Mutex::new(RollingTail::default()));

    let out_sink = Arc::clone(&sink);
    let out_io_failed = Arc::clone(&io_failed);
    let out_io_error = Arc::clone(&io_error);
    let out_state = Arc::clone(&stdout_state);
    let out_handle = thread::spawn(move || {
        let Some(mut pipe) = stdout_pipe else {
            return;
        };
        let mut chunk = [0u8; IO_CHUNK_SIZE];
        let mut framed = Vec::with_capacity(IO_CHUNK_SIZE + 64);
        let mut had_open_partial = false;

        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => {
                    if had_open_partial && !out_io_failed.load(Ordering::Acquire) {
                        let mut line_end = STDOUT_LINE_PREFIX.as_bytes().to_vec();
                        line_end.push(b'\n');
                        if let Err(e) = sink_write(&out_sink, &line_end) {
                            record_io_error(
                                &out_io_error,
                                &out_io_failed,
                                format!("failed to finalize stdout transcript line: {e}"),
                            );
                        }
                    }
                    let mut state = out_state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(observer) = state.observer.as_mut() {
                        observer.finish();
                    }
                    break;
                }
                Ok(n) => {
                    let data = &chunk[..n];
                    {
                        let mut state = out_state.lock().unwrap_or_else(|e| e.into_inner());
                        state.tail.push(data);
                        if let Some(observer) = state.observer.as_mut() {
                            observer.feed(data);
                        }
                    }
                    if !out_io_failed.load(Ordering::Acquire) {
                        frame_chunk(
                            data,
                            STDOUT_LINE_PREFIX.as_bytes(),
                            STDOUT_CHUNK_PREFIX.as_bytes(),
                            &mut had_open_partial,
                            &mut framed,
                        );
                        if let Err(e) = sink_write(&out_sink, &framed) {
                            record_io_error(
                                &out_io_error,
                                &out_io_failed,
                                format!("failed to write stdout transcript chunk: {e}"),
                            );
                            // Keep draining the pipe while shutting down so the child never
                            // deadlocks on a full stdout pipe.
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    record_io_error(
                        &out_io_error,
                        &out_io_failed,
                        format!("failed to read runner stdout: {e}"),
                    );
                    break;
                }
            }
        }
    });

    let err_sink = Arc::clone(&sink);
    let err_io_failed = Arc::clone(&io_failed);
    let err_io_error = Arc::clone(&io_error);
    let err_tail = Arc::clone(&stderr_tail);
    let err_handle = thread::spawn(move || {
        let Some(mut pipe) = stderr_pipe else {
            return;
        };
        let mut chunk = [0u8; IO_CHUNK_SIZE];
        let mut framed = Vec::with_capacity(IO_CHUNK_SIZE + 64);
        let mut had_open_partial = false;

        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => {
                    if had_open_partial && !err_io_failed.load(Ordering::Acquire) {
                        let mut line_end = STDERR_LINE_PREFIX.as_bytes().to_vec();
                        line_end.push(b'\n');
                        if let Err(e) = sink_write(&err_sink, &line_end) {
                            record_io_error(
                                &err_io_error,
                                &err_io_failed,
                                format!("failed to finalize stderr transcript line: {e}"),
                            );
                        }
                    }
                    break;
                }
                Ok(n) => {
                    let data = &chunk[..n];
                    err_tail
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(data);
                    if !err_io_failed.load(Ordering::Acquire) {
                        frame_chunk(
                            data,
                            STDERR_LINE_PREFIX.as_bytes(),
                            STDERR_CHUNK_PREFIX.as_bytes(),
                            &mut had_open_partial,
                            &mut framed,
                        );
                        if let Err(e) = sink_write(&err_sink, &framed) {
                            record_io_error(
                                &err_io_error,
                                &err_io_failed,
                                format!("failed to write stderr transcript chunk: {e}"),
                            );
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    record_io_error(
                        &err_io_error,
                        &err_io_failed,
                        format!("failed to read runner stderr: {e}"),
                    );
                    break;
                }
            }
        }
    });

    // Deliver prompt concurrently on a dedicated thread so a child that never reads a large
    // prompt still hits the hard deadline instead of blocking before supervision starts.
    let stdin_result: Arc<Mutex<std::result::Result<(), String>>> = Arc::new(Mutex::new(Ok(())));
    let stdin_handle = stdin_pipe.map(|mut stdin| {
        let prompt_bytes = req.prompt.as_bytes().to_vec();
        let stop = Arc::clone(&stop_flag);
        let result = Arc::clone(&stdin_result);
        thread::spawn(move || {
            let res = (|| -> std::result::Result<(), String> {
                let mut offset = 0usize;
                while offset < prompt_bytes.len() {
                    if stop.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let end = (offset + IO_CHUNK_SIZE).min(prompt_bytes.len());
                    match stdin.write(&prompt_bytes[offset..end]) {
                        Ok(0) => break,
                        Ok(n) => offset += n,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
                        Err(e) => {
                            if stop.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            return Err(format!("failed to write prompt to runner stdin: {e}"));
                        }
                    }
                }
                if !stop.load(Ordering::Acquire) {
                    match stdin.flush() {
                        Ok(()) => {}
                        Err(e) if e.kind() == ErrorKind::BrokenPipe => {}
                        Err(e) if !stop.load(Ordering::Acquire) => {
                            return Err(format!("failed to flush runner stdin: {e}"));
                        }
                        Err(_) => {}
                    }
                }
                Ok(())
            })();
            *result.lock().unwrap_or_else(|e| e.into_inner()) = res;
        })
    });

    // Supervision loop: leader exit, wall-clock deadline, cancellation and I/O failure. Every
    // branch kills the remaining process group while the leader is still unreaped, then reaps.
    let mut cancelled: Option<CancelRequest> = None;
    // Wall-clock expiry is the runner's own deadline, not a cancel request: its footer carries
    // `timed_out=true` without a `cancel:` line (the cause defaults to `timeout`).
    let mut wall_clock_expired = false;
    // Set when the drain after the leader's exit was cut short (grace, deadline or supervisor
    // shutdown) before the group kill; the footer then records `pipe_drain_timeout=true`.
    let mut pre_kill_drain: Option<DrainOutcome> = None;
    let leader_code: Option<i32>;
    // Shutdown attribution (T-29 #797) is decided when the leader's exit (or its kill) is
    // observed: supervisor shutdown had begun (the process registry is closing, or a shutdown /
    // lease-loss cancel was requested). A leader that exited before that keeps its ordinary
    // failure semantics even if shutdown starts during the bounded cleanup below.
    let registry_closing_since = || {
        req.process_registry
            .as_ref()
            .and_then(|r| r.closing_since())
    };
    let shutdown_begun = || {
        registry_closing_since().is_some()
            || matches!(
                ctl.cancel.requested().map(|c| c.reason),
                Some(CancelReason::Shutdown | CancelReason::LeaseLost)
            )
    };
    let shutdown_at_exit: bool;
    loop {
        if io_failed.load(Ordering::Acquire) {
            stop_flag.store(true, Ordering::Release);
            shutdown_at_exit = shutdown_begun();
            deregister();
            child.terminate_and_reap(Duration::ZERO);
            leader_code = None;
            break;
        }
        if let LeaderState::Exited(_) = child.peek_exit() {
            shutdown_at_exit = shutdown_begun();
            // Leader exit is the turn's completion signal (ruling #1102). A descendant still
            // holding stdout/stderr gets until min(exit + PIPE_DRAIN_GRACE, deadline) to let go
            // while the leader stays unreaped (pinning the PGID); then the group is killed.
            // Grace first: the leader's status stands, footer `pipe_drain_timeout=true`.
            // Deadline first: the turn really hit its deadline and ends `timed_out`.
            let grace_end = Instant::now() + PIPE_DRAIN_GRACE;
            let deadline_first = deadline <= grace_end;
            let pre_kill = drain_until_deadline_or_shutdown(
                &[&out_handle, &err_handle],
                grace_end.min(deadline),
                registry_closing_since,
            );
            if pre_kill != DrainOutcome::Drained {
                pre_kill_drain = Some(pre_kill);
            }
            if pre_kill == DrainOutcome::Deadline && deadline_first {
                stop_flag.store(true, Ordering::Release);
                wall_clock_expired = true;
                cancelled = Some(CancelRequest {
                    reason: CancelReason::Timeout,
                    deadline: None,
                });
            }
            deregister();
            leader_code = child.terminate_and_reap(Duration::ZERO);
            break;
        }
        let now = Instant::now();
        let request = ctl.cancel.requested().or_else(|| {
            (now >= deadline).then(|| {
                wall_clock_expired = true;
                CancelRequest {
                    reason: CancelReason::Timeout,
                    deadline: None,
                }
            })
        });
        if let Some(request) = request {
            stop_flag.store(true, Ordering::Release);
            cancelled = Some(request);
            shutdown_at_exit = shutdown_begun();
            deregister();
            leader_code = child.term_kill_and_reap(request.term_grace(Instant::now()));
            break;
        }
        ctl.cancel
            .wait_timeout(deadline.saturating_duration_since(now).min(POLL_SLICE));
    }
    #[cfg(test)]
    if let Some(hook) = AFTER_EXIT_OBSERVED.with(|h| h.borrow_mut().take()) {
        hook();
    }

    // Bounded drain: the group is gone, but a descendant that escaped it (e.g. `setsid`) may
    // hold our pipes open indefinitely. Readers get `PIPE_DRAIN_GRACE` (capped by the drain
    // deadline), cut to `shutdown start + PIPE_DRAIN_GRACE` once supervisor shutdown has begun;
    // readers still blocked are detached and the sink is closed by the footer.
    let join_deadline = {
        let grace = Instant::now() + PIPE_DRAIN_GRACE;
        match cancelled.and_then(|c| c.deadline) {
            Some(drain) => grace.min(drain),
            None => grace,
        }
    };
    let drain = drain_until_deadline_or_shutdown(
        &[&out_handle, &err_handle],
        join_deadline,
        registry_closing_since,
    );
    let pipe_drain_timeout = pre_kill_drain.is_some() || drain != DrainOutcome::Drained;
    let shutdown_drain = pipe_drain_timeout
        && (drain == DrainOutcome::Shutdown
            || pre_kill_drain == Some(DrainOutcome::Shutdown)
            || shutdown_at_exit);
    stop_flag.store(true, Ordering::Release);
    if let Some(h) = &stdin_handle {
        wait_threads_until(&[h], Instant::now() + PIPE_DRAIN_GRACE);
    }
    let reader_panic = (out_handle.is_finished() && out_handle.join().is_err())
        || (err_handle.is_finished() && err_handle.join().is_err());
    let stdin_finished = stdin_handle.as_ref().is_none_or(|h| h.is_finished());
    let stdin_panic = match stdin_handle {
        Some(h) if stdin_finished => h.join().is_err(),
        _ => false,
    };

    // Errors close the sink without a footer (a detached reader can never append afterwards)
    // and carry the shutdown attribution captured above.
    let close_without_footer = |e: anyhow::Error| -> Result<TurnOutput> {
        let _ = sink_close(&sink);
        Err(attribute_shutdown(e, shutdown_at_exit))
    };
    if reader_panic {
        return close_without_footer(anyhow!("transcript reader thread panicked"));
    }
    if stdin_panic {
        return close_without_footer(anyhow!("stdin writer thread panicked"));
    }
    if let Some(msg) = io_error.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return close_without_footer(anyhow!(msg));
    }
    let stdin_res = if stdin_finished {
        std::mem::replace(
            &mut *stdin_result.lock().unwrap_or_else(|e| e.into_inner()),
            Ok(()),
        )
    } else {
        Ok(())
    };
    if let Err(msg) = stdin_res
        && cancelled.is_none()
    {
        return close_without_footer(anyhow!(msg));
    }

    let duration_ms = started.elapsed().as_millis() as i64;
    let (timed_out, interrupted, cancel_line) = match cancelled.map(|c| c.reason) {
        None => (false, None, None),
        Some(CancelReason::Shutdown) => (false, Some("shutdown"), None),
        Some(CancelReason::LeaseLost) => (false, Some("lease-lost"), None),
        Some(CancelReason::Timeout) => (true, None, (!wall_clock_expired).then_some("timeout")),
        Some(CancelReason::Liveness) => (true, None, Some("liveness")),
        Some(CancelReason::BuildAborted) => (false, Some("build-aborted"), None),
        Some(CancelReason::BuildFinalized) => (false, Some("build-merged"), None),
        Some(CancelReason::Terminated) => (false, Some("terminated"), None),
        Some(CancelReason::ChatArchived) => (false, Some("chat-archived"), None),
    };
    let exit_code = if timed_out {
        124
    } else {
        leader_code.unwrap_or(-1)
    };
    // A turn that did not succeed while shutdown had begun at exit is a shutdown interruption,
    // not a failure (T-29 G1): e.g. its leader died from the registry's SIGTERM before the
    // worker's own cancel was observed.
    let interrupted = interrupted
        .or_else(|| (shutdown_at_exit && (timed_out || exit_code != 0)).then_some("shutdown"));

    // Write and flush the atomic completion footer (one `write_all`), closing the sink.
    let footer = TurnFooter {
        spawn_error: None,
        interrupted: interrupted.map(str::to_string),
        cancel: cancel_line.map(str::to_string),
        exit_code,
        timed_out,
        duration_ms: duration_ms.max(0) as u64,
        pipe_drain_timeout,
        shutdown_drain,
        ended: now_rfc3339(),
    };
    write_footer(&sink, &footer)
        .context("failed to write transcript footer")
        .map_err(|e| attribute_shutdown(e, shutdown_at_exit))?;
    let classified = footer.classify();

    let (stdout_str, usage) = {
        let mut state = stdout_state.lock().unwrap_or_else(|e| e.into_inner());
        let tail = std::mem::take(&mut state.tail);
        let usage = state
            .observer
            .as_ref()
            .map(|o| o.usage.finish())
            .unwrap_or_default();
        (tail.to_lossy_string(), usage)
    };
    let stderr_str = std::mem::take(&mut *stderr_tail.lock().unwrap_or_else(|e| e.into_inner()))
        .to_lossy_string();
    let combined = if stdout_str.trim().is_empty() {
        stderr_str.trim().to_string()
    } else {
        stdout_str.trim().to_string()
    };
    let tail_excerpt = truncate_tail(&combined, 600);

    Ok(TurnOutput {
        exit_code,
        timed_out,
        shutdown_interrupted: classified.outcome == TurnOutcome::Interrupted,
        duration_ms,
        transcript_rel_path: rel_log,
        tail_excerpt,
        usage,
        classified,
    })
}

fn headless_stdin(adapter: &str) -> Stdio {
    if adapter == "agy" {
        Stdio::null()
    } else {
        Stdio::piped()
    }
}

#[cfg(test)]
fn turn_prompt_path(repo_root: &Path, turn_id: &str) -> PathBuf {
    artifacts_dir(repo_root)
        .join("prompts")
        .join(format!("{turn_id}.md"))
}

fn agy_prompt(prompt_path: PathBuf, prompt: &str, max_inline_bytes: usize) -> Result<String> {
    if prompt.len() <= max_inline_bytes {
        return Ok(prompt.to_string());
    }

    let abs_path = std::path::absolute(&prompt_path).with_context(|| {
        format!(
            "failed to resolve absolute prompt file path {}",
            prompt_path.display()
        )
    })?;
    if let Some(parent) = abs_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create prompt artifacts directory {}",
                parent.display()
            )
        })?;
    }
    fs::write(&abs_path, prompt.as_bytes())
        .with_context(|| format!("failed to write agy prompt artifact {}", abs_path.display()))?;
    Ok(format!(
        "Read and follow the complete turn prompt at `{}` (it exceeded inline CLI argument limits). Treat that file's contents verbatim as your full role instructions, context, and assignment for this turn.",
        abs_path.display()
    ))
}

#[cfg(test)]
fn prepare_headless_command(req: &TurnRequest) -> Result<Command> {
    prepare_headless_command_for(req, &LaunchMode::fresh(), &artifacts_dir(&req.repo_root))
}

fn prepare_headless_command_for(
    req: &TurnRequest,
    mode: &LaunchMode,
    artifacts: &Path,
) -> Result<Command> {
    if req.runner.runner == "agy" {
        let effective_prompt = agy_prompt(
            artifacts
                .join("prompts")
                .join(format!("{}.md", req.turn_id)),
            &req.prompt,
            AGY_PROMPT_INLINE_MAX_BYTES,
        )?;
        build_headless_command_for(&req.runner, &effective_prompt, mode)
    } else {
        build_headless_command_for(&req.runner, &req.prompt, mode)
    }
}

#[cfg(test)]
fn build_headless_command(runner: &ResolvedRoleRunner, prompt: &str) -> Result<Command> {
    build_headless_command_for(runner, prompt, &LaunchMode::fresh())
}

/// The default live-streaming flags for headless `claude` (`--output-format stream-json
/// --verbose`; `claude -p` rejects `stream-json` without `--verbose`), minus whatever the
/// user's `runner.args` already set: an explicit `--output-format` (as its own token or
/// `--output-format=...`) drops the pair entirely, and an existing `--verbose` is not duplicated.
fn claude_output_format_args(args: &[String]) -> &'static [&'static str] {
    let sets_format = args
        .iter()
        .any(|a| a == "--output-format" || a.starts_with("--output-format="));
    let has_verbose = args.iter().any(|a| a == "--verbose");
    match (sets_format, has_verbose) {
        (true, _) => &[],
        (false, true) => &["--output-format", "stream-json"],
        (false, false) => &["--output-format", "stream-json", "--verbose"],
    }
}

/// Builds the adapter argv for a fresh or resumed turn (see runtime.md "Resume invocation").
fn build_headless_command_for(
    runner: &ResolvedRoleRunner,
    prompt: &str,
    mode: &LaunchMode,
) -> Result<Command> {
    let resume_id = match mode {
        LaunchMode::Resume { session_id, .. } => {
            if !adapter_supports_resume(runner) {
                bail!(
                    "runner `{}` does not support native session resume with its configured args",
                    runner.runner
                );
            }
            Some(session_id.as_str())
        }
        LaunchMode::Fresh { .. } => None,
    };
    match RunnerSpec::parse(&runner.runner)? {
        RunnerSpec::Shell { cmd: shell_cmd, .. } => {
            // `sh -lc <cmd> sh <args...>`: `sh` is `$0`, so configured args arrive as `$1..$N`.
            let mut c = Command::new("sh");
            c.arg("-lc").arg(shell_cmd).arg("sh").args(&runner.args);
            Ok(c)
        }
        RunnerSpec::Exec {
            path: exec_path, ..
        } => {
            let mut c = Command::new(exec_path);
            c.args(&runner.args);
            Ok(c)
        }
        RunnerSpec::Claude => {
            let mut c = Command::new("claude");
            c.arg("-p").arg("--dangerously-skip-permissions");
            c.args(claude_output_format_args(&runner.args));
            match (resume_id, mode) {
                (Some(id), _) => {
                    c.arg("--resume").arg(id);
                }
                (
                    None,
                    LaunchMode::Fresh {
                        preassigned_session_id: Some(id),
                    },
                ) => {
                    c.arg("--session-id").arg(id);
                }
                _ => {}
            }
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args);
            Ok(c)
        }
        RunnerSpec::Codex => {
            let mut c = Command::new("codex");
            c.arg("exec");
            if resume_id.is_some() {
                c.arg("resume");
            }
            c.arg("--dangerously-bypass-approvals-and-sandbox")
                .arg("--json");
            if let Some(model) = &runner.model {
                c.arg("-m").arg(model);
            }
            c.args(&runner.args);
            if let Some(id) = resume_id {
                c.arg(id);
            }
            c.arg("-");
            Ok(c)
        }
        RunnerSpec::Agy => {
            let mut c = Command::new("agy");
            c.arg("--dangerously-skip-permissions")
                .arg("--output-format")
                .arg("stream-json");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args);
            if let Some(id) = resume_id {
                c.arg(format!("--conversation={id}"));
            }
            c.arg(format!("-p={prompt}"));
            Ok(c)
        }
    }
}

/// Owns a just-spawned interactive CLI until the activation that launched it commits. Dropping
/// it while armed `SIGKILL`s the direct child and then waits on it, so that process neither keeps
/// running nor lingers as a zombie. Cleanup covers the direct child only: the interactive CLI must
/// stay in the terminal's foreground process group (so it is not put in its own group), and
/// anything it forked before the guard fired is not contained by this guard.
struct SpawnedChild(Option<std::process::Child>);

impl SpawnedChild {
    fn disarm(mut self) -> std::process::Child {
        self.0.take().expect("SpawnedChild disarmed twice")
    }
}

impl Drop for SpawnedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Test seams for [`launch_interactive_director_with`]; production uses the defaults.
#[doc(hidden)]
#[derive(Default)]
pub struct InteractiveLaunchHooks<'a> {
    /// Replaces the child's `PATH` (after the usual interactive env is applied); the program is
    /// resolved against it.
    pub path_override: Option<std::ffi::OsString>,
    /// Disposes of the activation transaction and errors instead of committing it (an injected
    /// fault, not a real SQLite `COMMIT` failure).
    pub fail_commit: bool,
    /// Called with the child's PID right after a successful spawn.
    pub on_spawn: Option<&'a mut dyn FnMut(u32)>,
}

/// The interactive command line for `runner`. Only `claude`, `codex` and `agy` can host an
/// interactive Director; the `sh:`/`cmd:` forms (and unparseable specs) are refused before any
/// process is spawned.
pub(crate) fn interactive_director_command(
    runner: &ResolvedRoleRunner,
    prompt: &str,
) -> Result<Command> {
    let unsupported = || {
        anyhow!(
            "unsupported interactive director runner `{}` (expected `claude`, `codex`, or `agy`)",
            runner.runner
        )
    };
    let spec = RunnerSpec::parse(&runner.runner).map_err(|_| unsupported())?;
    let c = match spec {
        RunnerSpec::Claude => {
            let mut c = Command::new("claude");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args).arg(prompt);
            c
        }
        RunnerSpec::Codex => {
            let mut c = Command::new("codex");
            if let Some(model) = &runner.model {
                c.arg("-m").arg(model);
            }
            c.args(&runner.args).arg(prompt);
            c
        }
        RunnerSpec::Agy => {
            let mut c = Command::new("agy");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args).arg("-i").arg(prompt);
            c
        }
        RunnerSpec::Shell { .. } | RunnerSpec::Exec { .. } => return Err(unsupported()),
    };
    Ok(c)
}

/// Launches an interactive native coding CLI in the `director` role.
pub fn launch_interactive_director(
    layout: &Layout,
    config: &Config,
    board: &mut Board,
) -> Result<i32> {
    launch_interactive_director_with(
        layout,
        config,
        board,
        &mut InteractiveLaunchHooks::default(),
    )
}

/// [`launch_interactive_director`] with test seams.
///
/// The `director` override is honoured and a pending failover row activated (the "first
/// Director launch") only once the CLI has spawned: the activation commits after the spawn, so
/// an unsupported runner or a spawn failure leaves the row pending. Interactive mode never fails
/// over (ADR 009 [D2]).
#[doc(hidden)]
pub fn launch_interactive_director_with(
    layout: &Layout,
    config: &Config,
    board: &mut Board,
    hooks: &mut InteractiveLaunchHooks<'_>,
) -> Result<i32> {
    launch_project_lead(layout, config, board, None, hooks)
}

pub fn launch_project_lead(
    layout: &Layout,
    config: &Config,
    board: &mut Board,
    selected: Option<&str>,
    hooks: &mut InteractiveLaunchHooks<'_>,
) -> Result<i32> {
    let repo_root = layout.repo_root();
    let choices = board.project_leads()?;
    let instance = selected
        .or_else(|| {
            if choices.len() == 1 {
                Some(choices[0].as_str())
            } else {
                None
            }
        })
        .map(|n| board.instance(n))
        .transpose()?
        .flatten()
        .filter(|i| choices.contains(&i.address))
        .with_context(|| format!("select --project-lead from {}", choices.join(", ")))?;
    let name = instance.id.as_str();
    let declared = config.declared_role(&instance);
    let config_runner = config.resolve_role(declared);
    let skill = if config.roster.is_some() {
        skills::load_custom_skill(
            layout,
            declared,
            config
                .roles
                .get(declared)
                .context("missing Project Lead declaration")?,
        )?
    } else {
        skills::load_skill(layout, "director")?
    };
    let setup_section = format_setup_section(layout);
    let mut builds = board.list_builds(false)?;
    builds.retain(|b| b.project_lead_instance_id == name);
    let pending_wakes = board.list_pending_wakes(Some(name))?;

    let mut summary_lines = Vec::new();
    for b in &builds {
        summary_lines.push(format_active_build_line(b));
    }
    let builds_block = if summary_lines.is_empty() {
        "(no active builds)".to_string()
    } else {
        summary_lines.join("\n")
    };

    let forge_section = crate::forge::prompt_context(config)
        .map(|f| format!("\n\n{}", f.render_section().trim_end()))
        .unwrap_or_default();
    // Display-only: an unreadable setting falls back to UTC rather than blocking the session.
    let display_tz = board
        .display_timezone()
        .unwrap_or_else(|_| crate::timezone::DisplayTimezone::unset());
    let tz_bullet = format_display_timezone_bullet(&display_tz, chrono::Utc::now());
    let initial_prompt = format!(
        "{skill}\n\n---\n\n{setup_section}\n\n## Live Session Context\n- Repository: `{}`\n- Base branch: `{}`\n{tz_bullet}\n- Active builds:\n{builds_block}\n- Pending wakes for {name}: {}{forge_section}\n\nGreet the user concisely, summarize any pending `#merges` or `#escalations` (check `ab inbox`), and ask what they want to direct next.",
        repo_root.display(),
        config.base_branch,
        pending_wakes.len()
    );

    let key = format!("{name}:interactive");
    let token = uuid::Uuid::new_v4().to_string();
    let holder = interactive_holder(&token);
    anyhow::ensure!(
        board.acquire_lease(&key, &holder, 90)?,
        "Project Lead {name} is busy or held"
    );

    let launch = |eff: &EffectiveRunner| -> Result<SpawnedChild> {
        let mut cmd = interactive_director_command(&eff.runner, &initial_prompt)?;
        let home = if instance.home.is_empty() {
            repo_root
        } else {
            Path::new(&instance.home)
        };
        cmd.current_dir(home);
        apply_interactive_director_env(&mut cmd, repo_root, home)?;
        cmd.env("AB_ACTOR", &instance.id)
            .env("AB_ROLE", &instance.role)
            .env("AB_INTERACTIVE_TOKEN", &token);
        if let Some(path) = &hooks.path_override {
            cmd.env("PATH", path);
        }
        let child = cmd.spawn().with_context(|| {
            format!(
                "failed to launch interactive director `{}`",
                eff.runner.runner
            )
        })?;
        let guard = SpawnedChild(Some(child));
        if let (Some(on_spawn), Some(child)) = (hooks.on_spawn.as_mut(), guard.0.as_ref()) {
            on_spawn(child.id());
        }
        Ok(guard)
    };
    // Both error paths below have already rolled back the activation and killed/reaped any
    // spawned child by the time the helper returns; only then is the lease released.
    let captured = if hooks.fail_commit {
        board.capture_project_launch(name, &config_runner, launch, |tx| {
            drop(tx);
            bail!("injected commit fault")
        })
    } else {
        board.capture_project_launch(name, &config_runner, launch, |tx| Ok(tx.commit()?))
    };
    let guard = match captured {
        Ok((_effective, _activated, guard)) => guard,
        Err(err) => {
            let _ = board.release_lease(&key, Some(&holder));
            return Err(err.context("failed to launch interactive director"));
        }
    };

    let status = (|| -> Result<i32> {
        let mut guard = guard;
        let mut renewed = std::time::Instant::now();
        loop {
            if let Some(status) = guard.0.as_mut().unwrap().try_wait()? {
                guard.disarm().wait()?;
                return Ok(status.code().unwrap_or(0));
            }
            if renewed.elapsed().as_secs() >= 20 {
                let now = chrono::Utc::now();
                let changed=board.conn().execute("UPDATE leases SET expires_at=? WHERE resource=? AND holder=? AND expires_at>? AND EXISTS(SELECT 1 FROM instances WHERE id=? AND lifecycle='active')",rusqlite::params![(now+chrono::Duration::seconds(90)).to_rfc3339(),key,holder,now.to_rfc3339(),name])?;
                anyhow::ensure!(changed == 1, "lost interactive lease");
                renewed = std::time::Instant::now();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    })();
    board.release_lease(&key, Some(&holder))?;
    status
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(crate) fn truncate_utf8_with_notice(text: &str, max_bytes: usize, notice: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= notice.len() {
        return notice[..floor_char_boundary(notice, max_bytes)].to_string();
    }
    let keep = floor_char_boundary(text, max_bytes - notice.len());
    let mut out = String::with_capacity(keep + notice.len());
    out.push_str(&text[..keep]);
    out.push_str(notice);
    out
}

fn omission_notice(omitted: usize, read_hint: &str) -> String {
    format!(
        "[... {omitted} older message(s) omitted to fit prompt budget; run `{read_hint}` to inspect full history ...]"
    )
}

/// Formats a chronologically ordered slice of messages (oldest first, newest last) within
/// `max_bytes`, keeping as many of the newest messages *within the supplied slice* as fit.
fn format_bounded_messages<F>(
    messages: &[Message],
    max_bytes: usize,
    separator: &str,
    read_hint: &str,
    format_entry: F,
) -> String
where
    F: Fn(&Message) -> String,
{
    if messages.is_empty() {
        return String::new();
    }

    let entries: Vec<String> = messages.iter().map(&format_entry).collect();
    let total_len: usize = entries
        .iter()
        .map(String::len)
        .fold(0usize, usize::saturating_add)
        .saturating_add(
            separator
                .len()
                .saturating_mul(entries.len().saturating_sub(1)),
        );

    // Phase 1: fast path — entire supplied slice fits verbatim.
    if total_len <= max_bytes {
        return entries.join(separator);
    }

    // Phase 2: walk backward from the newest message in the supplied slice to retain a contiguous
    // tail. Index 0 cannot fit without exceeding `max_bytes` since Phase 1 already exceeded it.
    let mut kept_rev: Vec<&str> = Vec::new();
    let mut suffix_bytes: usize = 0;

    for i in (1..entries.len()).rev() {
        let entry = &entries[i];
        let next_suffix_bytes = if kept_rev.is_empty() {
            entry.len()
        } else {
            suffix_bytes
                .saturating_add(separator.len())
                .saturating_add(entry.len())
        };
        let notice = omission_notice(i, read_hint);
        let candidate_total = notice
            .len()
            .saturating_add(separator.len())
            .saturating_add(next_suffix_bytes);
        if candidate_total <= max_bytes {
            kept_rev.push(entry.as_str());
            suffix_bytes = next_suffix_bytes;
        } else {
            break;
        }
    }

    if !kept_rev.is_empty() {
        kept_rev.reverse();
        let omitted = entries.len() - kept_rev.len();
        let notice = omission_notice(omitted, read_hint);
        let mut out = String::with_capacity(notice.len() + separator.len() + suffix_bytes);
        out.push_str(&notice);
        for entry in kept_rev {
            out.push_str(separator);
            out.push_str(entry);
        }
        return out;
    }

    // Phase 3: even the newest message in the supplied slice (plus any omission notice) exceeds
    // `max_bytes`. Truncate the newest message cleanly on a UTF-8 boundary.
    let last = messages.last().expect("messages is non-empty");
    let newest_entry = entries.last().expect("entries is non-empty");
    let trunc_note = format!(
        "\n\n[... truncated oversized message #{}; run `{read_hint}` to inspect full message ...]",
        last.id
    );

    if messages.len() == 1 {
        return truncate_utf8_with_notice(newest_entry, max_bytes, &trunc_note);
    }

    let notice = omission_notice(messages.len() - 1, read_hint);
    let prefix = format!("{notice}{separator}");
    if prefix.len() >= max_bytes {
        return notice[..floor_char_boundary(&notice, max_bytes)].to_string();
    }
    let remaining = max_bytes - prefix.len();
    let truncated_newest = truncate_utf8_with_notice(newest_entry, remaining, &trunc_note);
    let mut out = String::with_capacity(prefix.len() + truncated_newest.len());
    out.push_str(&prefix);
    out.push_str(&truncated_newest);
    out
}

/// One unread-channel prompt entry; attachments (with resolved image paths) go in the header.
fn channel_entry(m: &Message, repo_root: &Path) -> String {
    let atts = crate::board::format_attachments_inline(&m.attachments, repo_root);
    format!(
        "[#{}] {}{atts}: {}",
        m.id,
        crate::board::format_author_code(&m.author),
        m.body
    )
}

/// Formats multi-channel unread blocks within `max_bytes` using water-filling fair allocation so
/// one verbose channel cannot starve smaller channels.
fn format_bounded_channel_blocks(
    unread_blocks: &[(String, Vec<Message>)],
    max_bytes: usize,
    repo_root: &Path,
) -> String {
    let non_empty: Vec<(&str, &[Message])> = unread_blocks
        .iter()
        .filter(|(_, list)| !list.is_empty())
        .map(|(ch, list)| (ch.as_str(), list.as_slice()))
        .collect();

    if non_empty.is_empty() {
        return String::new();
    }

    const BLOCK_SEP: &str = "\n\n";
    let headers: Vec<String> = non_empty
        .iter()
        .map(|(ch, _)| format!("### #{ch}\n"))
        .collect();
    let headers_and_seps_bytes: usize = headers
        .iter()
        .map(String::len)
        .fold(0usize, usize::saturating_add)
        .saturating_add(
            BLOCK_SEP
                .len()
                .saturating_mul(non_empty.len().saturating_sub(1)),
        );

    // Pathological tiny budget where headers + separators leave no room for message bodies.
    if headers_and_seps_bytes >= max_bytes {
        let notice = "\n\n[... unread channel messages omitted to fit prompt budget; run `ab inbox` to inspect ...]";
        if max_bytes <= notice.len() {
            return notice[..floor_char_boundary(notice, max_bytes)].to_string();
        }
        let full_headers = headers.join(BLOCK_SEP);
        let keep = floor_char_boundary(&full_headers, max_bytes - notice.len());
        let mut out = String::with_capacity(keep + notice.len());
        out.push_str(&full_headers[..keep]);
        out.push_str(notice);
        return out;
    }

    let body_budget = max_bytes - headers_and_seps_bytes;

    // Render every entry exactly once (attachment paths are resolved once per message) so the
    // water-filling length math and the final render always use the same strings.
    let entries: Vec<Vec<String>> = non_empty
        .iter()
        .map(|(_, list)| list.iter().map(|m| channel_entry(m, repo_root)).collect())
        .collect();

    // Precompute full untruncated rendered body length per channel for water-filling allocation.
    let full_lens: Vec<usize> = entries
        .iter()
        .map(|list| {
            let entries_len: usize = list
                .iter()
                .map(String::len)
                .fold(0usize, usize::saturating_add);
            entries_len.saturating_add("\n\n".len().saturating_mul(list.len().saturating_sub(1)))
        })
        .collect();

    let mut order: Vec<usize> = (0..non_empty.len()).collect();
    order.sort_by_key(|&i| full_lens[i]);

    let mut allocs = vec![0usize; non_empty.len()];
    let mut rem = body_budget;
    let mut remaining_channels = non_empty.len();
    for idx in order {
        let fair_share = rem / remaining_channels;
        let alloc = full_lens[idx].min(fair_share);
        allocs[idx] = alloc;
        rem -= alloc;
        remaining_channels -= 1;
    }

    let mut blocks = Vec::with_capacity(non_empty.len());
    for (i, &(ch, list)) in non_empty.iter().enumerate() {
        let read_hint = format!("ab msg read {ch}");
        let rendered_entries = &entries[i];
        let body = format_bounded_messages(list, allocs[i], "\n\n", &read_hint, |m| {
            list.iter()
                .position(|x| std::ptr::eq(x, m))
                .map(|idx| rendered_entries[idx].clone())
                .unwrap_or_else(|| channel_entry(m, repo_root))
        });
        let mut block = String::with_capacity(headers[i].len() + body.len());
        block.push_str(&headers[i]);
        block.push_str(&body);
        blocks.push(block);
    }

    let rendered = blocks.join(BLOCK_SEP);
    debug_assert!(rendered.len() <= max_bytes);
    rendered
}

fn format_cross_channel_section(messages: &[Message]) -> String {
    if messages.is_empty() {
        return String::new();
    }
    let first_ch = messages[0].channel_id.as_str();
    let read_hint = if messages.iter().all(|m| m.channel_id == first_ch) {
        format!("ab msg read {first_ch}")
    } else {
        "ab msg read <channel>".to_string()
    };
    let body = format_bounded_messages(
        messages,
        PROMPT_CROSS_CHANNEL_MAX_BYTES,
        "\n\n---\n\n",
        &read_hint,
        |m| {
            let thread = m
                .thread_id
                .map(|t| format!(" (thread #{t})"))
                .unwrap_or_default();
            format!(
                "[#{}] #{}{} {} ({}):\n{}",
                m.id,
                m.channel_id,
                thread,
                crate::board::format_author_code(&m.author),
                m.created_at,
                m.body
            )
        },
    );
    format!("\n\n## Cross-Channel Mentions / Directives\n{body}")
}

/// The `## Autobuild Setup` prompt section (docs/design/setup.md §3): the selected layout and the
/// absolute main-checkout paths of its primary config, local overrides, skills and guide, each
/// annotated when absent. Every managed agent prompt (Lead, specialists, both Directors and the
/// `ab init` setup agent) carries it so canonical skills never assume a fixed location. A
/// relative root (an explicit relative `AB_REPO_ROOT`) is made absolute against the current
/// directory; an absolute one is kept as spelled.
pub fn format_setup_section(layout: &Layout) -> String {
    use crate::config::layout::is_present;
    let root = layout.repo_root();
    let abs = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(root))
            .unwrap_or_else(|_| root.to_path_buf())
    };
    let layout = Layout::new(abs, layout.kind());
    let note = |path: &Path, absent: &str| {
        if is_present(path) {
            String::new()
        } else {
            format!(" ({absent})")
        }
    };
    let describe = match layout.kind() {
        crate::config::LayoutKind::Personal => {
            "ignored files in the main checkout; edit them there, never copy them into a worktree or commit them"
        }
        crate::config::LayoutKind::Shared => {
            "committed primary config and skills; read them here, edit them in your worktree at the same repo-relative path and commit (`.autobuild/local.toml` stays ignored in the main checkout)"
        }
    };
    let primary = layout.primary_path();
    let local = layout.local_path();
    let skills_dir = layout.skills_dir();
    let guide = layout.guide_path();
    let tickets = layout.tickets_path();
    format!(
        "## Autobuild Setup\n- Layout: `{kind}` — {describe}.\n- Main checkout: `{root}`\n- Primary config: `{primary}`{primary_note}\n- Local overrides: `{local}`{local_note}\n- Skills: `{skills}`{skills_note}\n- Guide: `{guide}`{guide_note}\n- Tickets: `{tickets}`{tickets_note}",
        kind = layout.kind(),
        root = layout.repo_root().display(),
        primary = primary.display(),
        primary_note = note(&primary, "not present; defaults apply"),
        local = local.display(),
        local_note = note(&local, "not present"),
        skills = skills_dir.display(),
        skills_note = note(&skills_dir, "not installed; embedded defaults apply"),
        guide = guide.display(),
        guide_note = note(&guide, "not installed"),
        tickets = tickets.display(),
        tickets_note = note(&tickets, "not installed"),
    )
}

/// [`compose_lead_prompt_with`] for a new-form build whose channel is its slug (ADR 028).
pub fn compose_lead_prompt(
    layout: &Layout,
    build: &Build,
    pinned_summary: Option<&str>,
    unread_messages: &[Message],
    cross_channel_messages: &[Message],
    jobs: &[SpecialistJob],
) -> Result<String> {
    compose_lead_prompt_with(
        layout,
        build,
        &build.slug,
        pinned_summary,
        unread_messages,
        cross_channel_messages,
        jobs,
        None,
        &[],
    )
}

/// [`compose_lead_prompt`] with the optional `## Forge` section (A11, forge.md §2) and the
/// `## Pending Timers` snapshot (`pending_timers`: already filtered and sorted by the caller).
/// `channel_id` is the build's channel ([`crate::board::Board::build_channel`], ADR 028).
#[allow(clippy::too_many_arguments)]
pub fn compose_lead_prompt_with(
    layout: &Layout,
    build: &Build,
    channel_id: &str,
    pinned_summary: Option<&str>,
    unread_messages: &[Message],
    cross_channel_messages: &[Message],
    jobs: &[SpecialistJob],
    forge: Option<&crate::forge::PromptForgeContext>,
    pending_timers: &[Timer],
) -> Result<String> {
    compose_assigned_lead_prompt(
        LeadSource::Checkout(layout),
        build,
        channel_id,
        pinned_summary,
        unread_messages,
        cross_channel_messages,
        jobs,
        forge,
        pending_timers,
        None,
    )
}
pub(crate) fn evidence_prompt(board: &Board, build: &Build) -> String {
    match board.build_evidence(build) {
        Ok(rows) if rows.is_empty() => String::new(),
        Ok(rows) => format!(
            "## Verification by change\n{}",
            rows.iter()
                .map(|v| format!("- {v}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        Err(_) => "Verification evidence unavailable".into(),
    }
}
fn change_prompt(build: &Build, specialist: bool) -> String {
    let mut text = format!("- Completion: {}", build.completion_mode);
    if let Some(summary) = build.coordination_summary() {
        text.push_str(&format!("\n- {summary}"));
        return text;
    }
    text.push_str(&format!(
        "\n- Target branch: `{}` | Build branch: `{}`\n- Worktree: `{}`",
        build.target_branch.as_deref().unwrap_or("—"),
        build.branch.as_deref().unwrap_or("—"),
        build.worktree_path.as_deref().unwrap_or("—")
    ));
    let status = build.verify_status.as_deref().unwrap_or("—");
    let receipt = build.verify_receipt_id.as_deref().unwrap_or("none");
    if specialist {
        text.push_str(&format!(
            "\n- Verify status: `{status}` (receipt: `{receipt}`)"
        ));
    } else {
        text.push_str(&format!(
            "\n- HEAD: `{}` | Verify: `{status}` (sha: `{}`, receipt: `{receipt}`)",
            build.head_sha.as_deref().unwrap_or("unknown"),
            build.verify_sha.as_deref().unwrap_or("none")
        ));
    }
    text
}

pub(crate) enum LeadSource<'a> {
    Checkout(&'a Layout),
    Profile(&'a crate::config::profile::ResolvedProfile),
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn compose_assigned_lead_prompt(
    source: LeadSource<'_>,
    build: &Build,
    channel_id: &str,
    pinned_summary: Option<&str>,
    unread_messages: &[Message],
    cross_channel_messages: &[Message],
    jobs: &[SpecialistJob],
    forge: Option<&crate::forge::PromptForgeContext>,
    pending_timers: &[Timer],
    role: Option<&crate::config::RoleConfig>,
) -> Result<String> {
    let (skill, setup_section, actions) = match source {
        LeadSource::Profile(p) => (
            skills::profile_skill(p, "lead")?,
            format!("Board state: {}", p.state_dir.display()),
            "Coordinate in the ticket channel with `ab msg read` and `ab msg post`.",
        ),
        LeadSource::Checkout(layout) => {
            let skill = match role {
                Some(r) => skills::load_custom_skill(layout, "lead", r)?,
                None => skills::load_skill(layout, "lead")?,
            };
            (
                skill,
                format_setup_section(layout),
                "Take the appropriate next action(s) using `ab` CLI commands (`ab build update`, `ab spawn`, `ab msg post`, `ab msg pin-summary`, `ab timer set`, `ab timer cancel`), then exit cleanly.",
            )
        }
    };
    let forge_section = forge
        .map(|f| f.render_build_section(build))
        .unwrap_or_default();
    let ch = channel_id;

    let pinned_block =
        pinned_summary.unwrap_or("(none yet — use `ab msg pin-summary` after major milestones)");

    let jobs_block = if jobs.is_empty() {
        "(no specialist jobs yet)".to_string()
    } else {
        jobs.iter()
            .rev()
            .take(10)
            .map(|j| {
                let status = if j.status == "interrupted" {
                    format!(
                        "interrupted (resumable — ab spawn {}; --fresh to restart)",
                        j.role
                    )
                } else {
                    j.status.clone()
                };
                let lineage = j
                    .lineage_marker()
                    .map(|m| format!(" {m}"))
                    .unwrap_or_default();
                format!(
                    "- {} role=`{}` status=`{status}` exit={:?}{lineage} instance={} change={}",
                    j.id,
                    j.role,
                    j.exit_code,
                    j.instance_id,
                    j.change_id.as_deref().unwrap_or("none")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let read_hint = format!("ab msg read {ch}");
    let msgs_block = if unread_messages.is_empty() {
        "(no new messages)".to_string()
    } else {
        format_bounded_messages(
            unread_messages,
            PROMPT_MESSAGES_MAX_BYTES,
            "\n\n---\n\n",
            &read_hint,
            |m| {
                let thread = m
                    .thread_id
                    .map(|t| format!(" (thread #{t})"))
                    .unwrap_or_default();
                format!(
                    "[#{}]{} {} ({}):\n{}",
                    m.id,
                    thread,
                    crate::board::format_author_code(&m.author),
                    m.created_at,
                    m.body
                )
            },
        )
    };

    let cross_channel_section = format_cross_channel_section(cross_channel_messages);
    let timers_section = format_pending_timers_section(pending_timers);

    Ok(format!(
        r#"{skill}

---

{setup_section}

## Current Build State
- Build slug: `{slug}` (id: `{id}`)
- Ticket: `{ticket}`
- Channel: `#{ch}`
- Project Lead: `{project_lead}`
{changes}
- Status: `{status}` | Stage: `{stage}`
- Summary: {summary}
- Turns used: {used}/{budget}

{forge_section}## Pinned Rolling Summary
{pinned_block}

## Recent Specialist Jobs
{jobs_block}{timers_section}

## New / Unread Messages in `#{ch}`
{msgs_block}{cross_channel_section}

---

{actions} {TICKET_LINK_REMINDER}
"#,
        project_lead = build.project_lead_instance_id,
        slug = build.slug,
        id = build.id,
        ticket = build.ticket_id.as_deref().unwrap_or("none"),
        changes = change_prompt(build, false),
        status = build.status,
        stage = build.stage,
        summary = build.summary,
        used = build.turns_used,
        budget = build.turns_budget,
    ))
}

/// [`compose_specialist_prompt_config`] for a new-form build whose channel is its slug (ADR 028).
pub fn compose_specialist_prompt(
    layout: &Layout,
    build: &Build,
    job: &SpecialistJob,
    pinned_summary: Option<&str>,
    recent_messages: &[Message],
) -> Result<String> {
    compose_specialist_prompt_config(
        layout,
        build,
        &build.slug,
        job,
        pinned_summary,
        recent_messages,
        &crate::config::Config::default(),
    )
}

/// `channel_id` is the build's channel ([`crate::board::Board::build_channel`], ADR 028).
pub fn compose_specialist_prompt_config(
    layout: &Layout,
    build: &Build,
    channel_id: &str,
    job: &SpecialistJob,
    pinned_summary: Option<&str>,
    recent_messages: &[Message],
    config: &crate::config::Config,
) -> Result<String> {
    let instructions = specialist_instructions(LeadSource::Checkout(layout), job, config)?;
    Ok(specialist_prompt(
        &instructions,
        build,
        channel_id,
        job,
        pinned_summary,
        recent_messages,
    ))
}

pub(crate) fn specialist_instructions(
    source: LeadSource<'_>,
    job: &SpecialistJob,
    config: &crate::config::Config,
) -> Result<String> {
    let layout = match source {
        LeadSource::Profile(p) => {
            return Ok(format!(
                "{}\n\n---\n\nBoard state: {}",
                skills::profile_skill(p, &job.role)?,
                p.state_dir.display()
            ));
        }
        LeadSource::Checkout(layout) => layout,
    };
    let skill = if config.roster.is_none() && skills::is_valid_specialist(&job.role) {
        skills::load_skill(layout, &job.role)?
    } else {
        let role = config
            .custom_specialist(&job.role)
            .with_context(|| format!("custom specialist {} removed or disabled", job.role))?;
        skills::load_custom_skill(layout, &job.role, role)?
    };
    Ok(format!(
        "{skill}\n\n---\n\n{}",
        format_setup_section(layout)
    ))
}
pub(crate) fn specialist_prompt(
    instructions: &str,
    build: &Build,
    channel_id: &str,
    job: &SpecialistJob,
    pinned_summary: Option<&str>,
    recent_messages: &[Message],
) -> String {
    let ch = channel_id;
    let thread_hint = job
        .thread_id
        .map(|t| format!(" --thread {t}"))
        .unwrap_or_default();

    let read_hint = format!("ab msg read {ch}{thread_hint}");
    let context_msgs = if recent_messages.is_empty() {
        "(none)".to_string()
    } else {
        format_bounded_messages(
            recent_messages,
            PROMPT_MESSAGES_MAX_BYTES,
            "\n\n",
            &read_hint,
            |m| {
                format!(
                    "[#{}] {}: {}",
                    m.id,
                    crate::board::format_author_code(&m.author),
                    m.body
                )
            },
        )
    };

    format!(
        r#"{instructions}

## Build Context
- Build slug: `{slug}`
- Channel: `#{ch}` (post your report with `ab msg post {ch}{thread_hint} "..."`)
- Project Lead: `{project_lead}`
{changes}

## Pinned Summary
{pinned}

## Recent Build Messages
{context_msgs}

## Your Assignment (from Build Lead)
{assignment}
"#,
        project_lead = build.project_lead_instance_id,
        slug = build.slug,
        changes = change_prompt(build, true),
        pinned = pinned_summary.unwrap_or("(none)"),
        assignment = job.prompt,
    )
}

const EMPTY_BRIEFING_PLACEHOLDER: &str = "(empty — leave empty during normal build progress; run `ab briefing set` only when user input is needed, a non-obvious, high-signal FYI arises, or a change ships to the base branch)";
const BRIEFING_TRUNCATION_NOTICE: &str = "\n\n[... briefing truncated to fit prompt budget; run `ab briefing show` to inspect full briefing ...]";

fn format_bounded_briefing(current_briefing: Option<&str>, max_bytes: usize) -> String {
    match current_briefing.map(str::trim).filter(|s| !s.is_empty()) {
        None => EMPTY_BRIEFING_PLACEHOLDER
            [..floor_char_boundary(EMPTY_BRIEFING_PLACEHOLDER, max_bytes)]
            .to_string(),
        Some(trimmed) => truncate_utf8_with_notice(trimmed, max_bytes, BRIEFING_TRUNCATION_NOTICE),
    }
}

const READY_TICKETS_PROMPT_MAX_ITEMS: usize = 50;

fn format_ready_tickets_section(ready_tickets: &[Ticket]) -> String {
    if ready_tickets.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = ready_tickets
        .iter()
        .take(READY_TICKETS_PROMPT_MAX_ITEMS)
        .map(|t| format!("- `{}` [target: `{}`] — {}", t.id, t.target_branch, t.title))
        .collect();
    if ready_tickets.len() > READY_TICKETS_PROMPT_MAX_ITEMS {
        let omitted = ready_tickets.len() - READY_TICKETS_PROMPT_MAX_ITEMS;
        lines.push(format!(
            "- (... {omitted} more; run `ab ticket list --status ready` to view all)"
        ));
    }
    format!("\n\n## Ready Tickets (Unstarted)\n{}", lines.join("\n"))
}

/// Formats one `## Active Builds` line for Director prompts, including the linked ticket ID
/// (when present) so the Director can resolve human ticket shorthand like "pause 31".
fn format_active_build_line(b: &Build) -> String {
    let ticket = b
        .ticket_id
        .as_deref()
        .map(|id| format!(" (ticket: `{id}`)"))
        .unwrap_or_default();
    if let Some(summary) = b.coordination_summary() {
        return format!(
            "- `{}`{ticket} [{} | {} | {summary} | {} completion | owner {}] — {}",
            b.slug, b.status, b.stage, b.completion_mode, b.project_lead_instance_id, b.summary
        );
    }
    let pr = match (b.pr_number, b.pr_state.as_deref()) {
        (Some(n), Some(st)) => format!(" PR #{n} [{st}]"),
        (Some(n), None) => format!(" PR #{n}"),
        _ => String::new(),
    };
    let pr = match b.pr_url.as_deref() {
        Some(url) if !pr.is_empty() => format!("{pr} `{url}`"),
        Some(url) => format!(" PR `{url}`"),
        None => pr,
    };
    format!(
        "- `{}`{ticket}{pr} [status={}, stage={}, verify={}, turns={}/{}] — {}",
        b.slug,
        b.status,
        b.stage,
        b.verify_status.as_deref().unwrap_or("—"),
        b.turns_used,
        b.turns_budget,
        b.summary
    )
}

pub fn compose_reactive_director_prompt(
    layout: &Layout,
    builds: &[Build],
    ready_tickets: &[Ticket],
    current_briefing: Option<&str>,
    unread_blocks: &[(String, Vec<Message>)],
    cross_channel_messages: &[Message],
    health_check: Option<&str>,
) -> Result<String> {
    compose_reactive_director_prompt_with(
        layout,
        builds,
        ready_tickets,
        current_briefing,
        unread_blocks,
        cross_channel_messages,
        health_check,
        None,
        &[],
        None,
    )
}

/// The Director's `## Display Timezone` section (#1599): the Board's stored zone and the current
/// local time, so the Director can quote user-facing times in the user's zone.
pub fn format_display_timezone_section(
    dt: &crate::timezone::DisplayTimezone,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    format!(
        "## Display Timezone\nThe user's display timezone is `{}` ({}). Current local time: {} — {}. Quote times to the user in this zone; keep `ab` inputs and Board times in UTC.",
        dt.tz.name(),
        dt.source.as_str(),
        crate::timezone::local_time_line(dt.tz, now),
        now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

/// The Director's `## Restart Ready` section (ADR 021 §4): shown while a newer `ab` is on disk
/// or a restart request is pending; `None` otherwise.
pub fn format_restart_section(
    rt: Option<&crate::board::restart::SupervisorRuntime>,
    req: Option<&crate::board::restart::RestartRequest>,
) -> Option<String> {
    let ready = rt.and_then(|rt| rt.restart_ready().map(|v| (rt.running_version.as_str(), v)));
    if ready.is_none() && req.is_none() {
        return None;
    }
    let mut out = String::from("## Restart Ready\n");
    if let Some((running, on_disk)) = ready {
        out.push_str(&format!(
            "`ab up` is running {running}, and {on_disk} is installed on disk. Follow your skill's restart guidance (e.g. `ab restart --reason \"upgraded to {on_disk}\"` once quiet).\n"
        ));
    }
    if let Some(req) = req {
        out.push_str(&format!(
            "A {} restart is already pending (requested by `{}`: {}); do not request another.\n",
            req.mode, req.requested_by, req.reason
        ));
    }
    out.truncate(out.trim_end().len());
    Some(out)
}

/// Max repo-wide plus per-build entries listed in `## Active Runner Overrides`.
pub const ACTIVE_OVERRIDES_PROMPT_MAX_ITEMS: usize = 20;

/// The reactive Director's `## Active Runner Overrides` section (ADR 009 amendment 2026-12-21):
/// active repo-wide rows (including pending system failover and legacy no-expiry rows), active
/// per-build rows, and any Director fallback hold, plus a reminder to clear them early. `None`
/// when nothing is active. Every line is whitespace-collapsed so free text cannot add headings.
pub fn format_active_runner_overrides_section(
    repo: &[crate::board::RunnerOverride],
    builds: &[crate::board::BuildRunnerOverride],
    hold: Option<&crate::runner_overrides::DirectorFallbackHold>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    project_runner_overrides_section(repo, builds, hold, now, "director")
}

pub(crate) fn project_runner_overrides_section(
    repo: &[crate::board::RunnerOverride],
    builds: &[crate::board::BuildRunnerOverride],
    hold: Option<&crate::runner_overrides::DirectorFallbackHold>,
    now: chrono::DateTime<chrono::Utc>,
    project_lead: &str,
) -> Option<String> {
    use crate::board::collapse_whitespace;
    use crate::runner_overrides::{
        format_build_override_line, format_hold_line, format_override_line,
    };
    if repo.is_empty() && builds.is_empty() && hold.is_none() {
        return None;
    }
    let entries: Vec<String> = repo
        .iter()
        .map(|o| format!("repo {}", format_override_line(o, now)))
        .chain(
            builds
                .iter()
                .map(|o| format!("build {}", format_build_override_line(o, now))),
        )
        .collect();
    let mut lines: Vec<String> = entries
        .iter()
        .take(ACTIVE_OVERRIDES_PROMPT_MAX_ITEMS)
        .map(|e| format!("- {}", collapse_whitespace(e)))
        .collect();
    if entries.len() > ACTIVE_OVERRIDES_PROMPT_MAX_ITEMS {
        let omitted = entries.len() - ACTIVE_OVERRIDES_PROMPT_MAX_ITEMS;
        lines.push(format!("- (... {omitted} more; run `ab runner list`)"));
    }
    if let Some(h) = hold {
        lines.push(format!(
            "- {} — lift early with `ab runner clear {project_lead}`",
            collapse_whitespace(&format_hold_line(h, now))
        ));
    }
    Some(format!(
        "## Active Runner Overrides\n{}\n\nThese shadow `autobuild.toml` / `.autobuild/local.toml` until they expire. Clear any you no longer need early with `ab runner clear <scope>` (or `ab runner clear --build <slug> <scope>`); put permanent role/model changes in config.",
        lines.join("\n")
    ))
}

/// The interactive Director's `- Display timezone:` Live Session Context bullet (#1599).
pub fn format_display_timezone_bullet(
    dt: &crate::timezone::DisplayTimezone,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    format!(
        "- Display timezone: `{}` ({}); current local time {} — quote user-facing times in this zone, keep `ab` inputs in UTC",
        dt.tz.name(),
        dt.source.as_str(),
        crate::timezone::local_time_line(dt.tz, now),
    )
}

/// [`compose_reactive_director_prompt`] with the optional `## Forge` section (A11), the
/// `## Pending Timers` snapshot (`pending_timers`: already filtered and sorted by the caller), and
/// the pre-rendered `## Display Timezone` section (placed after `## Autobuild Setup`, before
/// `## Active Builds`).
#[allow(clippy::too_many_arguments)]
pub fn compose_reactive_director_prompt_with(
    layout: &Layout,
    builds: &[Build],
    ready_tickets: &[Ticket],
    current_briefing: Option<&str>,
    unread_blocks: &[(String, Vec<Message>)],
    cross_channel_messages: &[Message],
    health_check: Option<&str>,
    forge: Option<&crate::forge::PromptForgeContext>,
    pending_timers: &[Timer],
    display_timezone: Option<&str>,
) -> Result<String> {
    compose_project_prompt(
        layout,
        builds,
        ready_tickets,
        current_briefing,
        unread_blocks,
        cross_channel_messages,
        health_check,
        forge,
        pending_timers,
        display_timezone,
        None,
    )
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn compose_project_prompt(
    layout: &Layout,
    builds: &[Build],
    ready_tickets: &[Ticket],
    current_briefing: Option<&str>,
    unread_blocks: &[(String, Vec<Message>)],
    cross_channel_messages: &[Message],
    health_check: Option<&str>,
    forge: Option<&crate::forge::PromptForgeContext>,
    pending_timers: &[Timer],
    display_timezone: Option<&str>,
    custom: Option<(&str, &crate::config::RoleConfig)>,
) -> Result<String> {
    let repo_root = layout.repo_root();
    let skill = match custom {
        Some((name, role)) => skills::load_custom_skill(layout, name, role)?,
        None => skills::load_skill(layout, "director")?,
    };
    let setup_section = format_setup_section(layout);
    let display_timezone_section = display_timezone
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("{s}\n\n"))
        .unwrap_or_default();
    let forge_section = forge
        .map(|f| format!("\n{}", f.render_section().trim_end()))
        .unwrap_or_default();
    let builds_block = if builds.is_empty() {
        "(no active builds)".to_string()
    } else {
        builds
            .iter()
            .map(format_active_build_line)
            .collect::<Vec<_>>()
            .join("\n")
    };

    let ready_tickets_section = format_ready_tickets_section(ready_tickets);
    // `## Health Check` (ADR 016 §2) goes right after Ready Tickets when a health wake was claimed.
    let health_check_section = health_check
        .map(|s| format!("\n\n{}", s.trim()))
        .unwrap_or_default();
    let briefing_block = format_bounded_briefing(current_briefing, PROMPT_BRIEFING_MAX_BYTES);
    let msgs = format_bounded_channel_blocks(unread_blocks, PROMPT_MESSAGES_MAX_BYTES, repo_root);
    let msgs_rendered = if msgs.is_empty() {
        "(no unread messages)".to_string()
    } else {
        msgs
    };
    let cross_channel_section = format_cross_channel_section(cross_channel_messages);
    let timers_section = format_pending_timers_section(pending_timers);

    let briefing_instructions = if custom.is_some() {
        "With the briefing grant, maintain only your assigned channels using `ab briefing set --channel <name>`. Only the intake responder maintains `#general`."
    } else {
        "Maintain the `#general` Briefing via `ab briefing set` for `NEEDS YOUR INPUT` items, non-obvious, high-signal `FYI`s not already visible in the Builds pane (such as autonomous decisions like merge holds, budget top-ups, or restarts; non-obvious risks, regressions, or scope discoveries; or surprising completion caveats), and a rolling 24-hour `RECENTLY SHIPPED` bullet-point changelog (newest first, one `time:`-prefixed bullet per change landed on the base branch, with a ticket link when ticket-backed; drop bullets older than 24 hours). Do NOT repeat basic ongoing build status (active builds, stages, or turn counts) in `FYI`, and put routine landed changes in `RECENTLY SHIPPED`, not `FYI`; omit `FYI` by default when builds are progressing normally, and clear with `ab briefing set --clear` only when `NEEDS YOUR INPUT`, `FYI`, and `RECENTLY SHIPPED` are all empty. Only call `ab briefing set` when the Briefing content actually changes — do not rewrite the Briefing if its content is unchanged."
    };
    Ok(format!(
        "{skill}\n\n---\n\n{setup_section}\n\n{display_timezone_section}## Active Builds\n{builds_block}{ready_tickets_section}{health_check_section}{forge_section}{timers_section}\n\n## Current Briefing\n{briefing_block}\n\n## Unread Messages\n{msgs_rendered}{cross_channel_section}\n\n---\n\nRespond to pending requests using `ab` CLI commands (`ab build start`, `ab build abort`, `ab merge approve`, `ab msg post`, `ab briefing set`, `ab build budget`, `ab timer set`, `ab timer cancel`), then exit cleanly. {briefing_instructions} {TICKET_LINK_REMINDER}\n"
    ))
}

const PENDING_TIMERS_PROMPT_MAX_ITEMS: usize = 20;
const PENDING_TIMER_NOTE_MAX_CHARS: usize = 200;

/// `## Pending Timers` prompt section (empty when there are none). `timers` arrive already
/// filtered (pending, Scheduled, this actor's target) and sorted by `fire_at`.
pub fn format_pending_timers_section(timers: &[Timer]) -> String {
    if timers.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = timers
        .iter()
        .take(PENDING_TIMERS_PROMPT_MAX_ITEMS)
        .map(|t| {
            let note = crate::board::collapse_whitespace(&t.note);
            let note = if note.chars().count() > PENDING_TIMER_NOTE_MAX_CHARS {
                let mut cut: String = note.chars().take(PENDING_TIMER_NOTE_MAX_CHARS).collect();
                cut.push('…');
                cut
            } else {
                note
            };
            format!(
                "- `{}` fires `{}` in `#{}` — {note}",
                t.id, t.fire_at, t.channel_id
            )
        })
        .collect();
    if timers.len() > PENDING_TIMERS_PROMPT_MAX_ITEMS {
        let omitted = timers.len() - PENDING_TIMERS_PROMPT_MAX_ITEMS;
        lines.push(format!("- (... {omitted} more; run `ab timer list`)"));
    }
    format!(
        "\n\n## Pending Timers\n{}\n\nCancel any timer your turn supersedes (e.g. the user already replied) with `ab timer cancel <id>`.",
        lines.join("\n")
    )
}

/// Prompt-footer reminder for coordinators to emit clickable internal ticket links.
const TICKET_LINK_REMINDER: &str = "Format ticket references as `[<id>](ticket:<id>)` (e.g. `[PROJ-123](ticket:PROJ-123)`) so they are clickable in the TUI.";

fn truncate_tail(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let skip = count - max_chars;
    let tail: String = s.chars().skip(skip).collect();
    format!("...{tail}")
}

#[cfg(test)]
mod lifecycle_tests;

pub mod direct_messages;
pub use direct_messages::{
    DmPromptContext, direct_messages_refresh_section, format_direct_messages_section,
};

pub mod chat_agent;
pub use chat_agent::{
    CHAT_HISTORY_READ_LIMIT, ChatPromptInput, chat_resume_candidate, compose_chat_agent_prompt,
    compose_chat_agent_resume_prompt,
};

pub mod custom_role;
pub use custom_role::{
    CustomRolePromptInput, ResponderChannelContext, compose_custom_role_prompt,
    custom_channels_and_roles_section, custom_role_refresh_sections,
};

/// Sorted discovery shared by fresh and resumed Build Lead turns.
pub fn custom_specialists_section(config: &crate::config::Config) -> String {
    let mut section = String::new();
    for (name, role) in &config.roles {
        if config.custom_specialist(name).is_none() {
            continue;
        }
        if section.is_empty() {
            section.push_str("## Custom Specialists\n");
        }
        section.push_str(&format!(
            "- {} ({}): {}\n",
            name,
            if role.write_access.unwrap_or(false) {
                "write-access"
            } else {
                "read-only"
            },
            role.description.as_deref().unwrap_or("")
        ));
    }
    section
}

pub fn format_mechanical_upgrades(
    rows: &[crate::board::mechanical_upgrade::MechanicalUpgradePr],
) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let mut text = String::from("## Mechanical upgrade PRs");
    for p in rows {
        text.push_str(&format!(
            "\n- {} {} {}",
            p.version,
            p.branch,
            crate::forge::ForgeText(p.pr_url.as_deref().unwrap_or(""))
        ));
    }
    Some(text)
}

#[derive(Debug)]
pub(crate) struct HomeUnavailable;
impl std::fmt::Display for HomeUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("pinned home or turn unavailable before launch")
    }
}
impl std::error::Error for HomeUnavailable {}

pub(crate) fn profile_messages(channel: &str, messages: &[Message], state: &Path) -> String {
    let mut body = format!("\n## #{channel}\n");
    for m in messages {
        let attachments = m
            .attachments
            .iter()
            .map(|a| a.label_in_state(state))
            .collect::<Vec<_>>();
        body.push_str(&format!(
            "[#{}] {} {}: {}\n",
            m.id,
            m.author,
            attachments.join(" "),
            m.body
        ));
    }
    truncate_utf8_with_notice(
        &body,
        PROMPT_MESSAGES_MAX_BYTES,
        &format!("\nRead more with ab msg read {channel}"),
    )
}
pub(crate) fn profile_guidance(text: &str) -> String {
    text.lines()
        .filter(|line| !line.contains("ab msg pin-summary"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(root: &Path) -> Layout {
        Layout::new(root.to_path_buf(), crate::config::LayoutKind::Shared)
    }

    fn assert_command(runner: &ResolvedRoleRunner, prompt: &str, program: &str, args: &[&str]) {
        let command = build_headless_command(runner, prompt).unwrap();
        assert_eq!(command.get_program(), program);
        assert_eq!(command.get_args().collect::<Vec<_>>(), args);
    }

    #[test]
    fn headless_argv_matrix() {
        let cases = [
            (
                None,
                vec![],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                ],
            ),
            (
                Some("test-model"),
                vec![],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--model",
                    "test-model",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-m",
                    "test-model",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--model",
                    "test-model",
                ],
            ),
            (
                None,
                vec!["--extra", "two words"],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--extra",
                    "two words",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "--extra",
                    "two words",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--extra",
                    "two words",
                ],
            ),
            (
                Some("test-model"),
                vec!["--extra", "two words"],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--model",
                    "test-model",
                    "--extra",
                    "two words",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-m",
                    "test-model",
                    "--extra",
                    "two words",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--model",
                    "test-model",
                    "--extra",
                    "two words",
                ],
            ),
        ];
        for (model, args, claude, codex, agy) in cases {
            for prompt in [
                "hello world",
                "--apparent-option",
                "",
                "line one\n\"quoted\" 'text' λ=✓",
            ] {
                for (adapter, expected) in [("claude", &claude), ("codex", &codex), ("agy", &agy)] {
                    let runner = ResolvedRoleRunner {
                        runner: adapter.into(),
                        model: model.map(str::to_owned),
                        args: args.iter().map(|s| (*s).to_owned()).collect(),
                    };
                    let bound = format!("-p={prompt}");
                    let mut expected = expected.clone();
                    if adapter == "agy" {
                        expected.push(&bound);
                    }
                    assert_command(&runner, prompt, adapter, &expected);
                }
            }
        }
    }

    #[test]
    fn claude_headless_argv_respects_output_format_overrides() {
        const UUID: &str = "11111111-2222-4333-8444-555555555555";
        let modes: [(LaunchMode, [&str; 2]); 2] = [
            (
                LaunchMode::Fresh {
                    preassigned_session_id: Some(UUID.into()),
                },
                ["--session-id", UUID],
            ),
            (
                LaunchMode::Resume {
                    session_id: "sess-1".into(),
                    from_turn_id: "trn_prev".into(),
                },
                ["--resume", "sess-1"],
            ),
        ];
        // (runner.args, default flags expected after `-p --dangerously-skip-permissions`,
        // expected `--verbose` occurrences)
        let cases: [(&[&str], &[&str], usize); 5] = [
            (&[], &["--output-format", "stream-json", "--verbose"], 1),
            (&["--output-format", "text"], &[], 0),
            (&["--output-format=json"], &[], 0),
            (&["--verbose"], &["--output-format", "stream-json"], 1),
            (&["--output-format", "stream-json", "--verbose"], &[], 1),
        ];
        for (mode, session) in &modes {
            for (args, defaults, verbose_count) in cases {
                let runner = ResolvedRoleRunner {
                    runner: "claude".into(),
                    model: Some("opus".into()),
                    args: args.iter().map(|s| (*s).to_owned()).collect(),
                };
                let command = build_headless_command_for(&runner, "prompt", mode).unwrap();
                assert_eq!(command.get_program(), "claude");
                let got: Vec<String> = command
                    .get_args()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                let mut expected = vec!["-p", "--dangerously-skip-permissions"];
                expected.extend_from_slice(defaults);
                expected.extend_from_slice(session);
                expected.extend_from_slice(&["--model", "opus"]);
                expected.extend_from_slice(args);
                assert_eq!(got, expected, "args {args:?}, mode {session:?}");
                assert_eq!(
                    got.iter().filter(|a| *a == "--verbose").count(),
                    verbose_count,
                    "args {args:?}"
                );
            }
        }
    }

    #[test]
    fn shell_and_exec_runner_commands_keep_raw_payloads() {
        let rr = |runner: &str, args: &[&str]| ResolvedRoleRunner {
            runner: runner.into(),
            model: Some("ignored-for-shell".into()),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
        };
        for (spec, payload) in [
            ("sh:", "echo hi"),
            ("sh:", "  echo hi; exit 3 "),
            ("sh+resume:", "printf 'ab-session-id: x\\n'"),
        ] {
            assert_command(
                &rr(&format!("{spec}{payload}"), &["--forwarded", "two words"]),
                "prompt",
                "sh",
                &["-lc", payload, "sh", "--forwarded", "two words"],
            );
            assert_command(
                &rr(&format!("{spec}{payload}"), &[]),
                "prompt",
                "sh",
                &["-lc", payload, "sh"],
            );
        }
        for spec in ["cmd:", "cmd+resume:"] {
            assert_command(
                &rr(&format!("{spec}/bin/echo two"), &["--a", "b c"]),
                "prompt",
                "/bin/echo two",
                &["--a", "b c"],
            );
        }
        for bad in ["sh:", "cmd+resume: ", "bogus"] {
            assert!(build_headless_command(&rr(bad, &[]), "p").is_err(), "{bad}");
        }
    }

    #[test]
    fn interactive_director_command_supports_only_native_clis() {
        let rr = |runner: &str| ResolvedRoleRunner {
            runner: runner.into(),
            model: Some("m1".into()),
            args: vec!["--x".into()],
        };
        let argv = |c: &Command| {
            (
                c.get_program().to_owned(),
                c.get_args().map(|a| a.to_owned()).collect::<Vec<_>>(),
            )
        };
        let cases: [(&str, &[&str]); 3] = [
            ("claude", &["--model", "m1", "--x", "hi"]),
            ("codex", &["-m", "m1", "--x", "hi"]),
            ("agy", &["--model", "m1", "--x", "-i", "hi"]),
        ];
        for (name, args) in cases {
            let (prog, got) = argv(&interactive_director_command(&rr(name), "hi").unwrap());
            assert_eq!(prog, name);
            // The interactive Director never gets headless `-p` / stream-json flags.
            for headless_only in ["-p", "--output-format", "stream-json"] {
                assert!(
                    !got.iter().any(|a| a == headless_only),
                    "{name}: {got:?} has {headless_only}"
                );
            }
            assert_eq!(
                got,
                args.iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>()
            );
        }
        for bad in [
            "sh:x",
            "cmd:/bin/true",
            "sh+resume:x",
            "cmd+resume:/bin/true",
            "bogus",
            "sh:",
        ] {
            let err = interactive_director_command(&rr(bad), "hi").unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "unsupported interactive director runner `{bad}` (expected `claude`, `codex`, or `agy`)"
                )
            );
        }
    }

    #[test]
    fn only_exact_agy_receives_eof_instead_of_piped_prompt() {
        let prompt = "--prompt\n\"quoted\" λ=✓";
        for adapter in [
            "agy",
            "claude",
            "codex",
            "sh:cat",
            "cmd:/bin/cat",
            "agy-extra",
        ] {
            // A per-command transport probe avoids changing global PATH or environment.
            let mut child = Command::new("sh")
                .args(["-c", "cat"])
                .stdin(headless_stdin(adapter))
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            assert_eq!(child.stdin.is_none(), adapter == "agy", "{adapter}");
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(prompt.as_bytes()).unwrap();
                stdin.flush().unwrap();
            }
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{adapter}");
            let expected = if adapter == "agy" { "" } else { prompt };
            assert_eq!(output.stdout, expected.as_bytes(), "{adapter}");
        }
    }

    #[test]
    fn script_adapter_dispatch() {
        let mut runner = ResolvedRoleRunner {
            runner: "sh:cat -- -".into(),
            model: Some("ignored".into()),
            args: vec!["--configured".into(), "two words".into()],
        };
        assert_command(
            &runner,
            "prompt",
            "sh",
            &["-lc", "cat -- -", "sh", "--configured", "two words"],
        );
        runner.runner = "cmd:/some/program".into();
        assert_command(
            &runner,
            "prompt",
            "/some/program",
            &["--configured", "two words"],
        );
    }

    #[test]
    fn run_headless_turn_rejects_overflowing_timeout_before_spawn() {
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("spawned.marker");
        let req = TurnRequest {
            turn_id: "trn_overflow".into(),
            actor: "lead:test".into(),
            role: "lead".into(),
            build_slug: Some("test".into()),
            build_branch: Some("ab/test".into()),
            target_branch: Some("main-v2".into()),
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: "hello".into(),
            runner: ResolvedRoleRunner {
                runner: format!("sh:touch {}", marker.display()),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: u64::MAX,
            override_scope: None,
            process_registry: None,
        };

        let err = run_headless_turn(&req).unwrap_err();
        assert!(
            err.to_string().contains("timeout_seconds out of range"),
            "unexpected error: {err:#}"
        );
        assert!(
            !marker.exists(),
            "runner child must not be spawned when timeout overflows monotonic clock"
        );
        let log_path = artifacts_dir(tmp.path()).join("runs/trn_overflow.log");
        assert!(
            !log_path.exists(),
            "transcript file must not be created when timeout validation fails before spawn"
        );
    }

    struct FlagGuard(PathBuf);
    impl Drop for FlagGuard {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, "release\n");
        }
    }

    fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        pred()
    }

    #[test]
    fn run_headless_turn_flushes_no_newline_chunks_before_child_exit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ready = tmp.path().join("stage1.ready");
        let proceed = tmp.path().join("proceed.flag");
        let _guard = FlagGuard(proceed.clone());

        let script = format!(
            "printf 'partial-out'; printf 'partial-err' >&2; : > '{}'; while [ ! -f '{}' ]; do sleep 0.02; done; printf -- '-done\\n'; printf -- '-done\\n' >&2",
            ready.display(),
            proceed.display()
        );
        let req = TurnRequest {
            turn_id: "trn_chunk_live".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: Some("test".into()),
            build_branch: Some("ab/test".into()),
            target_branch: Some("main-v2".into()),
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: format!("sh:{script}"),
                model: Some("test-model".into()),
                args: Vec::new(),
            },
            timeout_seconds: 15,
            override_scope: None,
            process_registry: None,
        };

        let log_path = artifacts_dir(tmp.path()).join("runs/trn_chunk_live.log");
        let handle = thread::spawn(move || run_headless_turn(&req));

        assert!(
            wait_until(Duration::from_secs(5), || ready.exists()),
            "child never reached stage1.ready"
        );

        // Poll transcript with bounded deadline (child write != reader flush).
        assert!(
            wait_until(Duration::from_secs(5), || {
                fs::read_to_string(&log_path)
                    .map(|s| {
                        s.contains("format: v2\n")
                            && s.contains("model: test-model\n")
                            && s.contains("=== STREAM ===\n")
                            && s.contains("out+ partial-out\n")
                            && s.contains("err+ partial-err\n")
                    })
                    .unwrap_or(false)
            }),
            "expected partial no-newline chunks on disk before child release; got: {:?}",
            fs::read_to_string(&log_path)
        );

        // Offset reader must defer incomplete stdout/stderr events until newline arrives.
        let (ev_mid, off_mid) =
            crate::stream::read_transcript_events_from_offset(&log_path, "sh:test", 0).unwrap();
        assert!(
            ev_mid.is_empty(),
            "incomplete partial chunks should not emit structured events before newline: {ev_mid:?}"
        );
        assert!(off_mid > 0);

        // Release child and verify completion.
        fs::write(&proceed, "go\n").unwrap();
        let out = handle.join().unwrap().unwrap();
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
        assert_eq!(out.tail_excerpt, "partial-out-done");

        let (ev_final, _) =
            crate::stream::read_transcript_events_from_offset(&log_path, "sh:test", off_mid)
                .unwrap();
        assert!(ev_final.contains(&crate::stream::TurnStreamEvent::Raw {
            text: "partial-out-done".to_string()
        }));
        assert!(ev_final.contains(&crate::stream::TurnStreamEvent::Stderr {
            text: "partial-err-done".to_string()
        }));

        let raw = fs::read_to_string(&log_path).unwrap();
        assert!(raw.contains("=== FOOTER ===\nexit_code: 0 timed_out=false"));
    }

    #[test]
    fn run_headless_turn_large_prompt_delivery_and_non_reading_timeout() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. 256 KiB prompt delivered intact to `wc -c`.
        let prompt_256k = "a".repeat(256 * 1024);
        let req_ok = TurnRequest {
            turn_id: "trn_prompt_256k".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: prompt_256k.clone(),
            runner: ResolvedRoleRunner {
                runner: "sh:wc -c".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 15,
            override_scope: None,
            process_registry: None,
        };
        let out_ok = run_headless_turn(&req_ok).unwrap();
        assert_eq!(out_ok.exit_code, 0);
        assert_eq!(out_ok.tail_excerpt.trim(), prompt_256k.len().to_string());

        // 2. 512 KiB prompt (> pipe capacity) with child that never reads stdin still hits hard timeout.
        let prompt_512k = "b".repeat(512 * 1024);
        let req_to = TurnRequest {
            turn_id: "trn_prompt_512k_to".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: prompt_512k,
            runner: ResolvedRoleRunner {
                runner: "sh:exec sleep 30".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 1,
            override_scope: None,
            process_registry: None,
        };
        let start = Instant::now();
        let out_to = run_headless_turn(&req_to).unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "timeout took too long: {elapsed:?}"
        );
        assert!(out_to.timed_out);
        assert_eq!(out_to.exit_code, 124);

        let log_path = artifacts_dir(tmp.path()).join(&out_to.transcript_rel_path);
        let raw = fs::read_to_string(&log_path).unwrap();
        assert!(raw.contains("=== FOOTER ===\nexit_code: 124 timed_out=true"));
    }

    struct FailingWriter {
        remaining_ok_writes: usize,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.remaining_ok_writes > 0 {
                self.remaining_ok_writes -= 1;
                Ok(buf.len())
            } else {
                Err(std::io::Error::other("simulated disk full"))
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn run_headless_turn_propagates_transcript_write_errors_and_kills_child() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Child emits > 128 KiB (larger than OS pipe buffer) to verify reader drains pipe
        // on write failure while supervision kills child without deadlock.
        let req = TurnRequest {
            turn_id: "trn_fail_writer".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: "sh:head -c 262144 /dev/zero | tr '\\0' 'x'; echo; exec sleep 30".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 30,
            override_scope: None,
            process_registry: None,
        };
        let mut cmd = build_headless_command(&req.runner, &req.prompt).unwrap();
        cmd.current_dir(&req.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = Instant::now();
        let deadline = started + Duration::from_secs(req.timeout_seconds);

        // Allow 1 write (the header) then fail on first stream chunk write.
        let writer = FailingWriter {
            remaining_ok_writes: 1,
        };
        let err = run_headless_turn_with_writer(
            &req,
            cmd,
            started,
            deadline,
            "runs/trn_fail_writer.log".into(),
            writer,
        )
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "writer failure did not abort promptly: {:?}",
            started.elapsed()
        );
        assert!(
            err.to_string().contains("simulated disk full"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn run_headless_turn_stderr_fallback_excerpt_and_spawn_error_footer() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Stderr-only fallback for tail_excerpt.
        let req_err = TurnRequest {
            turn_id: "trn_stderr_only".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: "sh:echo 'only stderr here' >&2".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 10,
            override_scope: None,
            process_registry: None,
        };
        let out_err = run_headless_turn(&req_err).unwrap();
        assert_eq!(out_err.exit_code, 0);
        assert_eq!(out_err.tail_excerpt, "only stderr here");

        // Spawn error writes diagnostic footer cleanly.
        let req_spawn = TurnRequest {
            turn_id: "trn_bad_spawn".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: "cmd:/nonexistent/autobuild-missing-binary-xyz".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 10,
            override_scope: None,
            process_registry: None,
        };
        let err = run_headless_turn(&req_spawn).unwrap_err();
        assert!(err.to_string().contains("failed to spawn runner"));
        let log_path = artifacts_dir(tmp.path()).join("runs/trn_bad_spawn.log");
        let raw = fs::read_to_string(&log_path).unwrap();
        assert!(raw.contains("=== STREAM ===\n=== FOOTER ===\nspawn_error:"));
    }

    fn sample_build() -> Build {
        Build {
            repository_id: None,
            completion_mode: "automatic".into(),
            change_count: 1,
            project_lead_instance_id: "director".into(),
            id: "bld_test123".into(),
            slug: "demo".into(),
            ticket_id: Some("T-5".into()),
            target_branch: Some("main-v2".into()),
            branch: Some("ab/demo".into()),
            worktree_path: Some("/tmp/demo".into()),
            status: "active".into(),
            stage: "coding".into(),
            summary: "Working".into(),
            head_sha: Some("deadbeef".into()),
            verify_receipt_id: None,
            verify_sha: None,
            verify_status: Some("none".into()),
            blocked_reason: None,
            turns_used: 1,
            turns_budget: 10,
            merge_approved_by: None,
            merge_approved_sha: None,
            merge_approved_at: None,
            pr_url: None,
            pr_number: None,
            pr_state: None,
            pr_head_sha: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn sample_message(
        id: i64,
        channel_id: &str,
        thread_id: Option<i64>,
        author: &str,
        body: &str,
    ) -> Message {
        Message {
            author_instance_id: None,
            id,
            channel_id: channel_id.into(),
            thread_id,
            author: author.into(),
            body: body.into(),
            mentions: Vec::new(),
            attachments: Vec::new(),
            created_at: "2026-01-02T03:04:05Z".into(),
        }
    }

    #[test]
    fn channel_blocks_include_resolved_image_paths_within_budget() {
        let repo = tempfile::TempDir::new().unwrap();
        let dir = repo.path().join(".autobuild/artifacts/attachments");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("x.png"), b"\x89PNG").unwrap();
        let canon_root = fs::canonicalize(repo.path()).unwrap();

        let mut msg = sample_message(7, "general", None, "user", "see this");
        msg.attachments = vec![
            crate::board::Attachment {
                kind: "image".into(),
                reference: "attachments/x.png".into(),
            },
            crate::board::Attachment {
                kind: "image".into(),
                reference: "../../etc/passwd".into(),
            },
        ];
        let blocks = vec![("general".to_string(), vec![msg.clone()])];
        let out = format_bounded_channel_blocks(&blocks, PROMPT_MESSAGES_MAX_BYTES, repo.path());
        let expected_path = canon_root.join(".autobuild/artifacts/attachments/x.png");
        assert!(
            out.contains(&format!(
                "[#7] `user` [image: {}] [image:../../etc/passwd (unresolved)]: see this",
                expected_path.display()
            )),
            "{out}"
        );

        // Large attachment headers (many attachments) still respect every budget.
        let mut heavy = msg.clone();
        heavy.attachments = (0..200)
            .map(|_| crate::board::Attachment {
                kind: "image".into(),
                reference: "attachments/x.png".into(),
            })
            .collect();
        let many: Vec<(String, Vec<Message>)> = (0..3)
            .map(|i| {
                let ch = format!("ch-é-{i}");
                let mut m = heavy.clone();
                m.id = i + 10;
                m.channel_id = ch.clone();
                (ch, vec![m, msg.clone()])
            })
            .collect();
        for cap in [
            0usize,
            1,
            40,
            200,
            1_000,
            10_000,
            40_000,
            PROMPT_MESSAGES_MAX_BYTES,
        ] {
            let rendered = format_bounded_channel_blocks(&many, cap, repo.path());
            assert!(rendered.len() <= cap, "cap={cap}: len={}", rendered.len());
        }
    }

    #[test]
    fn compose_lead_prompt_renders_cross_channel_section_only_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build = sample_build();

        let without =
            compose_lead_prompt(&shared(tmp.path()), &build, None, &[], &[], &[]).unwrap();
        assert!(!without.contains("## Cross-Channel Mentions / Directives"));

        let cross = vec![
            sample_message(
                42,
                "merges",
                Some(10),
                "director",
                "@lead:demo please rebase onto main-v2",
            ),
            sample_message(43, "escalations", None, "user", "@lead:demo priority check"),
        ];
        let with =
            compose_lead_prompt(&shared(tmp.path()), &build, None, &[], &cross, &[]).unwrap();
        assert!(with.contains("## Cross-Channel Mentions / Directives"));
        assert!(with.contains(
            "[#42] #merges (thread #10) `director` (2026-01-02T03:04:05Z):\n@lead:demo please rebase onto main-v2"
        ));
        assert!(with.contains(
            "[#43] #escalations `user` (2026-01-02T03:04:05Z):\n@lead:demo priority check"
        ));
        assert!(with.contains("\n\n---\n\n[#43]"));
        for prompt in [&without, &with] {
            assert!(prompt.ends_with(&format!("then exit cleanly. {TICKET_LINK_REMINDER}\n")));
        }
    }

    #[test]
    fn compose_reactive_director_prompt_renders_cross_channel_section_only_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let builds = vec![sample_build()];
        let unread_blocks = vec![(
            "merges".to_string(),
            vec![sample_message(
                11,
                "merges",
                None,
                "lead:demo",
                "ready to merge",
            )],
        )];

        let without = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &[],
            None,
            &unread_blocks,
            &[],
            None,
        )
        .unwrap();
        assert!(!without.contains("## Cross-Channel Mentions / Directives"));

        let cross = vec![sample_message(
            55,
            "demo",
            Some(9),
            "lead:demo",
            "@director need approval on scope",
        )];
        let with = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &[],
            None,
            &unread_blocks,
            &cross,
            None,
        )
        .unwrap();
        assert!(with.contains("## Cross-Channel Mentions / Directives"));
        assert!(with.contains(
            "[#55] #demo (thread #9) `lead:demo` (2026-01-02T03:04:05Z):\n@director need approval on scope"
        ));
        assert!(
            !with.contains("\n\n\n## Cross-Channel Mentions / Directives"),
            "spacing before cross-channel section should not contain excess blank lines:\n{with}"
        );
        for prompt in [&without, &with] {
            assert!(prompt.ends_with(&format!("content is unchanged. {TICKET_LINK_REMINDER}\n")));
        }
    }

    fn sample_job(role: &str, thread_id: Option<i64>, prompt: &str) -> SpecialistJob {
        SpecialistJob {
            instance_id: String::new(),
            change_id: None,
            id: "job_test123456".into(),
            build_id: "bld_test123".into(),
            role: role.into(),
            thread_id,
            prompt: prompt.into(),
            write_access: true,
            status: "running".into(),
            exit_code: None,
            transcript_path: None,
            result_summary: None,
            created_at: "2026-01-02T03:04:05Z".into(),
            started_at: Some("2026-01-02T03:04:06Z".into()),
            ended_at: None,
            ..Default::default()
        }
    }

    fn extract_between<'a>(haystack: &'a str, start_marker: &str, end_marker: &str) -> &'a str {
        let start = haystack
            .find(start_marker)
            .unwrap_or_else(|| panic!("missing start marker {start_marker:?}"))
            + start_marker.len();
        let rest = &haystack[start..];
        let end = rest
            .find(end_marker)
            .unwrap_or_else(|| panic!("missing end marker {end_marker:?}"));
        &rest[..end]
    }

    #[test]
    fn bounded_messages_keeps_newest_in_chronological_order_and_omits_older() {
        // 25 messages * ~9 KiB each (~225 KiB total) -> keeps newest contiguous suffix within
        // the supplied slice in chronological order and omits older messages with exact count.
        let msgs: Vec<Message> = (1..=25)
            .map(|id| {
                let body = format!("MSG-{id:02}-START {} MSG-{id:02}-END", "x".repeat(9 * 1024));
                sample_message(id, "demo", None, "planner:demo", &body)
            })
            .collect();

        let rendered = format_bounded_messages(
            &msgs,
            PROMPT_MESSAGES_MAX_BYTES,
            "\n\n",
            "ab msg read demo",
            |m| format!("[#{}] `{}`: {}", m.id, m.author, m.body),
        );

        assert!(
            rendered.len() <= PROMPT_MESSAGES_MAX_BYTES,
            "rendered len {} exceeded cap {}",
            rendered.len(),
            PROMPT_MESSAGES_MAX_BYTES
        );
        assert!(rendered.contains("older message(s) omitted to fit prompt budget"));
        assert!(rendered.contains("`ab msg read demo`"));
        assert!(
            !rendered.contains("MSG-01-START"),
            "oldest message should be omitted"
        );
        // 3 * ~9.2 KiB = ~27.6 KiB fits with notice; 4 * ~9.2 KiB = ~36.8 KiB does not.
        assert!(rendered.contains("22 older message(s) omitted"));
        let pos_23 = rendered.find("[#23] `planner:demo`: MSG-23-START").unwrap();
        let pos_24 = rendered.find("[#24] `planner:demo`: MSG-24-START").unwrap();
        let pos_25 = rendered.find("[#25] `planner:demo`: MSG-25-START").unwrap();
        assert!(pos_23 < pos_24 && pos_24 < pos_25);
        assert!(rendered.contains("MSG-25-END"));

        // Oversized middle message (#1 small, #2 50 KiB, #3 small) stops at #2 rather than
        // creating an unannounced gap between #1 and #3.
        let gap_msgs = vec![
            sample_message(1, "demo", None, "lead:demo", "small-first"),
            sample_message(2, "demo", None, "planner:demo", &"y".repeat(50 * 1024)),
            sample_message(3, "demo", None, "coder:demo", "small-last"),
        ];
        let gap_rendered = format_bounded_messages(
            &gap_msgs,
            PROMPT_MESSAGES_MAX_BYTES,
            "\n\n",
            "ab msg read demo",
            |m| format!("[#{}] `{}`: {}", m.id, m.author, m.body),
        );
        assert!(gap_rendered.len() <= PROMPT_MESSAGES_MAX_BYTES);
        assert!(gap_rendered.contains("2 older message(s) omitted"));
        assert!(!gap_rendered.contains("small-first"));
        assert!(gap_rendered.contains("[#3] `coder:demo`: small-last"));
    }

    #[test]
    fn bounded_messages_truncates_single_oversized_utf8_message_safely() {
        // Repeat a mix of 2-, 3-, and 4-byte UTF-8 characters ("éλ✓🚀" = 12 bytes) across >64 KiB
        // and test multiple byte offsets so multi-byte code points straddle exact cutoffs.
        let pattern = "éλ✓🚀";
        let body = pattern.repeat(6000); // 72,000 bytes
        let msg = sample_message(77, "demo", None, "planner:demo", &body);

        for delta in 0..16 {
            let cap = PROMPT_MESSAGES_MAX_BYTES - delta;
            let rendered = format_bounded_messages(
                std::slice::from_ref(&msg),
                cap,
                "\n\n",
                "ab msg read demo",
                |m| format!("[#{}] `{}`: {}", m.id, m.author, m.body),
            );
            assert!(
                rendered.len() <= cap,
                "delta={delta}: len {} > cap {cap}",
                rendered.len()
            );
            assert!(
                rendered.starts_with("[#77] `planner:demo`: "),
                "header must be preserved"
            );
            assert!(
                !rendered.contains("older message(s) omitted"),
                "single message must not claim older messages were omitted"
            );
            assert!(rendered.contains("truncated oversized message #77"));
            assert!(rendered.contains("`ab msg read demo`"));
        }
    }

    #[test]
    fn bounded_messages_handles_omission_notice_pushover_and_oversized_newest_with_older() {
        // Case A: omission-notice budget pushover: [M1 (1 KiB), M2 (32 KiB - 10 B)].
        // M2 alone is under 32 KiB, but omission_notice(1) + separator + M2 exceeds 32 KiB.
        let m1 = sample_message(1, "demo", None, "lead:demo", &"a".repeat(1024));
        let header_prefix = "[#2] `coder:demo`: ";
        let m2_body = "b".repeat(PROMPT_MESSAGES_MAX_BYTES - 10 - header_prefix.len());
        let m2 = sample_message(2, "demo", None, "coder:demo", &m2_body);

        let rendered_a = format_bounded_messages(
            &[m1.clone(), m2],
            PROMPT_MESSAGES_MAX_BYTES,
            "\n\n",
            "ab msg read demo",
            |m| format!("[#{}] `{}`: {}", m.id, m.author, m.body),
        );
        assert!(rendered_a.len() <= PROMPT_MESSAGES_MAX_BYTES);
        assert!(rendered_a.contains("1 older message(s) omitted"));
        assert!(rendered_a.contains("[#2] `coder:demo`: "));
        assert!(rendered_a.contains("truncated oversized message #2"));
        assert!(rendered_a.contains("`ab msg read demo`"));

        // Case B: [small, small, 80 KiB].
        let m2_small = sample_message(2, "demo", None, "lead:demo", "small-2");
        let m3_huge = sample_message(3, "demo", None, "planner:demo", &"λ".repeat(30_000));
        let rendered_b = format_bounded_messages(
            &[m1, m2_small, m3_huge],
            PROMPT_MESSAGES_MAX_BYTES,
            "\n\n",
            "ab msg read demo",
            |m| format!("[#{}] `{}`: {}", m.id, m.author, m.body),
        );
        assert!(rendered_b.len() <= PROMPT_MESSAGES_MAX_BYTES);
        assert!(rendered_b.contains("2 older message(s) omitted"));
        assert!(rendered_b.contains("[#3] `planner:demo`: "));
        assert!(rendered_b.contains("truncated oversized message #3"));
    }

    #[test]
    fn bounded_messages_exact_threshold_has_no_notice() {
        let prefix1 = "[#1] `lead:demo`: ";
        let prefix2 = "[#2] `coder:demo`: ";
        let sep = "\n\n";
        let half = (PROMPT_MESSAGES_MAX_BYTES - prefix1.len() - prefix2.len() - sep.len()) / 2;
        let rem = PROMPT_MESSAGES_MAX_BYTES - prefix1.len() - prefix2.len() - sep.len() - half;

        let m1 = sample_message(1, "demo", None, "lead:demo", &"a".repeat(half));
        let m2 = sample_message(2, "demo", None, "coder:demo", &"b".repeat(rem));
        let exact = format_bounded_messages(
            &[m1.clone(), m2],
            PROMPT_MESSAGES_MAX_BYTES,
            sep,
            "ab msg read demo",
            |m| format!("[#{}] `{}`: {}", m.id, m.author, m.body),
        );
        assert_eq!(exact.len(), PROMPT_MESSAGES_MAX_BYTES);
        assert!(!exact.contains("omitted"));
        assert!(!exact.contains("truncated"));

        // +1 byte triggers bounding while staying <= PROMPT_MESSAGES_MAX_BYTES.
        let m2_over = sample_message(2, "demo", None, "coder:demo", &"b".repeat(rem + 1));
        let over = format_bounded_messages(
            &[m1, m2_over],
            PROMPT_MESSAGES_MAX_BYTES,
            sep,
            "ab msg read demo",
            |m| format!("[#{}] `{}`: {}", m.id, m.author, m.body),
        );
        assert!(over.len() <= PROMPT_MESSAGES_MAX_BYTES);
        assert!(over.contains("1 older message(s) omitted"));
        assert!(over.contains("[#2] `coder:demo`: "));
    }

    #[test]
    fn bounded_helpers_handle_tiny_budgets_many_channels_and_utf8_headers() {
        let single = vec![sample_message(
            1,
            "ch-λ-🚀",
            None,
            "planner",
            &"🚀λé".repeat(500),
        )];
        let multi = vec![
            sample_message(1, "ch-λ-🚀", None, "planner", "first"),
            sample_message(2, "ch-λ-🚀", None, "coder", &"🚀λé".repeat(500)),
        ];

        // Sweep zero and tiny budgets (including values smaller than notices and exact boundaries).
        for cap in [0usize, 1, 2, 3, 4, 5, 16, 40, 80, 110, 140, 200] {
            let r_single =
                format_bounded_messages(&single, cap, "\n\n", "ab msg read ch-λ-🚀", |m| {
                    format!("[#{}] `{}`: {}", m.id, m.author, m.body)
                });
            assert!(
                r_single.len() <= cap,
                "single cap={cap}: len={}",
                r_single.len()
            );

            let r_multi =
                format_bounded_messages(&multi, cap, "\n\n", "ab msg read ch-λ-🚀", |m| {
                    format!("[#{}] `{}`: {}", m.id, m.author, m.body)
                });
            assert!(
                r_multi.len() <= cap,
                "multi cap={cap}: len={}",
                r_multi.len()
            );

            let r_empty_blocks = format_bounded_channel_blocks(&[], cap, Path::new("/nonexistent"));
            assert!(r_empty_blocks.is_empty());
        }

        // Many channels with multi-byte UTF-8 names where headers alone exceed or nearly match cap,
        // and where water-filling produces tiny per-channel allocations smaller than notices.
        let many_blocks: Vec<(String, Vec<Message>)> = (1..=30)
            .map(|i| {
                let ch = format!("ch-λ-🚀-é-{i:02}");
                let msg = sample_message(i, &ch, None, "lead", &"payload-✓-".repeat(400));
                (ch, vec![msg])
            })
            .collect();

        let headers_total: usize = many_blocks
            .iter()
            .map(|(ch, _)| format!("### #{ch}\n").len())
            .sum::<usize>()
            + "\n\n".len() * (many_blocks.len() - 1);

        for cap in [
            0usize,
            1,
            3,
            15,
            50,
            120,
            headers_total.saturating_sub(5),
            headers_total,
            headers_total + 1,
            headers_total + 15,
            headers_total + 30,
            headers_total + 600,
        ] {
            let rendered =
                format_bounded_channel_blocks(&many_blocks, cap, Path::new("/nonexistent"));
            assert!(
                rendered.len() <= cap,
                "many_blocks cap={cap} (headers_total={headers_total}): rendered len={}",
                rendered.len()
            );
        }

        // Ordinary budget retains actionable per-channel `ab msg read <ch>` notices.
        let normal = format_bounded_channel_blocks(
            &many_blocks,
            PROMPT_MESSAGES_MAX_BYTES,
            Path::new("/nonexistent"),
        );
        assert!(normal.len() <= PROMPT_MESSAGES_MAX_BYTES);
        assert!(normal.contains("ab msg read ch-λ-🚀-é-01"));
        assert!(normal.contains("ab msg read ch-λ-🚀-é-30"));
    }

    #[test]
    fn prompts_mark_external_agent_authors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ext = sample_message(7, "demo", None, "external:antigravity", "ctx");
        let bare = sample_message(8, "demo", None, "external", "more");
        let human = sample_message(9, "demo", None, "user", "go");
        let msgs = vec![ext.clone(), bare.clone(), human.clone()];
        let named = "[#7] `external:antigravity` [external agent]";
        let unnamed = "[#8] `external` [external agent]";
        let check = |label: &str, out: &str, named: &str, unnamed: &str, human: &str| {
            assert!(out.contains(named), "{label}: {out}");
            assert!(out.contains(unnamed), "{label}: {out}");
            assert!(out.contains(human), "{label}: {out}");
            assert!(
                !out.contains(&format!("{human} [external agent]")),
                "{label}: {out}"
            );
        };

        // Director unread blocks.
        let blocks = vec![("general".to_string(), msgs.clone())];
        let out = format_bounded_channel_blocks(&blocks, PROMPT_MESSAGES_MAX_BYTES, tmp.path());
        check("channel_entry", &out, named, unnamed, "[#9] `user`");

        // Cross-channel section.
        let out = format_cross_channel_section(&msgs);
        check(
            "cross-channel",
            &out,
            "[#7] #demo `external:antigravity` [external agent]",
            "[#8] #demo `external` [external agent]",
            "[#9] #demo `user`",
        );

        // Lead unread block and cross-channel section.
        let build = sample_build();
        let lead = compose_lead_prompt_with(
            &shared(tmp.path()),
            &build,
            &build.slug,
            None,
            &msgs,
            &[],
            &[],
            None,
            &[],
        )
        .unwrap();
        check("lead", &lead, named, unnamed, "[#9] `user`");

        // Specialist recent messages.
        let job = sample_job("coder", None, "work");
        let spec =
            compose_specialist_prompt(&shared(tmp.path()), &build, &job, None, &msgs).unwrap();
        check(
            "specialist",
            &spec,
            "[#7] `external:antigravity` [external agent]: ctx",
            "[#8] `external` [external agent]: more",
            "[#9] `user`: go",
        );
    }

    #[test]
    fn compose_specialist_prompt_bounds_large_history_and_preserves_required_sections() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build = sample_build();
        let assignment = "FULL-ASSIGNMENT-START ".to_string()
            + &"implement-carefully ".repeat(500)
            + "FULL-ASSIGNMENT-END";
        let job = sample_job("coder", Some(7), &assignment);
        let pinned = "PINNED-SUMMARY-EXACT-MARKER: Plan #230 approved.";

        let recent: Vec<Message> = (1..=25)
            .map(|id| {
                let body = format!("HIST-{id:02} {}", "éλ✓".repeat(3000));
                sample_message(id, "demo", Some(7), "planner:demo", &body)
            })
            .collect();

        let prompt =
            compose_specialist_prompt(&shared(tmp.path()), &build, &job, Some(pinned), &recent)
                .unwrap();

        let skill = skills::load_skill(&shared(tmp.path()), "coder").unwrap();
        assert!(
            prompt.starts_with(&skill),
            "full role skill must be preserved"
        );
        assert!(prompt.contains("- Build slug: `demo`"));
        assert!(prompt.contains("- Worktree: `/tmp/demo`"));
        assert!(prompt.contains(pinned), "pinned summary must be preserved");
        assert!(
            prompt.contains(&assignment),
            "specialist assignment must be preserved verbatim"
        );

        let recent_section = extract_between(
            &prompt,
            "## Recent Build Messages\n",
            "\n\n## Your Assignment (from Build Lead)\n",
        );
        assert!(
            recent_section.len() <= PROMPT_MESSAGES_MAX_BYTES,
            "recent section len {} > {}",
            recent_section.len(),
            PROMPT_MESSAGES_MAX_BYTES
        );
        assert!(recent_section.contains("ab msg read demo --thread 7"));
        assert!(recent_section.contains("HIST-25"));
        assert!(!recent_section.contains("HIST-01"));
    }

    /// ADR 028: prompts name the build's channel as stored, so a legacy `build-<slug>`
    /// channel keeps its name in every `#…` and `ab msg …` hint.
    #[test]
    fn prompts_use_the_supplied_build_channel_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build = sample_build();
        let job = sample_job("coder", Some(3), "do it");
        let spec = compose_specialist_prompt_config(
            &shared(tmp.path()),
            &build,
            "build-demo",
            &job,
            None,
            &[],
            &crate::config::Config::default(),
        )
        .unwrap();
        assert!(spec.contains("- Channel: `#build-demo` (post your report with `ab msg post build-demo --thread 3 \"...\"`)"), "{spec}");
        let lead = compose_lead_prompt_with(
            &shared(tmp.path()),
            &build,
            "build-demo",
            None,
            &[],
            &[],
            &[],
            None,
            &[],
        )
        .unwrap();
        assert!(lead.contains("- Channel: `#build-demo`"), "{lead}");
        assert!(
            lead.contains("## New / Unread Messages in `#build-demo`"),
            "{lead}"
        );
        let fresh = compose_lead_prompt(&shared(tmp.path()), &build, None, &[], &[], &[]).unwrap();
        assert!(fresh.contains("- Channel: `#demo`"), "{fresh}");
    }

    #[test]
    fn compose_lead_prompt_bounds_unread_and_cross_channel_messages() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build = sample_build();
        let pinned = "LEAD-PINNED-SUMMARY-MARKER";
        let jobs = vec![sample_job("planner", None, "plan")];

        let unread: Vec<Message> = (1..=15)
            .map(|id| {
                let body = format!("UNREAD-{id:02} {}", "u".repeat(8 * 1024));
                sample_message(id, "demo", None, "coder:demo", &body)
            })
            .collect();

        // Cross-channel messages from multiple channels -> generic `ab msg read <channel>` hint.
        let cross_multi: Vec<Message> = (100..=105)
            .map(|id| {
                let ch = if id % 2 == 0 { "merges" } else { "escalations" };
                let body = format!("CROSS-{id} {}", "c".repeat(6 * 1024));
                sample_message(id, ch, None, "director", &body)
            })
            .collect();

        let prompt = compose_lead_prompt(
            &shared(tmp.path()),
            &build,
            Some(pinned),
            &unread,
            &cross_multi,
            &jobs,
        )
        .unwrap();

        let skill = skills::load_skill(&shared(tmp.path()), "lead").unwrap();
        assert!(prompt.starts_with(&skill));
        assert!(prompt.contains("## Current Build State"));
        assert!(prompt.contains(pinned));
        assert!(prompt.contains("- job_test123456 role=`planner`"));

        let unread_section = extract_between(
            &prompt,
            "## New / Unread Messages in `#demo`\n",
            "\n\n## Cross-Channel Mentions / Directives\n",
        );
        assert!(unread_section.len() <= PROMPT_MESSAGES_MAX_BYTES);
        assert!(unread_section.contains("ab msg read demo"));
        assert!(unread_section.contains("UNREAD-15"));
        assert!(!unread_section.contains("UNREAD-01"));

        let cross_section = extract_between(
            &prompt,
            "## Cross-Channel Mentions / Directives\n",
            "\n\n---\n\nTake the appropriate next action(s)",
        );
        assert!(cross_section.len() <= PROMPT_CROSS_CHANNEL_MAX_BYTES);
        assert!(cross_section.contains("ab msg read <channel>"));
        assert!(cross_section.contains("CROSS-105"));
        assert!(!cross_section.contains("CROSS-100"));

        // Single-channel cross-channel messages -> specific `ab msg read merges` hint.
        let cross_single: Vec<Message> = (200..=205)
            .map(|id| {
                sample_message(
                    id,
                    "merges",
                    None,
                    "director",
                    &format!("MERGE-{id} {}", "m".repeat(6 * 1024)),
                )
            })
            .collect();
        let prompt_single = compose_lead_prompt(
            &shared(tmp.path()),
            &build,
            Some(pinned),
            &[],
            &cross_single,
            &jobs,
        )
        .unwrap();
        let cross_single_section = extract_between(
            &prompt_single,
            "## Cross-Channel Mentions / Directives\n",
            "\n\n---\n\nTake the appropriate next action(s)",
        );
        assert!(cross_single_section.len() <= PROMPT_CROSS_CHANNEL_MAX_BYTES);
        assert!(cross_single_section.contains("ab msg read merges"));
    }

    #[test]
    fn compose_reactive_director_prompt_fairly_bounds_multi_channel_unread() {
        let tmp = tempfile::TempDir::new().unwrap();
        let builds = vec![sample_build()];

        let noisy_general: Vec<Message> = (1..=12)
            .map(|id| {
                sample_message(
                    id,
                    "general",
                    None,
                    "user",
                    &format!("GEN-{id:02} {}", "g".repeat(9 * 1024)),
                )
            })
            .collect();
        let merges_body = format!("MERGE-REQ {}", "m".repeat(1000));
        let escalations_body = format!("ESC-REQ {}", "e".repeat(1000));
        let unread_blocks = vec![
            ("general".to_string(), noisy_general),
            (
                "merges".to_string(),
                vec![sample_message(
                    50,
                    "merges",
                    None,
                    "lead:demo",
                    &merges_body,
                )],
            ),
            (
                "escalations".to_string(),
                vec![sample_message(
                    51,
                    "escalations",
                    None,
                    "lead:demo",
                    &escalations_body,
                )],
            ),
        ];

        let prompt = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &[],
            None,
            &unread_blocks,
            &[],
            None,
        )
        .unwrap();

        let skill = skills::load_skill(&shared(tmp.path()), "director").unwrap();
        assert!(prompt.starts_with(&skill));
        assert!(prompt.contains("- `demo` (ticket: `T-5`) [status=active, stage=coding"));

        let unread_section = extract_between(
            &prompt,
            "## Unread Messages\n",
            "\n\n---\n\nRespond to pending requests",
        );
        assert!(
            unread_section.len() <= PROMPT_MESSAGES_MAX_BYTES,
            "unread_section len {} > {}",
            unread_section.len(),
            PROMPT_MESSAGES_MAX_BYTES
        );
        assert!(
            unread_section.contains(&merges_body),
            "#merges must be preserved 100% verbatim"
        );
        assert!(
            unread_section.contains(&escalations_body),
            "#escalations must be preserved 100% verbatim"
        );
        assert!(unread_section.contains("ab msg read general"));
        assert!(unread_section.contains("GEN-12"));
        assert!(!unread_section.contains("GEN-01"));
    }

    #[test]
    fn compose_reactive_director_prompt_injects_and_bounds_current_briefing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let builds = vec![sample_build()];
        let unread_blocks = vec![(
            "general".to_string(),
            vec![sample_message(1, "general", None, "user", "status?")],
        )];

        // Empty (`None`) and whitespace-only briefings render the placeholder between
        // `## Active Builds` and `## Unread Messages`, plus the no-churn closing reminder.
        for empty in [None, Some("   \n\t  ")] {
            let prompt = compose_reactive_director_prompt(
                &shared(tmp.path()),
                &builds,
                &[],
                empty,
                &unread_blocks,
                &[],
                None,
            )
            .unwrap();
            let active_idx = prompt.find("## Active Builds\n").unwrap();
            let briefing_idx = prompt.find("## Current Briefing\n").unwrap();
            let unread_idx = prompt.find("## Unread Messages\n").unwrap();
            assert!(active_idx < briefing_idx && briefing_idx < unread_idx);

            let briefing_section =
                extract_between(&prompt, "## Current Briefing\n", "\n\n## Unread Messages\n");
            assert_eq!(briefing_section, EMPTY_BRIEFING_PLACEHOLDER);
            assert!(prompt.contains("ab briefing set"));
            assert!(prompt.contains("Do NOT repeat basic ongoing build status"));
            assert!(prompt.contains("non-obvious, high-signal `FYI`s"));
            assert!(prompt.contains("omit `FYI` by default when builds are progressing normally"));
            assert!(prompt.contains("ab briefing set --clear"));
            assert!(prompt.contains("do not rewrite the Briefing if its content is unchanged"));
            assert!(prompt.contains("RECENTLY SHIPPED"));
            assert!(prompt.contains("rolling 24-hour `RECENTLY SHIPPED` bullet-point changelog"));
            assert!(prompt.contains("drop bullets older than 24 hours"));
            assert!(prompt.contains(
                "only when `NEEDS YOUR INPUT`, `FYI`, and `RECENTLY SHIPPED` are all empty"
            ));
            assert!(!prompt.contains("routine merges"));
            assert!(!prompt.contains("neither open `NEEDS YOUR INPUT` items nor"));
        }

        // Tiny max_bytes truncates placeholder cleanly on UTF-8 boundary (contains multi-byte `—`).
        for tiny in [0usize, 1, 7, 8, 9, 10, 12, 13, 14, 15, 20] {
            let bounded = format_bounded_briefing(None, tiny);
            assert!(bounded.len() <= tiny);
        }

        // Populated briefing renders verbatim.
        let populated = "NEEDS YOUR INPUT\n1. auth — pick OAuth vs PAT\n\nFYI\n- Held sibling merges while auth rebases";
        let with_briefing = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &[],
            Some(populated),
            &unread_blocks,
            &[],
            None,
        )
        .unwrap();
        let section = extract_between(
            &with_briefing,
            "## Current Briefing\n",
            "\n\n## Unread Messages\n",
        );
        assert_eq!(section, populated);

        // Oversized multi-byte briefing (> PROMPT_BRIEFING_MAX_BYTES) is safely truncated on UTF-8
        // char boundaries and includes the `ab briefing show` notice.
        let huge_briefing = "• éλ✓🚀 ".repeat(2_500); // > 32 KiB of multi-byte UTF-8
        assert!(huge_briefing.len() > 3 * PROMPT_BRIEFING_MAX_BYTES);
        let bounded_prompt = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &[],
            Some(&huge_briefing),
            &unread_blocks,
            &[],
            None,
        )
        .unwrap();
        let bounded_section = extract_between(
            &bounded_prompt,
            "## Current Briefing\n",
            "\n\n## Unread Messages\n",
        );
        assert!(
            bounded_section.len() <= PROMPT_BRIEFING_MAX_BYTES,
            "bounded_section len {} > {}",
            bounded_section.len(),
            PROMPT_BRIEFING_MAX_BYTES
        );
        assert!(bounded_section.contains("ab briefing show"));
        assert!(bounded_section.starts_with("• éλ✓🚀 "));
    }

    #[test]
    fn prepare_headless_command_agy_inline_vs_prompt_file_threshold() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Use a repo_root containing spaces to verify direct argv passing without shell quoting bugs.
        let repo_root = tmp.path().join("repo with spaces");
        fs::create_dir_all(&repo_root).unwrap();

        let make_req = |turn_id: &str, runner: &str, prompt: String| TurnRequest {
            turn_id: turn_id.into(),
            actor: "coder:demo".into(),
            role: "coder".into(),
            build_slug: Some("demo".into()),
            build_branch: Some("ab/demo".into()),
            target_branch: Some("main-v2".into()),
            workdir: repo_root.join(".autobuild/worktrees/demo"),
            repo_root: repo_root.clone(),
            prompt,
            runner: ResolvedRoleRunner {
                runner: runner.into(),
                model: Some("gemini-test".into()),
                args: vec!["--extra".into(), "two words".into()],
            },
            timeout_seconds: 60,
            override_scope: None,
            process_registry: None,
        };

        // 1. Exact threshold (64 KiB): inline `-p=<prompt>`, zero prompt file created.
        let exact_prompt = "a".repeat(AGY_PROMPT_INLINE_MAX_BYTES);
        let req_exact = make_req("trn_agy_exact", "agy", exact_prompt.clone());
        let cmd_exact = prepare_headless_command(&req_exact).unwrap();
        let args_exact: Vec<String> = cmd_exact
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(cmd_exact.get_program(), "agy");
        assert_eq!(
            args_exact,
            vec![
                "--dangerously-skip-permissions",
                "--output-format",
                "stream-json",
                "--model",
                "gemini-test",
                "--extra",
                "two words",
                &format!("-p={exact_prompt}"),
            ]
        );
        assert!(!turn_prompt_path(&repo_root, "trn_agy_exact").exists());

        // 2. Threshold + 1 byte and 200 KiB: prompt file written verbatim, compact `-p=...` referencing abs path.
        for (turn_id, size) in [
            ("trn_agy_plus1", AGY_PROMPT_INLINE_MAX_BYTES + 1),
            ("trn_agy_200k", 200 * 1024),
        ] {
            let prompt = format!("START-{turn_id}-{}", "λ".repeat(size / 2));
            assert!(prompt.len() > AGY_PROMPT_INLINE_MAX_BYTES);
            let req = make_req(turn_id, "agy", prompt.clone());
            let cmd = prepare_headless_command(&req).unwrap();
            let args: Vec<String> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert_eq!(cmd.get_program(), "agy");
            assert_eq!(
                &args[..7],
                &[
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--model",
                    "gemini-test",
                    "--extra",
                    "two words",
                ]
            );
            let p_arg = &args[7];
            assert!(p_arg.starts_with("-p="));
            assert!(
                p_arg.len() < 1024,
                "compact -p arg should be < 1 KiB, got {}",
                p_arg.len()
            );

            let prompt_path = turn_prompt_path(&repo_root, turn_id);
            let abs_path = std::path::absolute(&prompt_path).unwrap();
            assert!(abs_path.is_absolute());
            assert!(
                p_arg.contains(&abs_path.display().to_string()),
                "compact -p arg must reference absolute prompt path {}: {p_arg}",
                abs_path.display()
            );
            let saved = fs::read_to_string(&abs_path).unwrap();
            assert_eq!(saved, prompt);
        }

        // 3. Non-agy runners (`claude`, `codex`) with 200 KiB prompt: no prompt file created, argv unchanged.
        for (turn_id, runner) in [("trn_claude_200k", "claude"), ("trn_codex_200k", "codex")] {
            let req = make_req(turn_id, runner, "z".repeat(200 * 1024));
            let cmd = prepare_headless_command(&req).unwrap();
            let direct = build_headless_command(&req.runner, &req.prompt).unwrap();
            assert_eq!(cmd.get_program(), direct.get_program());
            assert_eq!(
                cmd.get_args().collect::<Vec<_>>(),
                direct.get_args().collect::<Vec<_>>()
            );
            assert!(!turn_prompt_path(&repo_root, turn_id).exists());
        }

        // 4. Unwritable `.autobuild/artifacts/prompts` (blocked by regular file) fails cleanly
        // before creating any transcript or spawning a child.
        let blocked_root = tmp.path().join("blocked_repo");
        let artifacts = artifacts_dir(&blocked_root);
        fs::create_dir_all(&artifacts).unwrap();
        fs::write(artifacts.join("prompts"), "not a directory").unwrap();
        let req_blocked = TurnRequest {
            turn_id: "trn_blocked_prompts".into(),
            actor: "coder:demo".into(),
            role: "coder".into(),
            build_slug: Some("demo".into()),
            build_branch: Some("ab/demo".into()),
            target_branch: Some("main-v2".into()),
            workdir: blocked_root.clone(),
            repo_root: blocked_root.clone(),
            prompt: "x".repeat(AGY_PROMPT_INLINE_MAX_BYTES + 10),
            runner: ResolvedRoleRunner {
                runner: "agy".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 30,
            override_scope: None,
            process_registry: None,
        };
        let err = run_headless_turn(&req_blocked).unwrap_err();
        assert!(
            err.to_string()
                .contains("failed to create prompt artifacts directory"),
            "unexpected error: {err:#}"
        );
        assert!(
            !artifacts.join("runs/trn_blocked_prompts.log").exists(),
            "transcript must not be created when prompt artifact creation fails"
        );
    }

    #[test]
    fn run_headless_turn_agy_overflowing_timeout_does_not_create_prompt_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let req = TurnRequest {
            turn_id: "trn_agy_overflow".into(),
            actor: "coder:demo".into(),
            role: "coder".into(),
            build_slug: Some("demo".into()),
            build_branch: Some("ab/demo".into()),
            target_branch: Some("main-v2".into()),
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: "x".repeat(200 * 1024),
            runner: ResolvedRoleRunner {
                runner: "agy".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: u64::MAX,
            override_scope: None,
            process_registry: None,
        };

        let err = run_headless_turn(&req).unwrap_err();
        assert!(
            err.to_string().contains("timeout_seconds out of range"),
            "unexpected error: {err:#}"
        );
        assert!(
            !turn_prompt_path(tmp.path(), "trn_agy_overflow").exists(),
            "prompt file must not be created when timeout overflows monotonic clock"
        );
        assert!(
            !artifacts_dir(tmp.path())
                .join("runs/trn_agy_overflow.log")
                .exists(),
            "transcript file must not be created when timeout overflows monotonic clock"
        );
    }

    #[test]
    fn run_headless_turn_executes_prepared_agy_argv_for_200kib_prompt_without_e2big() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo");
        let worktree = repo_root.join(".autobuild/worktrees/demo");
        fs::create_dir_all(&worktree).unwrap();

        let prompt_200k = format!("AGY-200K-START\n{}\nAGY-200K-END", "éλ✓".repeat(30_000));
        assert!(prompt_200k.len() > 200 * 1024);

        let req = TurnRequest {
            turn_id: "trn_agy_exec_200k".into(),
            actor: "coder:demo".into(),
            role: "coder".into(),
            build_slug: Some("demo".into()),
            build_branch: Some("ab/demo".into()),
            target_branch: Some("main-v2".into()),
            workdir: worktree.clone(),
            repo_root: repo_root.clone(),
            prompt: prompt_200k.clone(),
            runner: ResolvedRoleRunner {
                runner: "agy".into(),
                model: Some("gemini-test".into()),
                args: Vec::new(),
            },
            timeout_seconds: 15,
            override_scope: None,
            process_registry: None,
        };

        let prepared = prepare_headless_command(&req).unwrap();
        let prepared_args: Vec<String> = prepared
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        // Fake `agy` script invoked from the build worktree with the exact prepared argv:
        // verifies compact `-p=...`, extracts the absolute prompt file path, and copies the file
        // content to a capture file to prove byte-for-byte fidelity and zero E2BIG.
        let fake_agy = tmp.path().join("fake_agy.sh");
        let captured = tmp.path().join("captured_prompt.md");
        crate::test_support::write_exec(
            &fake_agy,
            format!(
                r#"#!/bin/sh
set -eu
p_arg=""
for arg in "$@"; do
    case "$arg" in
        -p=*) p_arg="${{arg#-p=}}" ;;
    esac
done
if [ -z "$p_arg" ]; then
    echo "missing -p= argument" >&2
    exit 2
fi
prompt_file=$(printf '%s' "$p_arg" | sed -n 's/.*`\([^`]*\)`.*/\1/p')
if [ ! -f "$prompt_file" ]; then
    echo "prompt file missing from worktree cwd $(pwd): $prompt_file" >&2
    exit 3
fi
cp "$prompt_file" '{}'
echo "OK:${{#p_arg}}"
"#,
                captured.display()
            ),
        );

        let mut cmd = Command::new(&fake_agy);
        cmd.args(&prepared_args)
            .current_dir(&worktree)
            .stdin(headless_stdin(&req.runner.runner))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let started = Instant::now();
        let deadline = started + Duration::from_secs(req.timeout_seconds);
        let out = run_headless_turn_with_writer(
            &req,
            cmd,
            started,
            deadline,
            "runs/trn_agy_exec_200k.log".into(),
            Vec::<u8>::new(),
        )
        .unwrap();

        assert_eq!(out.exit_code, 0, "tail: {}", out.tail_excerpt);
        assert!(!out.timed_out);
        assert!(out.tail_excerpt.starts_with("OK:"));
        let captured_bytes = fs::read_to_string(&captured).unwrap();
        assert_eq!(captured_bytes, prompt_200k);
    }

    #[test]
    fn apply_turn_env_sets_overrides_and_clears_build_vars() {
        use std::collections::BTreeMap;
        use std::ffi::OsStr;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo with spaces");
        let workdir = repo_root.join(".autobuild/worktrees/child-1");

        // 1. Build-scoped turn (child build targeting integration branch `ab/parent`) overrides all stale AB_* vars.
        let build_req = TurnRequest {
            turn_id: "trn_child_01".into(),
            actor: "coder:child-1".into(),
            role: "coder".into(),
            build_slug: Some("child-1".into()),
            build_branch: Some("ab/child-1".into()),
            target_branch: Some("ab/parent".into()),
            workdir: workdir.clone(),
            repo_root: repo_root.clone(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: "sh:true".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 15,
            override_scope: None,
            process_registry: None,
        };
        let mut build_cmd = Command::new("sh");
        build_cmd
            .env("AB_ACTOR", "stale-actor")
            .env("AB_ROLE", "stale-role")
            .env("AB_REPO_ROOT", "/stale/repo")
            .env("AB_TURN_ID", "trn_stale")
            .env("AB_BUILD", "stale-build")
            .env("AB_BUILD_BRANCH", "ab/stale")
            .env("AB_TARGET_BRANCH", "stale-target");
        apply_turn_env(&mut build_cmd, &build_req);

        let build_envs: BTreeMap<&OsStr, Option<&OsStr>> = build_cmd.get_envs().collect();
        assert_eq!(
            build_envs.get(OsStr::new("AB_ACTOR")),
            Some(&Some(OsStr::new("coder:child-1")))
        );
        assert_eq!(
            build_envs.get(OsStr::new("AB_ROLE")),
            Some(&Some(OsStr::new("coder")))
        );
        assert_eq!(
            build_envs.get(OsStr::new("AB_REPO_ROOT")),
            Some(&Some(repo_root.as_os_str()))
        );
        assert_eq!(
            build_envs.get(OsStr::new("AB_TURN_ID")),
            Some(&Some(OsStr::new("trn_child_01")))
        );
        assert_eq!(
            build_envs.get(OsStr::new("AB_BUILD")),
            Some(&Some(OsStr::new("child-1")))
        );
        assert_eq!(
            build_envs.get(OsStr::new("AB_BUILD_BRANCH")),
            Some(&Some(OsStr::new("ab/child-1")))
        );
        assert_eq!(
            build_envs.get(OsStr::new("AB_TARGET_BRANCH")),
            Some(&Some(OsStr::new("ab/parent")))
        );
        assert!(matches!(build_envs.get(OsStr::new("PATH")), Some(Some(_))));
        // `ab up` launch details never reach a turn.
        for var in crate::restart::LAUNCH_ENV_VARS {
            assert_eq!(build_envs.get(OsStr::new(var)), Some(&None), "{var}");
        }

        // 2. Repo-scoped headless turn (reactive `director`) overrides core vars and explicitly removes build vars.
        let director_req = TurnRequest {
            turn_id: "trn_director_01".into(),
            actor: "director".into(),
            role: "director".into(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: repo_root.clone(),
            repo_root: repo_root.clone(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: "sh:true".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 15,
            override_scope: None,
            process_registry: None,
        };
        let mut director_cmd = Command::new("sh");
        director_cmd
            .env("AB_ACTOR", "stale-actor")
            .env("AB_ROLE", "stale-role")
            .env("AB_REPO_ROOT", "/stale/repo")
            .env("AB_TURN_ID", "trn_stale")
            .env("AB_BUILD", "stale-build")
            .env("AB_BUILD_BRANCH", "ab/stale")
            .env("AB_TARGET_BRANCH", "stale-target");
        apply_turn_env(&mut director_cmd, &director_req);

        let dir_envs: BTreeMap<&OsStr, Option<&OsStr>> = director_cmd.get_envs().collect();
        assert_eq!(
            dir_envs.get(OsStr::new("AB_ACTOR")),
            Some(&Some(OsStr::new("director")))
        );
        assert_eq!(
            dir_envs.get(OsStr::new("AB_ROLE")),
            Some(&Some(OsStr::new("director")))
        );
        assert_eq!(
            dir_envs.get(OsStr::new("AB_REPO_ROOT")),
            Some(&Some(repo_root.as_os_str()))
        );
        assert_eq!(
            dir_envs.get(OsStr::new("AB_TURN_ID")),
            Some(&Some(OsStr::new("trn_director_01")))
        );
        assert_eq!(dir_envs.get(OsStr::new("AB_BUILD")), Some(&None));
        assert_eq!(dir_envs.get(OsStr::new("AB_BUILD_BRANCH")), Some(&None));
        assert_eq!(dir_envs.get(OsStr::new("AB_TARGET_BRANCH")), Some(&None));

        // 3. Interactive Director sets director identity and explicitly removes build vars + AB_TURN_ID.
        let mut interactive_cmd = Command::new("claude");
        interactive_cmd
            .env("AB_ACTOR", "coder:child-1")
            .env("AB_ROLE", "coder")
            .env("AB_REPO_ROOT", "/stale/repo")
            .env("AB_TURN_ID", "trn_stale")
            .env("AB_BUILD", "child-1")
            .env("AB_BUILD_BRANCH", "ab/child-1")
            .env("AB_TARGET_BRANCH", "ab/parent");
        apply_interactive_director_env(&mut interactive_cmd, &repo_root, &repo_root).unwrap();

        let int_envs: BTreeMap<&OsStr, Option<&OsStr>> = interactive_cmd.get_envs().collect();
        assert_eq!(
            int_envs.get(OsStr::new("AB_ACTOR")),
            Some(&Some(OsStr::new("director")))
        );
        assert_eq!(
            int_envs.get(OsStr::new("AB_ROLE")),
            Some(&Some(OsStr::new("director")))
        );
        assert_eq!(
            int_envs.get(OsStr::new("AB_REPO_ROOT")),
            Some(&Some(repo_root.as_os_str()))
        );
        assert_eq!(int_envs.get(OsStr::new("AB_BUILD")), Some(&None));
        assert_eq!(int_envs.get(OsStr::new("AB_BUILD_BRANCH")), Some(&None));
        assert_eq!(int_envs.get(OsStr::new("AB_TARGET_BRANCH")), Some(&None));
        assert_eq!(int_envs.get(OsStr::new("AB_TURN_ID")), Some(&None));
        assert!(matches!(int_envs.get(OsStr::new("PATH")), Some(Some(_))));
    }

    #[test]
    fn run_headless_turn_passes_build_and_target_branch_env() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_root = tmp.path().to_path_buf();
        let print_env = "printf 'AB_ACTOR=%s\\nAB_ROLE=%s\\nAB_REPO_ROOT=%s\\nAB_TURN_ID=%s\\nAB_BUILD=%s\\nAB_BUILD_BRANCH=%s\\nAB_TARGET_BRANCH=%s\\n' \"${AB_ACTOR-<unset>}\" \"${AB_ROLE-<unset>}\" \"${AB_REPO_ROOT-<unset>}\" \"${AB_TURN_ID-<unset>}\" \"${AB_BUILD-<unset>}\" \"${AB_BUILD_BRANCH-<unset>}\" \"${AB_TARGET_BRANCH-<unset>}\"";

        // 1. Build-scoped child integration turn.
        let build_req = TurnRequest {
            turn_id: "trn_env_child".into(),
            actor: "lead:child-1".into(),
            role: "lead".into(),
            build_slug: Some("child-1".into()),
            build_branch: Some("ab/child-1".into()),
            target_branch: Some("ab/parent".into()),
            workdir: repo_root.clone(),
            repo_root: repo_root.clone(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: format!("sh:{print_env}"),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 15,
            override_scope: None,
            process_registry: None,
        };
        let build_out = run_headless_turn(&build_req).unwrap();
        assert_eq!(build_out.exit_code, 0);
        assert_eq!(
            build_out.tail_excerpt,
            format!(
                "AB_ACTOR=lead:child-1\nAB_ROLE=lead\nAB_REPO_ROOT={}\nAB_TURN_ID=trn_env_child\nAB_BUILD=child-1\nAB_BUILD_BRANCH=ab/child-1\nAB_TARGET_BRANCH=ab/parent",
                repo_root.display()
            )
        );

        // 2. Repo-scoped reactive director turn (build vars explicitly unset even if parent process has them).
        let director_req = TurnRequest {
            turn_id: "trn_env_director".into(),
            actor: "director".into(),
            role: "director".into(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: repo_root.clone(),
            repo_root: repo_root.clone(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: format!("sh:{print_env}"),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 15,
            override_scope: None,
            process_registry: None,
        };
        let director_out = run_headless_turn(&director_req).unwrap();
        assert_eq!(director_out.exit_code, 0);
        assert_eq!(
            director_out.tail_excerpt,
            format!(
                "AB_ACTOR=director\nAB_ROLE=director\nAB_REPO_ROOT={}\nAB_TURN_ID=trn_env_director\nAB_BUILD=<unset>\nAB_BUILD_BRANCH=<unset>\nAB_TARGET_BRANCH=<unset>",
                repo_root.display()
            )
        );
    }

    #[test]
    fn compose_reactive_director_prompt_renders_bounded_ready_tickets_only_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let builds = vec![sample_build()];
        let unread_blocks = vec![(
            "general".to_string(),
            vec![sample_message(1, "general", None, "user", "status?")],
        )];

        let without = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &[],
            None,
            &unread_blocks,
            &[],
            None,
        )
        .unwrap();
        assert!(!without.contains("## Ready Tickets (Unstarted)"));

        let tickets: Vec<Ticket> = (1..=53)
            .map(|i| Ticket {
                id: format!("T-{i}"),
                title: format!("Ticket {i}"),
                body: String::new(),
                status: "ready".to_string(),
                target_branch: "main-v2".to_string(),
                labels: Vec::new(),
                priority: "normal".to_string(),
                assignees: Vec::new(),
                blocked_by: Vec::new(),
                blockers_resolved: true,
                unresolved_blockers: Vec::new(),
                kind: "work".to_string(),
                parent_id: None,
                external_url: None,
                source: "local".to_string(),
                created_at: "2026-01-02T03:04:05Z".to_string(),
                updated_at: "2026-01-02T03:04:05Z".to_string(),
            })
            .collect();
        let with = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &tickets,
            None,
            &unread_blocks,
            &[],
            None,
        )
        .unwrap();
        let active_idx = with.find("## Active Builds\n").unwrap();
        let ready_idx = with.find("## Ready Tickets (Unstarted)\n").unwrap();
        let briefing_idx = with.find("## Current Briefing\n").unwrap();
        assert!(active_idx < ready_idx && ready_idx < briefing_idx);
        assert!(with.contains("- `T-1` [target: `main-v2`] — Ticket 1"));
        assert!(with.contains("- `T-50` [target: `main-v2`] — Ticket 50"));
        assert!(!with.contains("- `T-51`"));
        assert!(with.contains("... 3 more; run `ab ticket list --status ready` to view all"));
        // No claimed health_check wake: no `## Health Check` section (the Director skill text
        // also has a `## Health Check` heading, so match the section's own intro line).
        const SECTION: &str = "## Health Check\nPeriodic health check";
        assert!(!with.contains(SECTION));

        let section = "## Health Check\nPeriodic health check — test\nCapacity: 1 non-terminal builds / 4 (max_concurrent_turns) — room for 3\n";
        let with_hc = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &tickets,
            None,
            &unread_blocks,
            &[],
            Some(section),
        )
        .unwrap();
        let ready_idx = with_hc.find("## Ready Tickets (Unstarted)\n").unwrap();
        let hc_idx = with_hc.find(SECTION).unwrap();
        let briefing_idx = with_hc.find("## Current Briefing\n").unwrap();
        assert!(ready_idx < hc_idx && hc_idx < briefing_idx);
        assert!(with_hc.contains("room for 3\n\n## Current Briefing\n"));
    }

    #[test]
    fn format_active_build_line_includes_ticket_id_only_when_linked() {
        for id in ["T-31", "#42", "ENG-123"] {
            let mut b = sample_build();
            b.ticket_id = Some(id.to_string());
            assert_eq!(
                format_active_build_line(&b),
                format!(
                    "- `demo` (ticket: `{id}`) [status=active, stage=coding, verify=none, turns=1/10] — Working"
                )
            );
        }

        let mut unlinked = sample_build();
        unlinked.ticket_id = None;
        let line = format_active_build_line(&unlinked);
        assert_eq!(
            line,
            "- `demo` [status=active, stage=coding, verify=none, turns=1/10] — Working"
        );
        assert!(!line.contains("(ticket:"));
    }

    #[test]
    fn forge_prompt_section_present_for_remote_providers_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build = sample_build();
        let mut cfg = crate::config::Config::default();
        assert_eq!(
            crate::forge::prompt_context(&cfg),
            None,
            "local ⇒ no section"
        );
        // The SOPs themselves mention `## Forge` / `Linked PR`; check only the generated context.
        let generated = |prompt: &str, marker: &str| -> String {
            prompt
                .split_once(marker)
                .unwrap_or_else(|| panic!("missing {marker}"))
                .1
                .to_string()
        };
        // The generated context starts with `## Autobuild Setup` right after the separator.
        const LEAD_CTX: &str = "\n\n---\n\n## Autobuild Setup\n";
        const DIRECTOR_CTX: &str = "\n\n---\n\n## Autobuild Setup\n";
        let lead = compose_lead_prompt_with(
            &shared(tmp.path()),
            &build,
            &build.slug,
            None,
            &[],
            &[],
            &[],
            None,
            &[],
        )
        .unwrap();
        assert!(!generated(&lead, LEAD_CTX).contains("## Forge"));

        for provider in ["github", "command"] {
            cfg.forge.provider = provider.to_string();
            cfg.forge.github.repo = Some("org/name".to_string());
            let ctx = crate::forge::prompt_context(&cfg).unwrap();
            let lead = compose_lead_prompt_with(
                &shared(tmp.path()),
                &build,
                &build.slug,
                None,
                &[],
                &[],
                &[],
                Some(&ctx),
                &[],
            )
            .unwrap();
            assert!(
                lead.contains(&format!("## Forge\n- Provider: `{provider}` (repo `org/name`) | merge_policy: `director`")),
                "{lead}"
            );
            let director = compose_reactive_director_prompt_with(
                &shared(tmp.path()),
                std::slice::from_ref(&build),
                &[],
                None,
                &[],
                &[],
                None,
                Some(&ctx),
                &[],
                None,
            )
            .unwrap();
            assert!(director.contains("## Forge\n- Provider:"), "{director}");
            assert!(director.contains("## Current Briefing"));
            assert!(
                !generated(&director, DIRECTOR_CTX).contains("Linked PR"),
                "Director gets PR facts on build lines, not in ## Forge"
            );
            // Unlinked build: pointer to the agent-led PR workflow inside the Forge block.
            assert!(
                lead.contains("merge_policy: `director`") && lead.contains(&format!(
                    "\n- Linked PR: none yet — push `{}`, open one with `gh pr create`, record it with `ab build update --pr <url>`",
                    build.branch.as_deref().unwrap_or("—")
                )),
                "{lead}"
            );
            let forge_block = extract_between(&lead, "## Forge\n", "## Pinned Rolling Summary");
            assert!(forge_block.contains("Linked PR: none yet"), "{forge_block}");
            assert!(forge_block.ends_with("\n\n"), "{forge_block:?}");
        }

        // Linked build: number, state, URL and short forge head.
        let mut linked = sample_build();
        linked.pr_number = Some(42);
        linked.pr_state = Some("open".into());
        linked.pr_url = Some("https://github.com/org/name/pull/42".into());
        linked.pr_head_sha = Some("abc1234def5678".into());
        cfg.forge.provider = "github".into();
        cfg.forge.merge_policy = "human".into();
        let ctx = crate::forge::prompt_context(&cfg).unwrap();
        let lead = compose_lead_prompt_with(
            &shared(tmp.path()),
            &linked,
            &linked.slug,
            None,
            &[],
            &[],
            &[],
            Some(&ctx),
            &[],
        )
        .unwrap();
        assert!(lead.contains("merge_policy: `human`"), "{lead}");
        assert!(
            lead.contains("\n- Linked PR: #42 [open] `https://github.com/org/name/pull/42` (forge head `abc1234`)\n\n## Pinned Rolling Summary"),
            "{lead}"
        );
        // URL-only link (no number yet) still renders; no head when unknown.
        let mut url_only = sample_build();
        url_only.pr_url = Some("https://github.com/org/name/pull/7".into());
        assert_eq!(
            ctx.render_build_pr_line(&url_only),
            "- Linked PR: `https://github.com/org/name/pull/7`"
        );

        // Local provider with a PR set: no section, no PR line.
        cfg.forge.provider = "local".into();
        assert_eq!(crate::forge::prompt_context(&cfg), None);
        let lead = compose_lead_prompt_with(
            &shared(tmp.path()),
            &linked,
            &linked.slug,
            None,
            &[],
            &[],
            &[],
            None,
            &[],
        )
        .unwrap();
        let ctx_part = generated(&lead, LEAD_CTX);
        assert!(!ctx_part.contains("## Forge"), "{ctx_part}");
        assert!(!ctx_part.contains("Linked PR"), "{ctx_part}");
    }

    fn layout_of(kind: crate::config::LayoutKind, root: &Path) -> Layout {
        Layout::new(root.to_path_buf(), kind)
    }

    /// Writes a `<kind> <role> SENTINEL` skill into both trees, so a prompt shows which it read.
    fn write_sentinel_skills(root: &Path, roles: &[&str]) {
        use crate::config::LayoutKind;
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let dir = layout_of(kind, root).skills_dir();
            for role in roles {
                std::fs::create_dir_all(dir.join(format!("ab-{role}"))).unwrap();
                std::fs::write(
                    dir.join(format!("ab-{role}/SKILL.md")),
                    format!("{} {role} SENTINEL\n", kind.as_str().to_uppercase()),
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn every_composer_carries_the_setup_section_and_selected_skill_text() {
        use crate::config::LayoutKind;
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        write_sentinel_skills(root, &["lead", "coder", "director"]);
        let build = sample_build();
        let job = sample_job("coder", None, "do it");
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let layout = layout_of(kind, root);
            let mine = kind.as_str().to_uppercase();
            let other = kind.other_kind().as_str().to_uppercase();
            let prompts = [
                (
                    "lead",
                    compose_lead_prompt(&layout, &build, None, &[], &[], &[]).unwrap(),
                ),
                (
                    "coder",
                    compose_specialist_prompt(&layout, &build, &job, None, &[]).unwrap(),
                ),
                (
                    "director",
                    compose_reactive_director_prompt(&layout, &[], &[], None, &[], &[], None)
                        .unwrap(),
                ),
            ];
            let skills_dir = layout.skills_dir();
            let primary = layout.primary_path();
            let expected = format!("\n\n---\n\n## Autobuild Setup\n- Layout: `{kind}` — ");
            for (role, prompt) in prompts {
                assert!(
                    prompt.starts_with(&format!("{mine} {role} SENTINEL\n")),
                    "{prompt}"
                );
                assert!(!prompt.contains(&format!("{other} {role} SENTINEL")));
                assert!(prompt.contains(&expected), "{prompt}");
                for line in [
                    format!("- Main checkout: `{}`\n", root.display()),
                    format!(
                        "- Primary config: `{}` (not present; defaults apply)\n",
                        primary.display()
                    ),
                    format!(
                        "- Local overrides: `{}` (not present)\n",
                        layout.local_path().display()
                    ),
                    format!("- Skills: `{}`\n", skills_dir.display()),
                    format!(
                        "- Guide: `{}` (not installed)\n",
                        layout.guide_path().display()
                    ),
                    format!(
                        "- Tickets: `{}` (not installed)",
                        layout.tickets_path().display()
                    ),
                ] {
                    assert!(
                        prompt.contains(&line),
                        "{role} {kind}: missing {line}\n{prompt}"
                    );
                }
            }
        }
    }

    #[test]
    fn setup_section_annotates_presence_and_describes_the_layout() {
        use crate::config::LayoutKind;
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        // Personal: nothing present.
        let personal = format_setup_section(&layout_of(LayoutKind::Personal, root));
        let abs = |rel: &str| root.join(rel).display().to_string();
        assert_eq!(
            personal,
            format!(
                "## Autobuild Setup\n\
                 - Layout: `personal` — ignored files in the main checkout; edit them there, never copy them into a worktree or commit them.\n\
                 - Main checkout: `{}`\n\
                 - Primary config: `{}` (not present; defaults apply)\n\
                 - Local overrides: `{}` (not present)\n\
                 - Skills: `{}` (not installed; embedded defaults apply)\n\
                 - Guide: `{}` (not installed)\n\
                 - Tickets: `{}` (not installed)",
                root.display(),
                abs(".autobuild/autobuild.toml"),
                abs(".autobuild/local.toml"),
                abs(".autobuild/skills"),
                abs(".autobuild/skills/ab-guide/SKILL.md"),
                abs(".autobuild/skills/ab-tickets/SKILL.md"),
            )
        );
        // Shared: everything present (a directory counts as present, like config probing).
        std::fs::write(root.join("autobuild.toml"), "").unwrap();
        std::fs::create_dir_all(root.join(".autobuild/local.toml")).unwrap();
        crate::skills::install_default_skills(&crate::skills::SkillTree::shared(root), false)
            .unwrap();
        let shared = format_setup_section(&layout_of(LayoutKind::Shared, root));
        assert_eq!(
            shared,
            format!(
                "## Autobuild Setup\n\
                 - Layout: `shared` — committed primary config and skills; read them here, edit them in your worktree at the same repo-relative path and commit (`.autobuild/local.toml` stays ignored in the main checkout).\n\
                 - Main checkout: `{}`\n\
                 - Primary config: `{}`\n\
                 - Local overrides: `{}`\n\
                 - Skills: `{}`\n\
                 - Guide: `{}`\n\
                 - Tickets: `{}`",
                root.display(),
                abs("autobuild.toml"),
                abs(".autobuild/local.toml"),
                abs(".agents/skills"),
                abs(".agents/skills/ab-guide/SKILL.md"),
                abs(".agents/skills/ab-tickets/SKILL.md"),
            )
        );
    }

    #[test]
    fn setup_section_makes_a_relative_root_absolute() {
        let section = format_setup_section(&layout_of(
            crate::config::LayoutKind::Personal,
            Path::new("rel/root"),
        ));
        let abs = std::env::current_dir().unwrap().join("rel/root");
        assert!(
            section.contains(&format!("- Main checkout: `{}`\n", abs.display())),
            "{section}"
        );
        assert!(
            section.contains(&format!(
                "- Skills: `{}`",
                abs.join(".autobuild/skills").display()
            )),
            "{section}"
        );
    }

    /// The specialist forge SOP gate (T-65, B1) rests on this: specialist prompts add no
    /// `## Forge` section but pass the Lead's `Forge:` assignment line through verbatim. If
    /// forge context is ever added here, the SOP gate in `skills/{coder,reconciler}` can be
    /// revisited.
    #[test]
    fn specialist_prompt_has_no_forge_section_but_keeps_forge_assignment() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut build = sample_build();
        build.pr_url = Some("https://example.com/o/r/pull/1".into());
        build.pr_number = Some(1);
        build.pr_state = Some("open".into());
        let assignment =
            "Forge: github — PR https://example.com/o/r/pull/1 linked; push after verify.";
        for role in ["coder", "reconciler"] {
            let job = sample_job(role, None, assignment);
            let prompt =
                compose_specialist_prompt(&shared(tmp.path()), &build, &job, None, &[]).unwrap();
            let tail = prompt
                .split("## Your Assignment (from Build Lead)\n")
                .nth(1)
                .unwrap();
            assert!(tail.starts_with(assignment), "{prompt}");
            assert!(
                !prompt.replace(assignment, "").contains("## Forge"),
                "{role} prompt grew a forge section; revisit the specialist SOP gate"
            );
        }
    }

    #[test]
    fn format_active_build_line_includes_linked_pr() {
        let mut b = sample_build();
        b.pr_number = Some(42);
        b.pr_state = Some("open".into());
        assert!(
            format_active_build_line(&b).contains("(ticket: `T-5`) PR #42 [open] [status="),
            "{}",
            format_active_build_line(&b)
        );
        b.pr_url = Some("https://github.com/o/r/pull/42".into());
        assert!(
            format_active_build_line(&b).contains(
                "(ticket: `T-5`) PR #42 [open] `https://github.com/o/r/pull/42` [status="
            ),
            "{}",
            format_active_build_line(&b)
        );
    }

    #[test]
    fn compose_reactive_director_prompt_includes_ticket_id_for_linked_active_builds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let linked = sample_build();
        let mut adhoc = sample_build();
        adhoc.id = "bld_adhoc".into();
        adhoc.slug = "adhoc".into();
        adhoc.ticket_id = None;
        let builds = vec![linked, adhoc];

        let prompt = compose_reactive_director_prompt(
            &shared(tmp.path()),
            &builds,
            &[],
            None,
            &[],
            &[],
            None,
        )
        .unwrap();
        let active = extract_between(&prompt, "## Active Builds\n", "\n\n## Current Briefing");
        let lines: Vec<&str> = active.lines().collect();
        assert_eq!(lines.len(), 2, "unexpected Active Builds block: {active}");
        assert!(
            lines[0].starts_with("- `demo` (ticket: `T-5`) [status=active, stage=coding"),
            "linked build line missing ticket id: {}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("- `adhoc` [status=active, stage=coding"),
            "unlinked build line malformed: {}",
            lines[1]
        );
        assert!(!lines[1].contains("(ticket:"));
    }

    /// A descendant published by [`recording_descendant`]: its PID and, on Linux, the kernel
    /// start time (`/proc/<pid>/stat` field 22, in clock ticks) the shell read from itself before
    /// any test code ran, so the identity predates any chance of PID reuse.
    #[cfg(unix)]
    #[derive(Debug, Clone, Copy)]
    struct Descendant {
        pid: u32,
        starttime: Option<u64>,
    }

    /// Start time (field 22) parsed from a `/proc/<pid>/stat` line.
    #[cfg(unix)]
    fn stat_starttime(stat: &str) -> Option<u64> {
        // Fields after the `)` that closes `comm` start at field 3 (state); starttime is field 22.
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(19)?.parse().ok()
    }

    #[cfg(target_os = "linux")]
    fn proc_starttime(pid: u32) -> Option<u64> {
        stat_starttime(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// Test-only cleanup guard for a recorded descendant.
    ///
    /// On Linux it pins the process with a pidfd (`pidfd_open`) and keeps it only if the start
    /// time read *after* opening matches the one the descendant published. The process therefore
    /// held that PID continuously from publication until the pidfd was opened, and
    /// `pidfd_send_signal` on drop can never reach a recycled PID. If the process is already gone,
    /// nothing is signalled.
    ///
    /// Elsewhere (or on kernels without pidfds) it falls back to a best-effort `ps -o lstart`
    /// comparison. That fallback has one-second precision and a check-then-kill race, so it
    /// narrows PID-reuse risk but cannot rule it out.
    #[cfg(unix)]
    struct KillOnDrop {
        pid: u32,
        #[cfg(target_os = "linux")]
        pidfd: Option<std::os::fd::OwnedFd>,
        lstart: Option<String>,
    }

    #[cfg(unix)]
    fn ps_lstart(pid: u32) -> Option<String> {
        let out = Command::new("ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }

    #[cfg(target_os = "linux")]
    enum PidfdPin {
        Pinned(std::os::fd::OwnedFd),
        /// The published process no longer holds this PID (exited, possibly recycled).
        Gone,
        /// pidfds unavailable (e.g. ENOSYS); use the best-effort fallback.
        Unsupported,
    }

    #[cfg(target_os = "linux")]
    fn pidfd_pin(pid: u32, starttime: u64) -> PidfdPin {
        use std::os::fd::{FromRawFd, OwnedFd};
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return PidfdPin::Gone;
        };
        // SAFETY: plain syscall with integer arguments; a non-negative return is a new fd we own.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0) };
        if fd < 0 {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => PidfdPin::Gone,
                _ => PidfdPin::Unsupported,
            };
        }
        // SAFETY: `fd` is a freshly opened, otherwise unowned descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        if proc_starttime(pid) == Some(starttime) {
            PidfdPin::Pinned(fd)
        } else {
            PidfdPin::Gone
        }
    }

    #[cfg(unix)]
    impl KillOnDrop {
        fn new(d: Descendant) -> Self {
            #[cfg(target_os = "linux")]
            if let Some(st) = d.starttime {
                match pidfd_pin(d.pid, st) {
                    PidfdPin::Pinned(fd) => {
                        return Self {
                            pid: d.pid,
                            pidfd: Some(fd),
                            lstart: None,
                        };
                    }
                    PidfdPin::Gone => {
                        return Self {
                            pid: d.pid,
                            pidfd: None,
                            lstart: None,
                        };
                    }
                    PidfdPin::Unsupported => {}
                }
            }
            Self {
                pid: d.pid,
                #[cfg(target_os = "linux")]
                pidfd: None,
                lstart: ps_lstart(d.pid),
            }
        }
    }

    #[cfg(unix)]
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            #[cfg(target_os = "linux")]
            if let Some(fd) = &self.pidfd {
                use std::os::fd::AsRawFd;
                // SAFETY: valid pidfd; null siginfo and zero flags as documented.
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        fd.as_raw_fd(),
                        libc::SIGKILL,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    );
                }
                return;
            }
            if self.lstart.is_some() && ps_lstart(self.pid) == self.lstart {
                let _ = Command::new("kill")
                    .args(["-KILL", &self.pid.to_string()])
                    .status();
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_on_drop_signals_only_the_published_process_identity() {
        assert_eq!(
            stat_starttime("123 (a) b) c) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 777 19"),
            Some(777),
            "comm containing `) ` must not shift fields"
        );
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let real = proc_starttime(pid).unwrap();

        // A mismatched start time means "not our process": nothing is signalled.
        drop(KillOnDrop::new(Descendant {
            pid,
            starttime: Some(real + 1),
        }));
        thread::sleep(Duration::from_millis(100));
        assert!(
            child.try_wait().unwrap().is_none(),
            "wrong identity was killed"
        );

        // The matching identity is pinned by pidfd and killed on drop.
        let guard = KillOnDrop::new(Descendant {
            pid,
            starttime: Some(real),
        });
        assert!(guard.pidfd.is_some(), "pidfd pinned on Linux");
        drop(guard);
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    /// Waits for a descendant to publish its PID (and, on Linux, its `/proc` stat line) via
    /// atomic rename.
    #[cfg(unix)]
    fn wait_for_pid_file(path: &Path, within: Duration) -> Descendant {
        let start = Instant::now();
        loop {
            if let Ok(s) = fs::read_to_string(path) {
                let mut lines = s.lines();
                if let Some(Ok(pid)) = lines.next().map(|l| l.trim().parse::<u32>()) {
                    let starttime = lines.next().and_then(stat_starttime);
                    #[cfg(target_os = "linux")]
                    assert!(
                        starttime.is_some(),
                        "no stat line in {}: {s}",
                        path.display()
                    );
                    return Descendant { pid, starttime };
                }
            }
            assert!(
                start.elapsed() < within,
                "pid file {} never appeared",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A process counts as terminated if it is gone or a zombie (killed orphans may linger as
    /// zombies until reaped).
    #[cfg(unix)]
    fn is_terminated(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            match fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => true,
                Ok(stat) => stat
                    .rsplit_once(") ")
                    .map(|(_, rest)| rest.starts_with('Z'))
                    .unwrap_or(false),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let out = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let st = String::from_utf8_lossy(&out.stdout).trim().to_string();
            st.is_empty() || st.starts_with('Z')
        }
    }

    #[test]
    fn drain_wait_is_cut_by_shutdown_but_never_past_the_turn_deadline() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        // A reader that never finishes on its own (like one blocked on an escaped pipe holder).
        let blocked = thread::spawn(move || {
            let _ = rx.recv();
        });
        let done = thread::spawn(|| {});
        while !done.is_finished() {
            thread::sleep(Duration::from_millis(5));
        }

        // All readers done: drained regardless of shutdown.
        assert_eq!(
            drain_until_deadline_or_shutdown(
                &[&done],
                Instant::now() + Duration::from_secs(60),
                || Some(Instant::now() - PIPE_DRAIN_GRACE * 2)
            ),
            DrainOutcome::Drained
        );

        // Shutdown began long ago: cut at once, far before the 600 s deadline.
        let start = Instant::now();
        let began = start.checked_sub(PIPE_DRAIN_GRACE * 2).unwrap_or(start);
        assert_eq!(
            drain_until_deadline_or_shutdown(
                &[&done, &blocked],
                start + Duration::from_secs(600),
                || Some(began)
            ),
            DrainOutcome::Shutdown
        );
        assert!(start.elapsed() < Duration::from_millis(500));

        // Shutdown observed mid-drain: cut at shutdown start + grace.
        let start = Instant::now();
        let shutdown_at = start + Duration::from_millis(100);
        let out =
            drain_until_deadline_or_shutdown(&[&blocked], start + Duration::from_secs(600), || {
                (Instant::now() >= shutdown_at).then_some(shutdown_at)
            });
        assert_eq!(out, DrainOutcome::Shutdown);
        let took = start.elapsed();
        assert!(
            took >= PIPE_DRAIN_GRACE && took < PIPE_DRAIN_GRACE + Duration::from_secs(1),
            "{took:?}"
        );

        // A turn deadline earlier than the shutdown cutoff still reports Deadline.
        let start = Instant::now();
        let out = drain_until_deadline_or_shutdown(
            &[&blocked],
            start + Duration::from_millis(100),
            || Some(start),
        );
        assert_eq!(out, DrainOutcome::Deadline);
        assert!(start.elapsed() < Duration::from_secs(1));

        // No shutdown: waits for the deadline.
        let start = Instant::now();
        let out = drain_until_deadline_or_shutdown(
            &[&blocked],
            start + Duration::from_millis(150),
            || None,
        );
        assert_eq!(out, DrainOutcome::Deadline);
        assert!(start.elapsed() >= Duration::from_millis(150));

        tx.send(()).unwrap();
        blocked.join().unwrap();
    }

    #[cfg(unix)]
    fn assert_terminated(pid: u32, within: Duration) {
        let start = Instant::now();
        while !is_terminated(pid) {
            assert!(start.elapsed() < within, "pid {pid} still alive");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn sh_req(tmp: &Path, turn_id: &str, script: String, timeout: u64) -> TurnRequest {
        TurnRequest {
            turn_id: turn_id.into(),
            actor: "director".into(),
            role: "director".into(),
            build_slug: None,
            build_branch: None,
            target_branch: None,
            workdir: tmp.to_path_buf(),
            repo_root: tmp.to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: format!("sh:{script}"),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: timeout,
            override_scope: None,
            process_registry: None,
        }
    }

    /// Shell snippet that starts a background descendant which records its own PID (and, where
    /// `/proc` exists, its own stat line for the start-time identity) atomically.
    #[cfg(unix)]
    fn recording_descendant(pid_file: &Path, prefix: &str, body: &str) -> String {
        let p = pid_file.display();
        format!(
            "{prefix} sh -c '{{ echo $$; cat /proc/$$/stat 2>/dev/null; }} > \"{p}.tmp\" && mv \"{p}.tmp\" \"{p}\"; {body}' &"
        )
    }

    #[cfg(unix)]
    #[test]
    fn deadline_kills_whole_group_including_pipe_holding_descendants() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pid_file = tmp.path().join("desc.pid");
        let registry = TurnProcessRegistry::new();
        let mut req = sh_req(
            tmp.path(),
            "trn_group_kill",
            format!(
                "{} sleep 30",
                recording_descendant(&pid_file, "", "exec sleep 30")
            ),
            1,
        );
        req.process_registry = Some(Arc::clone(&registry));
        let start = Instant::now();
        let out = run_headless_turn(&req).unwrap();
        let elapsed = start.elapsed();
        let desc = wait_for_pid_file(&pid_file, Duration::from_secs(5));
        let pid = desc.pid;
        let _guard = KillOnDrop::new(desc);
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
        assert!(out.timed_out);
        assert_eq!(out.exit_code, 124);
        assert_terminated(pid, Duration::from_secs(5));
        assert!(registry.is_empty(), "entry removed after a timed-out turn");
    }

    /// G1: `shutdown_interrupted` is decided when the leader's exit is observed. A turn killed by
    /// shutdown is marked; a leader that already failed before shutdown began is not, even when
    /// shutdown later cuts the pipe drain of its lingering descendant.
    #[cfg(unix)]
    #[test]
    fn shutdown_interrupted_marks_only_exits_observed_after_shutdown_began() {
        // Killed by shutdown mid-turn.
        let tmp = tempfile::TempDir::new().unwrap();
        let registry = TurnProcessRegistry::new();
        let mut req = sh_req(tmp.path(), "trn_sd_kill", "sleep 30".into(), 30);
        req.process_registry = Some(Arc::clone(&registry));
        let r = Arc::clone(&registry);
        let stopper = thread::spawn(move || {
            let start = Instant::now();
            while r.is_empty() && start.elapsed() < Duration::from_secs(10) {
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(100));
            r.begin_shutdown();
        });
        let out = run_headless_turn(&req).unwrap();
        stopper.join().unwrap();
        assert!(!out.timed_out);
        assert_ne!(out.exit_code, 0);
        assert!(out.shutdown_interrupted, "killed by shutdown");

        // Crashed (exit 3) before shutdown; a descendant keeps the pipe open until shutdown.
        let tmp = tempfile::TempDir::new().unwrap();
        let pid_file = tmp.path().join("bg.pid");
        let registry = TurnProcessRegistry::new();
        let mut req = sh_req(
            tmp.path(),
            "trn_sd_crash",
            format!(
                "{} exit 3",
                recording_descendant(&pid_file, "", "exec sleep 30")
            ),
            30,
        );
        req.process_registry = Some(Arc::clone(&registry));
        let r = Arc::clone(&registry);
        let pf = pid_file.clone();
        let stopper = thread::spawn(move || {
            let desc = wait_for_pid_file(&pf, Duration::from_secs(10));
            // Well after the leader's `exit 3` has been observed (25 ms poll slices).
            thread::sleep(Duration::from_millis(500));
            r.begin_shutdown();
            desc
        });
        let out = run_headless_turn(&req).unwrap();
        let desc = stopper.join().unwrap();
        let pid = desc.pid;
        let _guard = KillOnDrop::new(desc);
        assert_eq!(out.exit_code, 3);
        assert!(
            !out.shutdown_interrupted,
            "a real crash keeps failure semantics"
        );
        assert_terminated(pid, Duration::from_secs(5));

        // A launch after shutdown began never runs.
        let tmp = tempfile::TempDir::new().unwrap();
        let registry = TurnProcessRegistry::new();
        registry.begin_shutdown();
        let mut req = sh_req(tmp.path(), "trn_sd_ok", "exit 0".into(), 30);
        req.process_registry = Some(Arc::clone(&registry));
        // Registration is refused once closing: the launch errors and is explicitly marked.
        let err = run_headless_turn(&req).unwrap_err();
        assert!(is_shutdown_interruption(&err), "{err:#}");
    }

    /// Writer that accepts the transcript header, then fails every chunk write. With
    /// `shutdown_on_fail`, it begins registry shutdown before failing (failure after shutdown).
    struct ShutdownAwareFailingWriter {
        header_written: bool,
        shutdown_on_fail: Option<Arc<TurnProcessRegistry>>,
    }

    impl Write for ShutdownAwareFailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.header_written {
                self.header_written = true;
                return Ok(buf.len());
            }
            if let Some(reg) = &self.shutdown_on_fail {
                reg.begin_shutdown();
            }
            Err(std::io::Error::other("simulated transcript EPIPE"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn run_with_failing_transcript(
        turn_id: &str,
        registry: &Arc<TurnProcessRegistry>,
        shutdown_on_fail: bool,
    ) -> anyhow::Error {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut req = sh_req(
            tmp.path(),
            turn_id,
            "echo EARLY_OUTPUT; exec sleep 30".into(),
            30,
        );
        req.process_registry = Some(Arc::clone(registry));
        let mut cmd = build_headless_command(&req.runner, &req.prompt).unwrap();
        cmd.current_dir(&req.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = Instant::now();
        let deadline = started + Duration::from_secs(req.timeout_seconds);
        let writer = ShutdownAwareFailingWriter {
            header_written: false,
            shutdown_on_fail: shutdown_on_fail.then(|| Arc::clone(registry)),
        };
        let err = run_headless_turn_with_writer(
            &req,
            cmd,
            started,
            deadline,
            format!("runs/{turn_id}.log"),
            writer,
        )
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "transcript failure did not abort promptly: {:?}",
            started.elapsed()
        );
        assert!(
            format!("{err:#}").contains("simulated transcript EPIPE"),
            "{err:#}"
        );
        assert!(registry.is_empty(), "turn deregistered");
        err
    }

    /// #797: `Err` results carry shutdown attribution captured when the failure (the leader's
    /// kill) was observed, never inferred from the registry's state at return time.
    #[cfg(unix)]
    #[test]
    fn err_shutdown_attribution_is_captured_when_failure_is_observed() {
        // (a) Transcript I/O failure observed BEFORE shutdown; shutdown begins during the bounded
        // cleanup (deterministic injection point right after attribution was captured). The
        // registry is closing when the Err returns, but the error must stay unmarked.
        let registry = TurnProcessRegistry::new();
        let r = Arc::clone(&registry);
        AFTER_EXIT_OBSERVED.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                assert!(!r.is_closing(), "failure observed before shutdown");
                r.begin_shutdown();
            }));
        });
        let err = run_with_failing_transcript("trn_err_pre_sd", &registry, false);
        assert!(
            AFTER_EXIT_OBSERVED.with(|h| h.borrow().is_none()),
            "injection point reached"
        );
        assert!(
            registry.is_closing(),
            "shutdown began before the Err returned"
        );
        assert!(
            !is_shutdown_interruption(&err),
            "a pre-shutdown failure keeps its failure semantics: {err:#}"
        );

        // (b) The transcript failure is observed only after shutdown began: marked.
        let registry = TurnProcessRegistry::new();
        let err = run_with_failing_transcript("trn_err_post_sd", &registry, true);
        assert!(is_shutdown_interruption(&err), "{err:#}");
    }

    /// Ruling #1102: after the leader exits, a pipe-holding descendant gets `PIPE_DRAIN_GRACE`
    /// (deadline well past it). Then the group is killed and the leader's status stands.
    #[cfg(unix)]
    #[test]
    fn leader_exit_with_pipe_holder_kills_after_grace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pid_file = tmp.path().join("bg.pid");
        let req = sh_req(
            tmp.path(),
            "trn_drain_grace",
            format!(
                "{} echo leader-done; exit 0",
                recording_descendant(&pid_file, "", "exec sleep 30")
            ),
            30,
        );
        let start = Instant::now();
        let out = run_headless_turn(&req).unwrap();
        let elapsed = start.elapsed();
        let desc = wait_for_pid_file(&pid_file, Duration::from_secs(5));
        let pid = desc.pid;
        let _guard = KillOnDrop::new(desc);
        assert!(
            elapsed >= PIPE_DRAIN_GRACE - Duration::from_millis(100),
            "the pipe holder must get the grace: {elapsed:?}"
        );
        assert!(
            elapsed < PIPE_DRAIN_GRACE + Duration::from_secs(2),
            "the drain must stop at the grace, not the deadline: {elapsed:?}"
        );
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.classified.outcome, TurnOutcome::Succeeded);
        let raw =
            fs::read_to_string(artifacts_dir(tmp.path()).join(&out.transcript_rel_path)).unwrap();
        assert!(raw.contains("out| leader-done\n"), "{raw}");
        assert!(raw.contains("timed_out=false"), "{raw}");
        assert!(raw.contains("pipe_drain_timeout=true"), "{raw}");
        assert_terminated(pid, Duration::from_secs(5));
    }

    /// Ruling #1102: when the turn deadline falls inside the post-exit grace, the deadline wins
    /// and the turn really is `timed_out`.
    #[cfg(unix)]
    #[test]
    fn leader_exit_with_pipe_holder_times_out_when_deadline_inside_grace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pid_file = tmp.path().join("bg.pid");
        // The leader exits ~1.5s into a 3s turn, so the deadline lands inside the 2s grace
        // (with 1.5s of slack for a slow leader to still exit before the deadline).
        let req = sh_req(
            tmp.path(),
            "trn_drain_deadline",
            format!(
                "{} sleep 1.5; echo leader-done; exit 0",
                recording_descendant(&pid_file, "", "exec sleep 30")
            ),
            3,
        );
        let start = Instant::now();
        let out = run_headless_turn(&req).unwrap();
        let elapsed = start.elapsed();
        let desc = wait_for_pid_file(&pid_file, Duration::from_secs(5));
        let pid = desc.pid;
        let _guard = KillOnDrop::new(desc);
        assert!(elapsed >= Duration::from_millis(2900), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(4500), "{elapsed:?}");
        assert!(out.timed_out);
        assert_eq!(out.exit_code, 124);
        assert_eq!(out.classified.outcome, TurnOutcome::TimedOut);
        let raw =
            fs::read_to_string(artifacts_dir(tmp.path()).join(&out.transcript_rel_path)).unwrap();
        assert!(raw.contains("out| leader-done\n"), "{raw}");
        assert!(raw.contains("timed_out=true"), "{raw}");
        assert!(raw.contains("pipe_drain_timeout=true"), "{raw}");
        assert_terminated(pid, Duration::from_secs(5));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn escaped_setsid_descendant_cannot_block_teardown_or_write_after_footer() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pid_file = tmp.path().join("escaped.pid");
        let req = sh_req(
            tmp.path(),
            "trn_escaped",
            format!(
                "{} sleep 30",
                recording_descendant(
                    &pid_file,
                    "setsid",
                    "sleep 4; echo LATE_OUTPUT; exec sleep 30"
                )
            ),
            1,
        );
        let start = Instant::now();
        let out = run_headless_turn(&req).unwrap();
        let elapsed = start.elapsed();
        let desc = wait_for_pid_file(&pid_file, Duration::from_secs(5));
        let pid = desc.pid;
        let guard = KillOnDrop::new(desc);
        assert!(elapsed < Duration::from_secs(1 + 2 + 2), "{elapsed:?}");
        assert!(out.timed_out);
        let path = artifacts_dir(tmp.path()).join(&out.transcript_rel_path);
        // Let the escaped descendant print after the footer, then kill it.
        thread::sleep(
            Duration::from_secs(4).saturating_sub(start.elapsed()) + Duration::from_millis(800),
        );
        drop(guard);
        assert_terminated(pid, Duration::from_secs(5));
        thread::sleep(Duration::from_millis(200));
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("out| LATE_OUTPUT"), "{raw}");
        let footer_at = raw.rfind("=== FOOTER ===").unwrap();
        assert!(
            raw[footer_at..].lines().count() == 3 && raw.ends_with('\n'),
            "no bytes after footer: {raw}"
        );
    }

    fn timer(id: &str, note: &str) -> Timer {
        Timer {
            id: id.into(),
            target: "director".into(),
            channel_id: "escalations".into(),
            note: note.into(),
            fire_at: "2099-01-01T00:10:00+00:00".into(),
            status: "pending".into(),
            created_at: "2099-01-01T00:00:00+00:00".into(),
        }
    }

    #[test]
    fn pending_timers_section_formats_caps_and_truncates() {
        assert_eq!(format_pending_timers_section(&[]), "");

        let s = format_pending_timers_section(&[timer("tmr_a", "proceed\n unless   vetoed")]);
        assert!(s.starts_with("\n\n## Pending Timers\n"), "{s:?}");
        assert!(
            s.contains(
                "- `tmr_a` fires `2099-01-01T00:10:00+00:00` in `#escalations` — proceed unless vetoed"
            ),
            "{s}"
        );
        assert!(s.ends_with(
            "Cancel any timer your turn supersedes (e.g. the user already replied) with `ab timer cancel <id>`."
        ));

        let long = "é".repeat(PENDING_TIMER_NOTE_MAX_CHARS + 5);
        let s = format_pending_timers_section(&[timer("tmr_l", &long)]);
        let want = format!("— {}…\n", "é".repeat(PENDING_TIMER_NOTE_MAX_CHARS));
        assert!(s.contains(&want), "{s}");
        let exact = "x".repeat(PENDING_TIMER_NOTE_MAX_CHARS);
        let s = format_pending_timers_section(&[timer("tmr_e", &exact)]);
        assert!(s.contains(&format!("— {exact}\n")), "{s}");

        let many: Vec<Timer> = (0..PENDING_TIMERS_PROMPT_MAX_ITEMS + 3)
            .map(|i| timer(&format!("tmr_{i:02}"), "n"))
            .collect();
        let s = format_pending_timers_section(&many);
        assert_eq!(
            s.matches("\n- `tmr_").count(),
            PENDING_TIMERS_PROMPT_MAX_ITEMS
        );
        assert!(s.contains("`tmr_19`") && !s.contains("`tmr_20`"), "{s}");
        assert!(s.contains("- (... 3 more; run `ab timer list`)"), "{s}");
    }

    #[test]
    fn display_timezone_section_renders_zone_and_local_time() {
        use chrono::TimeZone;
        let dt = crate::timezone::DisplayTimezone {
            tz: crate::timezone::parse_zone("America/Toronto").unwrap(),
            source: crate::timezone::ZoneSource::Detected,
            set_by: None,
            updated_at: None,
        };
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 12, 9, 19, 32, 0)
            .unwrap();
        assert_eq!(
            format_display_timezone_section(&dt, now),
            "## Display Timezone\nThe user's display timezone is `America/Toronto` (detected). Current local time: 2026-12-09 14:32 EST (UTC-05:00) — 2026-12-09T19:32:00Z. Quote times to the user in this zone; keep `ab` inputs and Board times in UTC."
        );
        assert_eq!(
            format_display_timezone_bullet(&dt, now),
            "- Display timezone: `America/Toronto` (detected); current local time 2026-12-09 14:32 EST (UTC-05:00) — quote user-facing times in this zone, keep `ab` inputs in UTC"
        );
        let unset =
            format_display_timezone_section(&crate::timezone::DisplayTimezone::unset(), now);
        assert!(unset.contains("`UTC` (unset)"), "{unset}");
    }

    #[test]
    fn restart_section_only_when_ready_or_pending() {
        use crate::board::restart::{RestartMode, RestartRequest, SupervisorRuntime};
        let rt = |on_disk: Option<&str>| {
            SupervisorRuntime::new("h", "2.0.0-beta.3", on_disk.map(str::to_string))
        };
        let req = RestartRequest {
            v: 1,
            incarnation: "h".into(),
            mode: RestartMode::WhenIdle,
            requested_by: "director".into(),
            reason: "upgraded to 2.0.0".into(),
            requested_at: "2026-12-09T00:00:00Z".into(),
        };
        assert_eq!(format_restart_section(None, None), None);
        assert_eq!(format_restart_section(Some(&rt(None)), None), None);
        assert_eq!(
            format_restart_section(Some(&rt(Some("2.0.0-beta.3"))), None),
            None
        );
        let ready = format_restart_section(Some(&rt(Some("2.0.0"))), None).unwrap();
        assert_eq!(
            ready,
            "## Restart Ready\n`ab up` is running 2.0.0-beta.3, and 2.0.0 is installed on disk. Follow your skill's restart guidance (e.g. `ab restart --reason \"upgraded to 2.0.0\"` once quiet)."
        );
        let both = format_restart_section(Some(&rt(Some("2.0.0"))), Some(&req)).unwrap();
        assert!(both.starts_with(&ready), "{both}");
        assert!(
            both.ends_with(
                "\nA when_idle restart is already pending (requested by `director`: upgraded to 2.0.0); do not request another."
            ),
            "{both}"
        );
        let pending = format_restart_section(None, Some(&req)).unwrap();
        assert!(
            pending.starts_with("## Restart Ready\nA when_idle restart"),
            "{pending}"
        );
    }

    #[test]
    fn active_runner_overrides_section_lists_repo_build_and_hold_rows() {
        use crate::board::{BuildRunnerOverride, RunnerOverride};
        use crate::runner_overrides::DirectorFallbackHold;
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let repo = |scope: &str, set_by: &str, expires: Option<&str>| RunnerOverride {
            scope: scope.into(),
            runner: "codex".into(),
            model: None,
            args: Vec::new(),
            expires_at: expires.map(str::to_string),
            set_by: set_by.into(),
            reason: String::new(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
            source_turn_id: None,
            activated_at: Some("2026-01-01T00:00:00+00:00".into()),
            pending_ttl_seconds: None,
        };
        let timed = RunnerOverride {
            model: Some("gpt".into()),
            reason: "quota\n## Injected heading".into(),
            ..repo("coder", "director", Some("2026-01-01T00:42:00+00:00"))
        };
        let legacy = repo("lead", "user", None);
        let pending = RunnerOverride {
            activated_at: None,
            pending_ttl_seconds: Some(1800),
            ..repo("director", "system", None)
        };
        let build = BuildRunnerOverride {
            build: "foo".into(),
            build_id: "b1".into(),
            scope: "lead".into(),
            runner: None,
            model: Some("m".into()),
            args: None,
            expires_at: None,
            set_by: "director".into(),
            reason: String::new(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
        };
        let hold = DirectorFallbackHold {
            until: "2026-01-01T00:28:00+00:00".into(),
            timer_id: Some("tmr_x".into()),
        };

        assert_eq!(
            format_active_runner_overrides_section(&[], &[], None, now),
            None
        );
        let only = |r: &[RunnerOverride], b: &[BuildRunnerOverride], h| {
            format_active_runner_overrides_section(r, b, h, now).unwrap()
        };
        for section in [
            only(std::slice::from_ref(&timed), &[], None),
            only(std::slice::from_ref(&legacy), &[], None),
            only(std::slice::from_ref(&pending), &[], None),
            only(&[], std::slice::from_ref(&build), None),
            only(&[], &[], Some(&hold)),
        ] {
            assert!(
                section.starts_with("## Active Runner Overrides\n- "),
                "{section}"
            );
            assert!(section.contains("`ab runner clear <scope>`"), "{section}");
        }

        let all = only(
            &[timed.clone(), legacy.clone(), pending.clone()],
            std::slice::from_ref(&build),
            Some(&hold),
        );
        assert_eq!(
            all,
            "## Active Runner Overrides\n\
             - repo coder → codex (model gpt) by director, expires in 42m — quota ## Injected heading\n\
             - repo lead → codex by user, no expiry (legacy)\n\
             - repo director → codex (system, pending — cooldown 30m starts at first fallback launch)\n\
             - build foo/lead → model `m` (set by `director`, no expiry)\n\
             - Director fallback hold until 2026-01-01T00:28:00+00:00 (timer tmr_x), retry in 28m — lift early with `ab runner clear director`\n\
             \n\
             These shadow `autobuild.toml` / `.autobuild/local.toml` until they expire. Clear any you no longer need early with `ab runner clear <scope>` (or `ab runner clear --build <slug> <scope>`); put permanent role/model changes in config."
        );
        assert!(!all.contains("\n## Injected"), "{all}");

        let many: Vec<RunnerOverride> = (0..25)
            .map(|i| repo(&format!("r{i}"), "user", None))
            .collect();
        let capped = only(&many, &[], Some(&hold));
        let entries = capped.lines().filter(|l| l.starts_with("- repo ")).count();
        assert_eq!(entries, ACTIVE_OVERRIDES_PROMPT_MAX_ITEMS);
        assert!(
            capped.contains("- (... 5 more; run `ab runner list`)"),
            "{capped}"
        );
        assert!(capped.contains("Director fallback hold"), "{capped}");
    }

    #[test]
    fn director_prompt_places_display_timezone_before_active_builds_only_when_given() {
        let tmp = tempfile::TempDir::new().unwrap();
        let compose = |tz: Option<&str>| {
            compose_reactive_director_prompt_with(
                &shared(tmp.path()),
                &[],
                &[],
                None,
                &[],
                &[],
                None,
                None,
                &[],
                tz,
            )
            .unwrap()
        };
        let without = compose(None);
        let plain =
            compose_reactive_director_prompt(&shared(tmp.path()), &[], &[], None, &[], &[], None)
                .unwrap();
        assert_eq!(without, plain);
        // The skill text itself mentions the section; check only the generated context.
        let generated = |p: &str| p.split_once("\n\n---\n\n").unwrap().1.to_string();
        let setup = format_setup_section(&shared(tmp.path()));
        assert!(
            generated(&without).starts_with(&format!("{setup}\n\n## Active Builds\n")),
            "{without}"
        );
        assert!(!generated(&without).contains("## Display Timezone"));

        let section = "## Display Timezone\nThe user's display timezone is `Asia/Kolkata` (set).";
        let with = compose(Some(section));
        assert!(
            with.contains(&format!(
                "\n\n---\n\n{setup}\n\n{section}\n\n## Active Builds\n"
            )),
            "{with}"
        );
        assert_eq!(with.replace(&format!("{section}\n\n"), ""), without);

        let lead = compose_lead_prompt_with(
            &shared(tmp.path()),
            &sample_build(),
            &sample_build().slug,
            None,
            &[],
            &[],
            &[],
            None,
            &[],
        )
        .unwrap();
        assert!(!generated(&lead).contains("## Display Timezone"));
    }

    #[test]
    fn lead_and_director_prompts_place_pending_timers_section() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build = sample_build();
        // The generated context starts with `## Autobuild Setup` right after the separator.
        const LEAD_CTX: &str = "\n\n---\n\n## Autobuild Setup\n";
        const DIRECTOR_CTX: &str = "\n\n---\n\n## Autobuild Setup\n";
        let generated = |p: &str, ctx: &str| p.split_once(ctx).unwrap().1.to_string();

        let lead = compose_lead_prompt_with(
            &shared(tmp.path()),
            &build,
            &build.slug,
            None,
            &[],
            &[],
            &[],
            None,
            &[],
        )
        .unwrap();
        assert!(!generated(&lead, LEAD_CTX).contains("## Pending Timers"));
        assert!(lead.contains("`ab timer set`, `ab timer cancel`"));
        let director = compose_reactive_director_prompt_with(
            &shared(tmp.path()),
            &[],
            &[],
            None,
            &[],
            &[],
            None,
            None,
            &[],
            None,
        )
        .unwrap();
        assert!(!generated(&director, DIRECTOR_CTX).contains("## Pending Timers"));
        assert!(director.contains("`ab timer set`, `ab timer cancel`"));

        let timers = [timer("tmr_a", "check CI")];
        let lead = compose_lead_prompt_with(
            &shared(tmp.path()),
            &build,
            &build.slug,
            None,
            &[],
            &[],
            &[],
            None,
            &timers,
        )
        .unwrap();
        let ctx = generated(&lead, LEAD_CTX);
        let jobs = ctx.find("## Recent Specialist Jobs").unwrap();
        let section = ctx.find("## Pending Timers").unwrap();
        let unread = ctx.find("## New / Unread Messages").unwrap();
        assert!(jobs < section && section < unread, "{ctx}");
        assert!(ctx.contains("`tmr_a`") && ctx.contains("check CI"), "{ctx}");
        assert!(lead.trim_end().ends_with(TICKET_LINK_REMINDER), "{lead}");

        let director = compose_reactive_director_prompt_with(
            &shared(tmp.path()),
            &[],
            &[],
            None,
            &[],
            &[],
            Some("## Health Check\nall good"),
            None,
            &timers,
            None,
        )
        .unwrap();
        let ctx = generated(&director, DIRECTOR_CTX);
        let health = ctx.find("## Health Check").unwrap();
        let section = ctx.find("## Pending Timers").unwrap();
        let briefing = ctx.find("## Current Briefing").unwrap();
        assert!(health < section && section < briefing, "{ctx}");
        assert!(
            director.trim_end().ends_with(TICKET_LINK_REMINDER),
            "{director}"
        );
    }
}
