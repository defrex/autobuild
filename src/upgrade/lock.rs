//! The cross-repository binary upgrade lock ([ADR 030] §1): an exclusive `flock` at
//! `$XDG_CACHE_HOME/autobuild/binary-upgrade.lock` (else `$HOME/.cache/…`), held by global npm,
//! Homebrew and standalone upgrades so concurrent repositories never race one shared binary.
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};

use crate::worktree_lock::WorktreeLock;

/// How long `ab upgrade` waits for another upgrade to finish.
pub const LOCK_WAIT: Duration = Duration::from_secs(120);

/// The lock path. Each candidate must be non-blank and absolute (like `config::state_home_from`).
pub fn binary_upgrade_lock_path(get_env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    fn usable(v: OsString) -> Option<PathBuf> {
        let non_blank = v.to_str().is_none_or(|s| !s.trim().is_empty());
        let path = PathBuf::from(v);
        (non_blank && path.is_absolute()).then_some(path)
    }
    let base = get_env("XDG_CACHE_HOME")
        .and_then(usable)
        .or_else(|| get_env("HOME").and_then(usable).map(|h| h.join(".cache")))?;
    Some(base.join("autobuild").join("binary-upgrade.lock"))
}

/// The fail-closed error when no lock path resolves.
pub fn no_lock_path_error() -> anyhow::Error {
    anyhow::anyhow!(
        "cannot resolve a lock path for the cross-repository upgrade lock; set HOME or XDG_CACHE_HOME to an absolute path"
    )
}

/// Acquires the lock, waiting up to `wait` (one `note` when it has to wait).
pub fn acquire(path: &Path, wait: Duration, note: &mut dyn FnMut(String)) -> Result<WorktreeLock> {
    if let Some(lock) = WorktreeLock::try_acquire_path_within(path, Duration::ZERO)? {
        return Ok(lock);
    }
    note(format!(
        "[ab upgrade] another Autobuild upgrade holds {}; waiting up to {}s",
        path.display(),
        wait.as_secs()
    ));
    match acquire_polling(path, wait)? {
        Some(lock) => Ok(lock),
        None => bail!(
            "timed out after {}s waiting for the binary upgrade lock {} (another `ab upgrade` is running)",
            wait.as_secs(),
            path.display()
        ),
    }
}

fn acquire_polling(path: &Path, wait: Duration) -> Result<Option<WorktreeLock>> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Some(lock) = WorktreeLock::try_acquire_path_within(path, Duration::ZERO)? {
            return Ok(Some(lock));
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(100).min(deadline - now));
    }
}
