//! Per-worktree `flock(2)` lock (forge.md §5.4, R4-2).
//!
//! The Board `worktree-write:<slug>` lease serializes *live* writers. It cannot keep a Git child
//! of a killed, aborted or stopped executor out of a later writer's way, because that child can
//! outlive the lease TTL. This lock closes that gap: it is a `flock` on
//! `.autobuild/locks/worktree-<slug>.lock` (outside every worktree), and a `flock` belongs to the
//! *open file description*. It is inherited across `fork`/`exec`, survives the original process
//! closing its own fd, and the kernel releases it only when the **last** fd referring to it is
//! closed, which includes process death by any signal.
//!
//! Rules (plan-review #1320, note 3):
//! - [`WorktreeLock`]'s `Drop` only **closes** its fd. It never calls `flock(LOCK_UN)`, which would
//!   release the lock for every holder of the description, including a Git child that inherited it.
//! - The lock file is never unlinked or replaced while holders may exist; a fresh `open` of the
//!   same path always contends with live holders.
//! - Contention fails closed without depending on the diagnostic contents of the file
//!   ([`LockDiag`] is only used to name the holder in messages).
//!
//! The guarantee covers the process that inherited the fd and every descendant that keeps it open.
//! A descendant that deliberately closes inherited fds and then outlives Git is not covered;
//! parent fast-forwards run with hooks, auto-gc, maintenance and fsmonitor disabled so a plain
//! `--ff-only` has no such descendant.
//!
//! There are two ways to hand the lock to a Git child (both via [`WorktreeLock::inherit_in_child`]):
//! - **hand-off** (the parent sync's ff, `git::run_bounded`): the executor closes its own fd right
//!   after spawn, so the child's process tree is the sole holder;
//! - **share** (the local merge CLI into a parent, `git::run_bounded_sharing_lock`, T-72): the CLI
//!   keeps its fd across its sequence of Git children, and each child also holds the description,
//!   so a SIGKILLed CLI still excludes writers until its in-flight Git child exits. Local-merge
//!   hooks stay enabled (only auto-gc, maintenance and fsmonitor are off), so a hook descendant
//!   that closes its inherited fds is not covered, and one that escapes the group (`setsid`)
//!   keeps the lock after Git exits while the diagnostics name the CLI (see forge.md §5.1.6).
//!
//! ## Fork-window self-refusals (T-76)
//!
//! `std` opens the lock file with `O_CLOEXEC`, but between a sibling thread's `fork` and its
//! child's `exec` the child still holds a copy of *every* fd of this process, including a
//! `WorktreeLock` this process just dropped. Until that child execs (closing the copy), the old
//! description keeps the `flock`, and a fresh acquisition by this same process is refused.
//! [`WorktreeLock::try_acquire`] therefore retries `flock` on the **same** freshly opened `File`
//! for [`FORK_WINDOW_GRACE`] before reporting contention ([`WorktreeLock::try_acquire_within`]
//! takes an explicit grace; Supervisor admission passes `Duration::ZERO`). Contention is still
//! decided by `flock` alone: no `LOCK_UN`, no unlink or reopen, no diagnostic-based authorization.
//!
//! The grace **mitigates, and does not eliminate,** these transient self-refusals: a child stuck
//! between `fork` and `exec` for longer than the grace still causes one. A residual spurious
//! refusal has these consequences:
//! - the parent **finalizer** step retries with backoff; if the previous holder's diagnostic
//!   record is older than the escalation threshold it can post a (deduplicated) false stale-lock
//!   notice, because it calls `maybe_escalate_stale_lock` on every refusal;
//! - the **local merge** (`ab merge` into a parent) fails that call with an error (it does not
//!   escalate);
//! - **Supervisor admission** (zero grace, a single attempt) leaves the job queued for the next
//!   tick and escalates only after refusals in two different ticks with no successful
//!   acquisition in between (see `LockRefusalStrikes` in `supervisor.rs`).
//!
//! Unix only: on other platforms [`WorktreeLock::try_acquire`] returns an `Unsupported` error and
//! callers keep their pre-lock behaviour (see [`supported`]).

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// How long [`WorktreeLock::try_acquire`] keeps retrying a refused `flock` on the same open file
/// before reporting contention: long enough to ride out a sibling thread's fork-to-exec window
/// (see the module docs), short enough to be negligible for the finalizer and local merge.
pub const FORK_WINDOW_GRACE: Duration = Duration::from_millis(100);

/// Sleep between grace retries (capped at the remaining grace).
const GRACE_POLL: Duration = Duration::from_millis(2);

/// Whether this platform provides the lock (`flock(2)`).
pub const fn supported() -> bool {
    cfg!(unix)
}

/// Diagnostic record written into the lock file by its most recent holder. Never used for
/// authorization: only to name the holder in messages and to age escalations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockDiag {
    pub pid: u32,
    pub pgid: u32,
    pub started_at: String,
    /// What holds it (`finalize-parent|<token>`, `specialist-launch`, `merge-local`, ...).
    pub holder: String,
}

impl LockDiag {
    /// A short human description, e.g. `pid 123 (pgid 123, finalize-parent|…, since …)`.
    pub fn describe(&self) -> String {
        format!(
            "pid {} (pgid {}, {}, since {})",
            self.pid, self.pgid, self.holder, self.started_at
        )
    }
}

/// An exclusive `flock` on a worktree's lock file, held through this value's open fd.
#[derive(Debug)]
pub struct WorktreeLock {
    file: File,
    compatibility: Option<Box<Self>>,
    path: PathBuf,
}

impl WorktreeLock {
    pub(crate) fn physical_path(state: &Path, key: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        state
            .join("locks")
            .join(format!("physical-{:x}.lock", Sha256::digest(key)))
    }

    // Always take physical first. Both descriptions follow a Git child.
    pub(crate) fn writer(
        state: &Path,
        key: Option<&str>,
        legacy: Option<(&Path, &str)>,
        grace: Duration,
    ) -> Result<Option<Self>> {
        let mut physical = if let Some(key) = key {
            let Some(lock) =
                Self::try_acquire_path_within(&Self::physical_path(state, key), grace)?
            else {
                return Ok(None);
            };
            Some(lock)
        } else {
            None
        };
        if let Some((root, slug)) = legacy {
            let Some(lock) = Self::try_acquire_within(root, slug, grace)? else {
                return Ok(None);
            };
            if let Some(p) = &mut physical {
                p.compatibility = Some(Box::new(lock))
            } else {
                return Ok(Some(lock));
            }
        }
        Ok(physical)
    }

    pub(crate) fn duplicate(&self) -> Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            compatibility: self
                .compatibility
                .as_ref()
                .map(|l| l.duplicate().map(Box::new))
                .transpose()?,
            path: self.path.clone(),
        })
    }
    pub(crate) fn parent_diag(
        board: &crate::board::Board,
        key: &str,
        legacy: Option<(&Path, &str)>,
    ) -> Option<LockDiag> {
        if let Some((root, slug)) = legacy {
            return Self::read_diag(root, slug);
        }
        Self::read_diag_at(&Self::physical_path(board.path().parent()?, key))
    }

    pub(crate) fn parent(
        board: &crate::board::Board,
        pin: &crate::board::assignments::Pin,
        legacy: Option<(&Path, &str)>,
        holder: &str,
    ) -> Result<Option<Self>> {
        let key = pin.resource();
        let lock = Self::writer(
            board.path().parent().context("missing Board directory")?,
            Some(&key),
            legacy,
            FORK_WINDOW_GRACE,
        )?;
        if lock.is_some() {
            pin.check()?;
            if crate::board::specialists::busy(board.conn(), &key)?
                || board
                    .get_active_lease(&key)?
                    .is_some_and(|l| l.holder != holder)
            {
                return Ok(None);
            }
        }
        Ok(lock)
    }

    /// `.autobuild/locks/worktree-<slug>.lock`.
    pub fn lock_path(repo_root: &Path, slug: &str) -> PathBuf {
        crate::config::state_dir(repo_root)
            .join("locks")
            .join(format!("worktree-{slug}.lock"))
    }

    /// Exclusive acquisition with the [`FORK_WINDOW_GRACE`]. `Ok(None)` ⇒ another open file
    /// description (in this or any process) still held it after the grace. Blocks for up to about
    /// the grace under genuine contention.
    pub fn try_acquire(repo_root: &Path, slug: &str) -> Result<Option<Self>> {
        Self::try_acquire_within(repo_root, slug, FORK_WINDOW_GRACE)
    }

    /// [`Self::try_acquire`] for an explicit path.
    pub fn try_acquire_path(path: &Path) -> Result<Option<Self>> {
        Self::try_acquire_path_within(path, FORK_WINDOW_GRACE)
    }

    /// Exclusive acquisition that retries a refused `flock` on the same open file until `grace`
    /// has elapsed. `grace == Duration::ZERO` is a single attempt with no sleep (one call to the
    /// nonblocking `flock` helper, which itself only retries `EINTR`). `Ok(None)` ⇒ still held by
    /// another open file description when the grace ran out; errors are never retried.
    pub fn try_acquire_within(
        repo_root: &Path,
        slug: &str,
        grace: Duration,
    ) -> Result<Option<Self>> {
        Self::try_acquire_path_within(&Self::lock_path(repo_root, slug), grace)
    }

    /// [`Self::try_acquire_within`] for an explicit path.
    pub fn try_acquire_path_within(path: &Path, grace: Duration) -> Result<Option<Self>> {
        Self::try_acquire_path_observed(path, grace, &mut |_| {})
    }

    /// The acquisition loop. Opens the file **once**, then attempts `flock(LOCK_EX | LOCK_NB)`;
    /// after every refused attempt it calls `on_refused(attempt)` (0-based) and then either
    /// returns `Ok(None)` (the grace has elapsed) or sleeps `min(GRACE_POLL, remaining)` and
    /// attempts again on the same `File`. A refused call therefore always takes at least `grace`.
    /// `Err` (open or `flock` failure) returns immediately without calling `on_refused`.
    /// `on_refused` is a test seam: it lets tests order events after an observed refusal.
    fn try_acquire_path_observed(
        path: &Path,
        grace: Duration,
        on_refused: &mut dyn FnMut(u32),
    ) -> Result<Option<Self>> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;
        }
        // `std` opens with `O_CLOEXEC`; only an explicit `pre_exec` hands the fd to a child.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("failed to open lock file {}", path.display()))?;
        let deadline = Instant::now().checked_add(grace);
        let mut attempt: u32 = 0;
        loop {
            if flock_exclusive_nonblocking(&file)
                .with_context(|| format!("flock({}) failed", path.display()))?
            {
                return Ok(Some(Self {
                    file,
                    compatibility: None,
                    path: path.to_path_buf(),
                }));
            }
            on_refused(attempt);
            let now = Instant::now();
            let remaining = match deadline {
                Some(deadline) => deadline.saturating_duration_since(now),
                None => GRACE_POLL, // an unrepresentable deadline: retry indefinitely
            };
            if remaining.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(GRACE_POLL.min(remaining));
            attempt = attempt.saturating_add(1);
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The raw fd a child must inherit to keep the lock alive (see `git::run_bounded`).
    #[cfg(unix)]
    pub fn raw_fd(&self) -> std::os::unix::io::RawFd {
        use std::os::unix::io::AsRawFd;
        self.file.as_raw_fd()
    }

    /// Makes this lock's fd inheritable by the child `cmd` spawns, **in the child only**: a
    /// `pre_exec` clears `FD_CLOEXEC` (preserving the other fd flags) after `fork`, so this
    /// process's fd stays `O_CLOEXEC` and sibling threads' children never inherit it. The caller
    /// must keep this lock (its fd) open until `cmd`'s `spawn` has returned.
    #[cfg(unix)]
    pub(crate) fn inherit_in_child(&self, cmd: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;
        if let Some(lock) = &self.compatibility {
            lock.inherit_in_child(cmd);
        }
        let fd = self.raw_fd();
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

    /// Replaces the diagnostic record (best effort; the record is informational only).
    pub fn write_diag(&self, diag: &LockDiag) -> Result<()> {
        if let Some(lock) = &self.compatibility {
            lock.write_diag(diag)?;
        }
        let body = serde_json::to_vec(diag)?;
        let mut f = &self.file;
        f.set_len(0)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            f.write_all_at(&body, 0)?;
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek, SeekFrom};
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&body)?;
        }
        f.flush()?;
        Ok(())
    }

    /// Records this process as the holder (in-process holders: specialist launch, local merge).
    pub fn mark_in_process(&self, holder: &str) {
        let pid = std::process::id();
        let _ = self.write_diag(&LockDiag {
            pid,
            pgid: current_pgid().unwrap_or(pid),
            started_at: crate::board::now_rfc3339(),
            holder: holder.to_string(),
        });
    }

    /// Reads the most recent holder's diagnostic record, if any (never for authorization).
    pub fn read_diag(repo_root: &Path, slug: &str) -> Option<LockDiag> {
        Self::read_diag_at(&Self::lock_path(repo_root, slug))
    }
    pub(crate) fn read_diag_at(path: &Path) -> Option<LockDiag> {
        let raw = std::fs::read(path).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    /// Human description of the current holder for refusal messages.
    pub fn holder_description(repo_root: &Path, slug: &str) -> String {
        describe_holder(Self::read_diag(repo_root, slug).as_ref())
    }
}

/// [`LockDiag::describe`], or `an unknown process` when there is no (parseable) diag.
pub(crate) fn describe_holder(diag: Option<&LockDiag>) -> String {
    diag.map(LockDiag::describe)
        .unwrap_or_else(|| "an unknown process".to_string())
}

// No `Drop` impl on purpose: dropping the `File` closes this process's fd only. It never calls
// `flock(LOCK_UN)`, so a child that inherited the description keeps the lock.

#[cfg(unix)]
fn flock_exclusive_nonblocking(file: &File) -> std::io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    loop {
        // SAFETY: `flock` on a valid fd owned by `file` has no memory-safety preconditions.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(true);
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => return Ok(false),
            _ => return Err(err),
        }
    }
}

#[cfg(not(unix))]
fn flock_exclusive_nonblocking(_file: &File) -> std::io::Result<bool> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "worktree locks require flock(2) (Unix only)",
    ))
}

#[cfg(unix)]
fn current_pgid() -> Option<u32> {
    // SAFETY: `getpgrp` has no preconditions.
    u32::try_from(unsafe { libc::getpgrp() }).ok()
}

#[cfg(not(unix))]
fn current_pgid() -> Option<u32> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::{Child, Command, ExitStatus, Stdio};

    /// Generous watchdog for steps that only wait on the kernel / a child we already released.
    /// Not a scheduler-independent bound (no finite timeout is).
    const WATCHDOG: Duration = Duration::from_secs(30);

    /// Owns a spawned child from the moment `spawn` returns: `Drop` SIGKILLs and reaps it, so no
    /// panic path leaks a process.
    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn child(&mut self) -> &mut Child {
            self.0.as_mut().expect("child already reaped")
        }

        /// Polls `try_wait` until the child exits or the watchdog expires (then panics; `Drop`
        /// kills and reaps).
        fn wait_bounded(&mut self, limit: Duration) -> ExitStatus {
            let start = Instant::now();
            loop {
                if let Some(status) = self.child().try_wait().expect("try_wait") {
                    self.0 = None;
                    return status;
                }
                assert!(
                    start.elapsed() < limit,
                    "child did not exit within {limit:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn parent_lock_rechecks_the_bound_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let board = crate::board::Board::open_and_init(&dir.path().join("board.db"))?;
        let wt = dir.path().join("parent");
        std::fs::create_dir(&wt)?;
        let pin = crate::board::assignments::Pin::resolve(&wt)?;
        std::fs::rename(&wt, dir.path().join("old"))?;
        std::fs::create_dir(&wt)?;
        assert!(WorktreeLock::parent(&board, &pin, None, "test").is_err());
        assert!(!wt.join(".autobuild").exists());
        Ok(())
    }

    #[test]
    fn second_open_in_same_process_conflicts_and_drop_releases() {
        let dir = tempfile::tempdir().unwrap();
        let a = WorktreeLock::try_acquire(dir.path(), "p").unwrap().unwrap();
        let start = Instant::now();
        assert!(
            WorktreeLock::try_acquire(dir.path(), "p")
                .unwrap()
                .is_none()
        );
        let elapsed = start.elapsed();
        // Deterministic lower bound: the production entry point applies the grace.
        assert!(
            elapsed >= FORK_WINDOW_GRACE,
            "a refused try_acquire must retry for the grace (took {elapsed:?})"
        );
        // Watchdog only (not a scheduler-independent bound): the refusal does not hang.
        assert!(elapsed < WATCHDOG, "refusal took {elapsed:?}");
        a.mark_in_process("test");
        let diag = WorktreeLock::read_diag(dir.path(), "p").unwrap();
        assert_eq!(diag.pid, std::process::id());
        drop(a);
        assert!(
            WorktreeLock::try_acquire(dir.path(), "p")
                .unwrap()
                .is_some()
        );
        // Other slugs are independent.
        let _b = WorktreeLock::try_acquire(dir.path(), "p").unwrap().unwrap();
        assert!(
            WorktreeLock::try_acquire(dir.path(), "q")
                .unwrap()
                .is_some()
        );
    }

    /// Structural guarantee Supervisor admission relies on: zero grace is one attempt (one call to
    /// the nonblocking `flock` helper) and no sleep.
    #[test]
    fn zero_grace_is_a_single_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let a = WorktreeLock::try_acquire(dir.path(), "p").unwrap().unwrap();
        let mut attempts = Vec::new();
        let got = WorktreeLock::try_acquire_path_observed(a.path(), Duration::ZERO, &mut |n| {
            attempts.push(n)
        })
        .unwrap();
        assert!(got.is_none(), "a live holder must refuse");
        assert_eq!(
            attempts,
            vec![0],
            "zero grace must make exactly one attempt"
        );
    }

    /// T-76 regression: our own dropped lock can stay held through a child that inherited the open
    /// file description (as a sibling thread's fork-to-exec window does). The grace must acquire
    /// once that reference goes away.
    ///
    /// Ordering: the child exits only on stdin EOF, and EOF is delivered from inside the
    /// `on_refused` callback for attempt 0, i.e. only after that attempt has returned
    /// `EWOULDBLOCK` against the live inherited reference. A single-attempt implementation
    /// therefore returns `None` regardless of scheduling. The passing path only needs the child to
    /// exit and the kernel to close its fd within the (watchdog) grace.
    #[test]
    fn grace_reacquires_after_inherited_ofd_reference_is_released() {
        use std::os::unix::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        let a = WorktreeLock::try_acquire(dir.path(), "p").unwrap().unwrap();
        let path = a.path().to_owned();
        let fd = a.raw_fd();

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "read _; exit 0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: runs in the forked child before `exec` and only calls the async-signal-safe,
        // allocation-free `fcntl`; `a` (and so `fd`) stays open in the parent across `spawn`.
        unsafe {
            cmd.pre_exec(move || {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // `spawn` returns only after the child's `exec` succeeded: it now holds our description.
        let mut guard = ChildGuard(Some(cmd.spawn().expect("spawn /bin/sh")));
        // Declared after `guard`, so unwinding drops it first (EOF), then kills and reaps.
        let mut stdin = guard.child().stdin.take();
        assert!(stdin.is_some(), "piped stdin");

        // Our fd is closed; the lock is now held only through the child's inherited fd.
        drop(a);

        let mut released = false;
        let mut later_refusals = 0u32;
        let got = WorktreeLock::try_acquire_path_observed(&path, WATCHDOG, &mut |attempt| {
            if attempt == 0 {
                assert!(
                    guard.child().try_wait().unwrap().is_none(),
                    "child alive at first refusal"
                );
                released = true;
                drop(stdin.take()); // EOF: the shell exits and the kernel closes its fd.
            } else {
                later_refusals += 1;
            }
        })
        .unwrap();
        assert!(
            released,
            "attempt 0 must be refused by the inherited reference"
        );
        assert!(
            got.is_some(),
            "grace must acquire once the inherited reference is released \
             ({later_refusals} refusals after the release)"
        );
        let status = guard.wait_bounded(WATCHDOG);
        assert!(
            status.success(),
            "child must exit from our EOF, got {status:?}"
        );
    }

    /// Supplemental, probabilistic: re-acquire right after drop while sibling threads fork/exec
    /// continuously (the real-world window). It can pass on unfixed code; the deterministic proof
    /// is `grace_reacquires_after_inherited_ofd_reference_is_released`.
    #[test]
    fn reacquire_after_drop_survives_concurrent_fork_exec() {
        use std::os::unix::process::CommandExt;
        use std::sync::atomic::{AtomicBool, Ordering};

        /// Sets the stop flag on every exit path, before the scope joins the spawners.
        struct StopOnDrop<'a>(&'a AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let _stop_guard = StopOnDrop(&stop);
            for _ in 0..4 {
                let stop = &stop;
                scope.spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let mut cmd = Command::new("true");
                        cmd.stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        // SAFETY: a no-op pre_exec (forces the fork + exec path).
                        unsafe {
                            cmd.pre_exec(|| Ok(()));
                        }
                        if let Ok(mut child) = cmd.spawn() {
                            let _ = child.wait();
                        }
                    }
                });
            }
            for i in 0..300 {
                let lock = WorktreeLock::try_acquire(dir.path(), "p")
                    .unwrap()
                    .unwrap_or_else(|| panic!("iteration {i}: acquire refused"));
                drop(lock);
            }
        });
    }

    #[test]
    fn describe_holder_falls_back_to_unknown_process() {
        assert_eq!(describe_holder(None), "an unknown process");
        let d = LockDiag {
            pid: 7,
            pgid: 7,
            started_at: "t".into(),
            holder: "merge-local".into(),
        };
        assert_eq!(describe_holder(Some(&d)), d.describe());
    }
}

#[cfg(all(test, unix))]
#[test]
fn physical_and_legacy_locks_survive_parent_drop_until_child_death() -> Result<()> {
    use crate::board::assignments::Pin;
    let d = tempfile::tempdir()?;
    let root = d.path();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(root, &alias)?;
    let key = Pin::resolve(root)?.resource();
    let alias_key = Pin::resolve(&alias)?.resource();
    assert_eq!(key, alias_key);
    let writer = |slug: &str| {
        WorktreeLock::writer(
            root,
            Some(&alias_key),
            Some((root, slug)),
            FORK_WINDOW_GRACE,
        )
    };
    let lock = writer("first")?.unwrap();
    let mut cmd = std::process::Command::new("cat");
    cmd.stdin(std::process::Stdio::piped());
    lock.inherit_in_child(&mut cmd);
    let mut child = cmd.spawn()?;
    drop(lock);
    assert!(writer("another-build")?.is_none());
    assert!(WorktreeLock::try_acquire(root, "first")?.is_none());
    child.kill()?;
    child.wait()?;
    assert!(writer("another-build")?.is_some());
    assert!(WorktreeLock::try_acquire(root, "first")?.is_some());
    Ok(())
}
