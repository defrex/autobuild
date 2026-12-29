//! One bounded, cancellable hook command run (runtime.md §1 "Command hooks").
//!
//! Everything runs on the calling thread and no helper thread is started, so nothing can outlive
//! the call. stdout/stderr go to an append-mode log file (no pipes to drain); stdin is a
//! non-blocking pipe written in poll slices. Every wait is a poll with a timeout or a sliced
//! leader check, so the call returns by `deadline + grace` even when an escaped descendant holds
//! stdin open without reading.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::proc_group::{GroupChild, LeaderState, configure_group};

use super::StopToken;

/// Identity variables of agent turns, never passed to hook commands.
pub const STRIPPED_ENV: &[&str] = &[
    "AB_ACTOR",
    "AB_ROLE",
    "AB_INTERACTIVE_TOKEN",
    "AB_BUILD",
    "AB_BUILD_BRANCH",
    "AB_TARGET_BRANCH",
    "AB_TURN_ID",
    "AB_RESUME_SESSION_ID",
    "AB_RESUME_FROM_TURN_ID",
    "AB_MODEL",
    "AB_RUNNER",
];

/// The hook log is truncated at delivery start once it exceeds this size.
pub const HOOK_LOG_MAX_BYTES: u64 = 1024 * 1024;
/// Bytes of the log (written by this run) kept as the failure tail.
pub const HOOK_ERROR_TAIL_BYTES: u64 = 1024;
/// Longest single poll / leader-check slice.
const SLICE: Duration = Duration::from_millis(50);
const LEADER_SLICE: Duration = Duration::from_millis(20);

/// One command run.
#[derive(Debug, Clone)]
pub struct HookCommandSpec<'a> {
    pub child: Option<&'a crate::context::Child>,
    pub hook: &'a str,
    pub command: &'a str,
    pub repo_root: &'a Path,
    pub log_path: &'a Path,
    pub event: &'a str,
    /// Longest TERM grace (further capped by the stop's hard deadline).
    pub term_grace: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    /// Exit 0 within the timeout.
    Success,
    /// Non-zero exit, signal, timeout or spawn error, with the log tail of this run.
    Failed { reason: String, tail: String },
    /// A stop was requested: neither success nor failure.
    Cancelled,
    /// The supervisor lease was lost (the fence flag was set): neither success nor failure.
    Fenced,
}

fn open_log(path: &Path) -> std::io::Result<(File, u64)> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > HOOK_LOG_MAX_BYTES) {
        File::create(path)?;
    }
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let start = file.metadata()?.len();
    Ok((file, start))
}

fn read_tail(path: &Path, start: u64) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return String::new();
    };
    let from = start
        .max(len.saturating_sub(HOOK_ERROR_TAIL_BYTES))
        .min(len);
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(from)).is_err() || f.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).trim().to_string()
}

#[cfg(unix)]
fn set_nonblocking(stdin: &ChildStdin) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = stdin.as_raw_fd();
    // SAFETY: `fd` is a valid open descriptor owned by `stdin` for the duration of the calls.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Poll result for the stdin write end.
enum WriteReady {
    Ready,
    Timeout,
    Closed,
}

#[cfg(unix)]
fn poll_writable(stdin: &ChildStdin, timeout: Duration) -> WriteReady {
    use std::os::fd::AsRawFd;
    let mut pfd = libc::pollfd {
        fd: stdin.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: `pfd` is a valid pollfd for one descriptor owned by `stdin`.
    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        return if err.kind() == ErrorKind::Interrupted {
            WriteReady::Timeout
        } else {
            WriteReady::Closed
        };
    }
    if rc == 0 {
        return WriteReady::Timeout;
    }
    if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        return WriteReady::Closed;
    }
    if pfd.revents & libc::POLLOUT != 0 {
        WriteReady::Ready
    } else {
        WriteReady::Timeout
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn grace_for(spec: &HookCommandSpec<'_>, stop: &StopToken) -> Duration {
    match stop.hard_deadline() {
        Some(d) => spec.term_grace.min(remaining(d)),
        None => spec.term_grace,
    }
}

/// Inherited environment minus the agent identity variables, plus `AB_HOOK`, `AB_REPO_ROOT` and
/// `AB_EVENT`.
pub(crate) fn configure_env(cmd: &mut Command, spec: &HookCommandSpec<'_>) {
    for key in STRIPPED_ENV {
        cmd.env_remove(key);
    }
    if let Some(child) = spec.child {
        child.apply(cmd);
    } else {
        crate::context::scrub(cmd);
        cmd.env("AB_REPO_ROOT", spec.repo_root);
    }
    cmd.env("AB_HOOK", spec.hook).env("AB_EVENT", spec.event);
}

/// Runs `sh -lc <command>` in the repo root in its own process group, writing `input` to its
/// stdin, until it exits, `deadline` passes (TERM, grace, KILL), `stop` is set (same, then
/// [`HookOutcome::Cancelled`]) or `fence` is set (same, then [`HookOutcome::Fenced`]). Stop and
/// fence are checked every poll slice, independently of whoever sets them. The group is killed
/// after the leader exits.
pub fn run_hook_command(
    spec: &HookCommandSpec<'_>,
    input: &[u8],
    deadline: Instant,
    stop: &StopToken,
    fence: &AtomicBool,
) -> HookOutcome {
    let interrupted = || {
        if stop.is_set() {
            Some(HookOutcome::Cancelled)
        } else if fence.load(Ordering::SeqCst) {
            Some(HookOutcome::Fenced)
        } else {
            None
        }
    };
    if let Some(out) = interrupted() {
        return out;
    }
    let (log, log_start) = match open_log(spec.log_path) {
        Ok(v) => v,
        Err(err) => {
            return HookOutcome::Failed {
                reason: format!("cannot open {}: {err}", spec.log_path.display()),
                tail: String::new(),
            };
        }
    };
    let failed = |reason: String| HookOutcome::Failed {
        reason,
        tail: read_tail(spec.log_path, log_start),
    };
    let (out, err) = match (log.try_clone(), log.try_clone()) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return failed(format!("cannot open log: {e}")),
    };
    drop(log);
    let mut cmd = Command::new("sh");
    cmd.arg("-lc")
        .arg(spec.command)
        .current_dir(spec.child.map_or(spec.repo_root, |c| &c.home))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    configure_env(&mut cmd, spec);
    configure_group(&mut cmd, true);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return failed(format!("spawn failed: {e}")),
    };
    drop(cmd);
    let mut group = GroupChild::new(child);
    let mut stdin = group.child.stdin.take();
    #[cfg(unix)]
    if let Some(s) = &stdin
        && set_nonblocking(s).is_err()
    {
        stdin = None;
    }
    let mut written = 0usize;
    let exit = loop {
        // 1. Feed stdin within one poll slice.
        let mut waited = false;
        if let Some(s) = stdin.as_mut() {
            if written >= input.len() {
                stdin = None; // EOF for the command.
            } else {
                match poll_writable(s, SLICE.min(remaining(deadline))) {
                    WriteReady::Ready => match s.write(&input[written..]) {
                        Ok(n) => written += n,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        // EPIPE and friends: the command stopped reading, which is fine.
                        Err(_) => stdin = None,
                    },
                    WriteReady::Timeout => waited = true,
                    WriteReady::Closed => stdin = None,
                }
            }
        }
        // 2. Leader exit.
        if let LeaderState::Exited(code) = group.peek_exit() {
            break code;
        }
        // 3. Stop / fence / deadline.
        if let Some(out) = interrupted() {
            drop(stdin.take());
            group.term_kill_and_reap(grace_for(spec, stop));
            return out;
        }
        if Instant::now() >= deadline {
            drop(stdin.take());
            group.term_kill_and_reap(grace_for(spec, stop));
            if let Some(out) = interrupted() {
                return out;
            }
            return failed("timed out".to_string());
        }
        if stdin.is_none() && !waited {
            thread::sleep(LEADER_SLICE.min(remaining(deadline)));
        }
    };
    drop(stdin);
    // Kill whatever the leader left behind in its group, and reap.
    let reaped = group.term_kill_and_reap(Duration::ZERO);
    match exit.or(reaped) {
        Some(0) => HookOutcome::Success,
        Some(code) => failed(format!("exit {code}")),
        None => failed("killed by a signal".to_string()),
    }
}

#[cfg(test)]
mod tests;
