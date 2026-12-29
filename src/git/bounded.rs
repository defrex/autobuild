//! Bounded, non-interactive Git subprocesses for network and finalizer Git (forge.md §6).
//!
//! [`run_git_bounded`] never blocks beyond `timeout + ~2.1s` (or ~2.1s after `stop`):
//! - the child runs in its own process group ([`crate::proc_group`]), so SSH, credential helpers
//!   and `git-remote-*` descendants are signalled together;
//! - credential prompts are disabled (`GIT_TERMINAL_PROMPT=0`, askpass `/bin/false`,
//!   `credential.interactive=never`, `ssh -o BatchMode=yes` unless the user configured their own
//!   SSH command), and stdin is null;
//! - stdout/stderr are drained by two threads into bounded buffers that keep the head and tail;
//! - on deadline or stop the group gets SIGTERM, then SIGKILL after 1s, and the leader is reaped;
//!   drain threads are joined for at most 1s afterwards.

use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::proc_group::{self, GroupChild, LeaderState};
use crate::worktree_lock::{LockDiag, WorktreeLock};

/// Default per-stream capture limit.
pub const CAPTURE_LIMIT: usize = 64 * 1024;
const POLL: Duration = Duration::from_millis(25);
const TERM_GRACE: Duration = Duration::from_secs(1);
const DRAIN_JOIN: Duration = Duration::from_secs(1);

/// Bounds for one Git subprocess.
#[derive(Clone, Copy)]
pub struct BoundedGit<'a> {
    pub timeout: Duration,
    pub stop: Option<&'a AtomicBool>,
    /// Per-stream capture limit in bytes.
    pub capture_limit: usize,
}

impl<'a> BoundedGit<'a> {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            stop: None,
            capture_limit: CAPTURE_LIMIT,
        }
    }

    pub fn with_stop(mut self, stop: Option<&'a AtomicBool>) -> Self {
        self.stop = stop;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn stop_requested(&self) -> bool {
        self.stop.is_some_and(|s| s.load(Ordering::SeqCst))
    }
}

/// Result of a bounded subprocess.
#[derive(Debug, Clone)]
pub struct BoundedOutput {
    /// Exit code; `None` when killed by a signal (including our own timeout/stop kill).
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub stopped: bool,
    /// The child's pid; `0` when a stop was already requested and nothing was spawned.
    pub pid: u32,
}

impl BoundedOutput {
    pub fn success(&self) -> bool {
        !self.timed_out && !self.stopped && self.code == Some(0)
    }

    /// One-line failure description (last stderr line or the exit status).
    pub fn failure_text(&self) -> String {
        if self.timed_out {
            return "timed out".to_string();
        }
        if self.stopped {
            return "stopped".to_string();
        }
        let err = self.stderr.trim();
        let line = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        match (line.is_empty(), self.code) {
            (false, _) => line.to_string(),
            (true, Some(c)) => format!("exit status {c}"),
            (true, None) => "killed by a signal".to_string(),
        }
    }

    /// Multi-line failure cause for user-facing warnings (forge.md §5.4).
    ///
    /// Same `timed out` / `stopped` precedence as [`Self::failure_text`]. Otherwise git's
    /// `fatal:`/`error:` stderr lines (at most [`SUMMARY_MAX_LINES`]) joined with `; `, falling
    /// back to [`Self::failure_text`] when there are none. URL credentials are redacted over the
    /// complete text *before* it is bounded to [`SUMMARY_MAX_CHARS`], so a cut can never leave a
    /// fragment of a secret behind. Mention neutralization is the caller's job (`src/git` stays
    /// forge-free).
    pub fn failure_summary(&self) -> String {
        if self.timed_out || self.stopped {
            return self.failure_text();
        }
        let selected: Vec<&str> = self
            .stderr
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("fatal:") || l.starts_with("error:"))
            .take(SUMMARY_MAX_LINES)
            .collect();
        let text = if selected.is_empty() {
            self.failure_text()
        } else {
            selected.join("; ")
        };
        bound_chars(&redact_url_credentials(&text), SUMMARY_MAX_CHARS)
    }
}

/// Maximum `fatal:`/`error:` lines kept by [`BoundedOutput::failure_summary`].
pub const SUMMARY_MAX_LINES: usize = 3;
/// Character bound (before the `…` marker) of [`BoundedOutput::failure_summary`].
pub const SUMMARY_MAX_CHARS: usize = 300;

/// Replace the userinfo of every `scheme://<userinfo>@` with `***`.
///
/// userinfo is the maximal run of non-`/`, non-whitespace characters after `://` up to the
/// *last* `@` before the next `/` or whitespace (so `u:p@ss@h` redacts `u:p@ss`).
pub fn redact_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find("://") {
        let (head, tail) = rest.split_at(idx + 3);
        out.push_str(head);
        let authority_end = tail
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(tail.len());
        let authority = &tail[..authority_end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***");
                rest = &tail[at..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// Cap `text` at `max` chars on a char boundary, appending `…` when cut.
pub fn bound_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

/// A [`WorktreeLock`] handed to the spawned child: the child inherits the fd (the executor's copy
/// is closed right after spawn), so the lock lives exactly as long as the child's process tree.
pub struct InheritLock {
    pub lock: WorktreeLock,
    /// Holder label recorded in the lock file's diagnostics.
    pub holder: String,
}

/// A non-interactive `git` command in `dir` (see the module docs for the environment).
pub fn git_command(dir: &Path, args: &[&str]) -> Command {
    git_command_with_stop(dir, args, None)
}

/// [`git_command`] whose `core.sshCommand` probe is itself bounded and stop-aware.
pub fn git_command_with_stop(dir: &Path, args: &[&str], stop: Option<&AtomicBool>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_remove("AB_INTERACTIVE_TOKEN");
    cmd.current_dir(dir);
    cmd.args(["-c", "credential.interactive=never"]);
    cmd.args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if cfg!(unix) {
        cmd.env("GIT_ASKPASS", "/bin/false");
        cmd.env("SSH_ASKPASS", "/bin/false");
    } else {
        cmd.env_remove("GIT_ASKPASS");
    }
    if std::env::var_os("GIT_SSH_COMMAND").is_none() && !has_core_ssh_command(dir, stop) {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    cmd
}

/// Bound for the `core.sshCommand` probe (a local config read).
const SSH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the user configured `core.sshCommand` (then we must not override it with
/// `GIT_SSH_COMMAND`). Bounded and stop-aware like every other finalizer Git child; a timeout,
/// stop or failure counts as "not configured".
fn has_core_ssh_command(dir: &Path, stop: Option<&AtomicBool>) -> bool {
    let mut cmd = Command::new("git");
    cmd.env_remove("AB_INTERACTIVE_TOKEN");
    cmd.current_dir(dir)
        .args(["config", "--get", "core.sshCommand"]);
    run_bounded(
        cmd,
        BoundedGit::new(SSH_PROBE_TIMEOUT).with_stop(stop),
        None,
    )
    .is_ok_and(|o| o.success() && !o.stdout.trim().is_empty())
}

/// Runs `git <args>` in `dir` within `opts`.
pub fn run_git_bounded(dir: &Path, args: &[&str], opts: BoundedGit<'_>) -> Result<BoundedOutput> {
    run_bounded(git_command_with_stop(dir, args, opts.stop), opts, None)
}

// --- Bounded local helpers (finalizer cleanup, refresh and parent probes) ----------------------

/// Marker error: a bounded Git operation was interrupted by its `stop` flag. Callers downcast it
/// to leave the step pending (`Interrupted`) rather than recording a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitStopped;

impl std::fmt::Display for GitStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("git operation stopped")
    }
}

impl std::error::Error for GitStopped {}

/// Whether `err` (anywhere in its chain) is a [`GitStopped`].
pub fn is_git_stopped(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|e| e.downcast_ref::<GitStopped>().is_some())
}

/// Default bound for short local probes (`rev-parse`, `show-ref`, `status`, `worktree list`).
pub const LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Disables fsmonitor (which may spawn a configured daemon/hook) for read-only probes.
const NO_FSMONITOR: &[&str] = &["-c", "core.fsmonitor=false"];

fn checked(o: BoundedOutput, what: &str) -> Result<BoundedOutput> {
    if o.stopped {
        return Err(GitStopped.into());
    }
    if o.timed_out {
        anyhow::bail!("`git {what}` timed out");
    }
    Ok(o)
}

fn with_quiet<'a>(pre: &[&'a str], args: &[&'a str]) -> Vec<&'a str> {
    let mut v = pre.to_vec();
    v.extend_from_slice(args);
    v
}

/// Bounded `git status --porcelain` emptiness check (fsmonitor disabled).
pub fn is_clean_bounded(dir: &Path, opts: BoundedGit<'_>) -> Result<bool> {
    let o = checked(
        run_git_bounded(
            dir,
            &with_quiet(NO_FSMONITOR, &["status", "--porcelain"]),
            opts,
        )?,
        "status",
    )?;
    if !o.success() {
        anyhow::bail!(
            "`git status` failed in {}: {}",
            dir.display(),
            o.failure_text()
        );
    }
    Ok(o.stdout.trim().is_empty())
}

/// Bounded `git rev-parse HEAD`.
pub fn head_sha_bounded(dir: &Path, opts: BoundedGit<'_>) -> Result<String> {
    let o = checked(
        run_git_bounded(dir, &["rev-parse", "HEAD"], opts)?,
        "rev-parse",
    )?;
    if !o.success() {
        anyhow::bail!(
            "`git rev-parse HEAD` failed in {}: {}",
            dir.display(),
            o.failure_text()
        );
    }
    Ok(o.stdout.trim().to_string())
}

/// Bounded `refs/heads/<branch>` existence check.
pub fn branch_exists_bounded(repo_root: &Path, branch: &str, opts: BoundedGit<'_>) -> Result<bool> {
    let o = checked(
        run_git_bounded(
            repo_root,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
            opts,
        )?,
        "show-ref",
    )?;
    match o.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!("`git show-ref` failed for `{branch}`: {}", o.failure_text()),
    }
}

/// Resolve a linked worktree's repository without blocking supervisor shutdown.
pub(crate) fn common_dir_bounded(dir: &Path, opts: BoundedGit<'_>) -> Result<std::path::PathBuf> {
    let out = checked(
        run_git_bounded(dir, &["rev-parse", "--git-common-dir"], opts)?,
        "rev-parse",
    )?;
    if !out.success() {
        anyhow::bail!(
            "cannot resolve repository for {}: {}",
            dir.display(),
            out.failure_text()
        );
    }
    Ok(dir.join(out.stdout.trim_end_matches('\n')).canonicalize()?)
}

/// Bounded `git worktree list --porcelain` (capture sized for many worktrees).
pub fn list_worktrees_bounded(
    repo_root: &Path,
    opts: BoundedGit<'_>,
) -> Result<Vec<super::WorktreeInfo>> {
    let mut opts = opts;
    opts.capture_limit = opts.capture_limit.max(8 * 1024 * 1024);
    let o = checked(
        run_git_bounded(repo_root, &["worktree", "list", "--porcelain"], opts)?,
        "worktree list",
    )?;
    if !o.success() {
        anyhow::bail!(
            "`git worktree list --porcelain` failed in {}: {}",
            repo_root.display(),
            o.failure_text()
        );
    }
    Ok(super::parse_worktree_list_porcelain(&o.stdout))
}

/// Bounded `git worktree prune`; only a stop is reported (prune is best effort).
fn prune_worktrees_bounded(repo_root: &Path, opts: BoundedGit<'_>) -> Result<()> {
    checked(
        run_git_bounded(repo_root, &["worktree", "prune"], opts)?,
        "worktree prune",
    )?;
    Ok(())
}

/// Bounded [`super::find_worktree_for_branch`].
pub fn find_worktree_for_branch_bounded(
    repo_root: &Path,
    branch: &str,
    opts: BoundedGit<'_>,
) -> Result<Option<std::path::PathBuf>> {
    for entry in list_worktrees_bounded(repo_root, opts)? {
        if entry.branch.as_deref() != Some(branch) {
            continue;
        }
        if !entry.path.exists() || entry.prunable {
            if entry.locked {
                anyhow::bail!(
                    "worktree at {} for `{branch}` is locked and missing/prunable on disk",
                    entry.path.display()
                );
            }
            // Prune is best effort, but a stop must not be swallowed: the caller would go on
            // to treat the branch as not checked out.
            if let Err(e) = prune_worktrees_bounded(repo_root, opts.with_timeout(LOCAL_GIT_TIMEOUT))
                && is_git_stopped(&e)
            {
                return Err(e);
            }
            return Ok(None);
        }
        return Ok(Some(entry.path));
    }
    Ok(None)
}

/// Bounded, stop-aware [`super::remove_worktree`] (fsmonitor disabled). A missing worktree is
/// pruned and tolerated.
pub fn remove_worktree_bounded(
    repo_root: &Path,
    worktree_path: &Path,
    opts: BoundedGit<'_>,
) -> Result<()> {
    let local = opts.with_timeout(opts.timeout.min(LOCAL_GIT_TIMEOUT));
    if !worktree_path.exists() {
        return prune_worktrees_bounded(repo_root, local);
    }
    let wt_str = worktree_path.to_str().context("non-UTF8 worktree path")?;
    let o = checked(
        run_git_bounded(
            repo_root,
            &with_quiet(NO_FSMONITOR, &["worktree", "remove", "--force", wt_str]),
            opts,
        )?,
        "worktree remove",
    )?;
    if !o.success() {
        anyhow::bail!("failed to remove worktree `{wt_str}`: {}", o.failure_text());
    }
    prune_worktrees_bounded(repo_root, local)
}

/// Bounded, stop-aware [`super::delete_branch`]. The repository's `reference-transaction` hook
/// still runs (it observes a real ref deletion), but within the bound: a hung hook is killed
/// with its process group.
pub fn delete_branch_bounded(repo_root: &Path, branch: &str, opts: BoundedGit<'_>) -> Result<()> {
    if !branch_exists_bounded(
        repo_root,
        branch,
        opts.with_timeout(opts.timeout.min(LOCAL_GIT_TIMEOUT)),
    )? {
        return Ok(());
    }
    let o = checked(
        run_git_bounded(repo_root, &["branch", "-D", branch], opts)?,
        "branch -D",
    )?;
    if !o.success() {
        anyhow::bail!("failed to delete branch `{branch}`: {}", o.failure_text());
    }
    Ok(())
}

/// Runs an arbitrary prepared command with the bounded wait/capture/kill loop. With
/// `inherit_lock`, the lock fd is made inheritable **in the child only** (`pre_exec` clears
/// `FD_CLOEXEC`, preserving the other fd flags) and the executor's fd is closed after spawn.
/// Spawn and `pre_exec` failures are returned as errors (the lock is then released with our fd).
pub fn run_bounded(
    cmd: Command,
    opts: BoundedGit<'_>,
    inherit_lock: Option<InheritLock>,
) -> Result<BoundedOutput> {
    let pass = match inherit_lock {
        Some(il) => LockPass::HandOff(il),
        None => LockPass::None,
    };
    let run = run_bounded_inner(cmd, opts, pass, StdoutMode::HeadTail)?;
    Ok(BoundedOutput {
        code: run.code,
        stdout: match run.stdout {
            StdoutOut::Text(s) => s,
            StdoutOut::Raw { bytes, .. } => String::from_utf8_lossy(&bytes).into_owned(),
        },
        stderr: run.stderr,
        timed_out: run.timed_out,
        stopped: run.stopped,
        pid: run.pid,
    })
}

/// Result of [`run_bounded_sharing_lock`]: stdout is the **complete** raw byte stream (never
/// rendered, never head/tail-truncated) only when neither `stdout_overflow` nor
/// `stdout_incomplete` is set; otherwise it is a prefix that must not be parsed. stderr is the
/// usual lossy head/tail capture, for diagnostics only.
#[derive(Debug, Clone)]
pub struct RawBoundedOutput {
    /// Exit code; `None` when killed by a signal (including our own timeout/stop kill).
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    /// The child wrote more than the capture limit: `stdout` is incomplete and must not be parsed.
    pub stdout_overflow: bool,
    /// stdout was not read to a clean end of file: a read error, a panicked drain, or the pipe
    /// still open when the bounded drain join expired after the child was reaped (e.g. held by a
    /// detached descendant that escaped the group kill). `stdout` is a prefix of unknown
    /// completeness and must not be parsed. Independent of `stdout_overflow`.
    pub stdout_incomplete: bool,
    pub stderr: String,
    pub timed_out: bool,
    pub stopped: bool,
    /// The child's pid; `0` when a stop was already requested and nothing was spawned.
    pub pid: u32,
}

impl RawBoundedOutput {
    /// Timeout and stop beat any exit code (a killed child can still report `0`).
    pub fn success(&self) -> bool {
        !self.timed_out && !self.stopped && self.code == Some(0)
    }
}

/// [`run_bounded`] for a caller that runs a **sequence** of Git children under one
/// [`WorktreeLock`] (the local merge CLI into a parent, forge.md §5.1.6): the lock fd is made
/// inheritable in the child only, the child gets its own process group and no parent-death signal
/// (as in a hand-off), and the lock's diagnostics name the child while it runs. Unlike a hand-off
/// the caller **keeps** its fd, so the lock stays held between children; after the child is
/// reaped the diagnostics name the caller again (`mark_in_process(holder)`). If the caller dies
/// mid-child, the child (and every descendant that keeps the fd) keeps the lock until it exits.
///
/// stdout is captured completely up to `opts.capture_limit` bytes; beyond that the rest is drained
/// and discarded and `stdout_overflow` is set. The drain join stays bounded (`DRAIN_JOIN` after
/// the reap); if stdout was not read to a clean EOF by then, `stdout_incomplete` is set. stderr
/// uses the default head/tail capture.
pub fn run_bounded_sharing_lock(
    cmd: Command,
    opts: BoundedGit<'_>,
    lock: &WorktreeLock,
    holder: &str,
) -> Result<RawBoundedOutput> {
    let run = run_bounded_inner(
        cmd,
        opts,
        LockPass::Share { lock, holder },
        StdoutMode::Complete,
    );
    // Whatever happened (spawn failure, stop before spawn, normal reap), the caller is the
    // in-process holder again.
    lock.mark_in_process(holder);
    let run = run?;
    let (stdout, stdout_overflow, stdout_incomplete) = match run.stdout {
        StdoutOut::Raw {
            bytes,
            overflow,
            eof,
        } => (bytes, overflow, !eof),
        // Unreachable for `StdoutMode::Complete`; a rendered capture is never parseable.
        StdoutOut::Text(s) => (s.into_bytes(), false, true),
    };
    Ok(RawBoundedOutput {
        code: run.code,
        stdout,
        stdout_overflow,
        stdout_incomplete,
        stderr: run.stderr,
        timed_out: run.timed_out,
        stopped: run.stopped,
        pid: run.pid,
    })
}

/// How a spawn passes a [`WorktreeLock`] to its child.
enum LockPass<'a> {
    None,
    /// The child inherits the fd and the executor's copy is closed right after spawn.
    HandOff(InheritLock),
    /// The child inherits the fd and the caller keeps its own copy.
    Share {
        lock: &'a WorktreeLock,
        holder: &'a str,
    },
}

#[derive(Clone, Copy)]
enum StdoutMode {
    HeadTail,
    Complete,
}

enum StdoutOut {
    Text(String),
    /// `eof`: the drain read the pipe to a clean EOF and was joined within `DRAIN_JOIN`.
    Raw {
        bytes: Vec<u8>,
        overflow: bool,
        eof: bool,
    },
}

struct InnerRun {
    code: Option<i32>,
    stdout: StdoutOut,
    stderr: String,
    timed_out: bool,
    stopped: bool,
    pid: u32,
}

fn run_bounded_inner(
    cmd: Command,
    opts: BoundedGit<'_>,
    pass: LockPass<'_>,
    mode: StdoutMode,
) -> Result<InnerRun> {
    // A stop raised before spawn is reported deterministically (a fast child could otherwise
    // exit before the first poll and hide it). Nothing is spawned; a lock hand-off is dropped.
    if opts.stop_requested() {
        drop(pass);
        return Ok(InnerRun {
            code: None,
            stdout: match mode {
                StdoutMode::HeadTail => StdoutOut::Text(String::new()),
                // Nothing was spawned or read: never a complete capture.
                StdoutMode::Complete => StdoutOut::Raw {
                    bytes: Vec::new(),
                    overflow: false,
                    eof: false,
                },
            },
            stderr: String::new(),
            timed_out: false,
            stopped: true,
            pid: 0,
        });
    }
    let child = spawn_piped(cmd, pass)?;
    let mut group = GroupChild::new(child);
    let pid = group.pid();
    enum OutCap {
        HeadTail(Capture),
        Complete(CompleteCapture),
    }
    let out_cap = match mode {
        StdoutMode::HeadTail => OutCap::HeadTail(Capture::new(opts.capture_limit)),
        StdoutMode::Complete => OutCap::Complete(CompleteCapture::new(opts.capture_limit)),
    };
    let err_cap = Capture::new(match mode {
        StdoutMode::HeadTail => opts.capture_limit,
        StdoutMode::Complete => CAPTURE_LIMIT,
    });
    let out_h = group.child.stdout.take().map(|s| match &out_cap {
        OutCap::HeadTail(c) => {
            let c = c.clone();
            spawn_drain(s, move |b| c.push(b))
        }
        OutCap::Complete(c) => {
            let c = c.clone();
            spawn_drain(s, move |b| c.push(b))
        }
    });
    let err_h = group.child.stderr.take().map(|s| {
        let c = err_cap.clone();
        spawn_drain(s, move |b| c.push(b))
    });

    let deadline = Instant::now() + opts.timeout;
    let (mut timed_out, mut stopped) = (false, false);
    loop {
        if let LeaderState::Exited(_) = group.peek_exit() {
            break;
        }
        if opts.stop_requested() {
            stopped = true;
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        thread::sleep(POLL);
    }
    let code = if timed_out || stopped {
        group.term_kill_and_reap(TERM_GRACE)
    } else {
        // Exited on its own: kill any leftover group member (it may hold our pipes) and reap.
        group.terminate_and_reap(Duration::ZERO)
    };
    let join_deadline = Instant::now() + DRAIN_JOIN;
    // A timed-out join detaches the thread; its partial buffer is still readable below. Only a
    // joined drain that reported a clean EOF proves stdout is complete (a missing pipe, a read
    // error, a panic or an unfinished join all leave it of unknown completeness).
    let out_eof =
        out_h.is_some_and(|h| matches!(proc_group::join_until(h, join_deadline), Some(Ok(true))));
    if let Some(h) = err_h {
        let _ = proc_group::join_until(h, join_deadline);
    }
    Ok(InnerRun {
        code,
        stdout: match out_cap {
            OutCap::HeadTail(c) => StdoutOut::Text(c.render()),
            OutCap::Complete(c) => {
                let (bytes, overflow) = c.take();
                StdoutOut::Raw {
                    bytes,
                    overflow,
                    eof: out_eof,
                }
            }
        },
        stderr: err_cap.render(),
        timed_out,
        stopped,
        pid,
    })
}

/// The spawn half of [`run_bounded`]: own process group, piped stdout/stderr, null stdin, and,
/// with a lock pass, the lock fd made inheritable **in the child only**
/// ([`WorktreeLock::inherit_in_child`]). A lock-carrying child gets no parent-death signal. After
/// a successful spawn the lock's diagnostics name the child; a hand-off then closes the
/// executor's fd (`WorktreeLock`'s drop: close only, never `LOCK_UN`), so the child's process
/// tree is the sole holder, while a share keeps the caller's fd. A spawn or `pre_exec` failure is
/// returned as an error (a hand-off lock is then released with our fd).
fn spawn_piped(mut cmd: Command, pass: LockPass<'_>) -> Result<std::process::Child> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A lock-carrying child must outlive a killed executor (the kernel then keeps the lock held
    // until it exits), so it gets no parent-death signal.
    proc_group::configure_group(&mut cmd, matches!(pass, LockPass::None));
    #[cfg(unix)]
    match &pass {
        LockPass::None => {}
        LockPass::HandOff(il) => il.lock.inherit_in_child(&mut cmd),
        LockPass::Share { lock, .. } => lock.inherit_in_child(&mut cmd),
    }
    let program = format!("{:?}", cmd.get_program());
    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {program}"))?;
    let pid = child.id();
    let diag = |holder: String| LockDiag {
        pid,
        pgid: pid,
        started_at: crate::board::now_rfc3339(),
        holder,
    };
    match pass {
        LockPass::None => {}
        LockPass::HandOff(il) => {
            let _ = il.lock.write_diag(&diag(il.holder));
            // Close the executor's copy: from here on only the child (and its descendants) hold it.
            drop(il.lock);
        }
        LockPass::Share { lock, holder } => {
            let _ = lock.write_diag(&diag(holder.to_string()));
        }
    }
    Ok(child)
}

/// Test seam: [`run_bounded`]'s production spawn + lock hand-off, without the wait loop. The
/// caller owns (and must reap) the returned child, which runs in its own process group.
#[doc(hidden)]
pub fn spawn_with_inherited_lock(
    cmd: Command,
    inherit_lock: InheritLock,
) -> Result<std::process::Child> {
    spawn_piped(cmd, LockPass::HandOff(inherit_lock))
}

/// Test seam: [`run_bounded_sharing_lock`]'s production spawn + lock share, without the wait
/// loop. Returns once the child is running; the caller keeps `lock` (and may drop it while the
/// child runs) and owns (and must reap) the child, which runs in its own process group.
#[doc(hidden)]
pub fn spawn_with_shared_lock(
    cmd: Command,
    lock: &WorktreeLock,
    holder: &str,
) -> Result<std::process::Child> {
    spawn_piped(cmd, LockPass::Share { lock, holder })
}

/// Complete capture up to `limit` bytes: past the limit the rest is drained and discarded (so the
/// child never blocks on a full pipe) and `overflow` is set. Never rendered or truncated in the
/// middle: callers either parse every byte or refuse.
#[derive(Clone)]
struct CompleteCapture(Arc<Mutex<(Vec<u8>, usize, bool)>>);

impl CompleteCapture {
    fn new(limit: usize) -> Self {
        Self(Arc::new(Mutex::new((Vec::new(), limit, false))))
    }

    fn push(&self, bytes: &[u8]) {
        let Ok(mut c) = self.0.lock() else { return };
        let (buf, limit, overflow) = &mut *c;
        let room = limit.saturating_sub(buf.len());
        let take = room.min(bytes.len());
        buf.extend_from_slice(&bytes[..take]);
        if take < bytes.len() {
            *overflow = true;
        }
    }

    fn take(&self) -> (Vec<u8>, bool) {
        match self.0.lock() {
            Ok(mut c) => (std::mem::take(&mut c.0), c.2),
            // A poisoned capture cannot be trusted to be complete.
            Err(_) => (Vec::new(), true),
        }
    }
}

/// Head + tail capture that drops the middle once `limit` is exceeded.
#[derive(Clone)]
struct Capture(Arc<Mutex<CaptureInner>>);

struct CaptureInner {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_limit: usize,
    tail_limit: usize,
    omitted: usize,
}

const OMIT_MARKER_RESERVE: usize = 64;

impl Capture {
    fn new(limit: usize) -> Self {
        let usable = limit.saturating_sub(OMIT_MARKER_RESERVE);
        Self(Arc::new(Mutex::new(CaptureInner {
            head: Vec::new(),
            tail: VecDeque::new(),
            head_limit: usable / 2,
            tail_limit: usable - usable / 2,
            omitted: 0,
        })))
    }

    fn push(&self, mut bytes: &[u8]) {
        let Ok(mut c) = self.0.lock() else { return };
        let room = c.head_limit.saturating_sub(c.head.len());
        let take = room.min(bytes.len());
        c.head.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= c.tail_limit {
            let skip = bytes.len() - c.tail_limit;
            c.omitted += c.tail.len() + skip;
            c.tail.clear();
            bytes = &bytes[skip..];
        } else {
            let overflow = (c.tail.len() + bytes.len()).saturating_sub(c.tail_limit);
            c.tail.drain(..overflow);
            c.omitted += overflow;
        }
        c.tail.extend(bytes.iter().copied());
    }

    fn render(&self) -> String {
        let Ok(c) = self.0.lock() else {
            return String::new();
        };
        let mut out = String::from_utf8_lossy(&c.head).into_owned();
        if c.omitted > 0 {
            out.push_str(&format!("\n…[{} bytes omitted]…\n", c.omitted));
        }
        let tail: Vec<u8> = c.tail.iter().copied().collect();
        out.push_str(&String::from_utf8_lossy(&tail));
        out
    }
}

/// Drains `r` into `push` on a thread. The thread's result is `true` only for a clean EOF; a read
/// error ends the drain with `false` (the stream is then of unknown completeness).
fn spawn_drain<R: Read + Send + 'static>(
    mut r: R,
    push: impl Fn(&[u8]) + Send + 'static,
) -> thread::JoinHandle<bool> {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) => return true,
                Ok(n) => push(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_keeps_head_and_tail_within_limit() {
        let cap = Capture::new(1024);
        for i in 0..1000u32 {
            cap.push(format!("line {i:05}\n").as_bytes());
        }
        let s = cap.render();
        assert!(s.len() <= 1024, "{}", s.len());
        assert!(s.starts_with("line 00000"));
        assert!(s.trim_end().ends_with("line 00999"));
        assert!(s.contains("bytes omitted"));

        let small = Capture::new(1024);
        small.push(b"hello");
        assert_eq!(small.render(), "hello");
    }

    /// Only a clean EOF reports the drained stream as complete; a read error does not.
    #[test]
    fn drain_reports_clean_eof_only() {
        struct FailAfter(bool);
        impl Read for FailAfter {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if std::mem::replace(&mut self.0, true) {
                    Err(std::io::Error::other("boom"))
                } else {
                    buf[..3].copy_from_slice(b"abc");
                    Ok(3)
                }
            }
        }
        let cap = CompleteCapture::new(1024);
        let c = cap.clone();
        assert!(
            !spawn_drain(FailAfter(false), move |b| c.push(b))
                .join()
                .unwrap()
        );
        assert_eq!(cap.take(), (b"abc".to_vec(), false));

        let cap = CompleteCapture::new(1024);
        let c = cap.clone();
        let eof = spawn_drain(std::io::Cursor::new(b"abc".to_vec()), move |b| c.push(b));
        assert!(eof.join().unwrap());
        assert_eq!(cap.take(), (b"abc".to_vec(), false));
    }

    fn failed(stderr: &str) -> BoundedOutput {
        BoundedOutput {
            code: Some(128),
            stdout: String::new(),
            stderr: stderr.to_string(),
            timed_out: false,
            stopped: false,
            pid: 1,
        }
    }

    #[test]
    fn failure_summary_prefers_fatal_lines() {
        let o = failed(
            "warning: something minor\n\
             fatal: '/nonexistent.git' does not appear to be a git repository\n\
             fatal: Could not read from remote repository.\n\
             \n\
             Please make sure you have the correct access rights\n\
             and the repository exists.\n",
        );
        let s = o.failure_summary();
        assert_eq!(
            s,
            "fatal: '/nonexistent.git' does not appear to be a git repository; \
             fatal: Could not read from remote repository."
        );
        assert!(!s.contains("repository exists."));
        // `failure_text` is unchanged for its other callers.
        assert_eq!(o.failure_text(), "and the repository exists.");

        let many = failed("error: a\nerror: b\nfatal: c\nfatal: d\n");
        assert_eq!(many.failure_summary(), "error: a; error: b; fatal: c");
    }

    #[test]
    fn failure_summary_redacts_before_truncating() {
        let o = failed("fatal: unable to access 'https://u:Zq9SECRETzq9@h/x': 403\n");
        let s = o.failure_summary();
        assert!(!s.contains("Zq9SECRETzq9"), "{s}");
        assert!(s.contains("https://***@h/x"), "{s}");

        // A credential straddling the 300-char cut leaves no fragment behind.
        let secret = "Zq9S3CR3TabcdefghijklmnopqrstuvwxyzQ9Zq9";
        assert_eq!(secret.len(), 40);
        let pad = "x".repeat(280);
        let o = failed(&format!("fatal: {pad} https://u:{secret}@h/x\n"));
        let s = o.failure_summary();
        assert!(s.chars().count() <= SUMMARY_MAX_CHARS + 1, "{}", s.len());
        let chars: Vec<char> = secret.chars().collect();
        for w in chars.windows(8) {
            let w: String = w.iter().collect();
            assert!(!s.contains(&w), "fragment {w} leaked: {s}");
        }
    }

    #[test]
    fn failure_summary_fallback_path() {
        let o = failed("remote: https://u:Zq9SECRETzq9@h/x denied\n");
        let s = o.failure_summary();
        assert!(!s.contains("Zq9SECRETzq9"), "{s}");
        assert_eq!(s, "remote: https://***@h/x denied");

        let long = failed(&format!("remote: {}\n", "y".repeat(2048)));
        let s = long.failure_summary();
        assert!(s.chars().count() <= SUMMARY_MAX_CHARS + 1);
        assert!(s.ends_with('…'));

        assert_eq!(failed("").failure_summary(), "exit status 128");
        let multibyte = failed(&format!("remote: {}\n", "é".repeat(400)));
        assert_eq!(multibyte.failure_summary().chars().count(), 301);
    }

    #[test]
    fn failure_summary_precedence() {
        let mut o = failed("fatal: nope\n");
        o.timed_out = true;
        assert_eq!(o.failure_summary(), "timed out");
        let mut o = failed("fatal: nope\n");
        o.stopped = true;
        assert_eq!(o.failure_summary(), "stopped");
    }

    #[test]
    fn redact_url_credentials_cases() {
        assert_eq!(redact_url_credentials("no url here"), "no url here");
        assert_eq!(
            redact_url_credentials("ssh://git@h:22/x and https://h/y"),
            "ssh://***@h:22/x and https://h/y"
        );
        assert_eq!(
            redact_url_credentials("https://u:p@ss@h/x"),
            "https://***@h/x"
        );
        assert_eq!(redact_url_credentials("a https://u:p@h"), "a https://***@h");
        assert_eq!(redact_url_credentials("trailing ://"), "trailing ://");
    }
}
