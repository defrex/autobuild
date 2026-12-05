//! Shared helpers for integration tests that spawn `ab` (or other) subprocesses.
//!
//! Tests frequently run inside a live Autobuild specialist turn whose environment carries
//! `AB_REPO_ROOT`, `AB_BUILD`, `AB_ACTOR`, `AB_ROLE`, `AB_TURN_ID`, ... for the *real* repository.
//! Every subprocess a test spawns must start from a sanitized baseline with **all** inherited
//! `AB_*` variables removed and (for `ab`) be pinned explicitly to the test's temp repository, or
//! it can resolve and write to the live board.
#![allow(dead_code)]

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

/// Builds a `Command` for `program` whose environment is `parent_env` minus every `AB_*` key.
///
/// The environment is cleared and rebuilt explicitly so no inherited `AB_*` value can survive,
/// whatever its name.
pub fn sanitized_command_from_env<I, K, V>(program: impl AsRef<OsStr>, parent_env: I) -> Command
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for (k, v) in parent_env {
        if k.as_ref().to_string_lossy().starts_with("AB_") {
            continue;
        }
        cmd.env(k, v);
    }
    cmd
}

/// [`sanitized_command_from_env`] using the current process environment.
pub fn sanitized_command(program: impl AsRef<OsStr>) -> Command {
    sanitized_command_from_env(program, std::env::vars_os())
}

/// Builds an `ab` command with all inherited `AB_*` removed from `parent_env`, `current_dir` set
/// to `repo_root`, and `AB_REPO_ROOT` pinned explicitly to the canonical `repo_root` (matching
/// what `ab` would resolve from Git on its own).
pub fn ab_command_from_env<I, K, V>(bin: &Path, repo_root: &Path, parent_env: I) -> Command
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let canonical = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut cmd = sanitized_command_from_env(bin, parent_env);
    cmd.current_dir(&canonical).env("AB_REPO_ROOT", &canonical);
    cmd
}

/// [`ab_command_from_env`] using the current process environment.
pub fn ab_command(bin: &Path, repo_root: &Path) -> Command {
    ab_command_from_env(bin, repo_root, std::env::vars_os())
}

/// Returns the current process environment with `overrides` applied, simulating a hostile parent
/// (e.g. a stale specialist turn) for regression tests.
pub fn env_with_overrides(overrides: &[(&str, &OsStr)]) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            !overrides
                .iter()
                .any(|(ok, _)| OsStr::new(ok) == k.as_os_str())
        })
        .collect();
    for (k, v) in overrides {
        env.push((OsString::from(k), v.to_os_string()));
    }
    env
}
