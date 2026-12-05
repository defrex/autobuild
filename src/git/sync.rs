//! Remote target sync (forge.md §6): fetch `origin/<branch>` and fast-forward the local branch
//! when it is strictly behind, without ever touching a dirty checkout or a diverged branch.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;

use super::bounded::{BoundedGit, GitStopped, run_git_bounded};

/// Hooks, auto-gc, maintenance and fsmonitor disabled: no detached or hook descendants.
pub const QUIET_GIT_CONFIG: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
    "-c",
    "core.fsmonitor=false",
];

/// Short local commands (`remote get-url`, `rev-parse`, ...) never wait long.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    Fetched,
    NoRemote,
    MissingRemoteBranch,
    TimedOut,
    Stopped,
    Failed(String),
}

impl FetchOutcome {
    /// Why the fetch did not produce `origin/<b>` (for warnings and skip reasons).
    pub fn reason(&self) -> String {
        match self {
            Self::Fetched => "fetched".to_string(),
            Self::NoRemote => "no `origin` remote".to_string(),
            Self::MissingRemoteBranch => "branch missing on `origin`".to_string(),
            Self::TimedOut => "fetch timed out".to_string(),
            Self::Stopped => "stopped".to_string(),
            Self::Failed(e) => format!("fetch failed: {e}"),
        }
    }
}

/// User-facing cause of a failed fetch: git's `fatal:`/`error:` lines (credentials redacted,
/// bounded) with `@` neutralized so remote-supplied text can never form a Board mention.
fn fetch_failure_cause(o: &super::bounded::BoundedOutput) -> String {
    crate::forge::neutralize_mentions(&o.failure_summary())
}

/// `git fetch --no-tags origin +refs/heads/<b>:refs/remotes/origin/<b>`, bounded.
pub fn fetch_origin_branch(repo_root: &Path, branch: &str, opts: BoundedGit<'_>) -> FetchOutcome {
    let probe = run_git_bounded(
        repo_root,
        &["remote", "get-url", "origin"],
        opts.with_timeout(opts.timeout.min(LOCAL_TIMEOUT)),
    );
    match probe {
        Ok(o) if o.stopped => return FetchOutcome::Stopped,
        Ok(o) if o.timed_out => return FetchOutcome::TimedOut,
        Ok(o) if !o.success() => return FetchOutcome::NoRemote,
        Ok(_) => {}
        Err(e) => return FetchOutcome::Failed(format!("{e:#}")),
    }
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let mut args: Vec<&str> = QUIET_GIT_CONFIG.to_vec();
    args.extend([
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "origin",
        &refspec,
    ]);
    match run_git_bounded(repo_root, &args, opts) {
        Ok(o) if o.stopped => FetchOutcome::Stopped,
        Ok(o) if o.timed_out => FetchOutcome::TimedOut,
        Ok(o) if o.success() => FetchOutcome::Fetched,
        Ok(o) => {
            let err = o.stderr.to_ascii_lowercase();
            if err.contains("couldn't find remote ref") || err.contains("could not find remote ref")
            {
                FetchOutcome::MissingRemoteBranch
            } else {
                FetchOutcome::Failed(fetch_failure_cause(&o))
            }
        }
        Err(e) => FetchOutcome::Failed(format!("{e:#}")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// `ab build start`: also choose the worktree start point.
    StartPoint,
    /// Post-merge refresh: fetch + fast-forward only.
    RefreshOnly,
}

/// What happened to the local target branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FfResult {
    /// Nothing was compared: the fetch did not produce `origin/<b>` (see `fetch`), or the refs
    /// could not be resolved or compared after it (see `warnings`).
    NotFetched,
    UpToDate,
    LocalAhead,
    Diverged,
    FastForwarded {
        from: String,
        to: String,
    },
    /// Origin is ahead but the local branch was left behind (dirty checkout, ref moved, ...).
    LeftBehind(String),
    /// The caller's authorization hook refused the local update (ownership lost).
    Unauthorized,
}

#[derive(Debug, Clone)]
pub struct TargetSync {
    pub fetch: FetchOutcome,
    /// Commit-ish to root a new worktree on (local branch name or the fetched origin SHA).
    pub start_point: String,
    pub local_ff: FfResult,
    pub warnings: Vec<String>,
}

/// `rev^{commit}`; `Ok(None)` when it does not resolve (or the probe failed/timed out). A stop
/// is never folded into `None`: it surfaces as a typed [`GitStopped`] error.
fn rev(repo_root: &Path, rev: &str, opts: BoundedGit<'_>) -> Result<Option<String>> {
    let Ok(o) = run_git_bounded(
        repo_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
        opts.with_timeout(LOCAL_TIMEOUT),
    ) else {
        return Ok(None);
    };
    if o.stopped {
        return Err(GitStopped.into());
    }
    Ok(o.success().then(|| o.stdout.trim().to_string()))
}

/// `merge-base --is-ancestor a b`: `Some(true)`/`Some(false)` from exit 0/1, `None` when the
/// probe could not decide (timeout, error exit, spawn failure). A stop is a [`GitStopped`] error,
/// never "not an ancestor" (which would misreport a cancelled probe as `Diverged`).
fn is_ancestor(repo_root: &Path, a: &str, b: &str, opts: BoundedGit<'_>) -> Result<Option<bool>> {
    let Ok(o) = run_git_bounded(
        repo_root,
        &["merge-base", "--is-ancestor", a, b],
        opts.with_timeout(LOCAL_TIMEOUT),
    ) else {
        return Ok(None);
    };
    if o.stopped {
        return Err(GitStopped.into());
    }
    Ok(match (o.timed_out, o.code) {
        (false, Some(0)) => Some(true),
        (false, Some(1)) => Some(false),
        _ => None,
    })
}

fn short(s: &str) -> &str {
    &s[..s.len().min(10)]
}

/// Fetches `origin/<branch>` and fast-forwards the local `<branch>` when it is strictly behind.
/// `authorize` runs immediately before any local ref/worktree update; `Ok(false)` aborts it.
///
/// Cancellation is never folded into an outcome: a stop observed by **any** of its Git children
/// (fetch, ref resolution, ancestry, worktree/cleanliness probes, `update-ref`, `merge
/// --ff-only`) returns a [`GitStopped`] error (see `is_git_stopped`), so callers can leave
/// their step pending instead of recording a terminal result.
pub fn sync_target_from_origin(
    repo_root: &Path,
    branch: &str,
    mode: SyncMode,
    opts: BoundedGit<'_>,
    authorize: &mut dyn FnMut() -> Result<bool>,
) -> Result<TargetSync> {
    let what = match mode {
        SyncMode::StartPoint => "the new worktree is rooted on",
        SyncMode::RefreshOnly => "kept",
    };
    let mut out = TargetSync {
        fetch: FetchOutcome::Fetched,
        start_point: branch.to_string(),
        local_ff: FfResult::NotFetched,
        warnings: Vec::new(),
    };
    let fetch = fetch_origin_branch(repo_root, branch, opts);
    if fetch == FetchOutcome::Stopped {
        return Err(GitStopped.into());
    }
    if fetch != FetchOutcome::Fetched {
        out.warnings.push(format!(
            "could not sync `{branch}` from `origin` ({}); {what} local `{branch}`",
            fetch.reason()
        ));
        out.fetch = fetch;
        return Ok(out);
    }
    let local_ref = format!("refs/heads/{branch}");
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let local = rev(repo_root, &local_ref, opts)?;
    let remote = rev(repo_root, &remote_ref, opts)?;
    let (Some(local), Some(remote)) = (local, remote) else {
        out.warnings.push(format!(
            "could not resolve `{branch}` or `origin/{branch}` after fetch; {what} local `{branch}`"
        ));
        return Ok(out);
    };
    if local == remote {
        out.local_ff = FfResult::UpToDate;
        return Ok(out);
    }
    let undetermined = |out: &mut TargetSync| {
        out.warnings.push(format!(
            "could not compare local `{branch}` ({}) with `origin/{branch}` ({}); {what} local `{branch}`",
            short(&local),
            short(&remote)
        ));
    };
    match is_ancestor(repo_root, &remote, &local, opts)? {
        Some(true) => {
            out.local_ff = FfResult::LocalAhead;
            return Ok(out);
        }
        Some(false) => {}
        None => {
            undetermined(&mut out);
            return Ok(out);
        }
    }
    match is_ancestor(repo_root, &local, &remote, opts)? {
        Some(true) => {}
        Some(false) => {
            out.local_ff = FfResult::Diverged;
            out.warnings.push(format!(
                "local `{branch}` ({}) has diverged from `origin/{branch}` ({}); {what} local `{branch}`",
                short(&local),
                short(&remote)
            ));
            return Ok(out);
        }
        None => {
            undetermined(&mut out);
            return Ok(out);
        }
    }
    // Origin strictly ahead.
    if mode == SyncMode::StartPoint {
        out.start_point = remote.clone();
    }
    if !authorize()? {
        out.local_ff = FfResult::Unauthorized;
        return Ok(out);
    }
    let left_behind = |reason: String, out: &mut TargetSync| {
        out.warnings.push(format!(
            "local `{branch}` was left at {} behind `origin/{branch}` ({}): {reason}",
            short(&local),
            short(&remote)
        ));
        out.local_ff = FfResult::LeftBehind(reason);
    };
    match super::find_worktree_for_branch_bounded(
        repo_root,
        branch,
        opts.with_timeout(LOCAL_TIMEOUT),
    )? {
        None => {
            let o = run_git_bounded(
                repo_root,
                &["update-ref", &local_ref, &remote, &local],
                opts.with_timeout(LOCAL_TIMEOUT),
            )?;
            if o.stopped {
                return Err(GitStopped.into());
            }
            if o.success() {
                out.local_ff = FfResult::FastForwarded {
                    from: local.clone(),
                    to: remote.clone(),
                };
            } else {
                left_behind(format!("update-ref failed: {}", o.failure_text()), &mut out);
            }
        }
        Some(wt) => {
            if !super::is_clean_bounded(&wt, opts.with_timeout(LOCAL_TIMEOUT))? {
                left_behind(
                    format!(
                        "`{branch}` is checked out at {} with local changes",
                        wt.display()
                    ),
                    &mut out,
                );
            } else {
                let mut args: Vec<&str> = QUIET_GIT_CONFIG.to_vec();
                args.extend(["merge", "--ff-only", "--quiet", &remote]);
                let o = run_git_bounded(&wt, &args, opts)?;
                if o.stopped {
                    return Err(GitStopped.into());
                }
                if o.success() {
                    out.local_ff = FfResult::FastForwarded {
                        from: local.clone(),
                        to: remote.clone(),
                    };
                } else {
                    left_behind(
                        format!("`merge --ff-only` failed: {}", o.failure_text()),
                        &mut out,
                    );
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::bounded::BoundedOutput;

    #[test]
    fn fetch_failure_cause_neutralizes_mentions_on_both_paths() {
        let out = |stderr: &str| BoundedOutput {
            code: Some(1),
            stdout: String::new(),
            stderr: stderr.to_string(),
            timed_out: false,
            stopped: false,
            pid: 1,
        };
        for stderr in [
            "remote: ping @director now\n",
            "fatal: repo '@lead:other' not found\n",
        ] {
            let cause = fetch_failure_cause(&out(stderr));
            assert!(!cause.contains('@'), "{cause}");
            assert!(
                crate::board::queries::parse_mentions(&cause).is_empty(),
                "{cause}"
            );
        }
    }
}
