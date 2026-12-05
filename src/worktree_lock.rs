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
//! Unix only: on other platforms [`WorktreeLock::try_acquire`] returns an `Unsupported` error and
//! callers keep their pre-lock behaviour (see [`supported`]).

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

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
    path: PathBuf,
}

impl WorktreeLock {
    /// `.autobuild/locks/worktree-<slug>.lock`.
    pub fn lock_path(repo_root: &Path, slug: &str) -> PathBuf {
        crate::config::state_dir(repo_root)
            .join("locks")
            .join(format!("worktree-{slug}.lock"))
    }

    /// Non-blocking exclusive acquisition. `Ok(None)` ⇒ another open file description (in this
    /// or any process) holds it.
    pub fn try_acquire(repo_root: &Path, slug: &str) -> Result<Option<Self>> {
        Self::try_acquire_path(&Self::lock_path(repo_root, slug))
    }

    /// [`Self::try_acquire`] for an explicit path.
    pub fn try_acquire_path(path: &Path) -> Result<Option<Self>> {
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
        if !flock_exclusive_nonblocking(&file)
            .with_context(|| format!("flock({}) failed", path.display()))?
        {
            return Ok(None);
        }
        Ok(Some(Self {
            file,
            path: path.to_path_buf(),
        }))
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

    /// Replaces the diagnostic record (best effort; the record is informational only).
    pub fn write_diag(&self, diag: &LockDiag) -> Result<()> {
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
        let raw = std::fs::read(Self::lock_path(repo_root, slug)).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    /// Human description of the current holder for refusal messages.
    pub fn holder_description(repo_root: &Path, slug: &str) -> String {
        Self::read_diag(repo_root, slug)
            .map(|d| d.describe())
            .unwrap_or_else(|| "an unknown process".to_string())
    }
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

    #[test]
    fn second_open_in_same_process_conflicts_and_drop_releases() {
        let dir = tempfile::tempdir().unwrap();
        let a = WorktreeLock::try_acquire(dir.path(), "p").unwrap().unwrap();
        assert!(
            WorktreeLock::try_acquire(dir.path(), "p")
                .unwrap()
                .is_none()
        );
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
}
