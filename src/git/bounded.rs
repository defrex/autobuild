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
    let mut cmd = Command::new("git");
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
    if std::env::var_os("GIT_SSH_COMMAND").is_none() && !has_core_ssh_command(dir) {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    cmd
}

fn has_core_ssh_command(dir: &Path) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(["config", "--get", "core.sshCommand"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.trim_ascii().is_empty())
}

/// Runs `git <args>` in `dir` within `opts`.
pub fn run_git_bounded(dir: &Path, args: &[&str], opts: BoundedGit<'_>) -> Result<BoundedOutput> {
    run_bounded(git_command(dir, args), opts, None)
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
    let child = spawn_piped(cmd, inherit_lock)?;
    let mut group = GroupChild::new(child);
    let pid = group.pid();
    let out_cap = Capture::new(opts.capture_limit);
    let err_cap = Capture::new(opts.capture_limit);
    let out_h = group
        .child
        .stdout
        .take()
        .map(|s| spawn_drain(s, out_cap.clone()));
    let err_h = group
        .child
        .stderr
        .take()
        .map(|s| spawn_drain(s, err_cap.clone()));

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
    for h in [out_h, err_h].into_iter().flatten() {
        // A timed-out join detaches the thread; its partial buffer is still readable below.
        let _ = proc_group::join_until(h, join_deadline);
    }
    Ok(BoundedOutput {
        code,
        stdout: out_cap.render(),
        stderr: err_cap.render(),
        timed_out,
        stopped,
        pid,
    })
}

/// The spawn half of [`run_bounded`]: own process group, piped stdout/stderr, null stdin, and,
/// with `inherit_lock`, the lock fd made inheritable **in the child only** (`pre_exec` clears
/// `FD_CLOEXEC`, preserving the other fd flags). After a successful spawn the lock's diagnostics
/// are written and the executor's fd is closed (`WorktreeLock`'s drop: close only, never
/// `LOCK_UN`), so the child's process tree is the sole holder. A spawn or `pre_exec` failure is
/// returned as an error and the lock is released with our fd.
fn spawn_piped(mut cmd: Command, inherit_lock: Option<InheritLock>) -> Result<std::process::Child> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A lock-carrying child must outlive a killed executor (the kernel then keeps the lock held
    // until it exits), so it gets no parent-death signal.
    proc_group::configure_group(&mut cmd, inherit_lock.is_none());
    #[cfg(unix)]
    if let Some(il) = &inherit_lock {
        use std::os::unix::process::CommandExt;
        let fd = il.lock.raw_fd();
        // SAFETY: the closure runs in the forked child before `exec` and only calls the
        // async-signal-safe `fcntl`; `fd` stays open in the parent until after `spawn` returns.
        unsafe {
            cmd.pre_exec(move || {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let program = format!("{:?}", cmd.get_program());
    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {program}"))?;
    if let Some(il) = inherit_lock {
        let pid = child.id();
        let _ = il.lock.write_diag(&LockDiag {
            pid,
            pgid: pid,
            started_at: crate::board::now_rfc3339(),
            holder: il.holder,
        });
        // Close the executor's copy: from here on only the child (and its descendants) hold it.
        drop(il.lock);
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
    spawn_piped(cmd, Some(inherit_lock))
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

fn spawn_drain<R: Read + Send + 'static>(mut r: R, cap: Capture) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => cap.push(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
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
}
