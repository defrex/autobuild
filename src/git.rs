use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

pub mod bounded;
pub mod sync;

pub use bounded::{
    BoundedGit, BoundedOutput, GitStopped, InheritLock, LOCAL_GIT_TIMEOUT, branch_exists_bounded,
    delete_branch_bounded, find_worktree_for_branch_bounded, git_command, git_command_with_stop,
    head_sha_bounded, is_clean_bounded, is_git_stopped, list_worktrees_bounded,
    remove_worktree_bounded, run_bounded, run_git_bounded,
};
pub use sync::{
    FetchOutcome, FfResult, SyncMode, TargetSync, fetch_origin_branch, sync_target_from_origin,
};

/// Parsed entry from `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub prunable: bool,
    pub locked: bool,
}

/// Typed preflight error returned when the target branch is checked out in a
/// worktree (either `repo_root` or a linked worktree) that has uncommitted
/// changes or an in-progress Git operation.
#[derive(Debug)]
pub struct DirtyTargetWorktreeError {
    pub branch: String,
    pub worktree_path: PathBuf,
    pub detail: String,
}

impl fmt::Display for DirtyTargetWorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot merge into `{}` because worktree at {} {}",
            self.branch,
            self.worktree_path.display(),
            self.detail
        )
    }
}

impl std::error::Error for DirtyTargetWorktreeError {}

fn run_git(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .with_context(|| {
            format!(
                "failed to run `git {}` in {}",
                args.join(" "),
                dir.display()
            )
        })?;
    Ok(output)
}

fn git_stdout(dir: &Path, args: &[&str]) -> Result<String> {
    let out = run_git(dir, args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "`git {}` failed in {} (status {}): {}",
            args.join(" "),
            dir.display(),
            out.status,
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Why an inherited `AB_REPO_ROOT` was refused for the current directory.
#[derive(Debug)]
pub enum MismatchReason {
    /// `AB_REPO_ROOT` names a path that does not exist.
    NotFound,
    /// `AB_REPO_ROOT` could not be resolved to a directory for another reason (permission
    /// denied, symlink loop, a non-directory path component, a regular file, ...).
    Inaccessible(std::io::Error),
    /// The current directory belongs to a different Git repository.
    DifferentRepo { cwd_repo_root: PathBuf },
    /// The current directory is not inside any Git repository and is not `AB_REPO_ROOT` itself.
    NotAGitRepo { discovery_error: String },
    /// The current directory is outside Git and could not itself be resolved.
    CwdInaccessible(std::io::Error),
}

/// Typed error returned when an inherited `AB_REPO_ROOT` does not match the repository of the
/// current directory. Raised before any configuration load, board open, or file write so a
/// process that inherited an Autobuild turn's environment in a scratch directory cannot touch the
/// live board.
#[derive(Debug)]
pub struct RepoRootMismatchError {
    pub env_root: PathBuf,
    pub cwd: PathBuf,
    pub reason: MismatchReason,
}

impl fmt::Display for RepoRootMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match &self.reason {
            MismatchReason::NotFound => "AB_REPO_ROOT does not exist".to_string(),
            MismatchReason::Inaccessible(err) => {
                format!("AB_REPO_ROOT could not be resolved: {err}")
            }
            MismatchReason::DifferentRepo { cwd_repo_root } => format!(
                "current directory belongs to repository {}",
                cwd_repo_root.display()
            ),
            MismatchReason::NotAGitRepo { discovery_error } => {
                let first = discovery_error
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("git discovery failed");
                format!("current directory is not in a git repository ({first})")
            }
            MismatchReason::CwdInaccessible(err) => {
                format!("current directory could not be resolved: {err}")
            }
        };
        write!(
            f,
            "refusing to run: inherited AB_REPO_ROOT={} does not match the repository at the \
             current directory {} ({reason}). This usually means ab inherited an Autobuild agent \
             turn's environment in a scratch directory. To use a board here, run with \
             AB_REPO_ROOT unset or set to this directory (e.g. AB_REPO_ROOT=\"$PWD\" ab init). \
             AB_REPO_ROOT=\"$PWD\" only works if this directory is the root of its own git \
             repository or is not inside any git repository. Inside another repo's tree, use an \
             independent temp dir (mktemp -d) or run git init here first. To use {}, run from \
             inside that repository.",
            self.env_root.display(),
            self.cwd.display(),
            self.env_root.display(),
        )
    }
}

impl std::error::Error for RepoRootMismatchError {}

/// Resolves the main repository root (even when invoked from inside a linked Git worktree),
/// honoring an inherited `AB_REPO_ROOT` only when it matches the current directory's repository.
pub fn resolve_main_repo_root(start: &Path) -> Result<PathBuf> {
    resolve_main_repo_root_with(start, std::env::var_os("AB_REPO_ROOT").as_deref())
}

/// Pure form of [`resolve_main_repo_root`] taking the `AB_REPO_ROOT` value explicitly.
///
/// 1. `env_root` unset or empty: discover the main root from `start` via Git.
/// 2. `env_root` cannot be resolved to a directory: refuse.
/// 3. `start` is inside a Git repository: allow only if its main root is `env_root`.
/// 4. `start` is outside Git: allow only if `start` is `env_root` itself (explicit opt-in for a
///    non-Git scratch board).
///
/// Comparisons use canonical paths; on success `env_root` is returned verbatim.
pub fn resolve_main_repo_root_with(start: &Path, env_root: Option<&OsStr>) -> Result<PathBuf> {
    let Some(env_root) = env_root.filter(|v| !v.is_empty()) else {
        return discover_main_repo_root(start);
    };
    let env_path = PathBuf::from(env_root);
    let refuse = |reason: MismatchReason| -> anyhow::Error {
        RepoRootMismatchError {
            env_root: env_path.clone(),
            cwd: start.to_path_buf(),
            reason,
        }
        .into()
    };

    let canonical_env = match env_path.canonicalize() {
        Ok(p) => p,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(refuse(MismatchReason::NotFound));
        }
        Err(err) => return Err(refuse(MismatchReason::Inaccessible(err))),
    };
    if !canonical_env.is_dir() {
        return Err(refuse(MismatchReason::Inaccessible(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "not a directory",
        ))));
    }

    match discover_main_repo_root(start) {
        Ok(cwd_root) => {
            let canonical_cwd_root = cwd_root.canonicalize().unwrap_or_else(|_| cwd_root.clone());
            if canonical_cwd_root == canonical_env {
                Ok(env_path)
            } else {
                Err(refuse(MismatchReason::DifferentRepo {
                    cwd_repo_root: cwd_root,
                }))
            }
        }
        Err(discovery_err) => {
            let canonical_start = match start.canonicalize() {
                Ok(p) => p,
                Err(err) => return Err(refuse(MismatchReason::CwdInaccessible(err))),
            };
            if canonical_start == canonical_env {
                Ok(env_path)
            } else {
                Err(refuse(MismatchReason::NotAGitRepo {
                    discovery_error: format!("{discovery_err:#}"),
                }))
            }
        }
    }
}

/// Discovers the main repository root from `start` using Git's common directory, ignoring the
/// environment.
fn discover_main_repo_root(start: &Path) -> Result<PathBuf> {
    let common_dir = git_stdout(start, &["rev-parse", "--git-common-dir"])?;
    let common_path = {
        let raw = PathBuf::from(&common_dir);
        if raw.is_absolute() {
            raw
        } else {
            start.join(raw)
        }
    };
    let canonical_common = common_path.canonicalize().unwrap_or(common_path);
    if canonical_common.file_name().and_then(|n| n.to_str()) == Some(".git")
        && let Some(parent) = canonical_common.parent()
    {
        return Ok(parent.to_path_buf());
    }
    // Fallback to toplevel if bare or unusual layout.
    let top = git_stdout(start, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(top))
}

pub fn current_branch(dir: &Path) -> Result<String> {
    git_stdout(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
}

pub fn head_sha(dir: &Path) -> Result<String> {
    git_stdout(dir, &["rev-parse", "HEAD"])
}

pub fn head_tree_sha(dir: &Path) -> Result<String> {
    git_stdout(dir, &["rev-parse", "HEAD^{tree}"])
}

pub fn branch_exists(repo_root: &Path, branch: &str) -> Result<bool> {
    let out = run_git(
        repo_root,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )?;
    Ok(out.status.success())
}

pub fn is_clean(dir: &Path) -> Result<bool> {
    let porcelain = git_stdout(dir, &["status", "--porcelain"])?;
    Ok(porcelain.is_empty())
}

/// One record of `git status --porcelain=v1 -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    /// Two-character `XY` status code (e.g. `"??"`, `" M"`, `"R "`).
    pub code: String,
    /// Path relative to the worktree root, decoded losslessly (on Unix, arbitrary bytes).
    pub path: PathBuf,
    /// Original path for rename/copy records.
    pub orig_path: Option<PathBuf>,
}

impl StatusEntry {
    pub fn is_untracked(&self) -> bool {
        self.code == "??"
    }
}

impl fmt::Display for StatusEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.code.trim(), self.path.display())?;
        if let Some(orig) = &self.orig_path {
            write!(f, " (from {})", orig.display())?;
        }
        Ok(())
    }
}

const STATUS_CODE_CHARS: &[u8] = b" MTADRCU?!";

#[cfg(unix)]
fn path_from_status_bytes(raw: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Ok(PathBuf::from(OsStr::from_bytes(raw)))
}

#[cfg(not(unix))]
fn path_from_status_bytes(raw: &[u8]) -> Result<PathBuf> {
    match std::str::from_utf8(raw) {
        Ok(s) => Ok(PathBuf::from(s)),
        Err(_) => bail!(
            "git status reported a non-UTF-8 path: {:?}",
            String::from_utf8_lossy(raw)
        ),
    }
}

/// Parses raw `git status --porcelain=v1 -z` output.
///
/// Records are `XY<space><path>NUL`; rename/copy records (`R`/`C` in either column) are followed by
/// an extra `<orig_path>NUL` field. Malformed or truncated input (unknown status codes, missing
/// separators, empty paths, an unterminated final record, or a rename without its original path)
/// is an error rather than a silently skipped record, so callers fail closed.
pub fn parse_status_porcelain_z(raw: &[u8]) -> Result<Vec<StatusEntry>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let Some(body) = raw.strip_suffix(&[0u8]) else {
        bail!("malformed git status output: final record is not NUL-terminated");
    };
    let mut fields = body.split(|b| *b == 0);
    let mut entries = Vec::new();
    while let Some(field) = fields.next() {
        if field.len() < 4
            || field[2] != b' '
            || !STATUS_CODE_CHARS.contains(&field[0])
            || !STATUS_CODE_CHARS.contains(&field[1])
        {
            bail!(
                "malformed git status record: {:?}",
                String::from_utf8_lossy(field)
            );
        }
        let code = String::from_utf8_lossy(&field[..2]).into_owned();
        let path = path_from_status_bytes(&field[3..])?;
        let orig_path = if matches!(field[0], b'R' | b'C') || matches!(field[1], b'R' | b'C') {
            match fields.next() {
                Some(orig) if !orig.is_empty() => Some(path_from_status_bytes(orig)?),
                _ => bail!(
                    "malformed git status output: rename/copy record for {} has no original path",
                    path.display()
                ),
            }
        } else {
            None
        };
        entries.push(StatusEntry {
            code,
            path,
            orig_path,
        });
    }
    Ok(entries)
}

/// Lists every change in `dir` via `git status --porcelain=v1 -z --untracked-files=all`.
///
/// `--untracked-files=all` overrides a repository's `status.showUntrackedFiles=no` and lists
/// untracked files individually (nested repositories/worktrees still appear as one `dir/` entry).
pub fn status_entries(dir: &Path) -> Result<Vec<StatusEntry>> {
    let args = ["status", "--porcelain=v1", "-z", "--untracked-files=all"];
    let out = run_git(dir, &args)?;
    if !out.status.success() {
        bail!(
            "`git {}` failed in {} (status {}): {}",
            args.join(" "),
            dir.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_status_porcelain_z(&out.stdout)
}

/// Changes in `dir` that block merging into it: every status entry except **untracked**
/// Autobuild-managed artifacts (see [`crate::managed_paths::is_pristine_managed_artifact`]).
/// Tracked, staged, deleted, or typechanged entries always block, even on managed paths.
pub fn merge_blocking_changes(dir: &Path) -> Result<Vec<StatusEntry>> {
    Ok(status_entries(dir)?
        .into_iter()
        .filter(|e| {
            !(e.is_untracked() && crate::managed_paths::is_pristine_managed_artifact(dir, &e.path))
        })
        .collect())
}

/// Maximum number of offending entries listed in a [`DirtyTargetWorktreeError`].
const DIRTY_DETAIL_LIMIT: usize = 5;

fn summarize_entries(entries: &[StatusEntry]) -> String {
    let mut text = entries
        .iter()
        .take(DIRTY_DETAIL_LIMIT)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if entries.len() > DIRTY_DETAIL_LIMIT {
        text.push_str(&format!(" (+{} more)", entries.len() - DIRTY_DETAIL_LIMIT));
    }
    text
}

/// Appends `pattern` as its own line to the repository's local exclude file
/// (`git rev-parse --git-path info/exclude`, which resolves to the common Git directory from
/// linked worktrees). Returns `true` if the line was added, `false` if an identical line already
/// exists.
///
/// The file is only ever opened in append mode, so existing patterns and comments are preserved
/// and a concurrent writer cannot be truncated; a race between two callers can at worst produce
/// a harmless duplicate line.
pub fn ensure_info_exclude(dir: &Path, pattern: &str) -> Result<bool> {
    use std::io::Write;

    let raw = git_stdout(dir, &["rev-parse", "--git-path", "info/exclude"])?;
    let exclude_path = {
        let p = PathBuf::from(raw);
        if p.is_absolute() { p } else { dir.join(p) }
    };
    let existing = match std::fs::read(&exclude_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", exclude_path.display()));
        }
    };
    let already = existing
        .split(|b| *b == b'\n')
        .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == pattern.as_bytes());
    if already {
        return Ok(false);
    }
    if let Some(parent) = exclude_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut line = String::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        line.push('\n');
    }
    line.push_str(pattern);
    line.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude_path)
        .with_context(|| format!("failed to open {}", exclude_path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("failed to append to {}", exclude_path.display()))?;
    Ok(true)
}

/// Returns `true` if `dir` is inside a Git working tree.
pub fn is_inside_work_tree(dir: &Path) -> bool {
    run_git(dir, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
}

pub fn create_worktree(
    repo_root: &Path,
    target_branch: &str,
    new_branch: &str,
    worktree_path: &Path,
) -> Result<String> {
    create_worktree_from(repo_root, target_branch, new_branch, worktree_path, None)
}

/// [`create_worktree`] rooted on `start_point` (e.g. a fetched `origin/<target>` SHA) instead of
/// the local target branch. The local-existence check stays on `target_branch`.
pub fn create_worktree_from(
    repo_root: &Path,
    target_branch: &str,
    new_branch: &str,
    worktree_path: &Path,
    start_point: Option<&str>,
) -> Result<String> {
    if !branch_exists(repo_root, target_branch)? {
        bail!("target branch `{target_branch}` does not exist locally");
    }
    if worktree_path.exists() {
        bail!("worktree path already exists: {}", worktree_path.display());
    }
    if let Some(parent) = worktree_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let wt_str = worktree_path.to_str().context("non-UTF8 worktree path")?;
    let out = run_git(
        repo_root,
        &[
            "worktree",
            "add",
            "-b",
            new_branch,
            wt_str,
            start_point.unwrap_or(target_branch),
        ],
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "failed to create worktree `{wt_str}` on branch `{new_branch}`: {}",
            stderr.trim()
        );
    }
    head_sha(worktree_path)
}

pub fn remove_worktree(repo_root: &Path, worktree_path: &Path) -> Result<()> {
    if !worktree_path.exists() {
        let _ = run_git(repo_root, &["worktree", "prune"]);
        return Ok(());
    }
    let wt_str = worktree_path.to_str().context("non-UTF8 worktree path")?;
    let out = run_git(repo_root, &["worktree", "remove", "--force", wt_str])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("failed to remove worktree `{wt_str}`: {}", stderr.trim());
    }
    let _ = run_git(repo_root, &["worktree", "prune"]);
    Ok(())
}

pub fn delete_branch(repo_root: &Path, branch: &str) -> Result<()> {
    if !branch_exists(repo_root, branch)? {
        return Ok(());
    }
    let out = run_git(repo_root, &["branch", "-D", branch])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("failed to delete branch `{branch}`: {}", stderr.trim());
    }
    Ok(())
}

/// Parses the raw stdout of `git worktree list --porcelain`.
pub fn parse_worktree_list_porcelain(output: &str) -> Vec<WorktreeInfo> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeInfo> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(info) = current.take() {
                entries.push(info);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(info) = current.take() {
                entries.push(info);
            }
            current = Some(WorktreeInfo {
                path: PathBuf::from(path),
                branch: None,
                bare: false,
                detached: false,
                prunable: false,
                locked: false,
            });
            continue;
        }
        if let Some(info) = current.as_mut() {
            if let Some(short) = line.strip_prefix("branch refs/heads/") {
                info.branch = Some(short.to_string());
            } else if line == "bare" {
                info.bare = true;
            } else if line == "detached" {
                info.detached = true;
            } else if line == "prunable" || line.starts_with("prunable ") {
                info.prunable = true;
            } else if line == "locked" || line.starts_with("locked ") {
                info.locked = true;
            }
        }
    }

    if let Some(info) = current.take() {
        entries.push(info);
    }
    entries
}

/// Lists all Git worktrees registered for `repo_root`.
pub fn list_worktrees(repo_root: &Path) -> Result<Vec<WorktreeInfo>> {
    let out = run_git(repo_root, &["worktree", "list", "--porcelain"])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "`git worktree list --porcelain` failed in {} (status {}): {}",
            repo_root.display(),
            out.status,
            stderr.trim()
        );
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    Ok(parse_worktree_list_porcelain(&raw))
}

/// Finds the active Git worktree that currently has `branch` checked out, if any.
///
/// If a matching worktree entry is stale (`prunable` or missing on disk):
/// - If it is `locked`, returns an actionable error (since `git worktree prune` cannot remove it).
/// - Otherwise prunes stale worktree metadata and returns `Ok(None)` so a temporary worktree
///   fallback can proceed cleanly.
pub fn find_worktree_for_branch(repo_root: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let entries = list_worktrees(repo_root)?;
    for entry in entries {
        if entry.branch.as_deref() != Some(branch) {
            continue;
        }
        let missing = !entry.path.exists();
        if missing || entry.prunable {
            if entry.locked {
                bail!(
                    "cannot merge into `{branch}`: worktree at {} is locked and missing/prunable on disk (unlock with `git worktree unlock` and prune before retrying)",
                    entry.path.display()
                );
            }
            let _ = run_git(repo_root, &["worktree", "prune"]);
            return Ok(None);
        }
        return Ok(Some(entry.path));
    }
    Ok(None)
}

/// Whether `git_ref` resolves in `dir`. `Ok(false)` only for Git's ordinary "no such ref" status
/// (`rev-parse -q --verify` exits 1); failing to run Git or any other exit status is an error, so
/// callers can tell a probe failure apart from a missing ref.
fn git_ref_exists(dir: &Path, git_ref: &str) -> Result<bool> {
    let out = run_git(dir, &["rev-parse", "-q", "--verify", git_ref])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "`git rev-parse -q --verify {git_ref}` in {} failed ({}): {}",
            dir.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

fn in_progress_git_op(dir: &Path) -> Option<&'static str> {
    for (git_ref, label) in [
        ("MERGE_HEAD", "has an in-progress git merge"),
        ("REBASE_HEAD", "has an in-progress git rebase"),
        ("CHERRY_PICK_HEAD", "has an in-progress git cherry-pick"),
        ("REVERT_HEAD", "has an in-progress git revert"),
    ] {
        if matches!(git_ref_exists(dir, git_ref), Ok(true)) {
            return Some(label);
        }
    }
    None
}

fn merge_in_existing_worktree(
    wt_path: &Path,
    target_branch: &str,
    source_branch: &str,
    commit_message: &str,
    is_root: bool,
) -> Result<String> {
    if let Some(op_detail) = in_progress_git_op(wt_path) {
        return Err(DirtyTargetWorktreeError {
            branch: target_branch.to_string(),
            worktree_path: wt_path.to_path_buf(),
            detail: op_detail.to_string(),
        }
        .into());
    }
    let blocking = merge_blocking_changes(wt_path)?;
    if !blocking.is_empty() {
        let scope = if is_root { " (main checkout)" } else { "" };
        let detail = format!(
            "has uncommitted changes{scope}: {}",
            summarize_entries(&blocking)
        );
        return Err(DirtyTargetWorktreeError {
            branch: target_branch.to_string(),
            worktree_path: wt_path.to_path_buf(),
            detail,
        }
        .into());
    }

    let pre_merge_head = head_sha(wt_path)?;
    let out = run_git(
        wt_path,
        &["merge", "--no-edit", "-m", commit_message, source_branch],
    )?;
    if !out.status.success() {
        // Probe MERGE_HEAD *before* aborting: when Git refuses up front (e.g. untracked files
        // would be overwritten) no merge exists and `merge --abort` would itself fail. Never parse
        // `merge --abort` stderr (locale-dependent). A probe failure still attempts the abort.
        let merge_started = git_ref_exists(wt_path, "MERGE_HEAD");
        let abort_ok = matches!(merge_started, Ok(false))
            || run_git(wt_path, &["merge", "--abort"]).is_ok_and(|o| o.status.success());
        // Always verify, whichever path was taken (fail closed).
        let restored_clean = merge_blocking_changes(wt_path).is_ok_and(|b| b.is_empty());
        let restored_head = head_sha(wt_path).ok().as_deref() == Some(pre_merge_head.as_str());
        let restored = abort_ok && restored_clean && restored_head;
        let state = format!("clean={restored_clean}, head_restored={restored_head}");
        let abort_status = match (&merge_started, restored) {
            (Ok(false), true) => "git refused the merge before starting it; worktree verified clean at pre-merge HEAD".to_string(),
            (Ok(false), false) => format!(
                "git refused the merge before starting it, but worktree is not clean at pre-merge HEAD ({state})"
            ),
            (_, true) => "aborted cleanly; worktree verified clean at pre-merge HEAD".to_string(),
            (Ok(true), false) => {
                format!("merge --abort did not cleanly restore worktree ({state})")
            }
            (Err(probe_err), false) => format!(
                "merge --abort did not cleanly restore worktree ({state}; MERGE_HEAD probe failed: {probe_err:#})"
            ),
        };
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "merge of `{source_branch}` into `{target_branch}` in worktree {} conflicted or failed ({abort_status}): {} {}",
            wt_path.display(),
            stdout.trim(),
            stderr.trim()
        );
    }
    head_sha(wt_path)
}

/// Safely merges `source_branch` into local `target_branch`.
/// Returns the resulting commit SHA on `target_branch`.
pub fn merge_branch_locally(
    repo_root: &Path,
    target_branch: &str,
    source_branch: &str,
    commit_message: &str,
) -> Result<String> {
    if target_branch == source_branch {
        bail!("cannot merge branch `{source_branch}` into itself");
    }
    if !branch_exists(repo_root, target_branch)? {
        bail!("target branch `{target_branch}` does not exist locally");
    }
    if !branch_exists(repo_root, source_branch)? {
        bail!("source branch `{source_branch}` does not exist locally");
    }

    // Case 1: target_branch is checked out directly in repo_root.
    if current_branch(repo_root).ok().as_deref() == Some(target_branch) {
        return merge_in_existing_worktree(
            repo_root,
            target_branch,
            source_branch,
            commit_message,
            true,
        );
    }

    // Case 2: target_branch is already checked out in an existing linked worktree
    // (e.g., an active parent Integration Branch worktree or another clean linked worktree).
    if let Some(wt_path) = find_worktree_for_branch(repo_root, target_branch)? {
        let canon_root = repo_root
            .canonicalize()
            .unwrap_or_else(|_| repo_root.to_path_buf());
        let canon_wt = wt_path.canonicalize().unwrap_or_else(|_| wt_path.clone());
        let is_root = canon_wt == canon_root;
        return merge_in_existing_worktree(
            &wt_path,
            target_branch,
            source_branch,
            commit_message,
            is_root,
        );
    }

    // Case 3: target_branch is NOT checked out anywhere — merge via short-lived temp worktree.
    let tmp_wt = repo_root.join(".autobuild").join("worktrees").join(format!(
        "_merge-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    let wt_str = tmp_wt.to_str().context("non-UTF8 temp merge worktree")?;
    let add = run_git(repo_root, &["worktree", "add", wt_str, target_branch])?;
    if !add.status.success() {
        let stderr = String::from_utf8_lossy(&add.stderr);
        bail!(
            "failed to attach temporary merge worktree for `{target_branch}`: {}",
            stderr.trim()
        );
    }

    let merge_res = (|| -> Result<String> {
        let out = run_git(
            &tmp_wt,
            &["merge", "--no-edit", "-m", commit_message, source_branch],
        )?;
        if !out.status.success() {
            let _ = run_git(&tmp_wt, &["merge", "--abort"]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            bail!(
                "merge of `{source_branch}` into `{target_branch}` conflicted or failed: {} {}",
                stdout.trim(),
                stderr.trim()
            );
        }
        head_sha(&tmp_wt)
    })();

    let _ = remove_worktree(repo_root, &tmp_wt);
    merge_res
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = run_git(dir, args).expect("spawn git");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo() -> TempDir {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        git_ok(root, &["init", "-b", "main-v2"]);
        git_ok(root, &["config", "user.email", "test@autobuild.local"]);
        git_ok(root, &["config", "user.name", "Autobuild Test"]);
        fs::write(root.join("shared.txt"), "base line\n").unwrap();
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-m", "initial"]);
        tmp
    }

    fn mismatch(err: &anyhow::Error) -> &RepoRootMismatchError {
        err.downcast_ref::<RepoRootMismatchError>()
            .unwrap_or_else(|| panic!("expected RepoRootMismatchError, got: {err:#}"))
    }

    fn canon(p: &Path) -> PathBuf {
        p.canonicalize().unwrap()
    }

    #[test]
    fn repo_root_unset_or_empty_env_discovers_from_cwd() {
        let repo = init_repo();
        let sub = repo.path().join("sub");
        fs::create_dir(&sub).unwrap();
        for env in [None, Some(OsStr::new(""))] {
            let got = resolve_main_repo_root_with(&sub, env).unwrap();
            assert_eq!(canon(&got), canon(repo.path()));
        }
    }

    #[test]
    fn repo_root_env_matching_repo_root_or_subdir_is_returned_verbatim() {
        let repo = init_repo();
        let sub = repo.path().join("a/b");
        fs::create_dir_all(&sub).unwrap();
        // A non-canonical spelling of the root must come back exactly as given.
        let spelled = repo.path().join("a/..");
        for cwd in [repo.path(), sub.as_path()] {
            let got = resolve_main_repo_root_with(cwd, Some(spelled.as_os_str())).unwrap();
            assert_eq!(got, spelled);
        }
    }

    #[test]
    fn repo_root_env_allows_linked_worktrees_inside_and_outside_root() {
        let repo = init_repo();
        let root = repo.path();
        let inside = root.join(".autobuild/worktrees/x");
        fs::create_dir_all(inside.parent().unwrap()).unwrap();
        git_ok(
            root,
            &["worktree", "add", "-b", "ab/x", inside.to_str().unwrap()],
        );
        let outside_tmp = TempDir::new().unwrap();
        let outside = outside_tmp.path().join("wt");
        git_ok(
            root,
            &["worktree", "add", "-b", "ab/y", outside.to_str().unwrap()],
        );
        let inside_sub = inside.join("deeper");
        fs::create_dir(&inside_sub).unwrap();
        for cwd in [&inside, &inside_sub, &outside] {
            let got = resolve_main_repo_root_with(cwd, Some(root.as_os_str()))
                .unwrap_or_else(|e| panic!("{}: {e:#}", cwd.display()));
            assert_eq!(got, root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn repo_root_env_through_symlink_is_allowed() {
        let repo = init_repo();
        let links = TempDir::new().unwrap();
        let link = links.path().join("live");
        std::os::unix::fs::symlink(repo.path(), &link).unwrap();
        let got = resolve_main_repo_root_with(repo.path(), Some(link.as_os_str())).unwrap();
        assert_eq!(got, link);
    }

    #[test]
    fn repo_root_env_for_different_repo_is_refused() {
        let live = init_repo();
        let scratch = init_repo();
        let err =
            resolve_main_repo_root_with(scratch.path(), Some(live.path().as_os_str())).unwrap_err();
        match &mismatch(&err).reason {
            MismatchReason::DifferentRepo { cwd_repo_root } => {
                assert_eq!(canon(cwd_repo_root), canon(scratch.path()));
            }
            other => panic!("unexpected reason {other:?}"),
        }
        let text = err.to_string();
        assert!(
            text.contains("refusing to run: inherited AB_REPO_ROOT="),
            "{text}"
        );
        assert!(
            text.contains("current directory belongs to repository"),
            "{text}"
        );
    }

    #[test]
    fn repo_root_env_with_nested_repo_inside_env_root_is_refused() {
        let live = init_repo();
        let nested = live.path().join("target/tmp/scratch");
        fs::create_dir_all(&nested).unwrap();
        git_ok(&nested, &["init", "-b", "main"]);
        let err = resolve_main_repo_root_with(&nested, Some(live.path().as_os_str())).unwrap_err();
        assert!(
            matches!(mismatch(&err).reason, MismatchReason::DifferentRepo { .. }),
            "{err:#}"
        );
    }

    #[test]
    fn repo_root_env_equal_to_non_git_cwd_is_allowed() {
        let scratch = TempDir::new().unwrap();
        let got =
            resolve_main_repo_root_with(scratch.path(), Some(scratch.path().as_os_str())).unwrap();
        assert_eq!(got, scratch.path());
    }

    #[test]
    fn repo_root_env_different_from_non_git_cwd_is_refused() {
        let live = init_repo();
        let scratch = TempDir::new().unwrap();
        let err =
            resolve_main_repo_root_with(scratch.path(), Some(live.path().as_os_str())).unwrap_err();
        assert!(
            matches!(mismatch(&err).reason, MismatchReason::NotAGitRepo { .. }),
            "{err:#}"
        );
        assert!(
            err.to_string()
                .contains("current directory is not in a git repository ("),
            "{err}"
        );
        // A non-git subdirectory of the env root is not an opt-in either.
        let sub = scratch.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let err = resolve_main_repo_root_with(&sub, Some(scratch.path().as_os_str())).unwrap_err();
        assert!(
            matches!(mismatch(&err).reason, MismatchReason::NotAGitRepo { .. }),
            "{err:#}"
        );
    }

    #[test]
    fn repo_root_env_nonexistent_is_refused_as_not_found() {
        let repo = init_repo();
        let missing = repo.path().join("does-not-exist");
        let err = resolve_main_repo_root_with(repo.path(), Some(missing.as_os_str())).unwrap_err();
        assert!(
            matches!(mismatch(&err).reason, MismatchReason::NotFound),
            "{err:#}"
        );
        assert!(
            err.to_string().contains("(AB_REPO_ROOT does not exist)"),
            "{err}"
        );
    }

    #[test]
    fn repo_root_env_beneath_regular_file_is_inaccessible_not_missing() {
        let repo = init_repo();
        let file = repo.path().join("shared.txt");
        // `file/child` fails to resolve with ENOTDIR, deterministically and even as root.
        let beneath = file.join("child");
        let err = resolve_main_repo_root_with(repo.path(), Some(beneath.as_os_str())).unwrap_err();
        assert!(
            matches!(mismatch(&err).reason, MismatchReason::Inaccessible(_)),
            "{err:#}"
        );
        let inaccessible_text = err.to_string();
        assert!(
            inaccessible_text.contains("AB_REPO_ROOT could not be resolved:"),
            "{inaccessible_text}"
        );
        assert!(
            !inaccessible_text.contains("does not exist"),
            "{inaccessible_text}"
        );

        // A regular file itself resolves, but is not a usable repository root.
        let err = resolve_main_repo_root_with(repo.path(), Some(file.as_os_str())).unwrap_err();
        assert!(
            matches!(mismatch(&err).reason, MismatchReason::Inaccessible(_)),
            "{err:#}"
        );
        assert!(
            err.to_string()
                .contains("AB_REPO_ROOT could not be resolved: not a directory"),
            "{err}"
        );

        let missing = repo.path().join("does-not-exist");
        let not_found = resolve_main_repo_root_with(repo.path(), Some(missing.as_os_str()))
            .unwrap_err()
            .to_string();
        assert_ne!(
            not_found.replace(&missing.display().to_string(), ""),
            inaccessible_text.replace(&beneath.display().to_string(), "")
        );
    }

    #[test]
    fn parse_worktree_list_porcelain_handles_all_stanza_forms() {
        let sample = "\
worktree /tmp/my repo/root
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main-v2

worktree /tmp/my repo/.autobuild/worktrees/foo
HEAD 2222222222222222222222222222222222222222
branch refs/heads/ab/foo

worktree /tmp/my repo/.autobuild/worktrees/foo-2
HEAD 3333333333333333333333333333333333333333
branch refs/heads/ab/foo-2
locked on removable drive

worktree /tmp/detached wt
HEAD 4444444444444444444444444444444444444444
detached
prunable gitdir file points to non-existent location

worktree /tmp/bare.git
bare
";
        let parsed = parse_worktree_list_porcelain(sample);
        assert_eq!(parsed.len(), 5);

        assert_eq!(parsed[0].path, PathBuf::from("/tmp/my repo/root"));
        assert_eq!(parsed[0].branch.as_deref(), Some("main-v2"));
        assert!(!parsed[0].bare && !parsed[0].detached && !parsed[0].prunable && !parsed[0].locked);

        assert_eq!(
            parsed[1].path,
            PathBuf::from("/tmp/my repo/.autobuild/worktrees/foo")
        );
        assert_eq!(parsed[1].branch.as_deref(), Some("ab/foo"));

        assert_eq!(parsed[2].branch.as_deref(), Some("ab/foo-2"));
        assert!(parsed[2].locked);
        assert!(!parsed[2].prunable);

        assert_eq!(parsed[3].path, PathBuf::from("/tmp/detached wt"));
        assert_eq!(parsed[3].branch, None);
        assert!(parsed[3].detached);
        assert!(parsed[3].prunable);

        assert_eq!(parsed[4].path, PathBuf::from("/tmp/bare.git"));
        assert!(parsed[4].bare);
    }

    #[test]
    fn find_worktree_for_branch_handles_exact_match_prunable_and_locked() {
        let tmp = init_repo();
        let root = tmp.path();

        let wt_foo = root.join(".autobuild/worktrees/foo");
        let wt_foo2 = root.join(".autobuild/worktrees/foo-2");
        create_worktree(root, "main-v2", "ab/foo", &wt_foo).unwrap();
        create_worktree(root, "main-v2", "ab/foo-2", &wt_foo2).unwrap();

        // Exact branch match does not collide on prefix (`ab/foo` vs `ab/foo-2`).
        let found_foo = find_worktree_for_branch(root, "ab/foo").unwrap().unwrap();
        assert_eq!(
            found_foo.canonicalize().unwrap(),
            wt_foo.canonicalize().unwrap()
        );
        let found_foo2 = find_worktree_for_branch(root, "ab/foo-2").unwrap().unwrap();
        assert_eq!(
            found_foo2.canonicalize().unwrap(),
            wt_foo2.canonicalize().unwrap()
        );

        // Locked + missing worktree returns clear actionable error.
        git_ok(
            root,
            &[
                "worktree",
                "lock",
                wt_foo2.to_str().unwrap(),
                "--reason",
                "test",
            ],
        );
        fs::remove_dir_all(&wt_foo2).unwrap();
        let err = find_worktree_for_branch(root, "ab/foo-2").unwrap_err();
        assert!(
            err.to_string().contains("locked"),
            "expected locked worktree error, got: {err}"
        );

        // Unlocked + missing worktree gets pruned and returns Ok(None).
        fs::remove_dir_all(&wt_foo).unwrap();
        assert_eq!(find_worktree_for_branch(root, "ab/foo").unwrap(), None);
    }

    #[test]
    fn merge_branch_locally_handles_linked_worktree_clean_dirty_conflict_and_temp_fallback() {
        let tmp = init_repo();
        let root = tmp.path();

        // Create parent integration branch worktree (`ab/parent`).
        let parent_wt = root.join(".autobuild/worktrees/parent");
        create_worktree(root, "main-v2", "ab/parent", &parent_wt).unwrap();

        // Create child-1 worktree from ab/parent and commit a clean change.
        let child1_wt = root.join(".autobuild/worktrees/child-1");
        create_worktree(root, "ab/parent", "ab/child-1", &child1_wt).unwrap();
        fs::write(child1_wt.join("child1.txt"), "from child 1\n").unwrap();
        git_ok(&child1_wt, &["add", "child1.txt"]);
        git_ok(&child1_wt, &["commit", "-m", "child 1 change"]);

        // Dirty parent worktree (tracked change) -> DirtyTargetWorktreeError.
        fs::write(parent_wt.join("shared.txt"), "dirty tracked edit\n").unwrap();
        let dirty_tracked_err =
            merge_branch_locally(root, "ab/parent", "ab/child-1", "Merge child-1").unwrap_err();
        assert!(
            dirty_tracked_err
                .downcast_ref::<DirtyTargetWorktreeError>()
                .is_some(),
            "expected DirtyTargetWorktreeError, got: {dirty_tracked_err}"
        );
        git_ok(&parent_wt, &["checkout", "--", "shared.txt"]);

        // Dirty parent worktree (untracked file) -> DirtyTargetWorktreeError.
        fs::write(parent_wt.join("scratch.tmp"), "untracked\n").unwrap();
        let dirty_untracked_err =
            merge_branch_locally(root, "ab/parent", "ab/child-1", "Merge child-1").unwrap_err();
        assert!(
            dirty_untracked_err
                .downcast_ref::<DirtyTargetWorktreeError>()
                .is_some(),
            "expected DirtyTargetWorktreeError for untracked file, got: {dirty_untracked_err}"
        );
        fs::remove_file(parent_wt.join("scratch.tmp")).unwrap();

        // Clean linked parent worktree -> merges directly inside parent_wt and updates HEAD.
        let merged_sha =
            merge_branch_locally(root, "ab/parent", "ab/child-1", "Merge child-1").unwrap();
        assert_eq!(head_sha(&parent_wt).unwrap(), merged_sha);
        assert_eq!(
            fs::read_to_string(parent_wt.join("child1.txt")).unwrap(),
            "from child 1\n"
        );

        // Conflicting merge into linked parent worktree -> aborts cleanly at pre-merge HEAD.
        let child2_wt = root.join(".autobuild/worktrees/child-2");
        create_worktree(root, "ab/parent", "ab/child-2", &child2_wt).unwrap();
        fs::write(parent_wt.join("shared.txt"), "parent line\n").unwrap();
        git_ok(&parent_wt, &["add", "shared.txt"]);
        git_ok(&parent_wt, &["commit", "-m", "parent edit"]);
        let pre_conflict_head = head_sha(&parent_wt).unwrap();

        fs::write(child2_wt.join("shared.txt"), "child 2 conflicting line\n").unwrap();
        git_ok(&child2_wt, &["add", "shared.txt"]);
        git_ok(&child2_wt, &["commit", "-m", "child 2 conflicting edit"]);

        let conflict_err =
            merge_branch_locally(root, "ab/parent", "ab/child-2", "Merge child-2").unwrap_err();
        assert!(
            conflict_err
                .downcast_ref::<DirtyTargetWorktreeError>()
                .is_none(),
            "conflict must not be classified as DirtyTargetWorktreeError"
        );
        assert!(
            conflict_err.to_string().contains("aborted cleanly"),
            "expected verified clean abort in error, got: {conflict_err}"
        );
        assert!(is_clean(&parent_wt).unwrap());
        assert_eq!(head_sha(&parent_wt).unwrap(), pre_conflict_head);
        assert!(
            !fs::read_to_string(parent_wt.join("shared.txt"))
                .unwrap()
                .contains("<<<<<<<")
        );

        // Target branch NOT checked out anywhere -> temp worktree fallback still works.
        git_ok(root, &["branch", "release"]);
        let rel_sha =
            merge_branch_locally(root, "release", "ab/parent", "Merge parent into release")
                .unwrap();
        assert!(!rel_sha.is_empty());
        assert_eq!(find_worktree_for_branch(root, "release").unwrap(), None);
    }

    // --- T-42: status parsing, merge guard managed-artifact exception, info/exclude ---

    #[test]
    fn parse_status_porcelain_z_handles_codes_renames_and_odd_paths() {
        let raw = b"?? notes.txt\0 M shared.txt\0R  new name.txt\0old\nname.txt\0?? .autobuild/worktrees/x/\0C  copy.txt\0src.txt\0 D gone.txt\0";
        let entries = parse_status_porcelain_z(raw).unwrap();
        let summary: Vec<(String, PathBuf, Option<PathBuf>)> = entries
            .iter()
            .map(|e| (e.code.clone(), e.path.clone(), e.orig_path.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("??".into(), "notes.txt".into(), None),
                (" M".into(), "shared.txt".into(), None),
                (
                    "R ".into(),
                    "new name.txt".into(),
                    Some("old\nname.txt".into())
                ),
                ("??".into(), ".autobuild/worktrees/x/".into(), None),
                ("C ".into(), "copy.txt".into(), Some("src.txt".into())),
                (" D".into(), "gone.txt".into(), None),
            ]
        );
        assert!(entries[0].is_untracked());
        assert!(!entries[1].is_untracked());
        assert_eq!(entries[1].to_string(), "M shared.txt");
        assert_eq!(
            entries[2].to_string(),
            "R new name.txt (from old\nname.txt)"
        );
        assert!(parse_status_porcelain_z(b"").unwrap().is_empty());
    }

    #[test]
    fn parse_status_porcelain_z_fails_closed_on_malformed_input() {
        for raw in [
            &b"?? notes.txt"[..],      // unterminated final record
            b"?? \0",                  // empty path
            b"??notes.txt\0",          // missing separator
            b"M\0",                    // truncated record
            b"ZZ odd.txt\0",           // unknown status code
            b"R  new.txt\0",           // rename without original path
            b"R  new.txt\0\0",         // rename with empty original path
            b"?? a.txt\0\0?? b.txt\0", // empty record in the middle
        ] {
            assert!(
                parse_status_porcelain_z(raw).is_err(),
                "expected error for {:?}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn parse_status_porcelain_z_keeps_non_utf8_paths_losslessly() {
        use std::os::unix::ffi::OsStrExt;
        let entries = parse_status_porcelain_z(b"?? .autobuild/\xff.db\0").unwrap();
        assert_eq!(
            entries[0].path.as_os_str().as_bytes(),
            b".autobuild/\xff.db"
        );
        // Invalid UTF-8 is never classified as a managed artifact, even under `.autobuild/`.
        assert!(!crate::managed_paths::is_pristine_managed_artifact(
            Path::new("/nonexistent"),
            &entries[0].path
        ));
    }

    fn exclude_file(root: &Path) -> PathBuf {
        root.join(".git/info/exclude")
    }

    #[test]
    fn ensure_info_exclude_is_idempotent_and_preserves_existing_content() {
        let repo = init_repo();
        let root = repo.path();
        let path = exclude_file(root);
        // Existing content without a trailing newline (comments + unrelated pattern).
        fs::write(&path, "# my comment\n*.swp\n/build").unwrap();
        assert!(ensure_info_exclude(root, "/.autobuild/").unwrap());
        assert!(!ensure_info_exclude(root, "/.autobuild/").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# my comment\n*.swp\n/build\n/.autobuild/\n"
        );
        // CRLF line endings count as the same line.
        fs::write(&path, "*.swp\r\n/.autobuild/\r\n").unwrap();
        assert!(!ensure_info_exclude(root, "/.autobuild/").unwrap());
        // A similar-but-different pattern is not a match.
        fs::write(&path, ".autobuild/\n# /.autobuild/\n").unwrap();
        assert!(ensure_info_exclude(root, "/.autobuild/").unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            ".autobuild/\n# /.autobuild/\n/.autobuild/\n"
        );
    }

    #[test]
    fn ensure_info_exclude_creates_missing_info_dir_and_ignores_state() {
        let repo = init_repo();
        let root = repo.path();
        fs::remove_dir_all(root.join(".git/info")).ok();
        fs::create_dir_all(root.join(".autobuild")).unwrap();
        fs::write(root.join(".autobuild/board.db"), "db").unwrap();
        assert!(!is_clean(root).unwrap());
        assert!(ensure_info_exclude(root, "/.autobuild/").unwrap());
        assert_eq!(
            fs::read_to_string(exclude_file(root)).unwrap(),
            "/.autobuild/\n"
        );
        assert!(is_clean(root).unwrap(), "excluded state must not show up");
    }

    #[test]
    fn ensure_info_exclude_from_linked_worktree_writes_common_dir_file() {
        let repo = init_repo();
        let root = repo.path();
        let outside = TempDir::new().unwrap();
        let wt = outside.path().join("wt");
        create_worktree(root, "main-v2", "ab/linked", &wt).unwrap();
        fs::write(exclude_file(root), "keep-me\n").unwrap();
        assert!(ensure_info_exclude(&wt, "/.autobuild/").unwrap());
        assert_eq!(
            fs::read_to_string(exclude_file(root)).unwrap(),
            "keep-me\n/.autobuild/\n"
        );
        assert!(!ensure_info_exclude(root, "/.autobuild/").unwrap());
    }

    #[test]
    fn git_ref_exists_distinguishes_missing_refs_from_probe_failures() {
        let repo = init_repo();
        let root = repo.path();
        assert!(git_ref_exists(root, "HEAD").unwrap());
        assert!(!git_ref_exists(root, "MERGE_HEAD").unwrap());
        // Git cannot even run here: an error, not "missing".
        assert!(git_ref_exists(&root.join("does-not-exist"), "HEAD").is_err());
    }

    /// Root checks out `main-v2` with Autobuild's install output present but untracked, and a
    /// `feat` branch (in a nested `.autobuild/worktrees/feat` worktree) adds `feat.txt`.
    fn repo_with_installed_artifacts() -> TempDir {
        let repo = init_repo();
        let root = repo.path();
        crate::skills::install_default_skills(root, false).unwrap();
        crate::skills::sync_claude_skills(root, false).unwrap();
        fs::create_dir_all(root.join(".autobuild/artifacts")).unwrap();
        fs::write(root.join(".autobuild/board.db"), "board").unwrap();
        let feat = root.join(".autobuild/worktrees/feat");
        create_worktree(root, "main-v2", "feat", &feat).unwrap();
        fs::write(feat.join("feat.txt"), "feature\n").unwrap();
        git_ok(&feat, &["add", "feat.txt"]);
        git_ok(&feat, &["commit", "-m", "feat"]);
        repo
    }

    fn assert_dirty_refusal(root: &Path, needle: &str) {
        let pre = head_sha(root).unwrap();
        let err = merge_branch_locally(root, "main-v2", "feat", "Merge feat").unwrap_err();
        let dirty = err
            .downcast_ref::<DirtyTargetWorktreeError>()
            .unwrap_or_else(|| panic!("expected DirtyTargetWorktreeError, got: {err:#}"));
        assert!(
            dirty.detail.contains(needle),
            "detail should name `{needle}`: {}",
            dirty.detail
        );
        assert!(dirty.detail.contains("(main checkout)"), "{}", dirty.detail);
        assert_eq!(head_sha(root).unwrap(), pre);
    }

    #[cfg(unix)]
    #[test]
    fn merge_guard_ignores_pristine_autobuild_artifacts_but_refuses_real_dirt() {
        use std::os::unix::fs::symlink;

        let repo = repo_with_installed_artifacts();
        let root = repo.path();
        assert!(!is_clean(root).unwrap(), "artifacts are untracked");
        assert!(merge_blocking_changes(root).unwrap().is_empty());

        // Untracked user file.
        fs::write(root.join("notes.txt"), "mine\n").unwrap();
        assert_dirty_refusal(root, "?? notes.txt");
        fs::remove_file(root.join("notes.txt")).unwrap();

        // Customized (untracked) vendored skill.
        let skill = root.join(".agents/skills/ab-coder/SKILL.md");
        let pristine = fs::read(&skill).unwrap();
        fs::write(&skill, "custom coder\n").unwrap();
        assert_dirty_refusal(root, "?? .agents/skills/ab-coder/SKILL.md");
        fs::write(&skill, &pristine).unwrap();

        // Symlink replaced with a real directory.
        let link = root.join(".claude/skills/ab-tester");
        fs::remove_file(&link).unwrap();
        fs::create_dir(&link).unwrap();
        fs::write(link.join("SKILL.md"), "x").unwrap();
        assert_dirty_refusal(root, "?? .claude/skills/ab-tester/SKILL.md");
        fs::remove_dir_all(&link).unwrap();
        symlink("../../.agents/skills/ab-tester", &link).unwrap();

        // Retargeted symlink.
        fs::remove_file(&link).unwrap();
        symlink("../../.agents/skills/ab-coder", &link).unwrap();
        assert_dirty_refusal(root, "?? .claude/skills/ab-tester");
        fs::remove_file(&link).unwrap();
        symlink("../../.agents/skills/ab-tester", &link).unwrap();

        // Lexically equivalent but non-identical targets are retargets too (exact match only).
        let exact = crate::skills::claude_skill_link_target("ab-tester");
        for spelling in [
            "../../.agents/skills/./ab-tester",
            "../../.agents//skills/ab-tester",
            "../../.agents/skills/ab-tester/",
            ".././../.agents/skills/ab-tester",
        ] {
            assert_eq!(Path::new(spelling), exact.as_path(), "{spelling}");
            fs::remove_file(&link).unwrap();
            symlink(spelling, &link).unwrap();
            assert_dirty_refusal(root, "?? .claude/skills/ab-tester");
        }
        fs::remove_file(&link).unwrap();
        symlink(&exact, &link).unwrap();

        // Staged managed symlink and staged reserved state are user changes.
        git_ok(root, &["add", ".claude/skills/ab-coder"]);
        assert_dirty_refusal(root, "A .claude/skills/ab-coder");
        git_ok(root, &["rm", "--cached", "-q", ".claude/skills/ab-coder"]);
        git_ok(root, &["add", "-f", ".autobuild/board.db"]);
        assert_dirty_refusal(root, "A .autobuild/board.db");
        git_ok(root, &["rm", "--cached", "-q", ".autobuild/board.db"]);

        // Tracked edit.
        fs::write(root.join("shared.txt"), "edited\n").unwrap();
        assert_dirty_refusal(root, "M shared.txt");
        git_ok(root, &["checkout", "--", "shared.txt"]);

        // Pristine artifacts only: merge lands and the artifacts survive untouched.
        let merged = merge_branch_locally(root, "main-v2", "feat", "Merge feat").unwrap();
        assert_eq!(head_sha(root).unwrap(), merged);
        assert_eq!(
            fs::read_to_string(root.join("feat.txt")).unwrap(),
            "feature\n"
        );
        assert_eq!(
            fs::read_link(root.join(".claude/skills/ab-coder")).unwrap(),
            PathBuf::from("../../.agents/skills/ab-coder")
        );
        assert_eq!(fs::read(&skill).unwrap(), pristine);

        // Conflict with artifacts present still aborts and verifies a clean restore.
        let feat = root.join(".autobuild/worktrees/feat");
        fs::write(feat.join("shared.txt"), "feat side\n").unwrap();
        git_ok(&feat, &["commit", "-am", "feat shared"]);
        fs::write(root.join("shared.txt"), "main side\n").unwrap();
        git_ok(root, &["commit", "-am", "main shared"]);
        let err = merge_branch_locally(root, "main-v2", "feat", "Merge feat").unwrap_err();
        assert!(err.downcast_ref::<DirtyTargetWorktreeError>().is_none());
        assert!(err.to_string().contains("aborted cleanly"), "{err:#}");
        assert!(merge_blocking_changes(root).unwrap().is_empty());
    }

    #[test]
    fn dirty_detail_is_capped() {
        let repo = repo_with_installed_artifacts();
        let root = repo.path();
        for i in 0..7 {
            fs::write(root.join(format!("n{i}.txt")), "x").unwrap();
        }
        assert_dirty_refusal(root, "(+2 more)");
    }

    #[cfg(unix)]
    #[test]
    fn merge_guard_keeps_full_protection_when_skills_are_tracked() {
        use std::os::unix::fs::symlink;

        let repo = repo_with_installed_artifacts();
        let root = repo.path();
        git_ok(root, &["add", ".agents", ".claude"]);
        git_ok(root, &["commit", "-qm", "track skills"]);
        assert!(merge_blocking_changes(root).unwrap().is_empty());

        // Retargeting a committed symlink is a tracked change.
        let link = root.join(".claude/skills/ab-coder");
        fs::remove_file(&link).unwrap();
        symlink("../../.agents/skills/ab-lead", &link).unwrap();
        assert_dirty_refusal(root, "M .claude/skills/ab-coder");
        git_ok(root, &["checkout", "--", ".claude/skills/ab-coder"]);

        // Deleting a committed symlink.
        fs::remove_file(&link).unwrap();
        assert_dirty_refusal(root, "D .claude/skills/ab-coder");
        git_ok(root, &["checkout", "--", ".claude/skills/ab-coder"]);

        // Editing a committed vendored skill.
        fs::write(root.join(".agents/skills/ab-lead/SKILL.md"), "custom\n").unwrap();
        assert_dirty_refusal(root, "M .agents/skills/ab-lead/SKILL.md");
        git_ok(root, &["checkout", "--", ".agents"]);

        // Untracking a committed skill leaves a pristine untracked copy, but the staged
        // deletion still blocks.
        git_ok(
            root,
            &["rm", "-q", "--cached", ".agents/skills/ab-lead/SKILL.md"],
        );
        assert_dirty_refusal(root, "D .agents/skills/ab-lead/SKILL.md");
        git_ok(root, &["reset", "-q", "--", ".agents"]);

        // A tracked file under `.autobuild/` is protected like any other tracked file.
        fs::write(root.join(".autobuild/tracked.txt"), "v1\n").unwrap();
        git_ok(root, &["add", "-f", ".autobuild/tracked.txt"]);
        git_ok(root, &["commit", "-qm", "track state file"]);
        fs::write(root.join(".autobuild/tracked.txt"), "v2\n").unwrap();
        assert_dirty_refusal(root, "M .autobuild/tracked.txt");
        git_ok(root, &["checkout", "--", ".autobuild/tracked.txt"]);

        merge_branch_locally(root, "main-v2", "feat", "Merge feat").unwrap();
    }

    #[test]
    fn merge_guard_sees_untracked_files_despite_show_untracked_files_no() {
        let repo = repo_with_installed_artifacts();
        let root = repo.path();
        git_ok(root, &["config", "status.showUntrackedFiles", "no"]);
        fs::create_dir_all(root.join("sub/dir")).unwrap();
        fs::write(root.join("sub/dir/notes.txt"), "mine\n").unwrap();
        // Untracked files are listed individually (not collapsed to `sub/`).
        assert_dirty_refusal(root, "?? sub/dir/notes.txt");
    }

    #[cfg(unix)]
    #[test]
    fn merge_refuses_source_branch_colliding_with_pristine_untracked_skill_paths() {
        let repo = repo_with_installed_artifacts();
        let root = repo.path();
        let skill = root.join(".agents/skills/ab-coder/SKILL.md");
        let link = root.join(".claude/skills/ab-coder");
        let pristine = fs::read(&skill).unwrap();

        // `collide` commits different content at both managed paths.
        let wt = root.join(".autobuild/worktrees/collide");
        create_worktree(root, "main-v2", "collide", &wt).unwrap();
        fs::create_dir_all(wt.join(".agents/skills/ab-coder")).unwrap();
        fs::write(wt.join(".agents/skills/ab-coder/SKILL.md"), "team coder\n").unwrap();
        fs::create_dir_all(wt.join(".claude/skills")).unwrap();
        fs::write(wt.join(".claude/skills/ab-coder"), "not a link\n").unwrap();
        git_ok(&wt, &["add", "."]);
        git_ok(&wt, &["commit", "-qm", "commit skills"]);

        let pre = head_sha(root).unwrap();
        let err = merge_branch_locally(root, "main-v2", "collide", "Merge collide").unwrap_err();
        assert!(err.downcast_ref::<DirtyTargetWorktreeError>().is_none());
        let text = format!("{err:#}");
        assert!(text.contains("would be overwritten"), "{text}");
        // Git refused before starting a merge: report that, not a failed abort.
        assert!(
            text.contains("refused the merge before starting it"),
            "{text}"
        );
        assert!(
            text.contains("worktree verified clean at pre-merge HEAD"),
            "{text}"
        );
        assert!(!text.contains("did not cleanly restore"), "{text}");
        assert!(!git_ref_exists(root, "MERGE_HEAD").unwrap());
        assert_eq!(head_sha(root).unwrap(), pre);
        // The untracked artifacts are untouched.
        assert_eq!(fs::read(&skill).unwrap(), pristine);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from("../../.agents/skills/ab-coder")
        );
        assert!(merge_blocking_changes(root).unwrap().is_empty());
    }
}
