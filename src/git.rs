use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub mod bounded;
pub mod sync;

pub use bounded::{
    BoundedGit, BoundedOutput, GitStopped, InheritLock, LOCAL_GIT_TIMEOUT, RawBoundedOutput,
    branch_exists_bounded, delete_branch_bounded, find_worktree_for_branch_bounded, git_command,
    git_command_with_stop, head_sha_bounded, is_clean_bounded, is_git_stopped,
    list_worktrees_bounded, remove_worktree_bounded, run_bounded, run_bounded_sharing_lock,
    run_git_bounded,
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

/// Case 3 of a local merge could not resolve or create the root for its temporary merge worktree.
///
/// This is an environment fault on the merging host (no usable state home, an unwritable or
/// non-UTF-8 path), not a problem with the branch, so callers must not ask for a rebase. It is
/// returned before any Git write. The cause is part of [`Display`](fmt::Display) so plain `{}`
/// formatting keeps it.
#[derive(Debug)]
pub struct TempMergeWorktreeError {
    pub cause: String,
}

impl fmt::Display for TempMergeWorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot create temporary merge worktree: {}", self.cause)
    }
}

impl std::error::Error for TempMergeWorktreeError {}

fn run_git(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let output = Command::new("git")
        .env_remove("AB_INTERACTIVE_TOKEN")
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

pub(crate) fn git_stdout(dir: &Path, args: &[&str]) -> Result<String> {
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

/// The toplevel of the working tree containing `dir` (a linked worktree's own root, not the main
/// checkout).
pub fn worktree_toplevel(dir: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git_stdout(
        dir,
        &["rev-parse", "--show-toplevel"],
    )?))
}

/// `true` if `git diff --name-only <base_ref>...HEAD -- <pathspec>` lists any path.
pub fn diff_touches(dir: &Path, base_ref: &str, pathspec: &str) -> Result<bool> {
    let range = format!("{base_ref}...HEAD");
    let out = run_git(dir, &["diff", "--name-only", "-z", &range, "--", pathspec])?;
    if !out.status.success() {
        bail!(
            "`git diff --name-only {range} -- {pathspec}` failed in {} (status {}): {}",
            dir.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(!out.stdout.is_empty())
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

/// Whether the fully qualified `refname` (e.g. `refs/remotes/origin/main`) exists. Read-only.
pub fn ref_exists(repo_root: &Path, refname: &str) -> Result<bool> {
    let out = run_git(repo_root, &["show-ref", "--verify", "--quiet", refname])?;
    Ok(out.status.success())
}

/// Short names of local branches under `refs/heads/<prefix>` (e.g. `ab/`), sorted. Read-only.
pub fn list_local_branches(repo_root: &Path, prefix: &str) -> Result<Vec<String>> {
    let pattern = format!("refs/heads/{}", prefix.trim_end_matches('/'));
    let raw = git_stdout(
        repo_root,
        &["for-each-ref", "--format=%(refname:short)", &pattern],
    )?;
    let mut branches: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with(prefix))
        .map(str::to_string)
        .collect();
    branches.sort();
    Ok(branches)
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
    status_entries_with(LocalGit::unlocked(), dir)
}

fn status_entries_with(git: LocalGit<'_>, dir: &Path) -> Result<Vec<StatusEntry>> {
    let args = ["status", "--porcelain=v1", "-z", "--untracked-files=all"];
    let out = git.probe(dir, &args)?;
    let stdout = out.complete_stdout()?;
    if !out.success() {
        bail!(
            "`git {}` failed in {} (status {}): {}",
            args.join(" "),
            dir.display(),
            out.status,
            out.stderr.trim()
        );
    }
    parse_status_porcelain_z(stdout)
}

/// Changes in `dir` that block merging into it: every status entry except **untracked**
/// Autobuild-managed artifacts (see [`crate::managed_paths::is_pristine_managed_artifact`]).
/// Tracked, staged, deleted, or typechanged entries always block, even on managed paths.
pub fn merge_blocking_changes(dir: &Path) -> Result<Vec<StatusEntry>> {
    merge_blocking_changes_with(LocalGit::unlocked(), dir)
}

fn merge_blocking_changes_with(git: LocalGit<'_>, dir: &Path) -> Result<Vec<StatusEntry>> {
    Ok(status_entries_with(git, dir)?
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

    let exclude_path = info_exclude_path(dir)?;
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

/// The repository's local exclude file (`git rev-parse --git-path info/exclude`), absolute.
fn info_exclude_path(dir: &Path) -> Result<PathBuf> {
    let raw = git_stdout(dir, &["rev-parse", "--git-path", "info/exclude"])?;
    let p = PathBuf::from(raw);
    Ok(if p.is_absolute() { p } else { dir.join(p) })
}

/// Removes every line of the local exclude file ([`ensure_info_exclude`]'s file) that equals one
/// of `patterns` exactly (a trailing `\r` is tolerated), returning the patterns removed in file
/// order (deduplicated). Every other byte, line ending and comment is kept. A missing file or no
/// matching line returns `Ok([])` without rewriting anything; otherwise the file is replaced
/// atomically (a temp file in the same directory, the original permissions, then a rename). A
/// symlinked exclude file is rewritten at its target.
pub fn remove_info_exclude_lines(dir: &Path, patterns: &[&str]) -> Result<Vec<String>> {
    use std::io::Write;

    let exclude_path = info_exclude_path(dir)?;
    let existing = match std::fs::read(&exclude_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", exclude_path.display()));
        }
    };
    let mut kept = Vec::with_capacity(existing.len());
    let mut removed: Vec<String> = Vec::new();
    for line in existing.split_inclusive(|b| *b == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        if let Some(p) = patterns.iter().find(|p| p.as_bytes() == body) {
            if !removed.iter().any(|r| r == p) {
                removed.push(p.to_string());
            }
            continue;
        }
        kept.extend_from_slice(line);
    }
    if removed.is_empty() {
        return Ok(removed);
    }
    let target = std::fs::canonicalize(&exclude_path)
        .with_context(|| format!("failed to resolve {}", exclude_path.display()))?;
    let parent = target
        .parent()
        .with_context(|| format!("{} has no parent directory", target.display()))?;
    let perms = std::fs::metadata(&target)
        .with_context(|| format!("failed to inspect {}", target.display()))?
        .permissions();
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create a temp file in {}", parent.display()))?;
    tmp.write_all(&kept)
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("failed to write {}", tmp.path().display()))?;
    std::fs::set_permissions(tmp.path(), perms)
        .with_context(|| format!("failed to set permissions on {}", tmp.path().display()))?;
    tmp.persist(&target)
        .map_err(|err| err.error)
        .with_context(|| format!("failed to replace {}", target.display()))?;
    Ok(removed)
}

/// Which of `patterns` are lines of the local exclude file (exact, a trailing `\r` tolerated), in
/// `patterns` order. A missing file has none.
pub fn info_exclude_lines_present(dir: &Path, patterns: &[&str]) -> Result<Vec<String>> {
    let exclude_path = info_exclude_path(dir)?;
    let existing = match std::fs::read(&exclude_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", exclude_path.display()));
        }
    };
    let lines: Vec<&[u8]> = existing
        .split(|b| *b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .collect();
    Ok(patterns
        .iter()
        .filter(|p| lines.contains(&p.as_bytes()))
        .map(|p| p.to_string())
        .collect())
}

/// Whether the rule deciding `rel` (`git check-ignore -v --no-index`, read NUL-separated) is one
/// of `patterns` in the local exclude file. Any failure to run or parse the check, a rule from
/// another source (a `.gitignore`, `core.excludesFile`) or another pattern is `false`.
pub fn info_exclude_decides(dir: &Path, rel: &str, patterns: &[String]) -> bool {
    use std::io::Write;
    use std::process::Stdio;

    let run = || -> Option<Vec<u8>> {
        let mut child = Command::new("git")
            .env_remove("AB_INTERACTIVE_TOKEN")
            .current_dir(dir)
            .args(["check-ignore", "-v", "-z", "--stdin", "--no-index"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        {
            let mut stdin = child.stdin.take()?;
            stdin.write_all(rel.as_bytes()).ok()?;
            stdin.write_all(b"\0").ok()?;
        }
        Some(child.wait_with_output().ok()?.stdout)
    };
    let Some(stdout) = run() else {
        return false;
    };
    // `<source>\0<line>\0<pattern>\0<path>\0`; no match prints nothing.
    let mut fields = stdout.split(|b| *b == 0);
    let (Some(source), Some(_line), Some(pattern)) = (fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    if source.is_empty() || !patterns.iter().any(|p| p.as_bytes() == pattern) {
        return false;
    }
    let Ok(source) = std::str::from_utf8(source) else {
        return false;
    };
    let source = {
        let p = PathBuf::from(source);
        if p.is_absolute() { p } else { dir.join(p) }
    };
    match (
        std::fs::canonicalize(source),
        info_exclude_path(dir).and_then(|p| Ok(std::fs::canonicalize(p)?)),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Returns `true` if `dir` is inside a Git working tree.
/// Whether Git ignores `rel` (relative to `dir`) through any exclude source (`.gitignore` files,
/// `info/exclude`, `core.excludesFile`): `git check-ignore -q -- <rel>`. `Some(true)` on exit 0,
/// `Some(false)` on exit 1 (not ignored, including tracked paths), `None` when the check itself
/// fails (not a repository, `git` missing, ...).
pub fn is_ignored(dir: &Path, rel: &str) -> Option<bool> {
    let out = run_git(dir, &["check-ignore", "-q", "--", rel]).ok()?;
    match out.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Which of `rels` Git ignores, in one `git check-ignore` run (sorted). Errors when the check
/// cannot run.
pub fn ignored_paths(dir: &Path, rels: &[&str]) -> Result<Vec<String>> {
    if rels.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["check-ignore", "--"];
    args.extend_from_slice(rels);
    let out = run_git(dir, &args)?;
    if !matches!(out.status.code(), Some(0 | 1)) {
        bail!(
            "`git check-ignore` failed in {} (status {}): {}",
            dir.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    // Paths with special characters come back C-quoted; they are not ours.
    let mut paths: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// The exclude rule that decides whether `rel` is ignored, as `<source>:<line>:<pattern>` from
/// `git check-ignore -v --no-index -- <rel>`, or `None` when no rule matches (or the check cannot
/// run). Negated (`!`) matches are reported too: `-v` exits 0 for them, so stdout is parsed
/// whatever the exit status. Only names a rule for diagnostics; [`is_ignored`] decides.
///
/// Git omits a directory-only rule's match for a child path whose directory does not exist yet,
/// so a child path with no match falls back to its first component (e.g. `.autobuild`).
pub fn ignore_rule(dir: &Path, rel: &str) -> Option<String> {
    let query = |path: &str| -> Option<String> {
        let out = run_git(dir, &["check-ignore", "-v", "--no-index", "--", path]).ok()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout.lines().next()?.trim_end();
        // `<source>:<linenum>:<pattern>\t<pathname>`
        let rule = line.split_once('\t').map_or(line, |(rule, _)| rule);
        (!rule.is_empty()).then(|| rule.to_string())
    };
    query(rel).or_else(|| {
        let first = rel.split('/').find(|p| !p.is_empty())?;
        (first != rel.trim_end_matches('/'))
            .then(|| query(first))
            .flatten()
    })
}

/// The tracked paths matching `specs` (pathspecs relative to `dir`): `git ls-files -z -- <specs>`,
/// sorted and deduplicated.
pub fn tracked_paths(dir: &Path, specs: &[&str]) -> Result<Vec<String>> {
    let mut args = vec!["ls-files", "-z", "--"];
    args.extend_from_slice(specs);
    let out = run_git(dir, &args)?;
    if !out.status.success() {
        bail!(
            "`git ls-files` failed in {} (status {}): {}",
            dir.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut paths: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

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
        bail!(
            "worktree path already exists: {} (a leftover worktree from an earlier build or Autobuild 1.x?); remove it, then run `git worktree prune`, and retry",
            worktree_path.display()
        );
    }
    // Checked before creating the parent so a non-UTF-8 path leaves no empty directory behind.
    let wt_str = worktree_path.to_str().context("non-UTF8 worktree path")?;
    if let Some(parent) = worktree_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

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
    remove_worktree_with(LocalGit::unlocked(), repo_root, worktree_path)
}

fn remove_worktree_with(git: LocalGit<'_>, repo_root: &Path, worktree_path: &Path) -> Result<()> {
    if !worktree_path.exists() {
        let _ = git.probe(repo_root, &["worktree", "prune"]);
        return Ok(());
    }
    let wt_str = worktree_path.to_str().context("non-UTF8 worktree path")?;
    let out = git.write(repo_root, &["worktree", "remove", "--force", wt_str])?;
    if !out.success() {
        bail!(
            "failed to remove worktree `{wt_str}`: {}",
            out.stderr_text()
        );
    }
    let _ = git.probe(repo_root, &["worktree", "prune"]);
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
    list_worktrees_with(LocalGit::unlocked(), repo_root)
}

fn list_worktrees_with(git: LocalGit<'_>, repo_root: &Path) -> Result<Vec<WorktreeInfo>> {
    let out = git.probe(repo_root, &["worktree", "list", "--porcelain"])?;
    let stdout = out.complete_stdout()?;
    if !out.success() {
        bail!(
            "`git worktree list --porcelain` failed in {} (status {}): {}",
            repo_root.display(),
            out.status,
            out.stderr.trim()
        );
    }
    let raw = String::from_utf8_lossy(stdout);
    Ok(parse_worktree_list_porcelain(&raw))
}

/// Finds the active Git worktree that currently has `branch` checked out, if any.
///
/// If a matching worktree entry is stale (`prunable` or missing on disk):
/// - If it is `locked`, returns an actionable error (since `git worktree prune` cannot remove it).
/// - Otherwise prunes stale worktree metadata and returns `Ok(None)` so a temporary worktree
///   fallback can proceed cleanly.
pub fn find_worktree_for_branch(repo_root: &Path, branch: &str) -> Result<Option<PathBuf>> {
    find_worktree_for_branch_with(LocalGit::unlocked(), repo_root, branch)
}

fn find_worktree_for_branch_with(
    git: LocalGit<'_>,
    repo_root: &Path,
    branch: &str,
) -> Result<Option<PathBuf>> {
    let entries = list_worktrees_with(git, repo_root)?;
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
            let _ = git.probe(repo_root, &["worktree", "prune"]);
            return Ok(None);
        }
        return Ok(Some(entry.path));
    }
    Ok(None)
}

// --- Local merge Git runner (T-72, forge.md §5.1.6/§5.1.7) ------------------------------------

/// Bound for the locked local merge's **write** children (`merge`, `merge --abort`,
/// `worktree add`, `worktree remove`): long enough for the repository's own merge hooks.
pub const LOCAL_MERGE_GIT_TIMEOUT: Duration = Duration::from_secs(600);

/// Complete-stdout cap for the locked local merge's children. Output beyond it is an explicit
/// error (never parsed truncated).
pub const LOCAL_MERGE_STDOUT_LIMIT: usize = 64 * 1024 * 1024;

/// Lock diagnostics holder for the local merge CLI and its Git children.
pub(crate) const LOCAL_MERGE_HOLDER: &str = "merge-local";

/// Config for every locked local-merge child: no detached auto-gc, no background maintenance and
/// no fsmonitor daemon, the known long-lived descendants that would otherwise inherit the lock.
/// Hooks deliberately stay enabled: this is the user's own landing merge.
const LOCAL_MERGE_NO_AUTO: &[&str] = &[
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
    "-c",
    "core.fsmonitor=false",
];

/// The only way the local merge path spawns Git.
///
/// - `lock: None` (the target is not an active parent, or non-Unix): today's unbounded
///   `Command::output()` exactly; no timeout, no overflow.
/// - `lock: Some`: a probe-free command (no `core.sshCommand` probe: local operations need no SSH
///   environment) with [`LOCAL_MERGE_NO_AUTO`], run through [`run_bounded_sharing_lock`], so the
///   child inherits the parent worktree lock (own process group, no parent-death signal, the
///   lock's diagnostics name it while it runs) while the CLI keeps its own fd between children.
#[derive(Clone, Copy)]
struct LocalGit<'a> {
    lock: Option<&'a crate::worktree_lock::WorktreeLock>,
    /// Bound for read probes (`rev-parse`, `show-ref`, `status`, `worktree list/prune`).
    probe_timeout: Duration,
    /// Bound for write children (see [`LOCAL_MERGE_GIT_TIMEOUT`]).
    write_timeout: Duration,
    stdout_limit: usize,
    /// Test shim for the `git` program (unit tests only).
    #[cfg(test)]
    program: Option<&'a OsStr>,
}

impl<'a> LocalGit<'a> {
    fn new(lock: Option<&'a crate::worktree_lock::WorktreeLock>) -> Self {
        Self {
            lock,
            probe_timeout: LOCAL_GIT_TIMEOUT,
            write_timeout: LOCAL_MERGE_GIT_TIMEOUT,
            stdout_limit: LOCAL_MERGE_STDOUT_LIMIT,
            #[cfg(test)]
            program: None,
        }
    }

    fn unlocked() -> Self {
        Self::new(None)
    }

    fn program(&self) -> &OsStr {
        #[cfg(test)]
        if let Some(p) = self.program {
            return p;
        }
        OsStr::new("git")
    }

    /// A read probe whose outcome is decided: a stop is [`GitStopped`] and a timeout an error,
    /// so a killed child's exit code is never read as "missing"/"false"/"clean".
    fn probe(&self, dir: &Path, args: &[&str]) -> Result<GitOut> {
        self.run(dir, args, self.probe_timeout)?.decided()
    }

    /// A write child. A timeout or stop is reported as a non-success [`GitOut`] (the caller's
    /// failure path, e.g. merge abort and verification, still runs).
    fn write(&self, dir: &Path, args: &[&str]) -> Result<GitOut> {
        self.run(dir, args, self.write_timeout)
    }

    fn run(&self, dir: &Path, args: &[&str], timeout: Duration) -> Result<GitOut> {
        let what = args.join(" ");
        let context = || format!("failed to run `git {what}` in {}", dir.display());
        let Some(lock) = self.lock else {
            let out = Command::new(self.program())
                .env_remove("AB_INTERACTIVE_TOKEN")
                .current_dir(dir)
                .args(args)
                .output()
                .with_context(context)?;
            return Ok(GitOut {
                code: out.status.code(),
                status: out.status.to_string(),
                stdout: out.stdout,
                stdout_overflow: false,
                stdout_incomplete: false,
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                timed_out: false,
                stopped: false,
                what,
                dir: dir.to_path_buf(),
                timeout,
                limit: self.stdout_limit,
            });
        };
        let mut cmd = Command::new(self.program());
        cmd.env_remove("AB_INTERACTIVE_TOKEN");
        cmd.current_dir(dir).args(LOCAL_MERGE_NO_AUTO).args(args);
        let mut opts = BoundedGit::new(timeout);
        opts.capture_limit = self.stdout_limit;
        let o =
            run_bounded_sharing_lock(cmd, opts, lock, LOCAL_MERGE_HOLDER).with_context(context)?;
        Ok(GitOut {
            status: match o.code {
                Some(c) => format!("exit status: {c}"),
                None => "killed by a signal".to_string(),
            },
            code: o.code,
            stdout: o.stdout,
            stdout_overflow: o.stdout_overflow,
            stdout_incomplete: o.stdout_incomplete,
            stderr: o.stderr,
            timed_out: o.timed_out,
            stopped: o.stopped,
            what,
            dir: dir.to_path_buf(),
            timeout,
            limit: self.stdout_limit,
        })
    }
}

/// One local-merge Git child's result.
struct GitOut {
    code: Option<i32>,
    /// Human exit status (`exit status: N`).
    status: String,
    stdout: Vec<u8>,
    stdout_overflow: bool,
    /// stdout was not read to a clean EOF (see [`RawBoundedOutput::stdout_incomplete`]).
    stdout_incomplete: bool,
    stderr: String,
    timed_out: bool,
    stopped: bool,
    what: String,
    dir: PathBuf,
    timeout: Duration,
    limit: usize,
}

impl GitOut {
    /// Timeout and stop beat any exit code, including `0`.
    fn success(&self) -> bool {
        !self.timed_out && !self.stopped && self.code == Some(0)
    }

    /// Outcome order for probes: stopped, then timed out; only then may the exit code be read.
    fn decided(self) -> Result<Self> {
        if self.stopped {
            return Err(GitStopped.into());
        }
        if self.timed_out {
            bail!(
                "`git {}` in {} timed out after {:?}",
                self.what,
                self.dir.display(),
                self.timeout
            );
        }
        Ok(self)
    }

    /// The complete stdout, or an explicit error when it exceeded the capture limit or was not
    /// read to a clean end of file.
    fn complete_stdout(&self) -> Result<&[u8]> {
        if self.stdout_overflow {
            bail!(
                "`git {}` output in {} exceeded {} bytes; refusing to parse truncated output",
                self.what,
                self.dir.display(),
                self.limit
            );
        }
        if self.stdout_incomplete {
            bail!(
                "`git {}` output in {} was not read to end of file (read error, or the pipe was \
                 still held open after the child exited); refusing to parse incomplete output",
                self.what,
                self.dir.display()
            );
        }
        Ok(&self.stdout)
    }

    /// Lossy stdout for error messages only.
    fn diag_stdout(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.stdout).trim().to_string();
        if self.stdout_overflow {
            text.push_str(" [output truncated]");
        } else if self.stdout_incomplete {
            text.push_str(" [output incomplete]");
        }
        text
    }

    /// Trimmed stderr, followed by the timeout/stop when the child was killed.
    fn stderr_text(&self) -> String {
        let mut text = self.stderr.trim().to_string();
        let killed = if self.timed_out {
            Some(format!(
                "`git {}` timed out after {:?}",
                self.what, self.timeout
            ))
        } else if self.stopped {
            Some(format!("`git {}` stopped", self.what))
        } else {
            None
        };
        if let Some(k) = killed {
            if !text.is_empty() {
                text.push_str("; ");
            }
            text.push_str(&k);
        }
        text
    }

    /// [`Self::stderr_text`], or the exit status when there is none.
    fn failure_text(&self) -> String {
        let text = self.stderr_text();
        if text.is_empty() {
            self.status.clone()
        } else {
            text
        }
    }
}

/// [`git_stdout`] through `git`: the parse refuses truncated output.
fn git_stdout_with(git: LocalGit<'_>, dir: &Path, args: &[&str]) -> Result<String> {
    let out = git.probe(dir, args)?;
    let stdout = out.complete_stdout()?;
    if !out.success() {
        bail!(
            "`git {}` failed in {} (status {}): {}",
            args.join(" "),
            dir.display(),
            out.status,
            out.stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(stdout).trim().to_string())
}

fn head_sha_with(git: LocalGit<'_>, dir: &Path) -> Result<String> {
    git_stdout_with(git, dir, &["rev-parse", "HEAD"])
}

/// The branch checked out in `dir`, for merge routing.
///
/// Unlocked: any failure reads as `None` (today's behaviour). Locked: only a clean exit 0 is
/// decided; a stop, timeout, overflow, spawn failure or any non-zero exit (including 128, e.g. an
/// unborn HEAD) is an error that refuses the merge rather than silently misrouting it.
fn current_branch_opt_with(git: LocalGit<'_>, dir: &Path) -> Result<Option<String>> {
    let res = git_stdout_with(git, dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    if git.lock.is_none() {
        return Ok(res.ok());
    }
    res.map(Some)
}

/// `refs/heads/<branch>` existence. Unlocked: any failure is "missing" (today's behaviour).
/// Locked: strict (0 = exists, 1 = missing, anything else is an error).
fn branch_exists_with(git: LocalGit<'_>, repo_root: &Path, branch: &str) -> Result<bool> {
    let refname = format!("refs/heads/{branch}");
    let out = git.probe(repo_root, &["show-ref", "--verify", "--quiet", &refname])?;
    if git.lock.is_none() {
        return Ok(out.success());
    }
    match out.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "`git show-ref` failed for `{branch}` ({}): {}",
            out.status,
            out.failure_text()
        ),
    }
}

/// Whether `git_ref` resolves in `dir`. `Ok(false)` only for Git's ordinary "no such ref" status
/// (`rev-parse -q --verify` exits 1); failing to run Git or any other exit status is an error, so
/// callers can tell a probe failure apart from a missing ref.
#[cfg(test)]
fn git_ref_exists(dir: &Path, git_ref: &str) -> Result<bool> {
    git_ref_exists_with(LocalGit::unlocked(), dir, git_ref)
}

/// [`git_ref_exists`] through `git` (a timeout or stop is an error, never "missing").
fn git_ref_exists_with(git: LocalGit<'_>, dir: &Path, git_ref: &str) -> Result<bool> {
    let out = git.probe(dir, &["rev-parse", "-q", "--verify", git_ref])?;
    match out.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "`git rev-parse -q --verify {git_ref}` in {} failed ({}): {}",
            dir.display(),
            out.status,
            out.stderr.trim()
        ),
    }
}

/// The in-progress Git operation in `dir`, if any. Fails closed: an undecided probe is an error
/// ("could not determine ..."), never "no operation".
pub(crate) fn guard_upgrade_checkout(
    root: &Path,
    lock: &crate::worktree_lock::WorktreeLock,
) -> Result<()> {
    let git = LocalGit::new(Some(lock));
    if let Some(op) = in_progress_git_op_with(git, root)? {
        bail!("Git operation in progress: {op}")
    }
    if !merge_blocking_changes_with(git, root)?.is_empty() {
        bail!("checkout has local changes")
    }
    Ok(())
}

fn in_progress_git_op_with(git: LocalGit<'_>, dir: &Path) -> Result<Option<&'static str>> {
    for (git_ref, label) in [
        ("MERGE_HEAD", "has an in-progress git merge"),
        ("REBASE_HEAD", "has an in-progress git rebase"),
        ("CHERRY_PICK_HEAD", "has an in-progress git cherry-pick"),
        ("REVERT_HEAD", "has an in-progress git revert"),
    ] {
        let exists = git_ref_exists_with(git, dir, git_ref).with_context(|| {
            format!(
                "could not determine whether {} has an in-progress git operation",
                dir.display()
            )
        })?;
        if exists {
            return Ok(Some(label));
        }
    }
    Ok(None)
}

fn merge_in_existing_worktree_with(
    git: LocalGit<'_>,
    wt_path: &Path,
    target_branch: &str,
    source_branch: &str,
    commit_message: &str,
    is_root: bool,
) -> Result<String> {
    if let Some(op_detail) = in_progress_git_op_with(git, wt_path)? {
        return Err(DirtyTargetWorktreeError {
            branch: target_branch.to_string(),
            worktree_path: wt_path.to_path_buf(),
            detail: op_detail.to_string(),
        }
        .into());
    }
    let blocking = merge_blocking_changes_with(git, wt_path)?;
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

    let pre_merge_head = head_sha_with(git, wt_path)?;
    let out = git.write(
        wt_path,
        &["merge", "--no-edit", "-m", commit_message, source_branch],
    )?;
    if !out.success() {
        // Probe MERGE_HEAD *before* aborting: when Git refuses up front (e.g. untracked files
        // would be overwritten) no merge exists and `merge --abort` would itself fail. Never parse
        // `merge --abort` stderr (locale-dependent). A probe failure still attempts the abort.
        let merge_started = git_ref_exists_with(git, wt_path, "MERGE_HEAD");
        let abort_ok = matches!(merge_started, Ok(false))
            || git
                .write(wt_path, &["merge", "--abort"])
                .is_ok_and(|o| o.success());
        // Always verify, whichever path was taken (fail closed). Both checks are deliberately
        // lossy: a probe that fails, times out or overflows here already means "did not cleanly
        // restore", which is what the error then reports.
        let restored_clean = merge_blocking_changes_with(git, wt_path).is_ok_and(|b| b.is_empty());
        let restored_head =
            head_sha_with(git, wt_path).ok().as_deref() == Some(pre_merge_head.as_str());
        let restored = abort_ok && restored_clean && restored_head;
        let state = format!("clean={restored_clean}, head_restored={restored_head}");
        // A killed merge (timeout/stop) may have updated the index before recording MERGE_HEAD
        // (e.g. inside `pre-merge-commit`): say so rather than "git refused".
        let no_merge_head = if out.timed_out || out.stopped {
            "git merge was killed before recording MERGE_HEAD"
        } else {
            "git refused the merge before starting it"
        };
        let abort_status = match (&merge_started, restored) {
            (Ok(false), true) => {
                format!("{no_merge_head}; worktree verified clean at pre-merge HEAD")
            }
            (Ok(false), false) => {
                format!("{no_merge_head}, but worktree is not clean at pre-merge HEAD ({state})")
            }
            (_, true) => "aborted cleanly; worktree verified clean at pre-merge HEAD".to_string(),
            (Ok(true), false) => {
                format!("merge --abort did not cleanly restore worktree ({state})")
            }
            (Err(probe_err), false) => format!(
                "merge --abort did not cleanly restore worktree ({state}; MERGE_HEAD probe failed: {probe_err:#})"
            ),
        };
        bail!(
            "merge of `{source_branch}` into `{target_branch}` in worktree {} conflicted or failed ({abort_status}): {} {}",
            wt_path.display(),
            out.diag_stdout(),
            out.stderr_text()
        );
    }
    head_sha_with(git, wt_path)
}

/// Safely merges `source_branch` into local `target_branch`.
/// Returns the resulting commit SHA on `target_branch`.
///
/// When `target_branch` is not checked out anywhere, the merge runs in a short-lived
/// `_merge-<id>` worktree under `temp_worktree_root`.
pub fn merge_branch_locally(
    repo_root: &Path,
    target_branch: &str,
    source_branch: &str,
    commit_message: &str,
    temp_worktree_root: &Path,
) -> Result<String> {
    merge_branch_locally_with_lock(
        repo_root,
        target_branch,
        source_branch,
        commit_message,
        None,
        &|| Ok(temp_worktree_root.to_path_buf()),
    )
}

/// [`merge_branch_locally`] while holding a parent worktree lock (forge.md §5.1.6, T-72).
///
/// With `lock`, **every** Git child of the merge (branch/ref/HEAD probes, `status`,
/// `worktree list/prune/add/remove`, `merge`, `merge --abort`) inherits the lock fd while the
/// caller keeps its own ([`run_bounded_sharing_lock`]), so a SIGKILLed caller still excludes
/// other parent writers until its in-flight Git child exits. Locked children are bounded
/// ([`LOCAL_GIT_TIMEOUT`] for probes, [`LOCAL_MERGE_GIT_TIMEOUT`] for writes), run with auto-gc,
/// maintenance and fsmonitor disabled (hooks stay enabled), and their parsed stdout is complete or
/// the merge is refused ([`LOCAL_MERGE_STDOUT_LIMIT`]). Without `lock`, this is
/// [`merge_branch_locally`].
///
/// `temp_worktree_root` resolves the directory for the temporary merge worktree. It is invoked
/// only when `target_branch` is checked out nowhere (Case 3), so merges into a checked-out target
/// never need it; its error is returned before any Git write.
pub fn merge_branch_locally_with_lock(
    repo_root: &Path,
    target_branch: &str,
    source_branch: &str,
    commit_message: &str,
    lock: Option<&crate::worktree_lock::WorktreeLock>,
    temp_worktree_root: &dyn Fn() -> Result<PathBuf>,
) -> Result<String> {
    merge_branch_locally_with(
        LocalGit::new(lock),
        repo_root,
        target_branch,
        source_branch,
        commit_message,
        temp_worktree_root,
    )
}

fn merge_branch_locally_with(
    git: LocalGit<'_>,
    repo_root: &Path,
    target_branch: &str,
    source_branch: &str,
    commit_message: &str,
    temp_worktree_root: &dyn Fn() -> Result<PathBuf>,
) -> Result<String> {
    merge_revision(
        git,
        repo_root,
        target_branch,
        source_branch,
        None,
        commit_message,
        temp_worktree_root,
    )
}

pub(crate) fn merge_approved(
    root: &Path,
    target: &str,
    source: &str,
    oid: &str,
    message: &str,
    lock: Option<&crate::worktree_lock::WorktreeLock>,
    temp: &dyn Fn() -> Result<PathBuf>,
) -> Result<String> {
    merge_revision(
        LocalGit::new(lock),
        root,
        target,
        source,
        Some(oid),
        message,
        temp,
    )
}
fn merge_revision(
    git: LocalGit<'_>,
    repo_root: &Path,
    target_branch: &str,
    source_branch: &str,
    expected: Option<&str>,
    commit_message: &str,
    temp_worktree_root: &dyn Fn() -> Result<PathBuf>,
) -> Result<String> {
    if target_branch == source_branch {
        bail!("cannot merge branch `{source_branch}` into itself");
    }
    if !branch_exists_with(git, repo_root, target_branch)? {
        bail!("target branch `{target_branch}` does not exist locally");
    }
    if !branch_exists_with(git, repo_root, source_branch)? {
        bail!("source branch `{source_branch}` does not exist locally");
    }

    let source_branch = if let Some(oid) = expected {
        anyhow::ensure!(
            git_stdout_with(
                git,
                repo_root,
                &[
                    "rev-parse",
                    "--verify",
                    &format!("refs/heads/{source_branch}")
                ]
            )? == oid,
            "source revision changed"
        );
        oid
    } else {
        source_branch
    };
    // Case 1: target_branch is checked out directly in repo_root.
    if current_branch_opt_with(git, repo_root)?.as_deref() == Some(target_branch) {
        return merge_in_existing_worktree_with(
            git,
            repo_root,
            target_branch,
            source_branch,
            commit_message,
            true,
        );
    }

    // Case 2: target_branch is already checked out in an existing linked worktree
    // (e.g., an active parent Integration Branch worktree or another clean linked worktree).
    if let Some(wt_path) = find_worktree_for_branch_with(git, repo_root, target_branch)? {
        let canon_root = repo_root
            .canonicalize()
            .unwrap_or_else(|_| repo_root.to_path_buf());
        let canon_wt = wt_path.canonicalize().unwrap_or_else(|_| wt_path.clone());
        let is_root = canon_wt == canon_root;
        return merge_in_existing_worktree_with(
            git,
            &wt_path,
            target_branch,
            source_branch,
            commit_message,
            is_root,
        );
    }

    // Case 3: target_branch is NOT checked out anywhere — merge via short-lived temp worktree.
    // The root is resolved here, before any Git write, so a failure leaves no Git state behind.
    let root = temp_worktree_root().map_err(|e| TempMergeWorktreeError {
        cause: format!("{e:#}"),
    })?;
    let tmp_wt = root.join(format!(
        "_merge-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    // Checked before creating the root so a non-UTF-8 path leaves no empty directory behind.
    let wt_str = tmp_wt.to_str().ok_or_else(|| TempMergeWorktreeError {
        cause: format!("non-UTF-8 path {}", root.display()),
    })?;
    std::fs::create_dir_all(&root).map_err(|e| TempMergeWorktreeError {
        cause: format!("failed to create {}: {e}", root.display()),
    })?;
    let add = git.write(repo_root, &["worktree", "add", wt_str, target_branch])?;
    if !add.success() {
        // A killed `worktree add` may have left a partial worktree behind.
        if add.timed_out || add.stopped {
            let _ = remove_worktree_with(git, repo_root, &tmp_wt);
        }
        bail!(
            "failed to attach temporary merge worktree for `{target_branch}`: {}",
            add.failure_text()
        );
    }

    let merge_res = (|| -> Result<String> {
        let out = git.write(
            &tmp_wt,
            &["merge", "--no-edit", "-m", commit_message, source_branch],
        )?;
        if !out.success() {
            let _ = git.write(&tmp_wt, &["merge", "--abort"]);
            bail!(
                "merge of `{source_branch}` into `{target_branch}` conflicted or failed: {} {}",
                out.diag_stdout(),
                out.stderr_text()
            );
        }
        head_sha_with(git, &tmp_wt)
    })();

    let _ = remove_worktree_with(git, repo_root, &tmp_wt);
    merge_res
}

/// Linked worktrees share the same ownership resource.
pub fn common_dir(root: &Path) -> Result<PathBuf> {
    Ok(root
        .join(git_stdout(root, &["rev-parse", "--git-common-dir"])?)
        .canonicalize()?)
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

    /// Root for Case-3 temporary merge worktrees in these unit tests (production resolves it
    /// under the user state home; see `Service::build_worktrees_root`).
    fn merge_tmp(root: &Path) -> PathBuf {
        root.join(".autobuild/merge-tmp")
    }

    fn rev_parse(root: &Path, rev: &str) -> Result<String> {
        let out = run_git(root, &["rev-parse", rev])?;
        assert!(out.status.success(), "rev-parse {rev} failed");
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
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

    /// A branch `feat` with one commit on top of `main-v2`, plus a `release` branch at `main-v2`
    /// that is checked out nowhere (so merging into it is Case 3).
    fn repo_with_unchecked_out_target() -> TempDir {
        let tmp = init_repo();
        let root = tmp.path();
        git_ok(root, &["branch", "release"]);
        git_ok(root, &["checkout", "-q", "-b", "feat"]);
        fs::write(root.join("feat.txt"), "feat\n").unwrap();
        git_ok(root, &["add", "feat.txt"]);
        git_ok(root, &["commit", "-q", "-m", "feat"]);
        git_ok(root, &["checkout", "-q", "main-v2"]);
        tmp
    }

    #[test]
    fn merge_approved_rejects_moved_source_before_mutating_target() {
        let repo = init_repo();
        let root = repo.path();
        let approved = head_sha(root).unwrap();
        git_ok(root, &["switch", "-c", "feature"]);
        git_ok(root, &["commit", "--allow-empty", "-m", "move"]);
        git_ok(root, &["switch", "main-v2"]);
        let error = merge_approved(root, "main-v2", "feature", &approved, "land", None, &|| {
            panic!("checked out target")
        })
        .unwrap_err();
        assert!(
            error.to_string().contains("source revision changed"),
            "{error}"
        );
        assert_eq!(head_sha(root).unwrap(), approved);
    }

    #[test]
    fn merge_case3_resolver_error_leaves_no_temp_worktree() {
        let tmp = repo_with_unchecked_out_target();
        let root = tmp.path();
        let worktrees_before = list_worktrees(root).unwrap();
        let release_before = rev_parse(root, "refs/heads/release").unwrap();

        let err = merge_branch_locally_with_lock(root, "release", "feat", "Merge", None, &|| {
            Err(anyhow::anyhow!("no state home"))
        })
        .unwrap_err();
        assert!(
            err.downcast_ref::<TempMergeWorktreeError>().is_some(),
            "expected TempMergeWorktreeError, got: {err:#}"
        );
        // Plain `{}` formatting (what `#merges` uses) keeps the cause.
        let msg = err.to_string();
        assert!(
            msg.contains("cannot create temporary merge worktree") && msg.contains("no state home"),
            "{msg}"
        );
        assert_eq!(list_worktrees(root).unwrap(), worktrees_before);
        assert_eq!(
            rev_parse(root, "refs/heads/release").unwrap(),
            release_before
        );
        assert!(
            !root.join(".autobuild").exists(),
            "nothing created in the checkout"
        );

        // A root that cannot be created (a regular file stands in its way) also fails before
        // any Git write.
        let blocker = TempDir::new().unwrap();
        let file = blocker.path().join("not-a-dir");
        fs::write(&file, "x").unwrap();
        let err =
            merge_branch_locally(root, "release", "feat", "Merge", &file.join("sub")).unwrap_err();
        assert!(
            err.downcast_ref::<TempMergeWorktreeError>().is_some(),
            "expected TempMergeWorktreeError, got: {err:#}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("cannot create temporary merge worktree")
                && msg.contains("failed to create"),
            "{msg}"
        );
        assert_eq!(list_worktrees(root).unwrap(), worktrees_before);
        assert_eq!(
            rev_parse(root, "refs/heads/release").unwrap(),
            release_before
        );
    }

    #[test]
    fn merge_case3_places_temp_worktree_under_resolved_root_and_removes_it() {
        let tmp = repo_with_unchecked_out_target();
        let root = tmp.path();
        let outside = TempDir::new().unwrap();
        let temp_root = outside.path().join("nested/root");
        let sha = merge_branch_locally(root, "release", "feat", "Merge", &temp_root).unwrap();
        assert_eq!(rev_parse(root, "refs/heads/release").unwrap(), sha);
        assert!(temp_root.is_dir(), "the resolved root is created on demand");
        assert_eq!(
            fs::read_dir(&temp_root).unwrap().count(),
            0,
            "temp worktree removed"
        );
        assert!(
            !root.join(".autobuild").exists(),
            "nothing created in the checkout"
        );
    }

    #[test]
    fn merge_into_checked_out_target_never_resolves_temp_root() {
        let tmp = repo_with_unchecked_out_target();
        let root = tmp.path();
        // Case 1: `main-v2` is checked out in the main checkout.
        let sha = merge_branch_locally_with_lock(root, "main-v2", "feat", "Merge", None, &|| {
            panic!("Case 1 must not resolve a temporary merge worktree root")
        })
        .unwrap();
        assert_eq!(head_sha(root).unwrap(), sha);

        // Case 2: `release` is checked out in a linked worktree.
        let wt = root.join(".autobuild/worktrees/release");
        git_ok(
            root,
            &["worktree", "add", "-q", wt.to_str().unwrap(), "release"],
        );
        let sha = merge_branch_locally_with_lock(root, "release", "feat", "Merge", None, &|| {
            panic!("Case 2 must not resolve a temporary merge worktree root")
        })
        .unwrap();
        assert_eq!(head_sha(&wt).unwrap(), sha);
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
        let dirty_tracked_err = merge_branch_locally(
            root,
            "ab/parent",
            "ab/child-1",
            "Merge child-1",
            &merge_tmp(root),
        )
        .unwrap_err();
        assert!(
            dirty_tracked_err
                .downcast_ref::<DirtyTargetWorktreeError>()
                .is_some(),
            "expected DirtyTargetWorktreeError, got: {dirty_tracked_err}"
        );
        git_ok(&parent_wt, &["checkout", "--", "shared.txt"]);

        // Dirty parent worktree (untracked file) -> DirtyTargetWorktreeError.
        fs::write(parent_wt.join("scratch.tmp"), "untracked\n").unwrap();
        let dirty_untracked_err = merge_branch_locally(
            root,
            "ab/parent",
            "ab/child-1",
            "Merge child-1",
            &merge_tmp(root),
        )
        .unwrap_err();
        assert!(
            dirty_untracked_err
                .downcast_ref::<DirtyTargetWorktreeError>()
                .is_some(),
            "expected DirtyTargetWorktreeError for untracked file, got: {dirty_untracked_err}"
        );
        fs::remove_file(parent_wt.join("scratch.tmp")).unwrap();

        // Clean linked parent worktree -> merges directly inside parent_wt and updates HEAD.
        let merged_sha = merge_branch_locally(
            root,
            "ab/parent",
            "ab/child-1",
            "Merge child-1",
            &merge_tmp(root),
        )
        .unwrap();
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

        let conflict_err = merge_branch_locally(
            root,
            "ab/parent",
            "ab/child-2",
            "Merge child-2",
            &merge_tmp(root),
        )
        .unwrap_err();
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
        let rel_sha = merge_branch_locally(
            root,
            "release",
            "ab/parent",
            "Merge parent into release",
            &merge_tmp(root),
        )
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
    fn ignored_paths_lists_only_ignored_paths_in_one_run() {
        let tmp = init_repo();
        let root = tmp.path();
        std::fs::write(root.join(".gitignore"), "*.log\nbuild/\n").unwrap();
        assert_eq!(
            ignored_paths(root, &["a.log", "src/x.rs", "build/out", "docs/b.log"]).unwrap(),
            vec!["a.log", "build/out", "docs/b.log"]
        );
        assert!(ignored_paths(root, &["src/x.rs"]).unwrap().is_empty());
        assert!(ignored_paths(root, &[]).unwrap().is_empty());
        let not_a_repo = tempfile::TempDir::new().unwrap();
        assert!(ignored_paths(not_a_repo.path(), &["a.log"]).is_err());
    }

    #[test]
    fn is_ignored_reports_gitignore_exclude_tracked_and_non_repo() {
        let tmp = init_repo();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".autobuild")).unwrap();
        assert_eq!(is_ignored(root, ".autobuild/"), Some(false));

        std::fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
        assert_eq!(is_ignored(root, ".autobuild/"), Some(true));

        std::fs::write(root.join(".gitignore"), "").unwrap();
        assert!(ensure_info_exclude(root, "/.autobuild/").unwrap());
        assert_eq!(is_ignored(root, ".autobuild/"), Some(true));

        // A tracked path is never reported as ignored.
        std::fs::write(root.join("tracked.txt"), "x").unwrap();
        git_ok(root, &["add", "tracked.txt"]);
        std::fs::write(root.join(".gitignore"), "tracked.txt\n").unwrap();
        assert_eq!(is_ignored(root, "tracked.txt"), Some(false));

        let not_repo = TempDir::new().unwrap();
        assert_eq!(is_ignored(not_repo.path(), ".autobuild/"), None);
    }

    #[test]
    fn ignore_rule_names_plain_and_negated_rules() {
        let tmp = init_repo();
        let root = tmp.path();
        assert_eq!(ignore_rule(root, ".autobuild/autobuild.toml"), None);

        std::fs::write(root.join(".gitignore"), "# c\n.autobuild/\n").unwrap();
        assert_eq!(
            ignore_rule(root, ".autobuild/autobuild.toml").as_deref(),
            Some(".gitignore:2:.autobuild/")
        );

        // A negation exits 0 under `-v`; it is still named. Before `.autobuild/` exists, Git only
        // reports it for the directory itself, so a child path falls back to it.
        std::fs::write(root.join(".gitignore"), "!/.autobuild\n").unwrap();
        assert_eq!(
            ignore_rule(root, ".autobuild/autobuild.toml").as_deref(),
            Some(".gitignore:1:!/.autobuild")
        );
        assert_eq!(is_ignored(root, ".autobuild/autobuild.toml"), Some(false));

        // Once the directory exists, a directory-only negation is named for children too.
        std::fs::write(root.join(".gitignore"), "!/.autobuild/\n").unwrap();
        std::fs::create_dir_all(root.join(".autobuild")).unwrap();
        assert_eq!(
            ignore_rule(root, ".autobuild/autobuild.toml").as_deref(),
            Some(".gitignore:1:!/.autobuild/")
        );

        let not_repo = TempDir::new().unwrap();
        assert_eq!(ignore_rule(not_repo.path(), ".autobuild"), None);
    }

    #[test]
    fn tracked_paths_lists_sorted_tracked_matches_only() {
        let tmp = init_repo();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".autobuild/skills/ab-coder")).unwrap();
        std::fs::write(root.join(".autobuild/skills/ab-coder/SKILL.md"), "x").unwrap();
        std::fs::write(root.join(".autobuild/autobuild.toml"), "x").unwrap();
        std::fs::write(root.join(".autobuild/untracked.txt"), "x").unwrap();
        let specs = [".autobuild/skills", ".autobuild/autobuild.toml"];
        assert!(tracked_paths(root, &specs).unwrap().is_empty());
        git_ok(
            root,
            &[
                "add",
                "-f",
                ".autobuild/skills/ab-coder/SKILL.md",
                ".autobuild/autobuild.toml",
            ],
        );
        assert_eq!(
            tracked_paths(root, &specs).unwrap(),
            vec![
                ".autobuild/autobuild.toml".to_string(),
                ".autobuild/skills/ab-coder/SKILL.md".to_string()
            ]
        );
        let not_repo = TempDir::new().unwrap();
        assert!(tracked_paths(not_repo.path(), &specs).is_err());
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
    fn remove_info_exclude_lines_drops_exact_lines_only() {
        let repo = init_repo();
        let root = repo.path();
        let path = exclude_file(root);
        fs::write(
            &path,
            "# keep\r\n/.agents/skills/ab-guide\r\n*.swp\n/.agents/skills/ab-guide/\n/.claude/skills/ab-guide\n/.agents/skills/ab-guide\n/tail",
        )
        .unwrap();
        let removed = remove_info_exclude_lines(
            root,
            &["/.agents/skills/ab-guide", "/.claude/skills/ab-guide", "/x"],
        )
        .unwrap();
        assert_eq!(
            removed,
            vec!["/.agents/skills/ab-guide", "/.claude/skills/ab-guide"]
        );
        // Comments, other lines, CRLF endings and the missing final newline are kept.
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# keep\r\n*.swp\n/.agents/skills/ab-guide/\n/tail"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remove_info_exclude_lines_keeps_mode_and_skips_rewrite_without_a_match() {
        use std::os::unix::fs::PermissionsExt;
        let repo = init_repo();
        let root = repo.path();
        let path = exclude_file(root);
        fs::write(&path, "/a\n/b\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        use std::os::unix::fs::MetadataExt;
        assert!(remove_info_exclude_lines(root, &["/c"]).unwrap().is_empty());
        let after = fs::symlink_metadata(&path).unwrap();
        assert_eq!(before.ino(), after.ino(), "no match must not rewrite");
        assert_eq!(fs::read(&path).unwrap(), b"/a\n/b\n");

        assert_eq!(
            remove_info_exclude_lines(root, &["/a"]).unwrap(),
            vec!["/a"]
        );
        assert_eq!(fs::read(&path).unwrap(), b"/b\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        fs::remove_file(&path).unwrap();
        assert!(remove_info_exclude_lines(root, &["/b"]).unwrap().is_empty());
        assert!(!path.exists(), "a missing file is never created");
    }

    #[test]
    fn info_exclude_decides_only_for_listed_info_exclude_rules() {
        let repo = init_repo();
        let root = repo.path();
        let mine = vec!["/.agents/skills/ab-guide".to_string()];
        fs::write(exclude_file(root), "/.agents/skills/ab-guide\n/other\n").unwrap();
        assert!(info_exclude_decides(root, ".agents/skills/ab-guide", &mine));
        // A pattern this run does not own.
        assert!(!info_exclude_decides(root, "other", &mine));
        // Not ignored at all.
        assert!(!info_exclude_decides(root, "nothing", &mine));
        // The same pattern in a `.gitignore` decides first: not the exclude file.
        fs::write(root.join(".gitignore"), "/.agents/skills/ab-guide\n").unwrap();
        assert!(!info_exclude_decides(
            root,
            ".agents/skills/ab-guide",
            &mine
        ));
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
        crate::skills::install_default_skills(&crate::skills::SkillTree::shared(root), false)
            .unwrap();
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
        let err = merge_branch_locally(root, "main-v2", "feat", "Merge feat", &merge_tmp(root))
            .unwrap_err();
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

        // Pristine baseline (ADR 017 §5): modified, extra or unknown-role entries block.
        let baseline = root.join(".agents/skills/.ab-pristine/ab-coder/SKILL.md");
        let base_bytes = fs::read(&baseline).unwrap();
        fs::write(&baseline, "pending upgrade\n").unwrap();
        assert_dirty_refusal(root, "?? .agents/skills/.ab-pristine/ab-coder/SKILL.md");
        fs::write(&baseline, &base_bytes).unwrap();
        fs::write(
            root.join(".agents/skills/.ab-pristine/ab-coder/extra.md"),
            "x",
        )
        .unwrap();
        assert_dirty_refusal(root, "?? .agents/skills/.ab-pristine/ab-coder/extra.md");
        fs::remove_file(root.join(".agents/skills/.ab-pristine/ab-coder/extra.md")).unwrap();
        fs::create_dir_all(root.join(".agents/skills/.ab-pristine/ab-plan")).unwrap();
        fs::write(
            root.join(".agents/skills/.ab-pristine/ab-plan/SKILL.md"),
            "1.x",
        )
        .unwrap();
        assert_dirty_refusal(root, "?? .agents/skills/.ab-pristine/ab-plan/SKILL.md");
        fs::remove_dir_all(root.join(".agents/skills/.ab-pristine/ab-plan")).unwrap();
        assert!(merge_blocking_changes(root).unwrap().is_empty());

        // Tracked edit.
        fs::write(root.join("shared.txt"), "edited\n").unwrap();
        assert_dirty_refusal(root, "M shared.txt");
        git_ok(root, &["checkout", "--", "shared.txt"]);

        // Pristine artifacts only: merge lands and the artifacts survive untouched.
        let merged =
            merge_branch_locally(root, "main-v2", "feat", "Merge feat", &merge_tmp(root)).unwrap();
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
        assert_eq!(fs::read(&baseline).unwrap(), base_bytes);

        // Conflict with artifacts present still aborts and verifies a clean restore.
        let feat = root.join(".autobuild/worktrees/feat");
        fs::write(feat.join("shared.txt"), "feat side\n").unwrap();
        git_ok(&feat, &["commit", "-am", "feat shared"]);
        fs::write(root.join("shared.txt"), "main side\n").unwrap();
        git_ok(root, &["commit", "-am", "main shared"]);
        let err = merge_branch_locally(root, "main-v2", "feat", "Merge feat", &merge_tmp(root))
            .unwrap_err();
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

        merge_branch_locally(root, "main-v2", "feat", "Merge feat", &merge_tmp(root)).unwrap();
    }

    /// #1666: the personal primary and customized personal skills live under `.autobuild/`, so
    /// they never block a merge, while customized shared skills still do.
    #[test]
    fn merge_guard_ignores_customized_personal_files_but_still_blocks_shared_dirt() {
        let repo = init_repo();
        let root = repo.path();
        crate::skills::install_default_skills(&crate::skills::SkillTree::personal(root), false)
            .unwrap();
        fs::write(
            root.join(".autobuild/skills/ab-coder/SKILL.md"),
            "my coder\n",
        )
        .unwrap();
        fs::write(
            root.join(".autobuild/skills/ab-guide/references/cookbook.md"),
            "my cookbook\n",
        )
        .unwrap();
        fs::write(
            root.join(".autobuild/autobuild.toml"),
            "base_branch = \"main-v2\"\n",
        )
        .unwrap();
        let feat = root.join(".autobuild/worktrees/feat");
        create_worktree(root, "main-v2", "feat", &feat).unwrap();
        fs::write(feat.join("feat.txt"), "feature\n").unwrap();
        git_ok(&feat, &["add", "feat.txt"]);
        git_ok(&feat, &["commit", "-m", "feat"]);
        assert!(merge_blocking_changes(root).unwrap().is_empty());

        // An untracked customized shared skill still blocks.
        let shared = root.join(".agents/skills/ab-coder/SKILL.md");
        fs::create_dir_all(shared.parent().unwrap()).unwrap();
        fs::write(&shared, "custom shared coder\n").unwrap();
        assert_dirty_refusal(root, "?? .agents/skills/ab-coder/SKILL.md");
        fs::remove_dir_all(root.join(".agents")).unwrap();

        merge_branch_locally(root, "main-v2", "feat", "Merge feat", &merge_tmp(root)).unwrap();
        assert!(root.join("feat.txt").is_file());
        assert_eq!(
            fs::read_to_string(root.join(".autobuild/skills/ab-coder/SKILL.md")).unwrap(),
            "my coder\n"
        );
    }

    /// #1563: the non-role `ab-guide` skill (with nested `references/`) is install output like
    /// the role skills: untracked pristine copies never block, but edits, extras and tracked
    /// changes do.
    #[test]
    fn merge_guard_handles_the_multi_file_guide_skill() {
        let repo = repo_with_installed_artifacts();
        let root = repo.path();
        let dist = crate::skills::SkillDistribution::embedded();
        let reference = dist
            .files("ab-guide")
            .unwrap()
            .keys()
            .find(|rel| rel.starts_with("references/"))
            .unwrap()
            .clone();
        let live = format!(".agents/skills/ab-guide/{reference}");
        assert!(root.join(&live).is_file());
        assert!(root.join(".claude/skills/ab-guide").exists());
        assert!(merge_blocking_changes(root).unwrap().is_empty());

        // Untracked edit to a reference.
        let pristine = fs::read(root.join(&live)).unwrap();
        fs::write(root.join(&live), "custom\n").unwrap();
        assert_dirty_refusal(root, &format!("?? {live}"));
        fs::write(root.join(&live), &pristine).unwrap();

        // Untracked extra reference.
        fs::write(root.join(".agents/skills/ab-guide/references/x.md"), "x").unwrap();
        assert_dirty_refusal(root, "?? .agents/skills/ab-guide/references/x.md");
        fs::remove_file(root.join(".agents/skills/ab-guide/references/x.md")).unwrap();
        assert!(merge_blocking_changes(root).unwrap().is_empty());

        // Tracked modification of a committed reference.
        git_ok(root, &["add", ".agents", ".claude"]);
        git_ok(root, &["commit", "-qm", "track skills"]);
        assert!(merge_blocking_changes(root).unwrap().is_empty());
        fs::write(root.join(&live), "custom\n").unwrap();
        assert_dirty_refusal(root, &format!("M {live}"));
        git_ok(root, &["checkout", "--", &live]);

        merge_branch_locally(root, "main-v2", "feat", "Merge feat", &merge_tmp(root)).unwrap();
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
        let err = merge_branch_locally(
            root,
            "main-v2",
            "collide",
            "Merge collide",
            &merge_tmp(root),
        )
        .unwrap_err();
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

    // --- T-72: locked local merge (children share the parent worktree lock) ---

    #[cfg(target_os = "linux")]
    mod locked {
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::time::{Duration, Instant};

        use tempfile::TempDir;

        use super::super::*;
        use super::{git_ok, init_repo, merge_tmp};
        use crate::test_support::write_exec;
        use crate::worktree_lock::WorktreeLock;

        /// A lock held by this test (outside the repository), with its resolved path.
        fn test_lock(dir: &Path) -> (WorktreeLock, PathBuf) {
            let lock = WorktreeLock::try_acquire_path(&dir.join("parent.lock"))
                .unwrap()
                .expect("fresh lock");
            let path = lock.path().canonicalize().unwrap();
            (lock, path)
        }

        /// A `git` shim that logs each subcommand (leading `-c k=v` pairs stripped in a copy of
        /// argv only), applies `cases` (a `case "$sub" in` body), then execs real Git with the
        /// **original** argv.
        fn shim(dir: &Path, cases: &str) -> (PathBuf, PathBuf) {
            let log = dir.join("shim.log");
            let path = dir.join("git-shim");
            write_exec(
                &path,
                format!(
                    "#!/bin/sh\nsub=$(while [ \"$1\" = -c ]; do shift 2; done; printf '%s' \"$*\")\n\
                     printf '%s\\n' \"$sub\" >> '{log}'\ncase \"$sub\" in\n{cases}\nesac\nexec git \"$@\"\n",
                    log = log.display()
                ),
            );
            (path, log)
        }

        fn log_text(log: &Path) -> String {
            fs::read_to_string(log).unwrap_or_default()
        }

        /// `main-v2` at the root, `ab/parent` in a linked worktree with its own commit, and
        /// `ab/child-<name>` branches (one commit each, branched before that commit), so every
        /// child merge is non-fast-forward.
        struct Repo {
            tmp: TempDir,
            parent_wt: PathBuf,
        }

        impl Repo {
            fn root(&self) -> &Path {
                self.tmp.path()
            }
        }

        fn repo_with_children(children: &[&str]) -> Repo {
            let tmp = init_repo();
            let root = tmp.path();
            let parent_wt = root.join(".autobuild/worktrees/parent");
            create_worktree(root, "main-v2", "ab/parent", &parent_wt).unwrap();
            for name in children {
                let wt = root.join(format!(".autobuild/worktrees/child-{name}"));
                create_worktree(root, "ab/parent", &format!("ab/child-{name}"), &wt).unwrap();
                fs::write(wt.join(format!("{name}.txt")), format!("{name}\n")).unwrap();
                git_ok(&wt, &["add", "."]);
                git_ok(&wt, &["commit", "-m", name]);
            }
            fs::write(parent_wt.join("parent.txt"), "parent\n").unwrap();
            git_ok(&parent_wt, &["add", "."]);
            git_ok(&parent_wt, &["commit", "-m", "parent"]);
            Repo { tmp, parent_wt }
        }

        fn set_hook(root: &Path, hooks: &Path, name: &str, body: &str) {
            fs::create_dir_all(hooks).unwrap();
            write_exec(&hooks.join(name), body);
            git_ok(root, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
        }

        #[test]
        fn locked_merge_hook_inherits_lock_with_auto_children_disabled() {
            let repo = repo_with_children(&["a", "b"]);
            let root = repo.root();
            let aux = TempDir::new().unwrap();
            let (lock, lock_path) = test_lock(aux.path());
            let report = aux.path().join("hook.txt");
            set_hook(
                root,
                &aux.path().join("hooks"),
                "pre-merge-commit",
                &format!(
                    "#!/bin/sh\nfd=no\nfor f in /proc/$$/fd/*; do [ \"$(readlink \"$f\")\" = '{lock}' ] && fd=yes; done\n\
                     echo \"fd=$fd gc=$(git config gc.auto) maint=$(git config maintenance.auto) fsm=$(git config core.fsmonitor)\" > '{report}'\n",
                    lock = lock_path.display(),
                    report = report.display()
                ),
            );

            // Control: the lock-free path neither shares the lock nor changes Git's config.
            merge_branch_locally(root, "ab/parent", "ab/child-a", "Merge a", &merge_tmp(root))
                .unwrap();
            assert_eq!(
                fs::read_to_string(&report).unwrap().trim(),
                "fd=no gc= maint= fsm="
            );

            let sha = merge_branch_locally_with_lock(
                root,
                "ab/parent",
                "ab/child-b",
                "Merge b",
                Some(&lock),
                &|| Ok(merge_tmp(root)),
            )
            .unwrap();
            assert_eq!(head_sha(&repo.parent_wt).unwrap(), sha);
            assert_eq!(
                fs::read_to_string(&report).unwrap().trim(),
                "fd=yes gc=0 maint=false fsm=false"
            );
            // The caller still holds its own fd after the children are reaped.
            assert!(
                WorktreeLock::try_acquire_path(&lock_path)
                    .unwrap()
                    .is_none()
            );
            let diag: crate::worktree_lock::LockDiag =
                serde_json::from_slice(&fs::read(&lock_path).unwrap()).unwrap();
            assert_eq!(diag.pid, std::process::id(), "diag names the caller again");
            assert_eq!(diag.holder, "merge-local");
        }

        #[test]
        fn locked_status_keeps_non_utf8_paths_and_refuses_them() {
            use std::os::unix::ffi::OsStrExt;
            let repo = repo_with_children(&["a"]);
            let root = repo.root();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            let name = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
            fs::write(repo.parent_wt.join(name), "x").unwrap();
            let git = LocalGit::new(Some(&lock));
            let entries = status_entries_with(git, &repo.parent_wt).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].path.as_os_str().as_bytes(), b"bad\xff.txt");

            let pre = head_sha(&repo.parent_wt).unwrap();
            let err = merge_branch_locally_with_lock(
                root,
                "ab/parent",
                "ab/child-a",
                "Merge a",
                Some(&lock),
                &|| Ok(merge_tmp(root)),
            )
            .unwrap_err();
            assert!(
                err.downcast_ref::<DirtyTargetWorktreeError>().is_some(),
                "{err:#}"
            );
            assert_eq!(head_sha(&repo.parent_wt).unwrap(), pre);
        }

        #[test]
        fn locked_status_overflow_refuses_instead_of_parsing_a_prefix() {
            let repo = repo_with_children(&["a"]);
            let root = repo.root();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            // ~800 non-blocking managed artifacts, then one real blocker sorting after them.
            let managed = repo.parent_wt.join(".autobuild/a");
            fs::create_dir_all(&managed).unwrap();
            for i in 0..800 {
                fs::write(managed.join(format!("{i:04}")), "").unwrap();
            }
            fs::write(repo.parent_wt.join(".b-blocker.txt"), "x").unwrap();
            let pre = head_sha(&repo.parent_wt).unwrap();

            let small = LocalGit {
                stdout_limit: 4 * 1024,
                ..LocalGit::new(Some(&lock))
            };
            let err = merge_branch_locally_with(
                small,
                root,
                "ab/parent",
                "ab/child-a",
                "Merge a",
                &|| Ok(merge_tmp(root)),
            )
            .unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("exceeded") && text.contains("refusing to parse truncated output"),
                "{text}"
            );
            assert!(err.downcast_ref::<DirtyTargetWorktreeError>().is_none());
            assert_eq!(head_sha(&repo.parent_wt).unwrap(), pre);
            assert!(!git_ref_exists(&repo.parent_wt, "MERGE_HEAD").unwrap());

            // Control: the default limit parses everything and names the blocker.
            let err = merge_branch_locally_with_lock(
                root,
                "ab/parent",
                "ab/child-a",
                "Merge a",
                Some(&lock),
                &|| Ok(merge_tmp(root)),
            )
            .unwrap_err();
            let dirty = err
                .downcast_ref::<DirtyTargetWorktreeError>()
                .unwrap_or_else(|| panic!("expected a dirty refusal: {err:#}"));
            assert!(dirty.detail.contains(".b-blocker.txt"), "{}", dirty.detail);
            assert_eq!(head_sha(&repo.parent_wt).unwrap(), pre);
        }

        #[test]
        fn locked_worktree_list_overflow_never_routes_to_a_temp_worktree() {
            let repo = init_repo();
            let root = repo.path();
            git_ok(root, &["branch", "release"]);
            git_ok(root, &["branch", "feature"]);
            for i in 0..20 {
                let wt = root.join(format!(".autobuild/worktrees/w{i:02}"));
                create_worktree(root, "main-v2", &format!("ab/w{i:02}"), &wt).unwrap();
            }
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            let before = list_worktrees(root).unwrap().len();
            let small = LocalGit {
                stdout_limit: 2 * 1024,
                ..LocalGit::new(Some(&lock))
            };
            let err = find_worktree_for_branch_with(small, root, "release").unwrap_err();
            assert!(format!("{err:#}").contains("exceeded"), "{err:#}");

            let err =
                merge_branch_locally_with(small, root, "release", "feature", "Merge", &|| {
                    Ok(merge_tmp(root))
                })
                .unwrap_err();
            assert!(format!("{err:#}").contains("exceeded"), "{err:#}");
            assert_eq!(list_worktrees(root).unwrap().len(), before);
            let temp = fs::read_dir(merge_tmp(root))
                .map(|dir| {
                    dir.filter_map(|e| e.ok())
                        .filter(|e| e.file_name().to_string_lossy().starts_with("_merge-"))
                        .count()
                })
                .unwrap_or(0);
            assert_eq!(temp, 0, "no temporary merge worktree was created");
        }

        #[test]
        fn locked_merge_timeout_never_succeeds_and_reports_truthfully() {
            let repo = repo_with_children(&["a"]);
            let root = repo.root();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            set_hook(
                root,
                &aux.path().join("hooks"),
                "pre-merge-commit",
                "#!/bin/sh\nsleep 30\n",
            );
            let pre = head_sha(&repo.parent_wt).unwrap();
            let git = LocalGit {
                write_timeout: Duration::from_secs(1),
                ..LocalGit::new(Some(&lock))
            };
            let started = Instant::now();
            let err =
                merge_branch_locally_with(git, root, "ab/parent", "ab/child-a", "Merge a", &|| {
                    Ok(merge_tmp(root))
                })
                .unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the hook was killed"
            );
            let text = format!("{err:#}");
            assert!(text.contains("timed out after 1s"), "{text}");
            assert!(!text.contains("git refused the merge"), "{text}");
            // Truthful either way: a "verified clean" claim must hold; otherwise it says not clean.
            if text.contains("verified clean at pre-merge HEAD") {
                assert_eq!(head_sha(&repo.parent_wt).unwrap(), pre);
                assert!(merge_blocking_changes(&repo.parent_wt).unwrap().is_empty());
            } else {
                assert!(
                    text.contains("did not cleanly restore") || text.contains("is not clean"),
                    "{text}"
                );
                assert!(
                    head_sha(&repo.parent_wt).unwrap() != pre
                        || !merge_blocking_changes(&repo.parent_wt).unwrap().is_empty()
                        || text.contains("did not cleanly restore"),
                    "a 'not clean' report must match the worktree: {text}"
                );
            }
        }

        #[test]
        fn locked_abort_timeout_is_not_reported_as_a_clean_abort() {
            let repo = repo_with_children(&["a"]);
            let root = repo.root();
            // Conflict: the child and the parent both edit shared.txt.
            let child_wt = root.join(".autobuild/worktrees/child-a");
            fs::write(child_wt.join("shared.txt"), "child\n").unwrap();
            git_ok(&child_wt, &["commit", "-am", "child edit"]);
            fs::write(repo.parent_wt.join("shared.txt"), "parent edit\n").unwrap();
            git_ok(&repo.parent_wt, &["commit", "-am", "parent edit"]);
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            let (program, log) = shim(aux.path(), "'merge --abort') sleep 30; exit 1;;");
            let git = LocalGit {
                write_timeout: Duration::from_secs(1),
                program: Some(program.as_os_str()),
                ..LocalGit::new(Some(&lock))
            };
            let err =
                merge_branch_locally_with(git, root, "ab/parent", "ab/child-a", "Merge a", &|| {
                    Ok(merge_tmp(root))
                })
                .unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("merge --abort did not cleanly restore"),
                "{text}"
            );
            assert!(!text.contains("aborted cleanly"), "{text}");
            assert!(log_text(&log).contains("merge --abort"));
            // Leave the fixture as Git would after a manual abort.
            git_ok(&repo.parent_wt, &["merge", "--abort"]);
        }

        #[test]
        fn undecided_in_progress_probe_refuses_before_merging() {
            let repo = repo_with_children(&["a"]);
            let root = repo.root();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            let (program, log) = shim(
                aux.path(),
                "'rev-parse -q --verify REBASE_HEAD') exit 128;;",
            );
            for git in [
                LocalGit {
                    program: Some(program.as_os_str()),
                    ..LocalGit::new(Some(&lock))
                },
                LocalGit {
                    program: Some(program.as_os_str()),
                    ..LocalGit::unlocked()
                },
            ] {
                let _ = fs::remove_file(&log);
                let err = merge_branch_locally_with(
                    git,
                    root,
                    "ab/parent",
                    "ab/child-a",
                    "Merge a",
                    &|| Ok(merge_tmp(root)),
                )
                .unwrap_err();
                assert!(err.to_string().contains("could not determine"), "{err:#}");
                assert!(
                    !log_text(&log).contains("merge --no-edit"),
                    "{}",
                    log_text(&log)
                );
            }
        }

        #[test]
        fn in_progress_git_op_cases() {
            let repo = init_repo();
            let root = repo.path();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            for git in [LocalGit::new(Some(&lock)), LocalGit::unlocked()] {
                assert_eq!(in_progress_git_op_with(git, root).unwrap(), None);
            }
            let head = head_sha(root).unwrap();
            fs::write(root.join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();
            for git in [LocalGit::new(Some(&lock)), LocalGit::unlocked()] {
                assert_eq!(
                    in_progress_git_op_with(git, root).unwrap(),
                    Some("has an in-progress git merge")
                );
            }
            fs::remove_file(root.join(".git/MERGE_HEAD")).unwrap();
            let (program, _) = shim(aux.path(), "'rev-parse -q --verify MERGE_HEAD') exit 128;;");
            let git = LocalGit {
                program: Some(program.as_os_str()),
                ..LocalGit::new(Some(&lock))
            };
            let err = in_progress_git_op_with(git, root).unwrap_err();
            assert!(err.to_string().contains("could not determine"), "{err:#}");
        }

        #[test]
        fn locked_git_ref_exists_distinguishes_missing_refs_from_probe_failures() {
            let repo = init_repo();
            let root = repo.path();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            let git = LocalGit::new(Some(&lock));
            assert!(git_ref_exists_with(git, root, "HEAD").unwrap());
            assert!(!git_ref_exists_with(git, root, "MERGE_HEAD").unwrap());
            assert!(git_ref_exists_with(git, &root.join("does-not-exist"), "HEAD").is_err());
        }

        #[test]
        fn locked_probe_timeout_is_an_error_not_missing() {
            let repo = init_repo();
            let root = repo.path();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            let (program, _) = shim(aux.path(), "show-ref*) sleep 30;;");
            let git = LocalGit {
                probe_timeout: Duration::from_secs(1),
                program: Some(program.as_os_str()),
                ..LocalGit::new(Some(&lock))
            };
            let err = branch_exists_with(git, root, "main-v2").unwrap_err();
            assert!(format!("{err:#}").contains("timed out"), "{err:#}");
            let err = branch_exists_with(git, root, "nope").unwrap_err();
            assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        }

        #[test]
        fn locked_current_branch_failure_refuses_instead_of_misrouting() {
            let repo = repo_with_children(&["a", "b"]);
            let root = repo.root();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            let (program, log) = shim(
                aux.path(),
                "'rev-parse --abbrev-ref HEAD') echo boom >&2; exit 128;;",
            );
            let locked = LocalGit {
                program: Some(program.as_os_str()),
                ..LocalGit::new(Some(&lock))
            };
            assert!(current_branch_opt_with(locked, root).is_err());
            let pre = head_sha(&repo.parent_wt).unwrap();
            let err = merge_branch_locally_with(
                locked,
                root,
                "ab/parent",
                "ab/child-a",
                "Merge a",
                &|| Ok(merge_tmp(root)),
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("rev-parse --abbrev-ref HEAD"),
                "{err:#}"
            );
            assert!(!log_text(&log).contains("merge --no-edit"));
            assert_eq!(head_sha(&repo.parent_wt).unwrap(), pre);

            // Lock-free: today's lossy routing falls through to the linked worktree (case 2).
            let unlocked = LocalGit {
                program: Some(program.as_os_str()),
                ..LocalGit::unlocked()
            };
            assert_eq!(current_branch_opt_with(unlocked, root).unwrap(), None);
            let sha = merge_branch_locally_with(
                unlocked,
                root,
                "ab/parent",
                "ab/child-b",
                "Merge b",
                &|| Ok(merge_tmp(root)),
            )
            .unwrap();
            assert_eq!(head_sha(&repo.parent_wt).unwrap(), sha);
        }

        /// A status probe whose stdout is still held open by a detached descendant when the
        /// bounded drain join expires: the prefix seen so far (nothing) would parse as a clean
        /// worktree, and the blocker arrives only later. The merge must refuse as incomplete,
        /// not merge into what it read as clean.
        #[test]
        fn locked_status_held_open_refuses_instead_of_parsing_a_prefix() {
            let repo = repo_with_children(&["a"]);
            let root = repo.root();
            let aux = TempDir::new().unwrap();
            let (lock, _) = test_lock(aux.path());
            let started = aux.path().join("writer-started");
            let release = aux.path().join("writer-release");
            // Releases the writer on every exit path (before `aux` is removed) and waits for it,
            // SIGKILLing it (pid-specific) only if it is somehow still alive after 5s.
            struct Release(PathBuf, PathBuf);
            impl Drop for Release {
                fn drop(&mut self) {
                    let _ = fs::write(&self.1, "");
                    let Some(pid) = fs::read_to_string(&self.0)
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .filter(|p| *p > 1)
                    else {
                        return;
                    };
                    // Gone or a zombie (an orphan is reaped by its new parent shortly).
                    let dead = || {
                        fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |st| {
                            st.rsplit_once(')')
                                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
                        })
                    };
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !dead() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    if !dead() {
                        // SAFETY: a pid-specific SIGKILL of the writer this test started.
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                    }
                }
            }
            let _release = Release(started.clone(), release.clone());
            let (program, log) = shim(
                aux.path(),
                &format!(
                    "status*) setsid sh -c 'echo $$ > \"{s}.tmp\"; mv \"{s}.tmp\" \"{s}\"; i=0; \
                       until [ -e \"{r}\" ] || [ $i -ge 500 ]; do sleep 0.02; i=$((i+1)); done; \
                       printf \"?? .b-blocker.txt\\000\"' & \
                     i=0; until [ -e \"{s}\" ] || [ $i -ge 500 ]; do sleep 0.02; i=$((i+1)); done; \
                     exit 0;;",
                    s = started.display(),
                    r = release.display()
                ),
            );
            let pre = head_sha(&repo.parent_wt).unwrap();
            let git = LocalGit {
                program: Some(program.as_os_str()),
                ..LocalGit::new(Some(&lock))
            };
            let err =
                merge_branch_locally_with(git, root, "ab/parent", "ab/child-a", "Merge a", &|| {
                    Ok(merge_tmp(root))
                })
                .unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("not read to end of file")
                    && text.contains("refusing to parse incomplete output"),
                "{text}"
            );
            assert!(fs::read_to_string(&started).is_ok(), "the writer ran");
            let log = log_text(&log);
            assert!(
                !log.lines().any(|l| l.starts_with("merge")),
                "no merge after an incomplete status: {log}"
            );
            assert_eq!(head_sha(&repo.parent_wt).unwrap(), pre);
            assert!(!git_ref_exists(&repo.parent_wt, "MERGE_HEAD").unwrap());
        }

        #[test]
        fn git_out_success_requires_an_undisturbed_zero_exit() {
            let out = |code, timed_out, stopped| GitOut {
                code,
                status: String::new(),
                stdout: Vec::new(),
                stdout_overflow: false,
                stdout_incomplete: false,
                stderr: String::new(),
                timed_out,
                stopped,
                what: "x".into(),
                dir: PathBuf::from("/"),
                timeout: Duration::from_secs(1),
                limit: 1,
            };
            assert!(out(Some(0), false, false).success());
            assert!(!out(Some(0), true, false).success());
            assert!(!out(Some(0), false, true).success());
            assert!(!out(Some(1), false, false).success());
            assert!(!out(None, false, false).success());
            assert!(out(Some(0), true, false).decided().is_err());
            let stopped = out(Some(0), false, true).decided().err().unwrap();
            assert!(crate::git::is_git_stopped(&stopped));

            // Only a capture read to a clean EOF within the limit may be parsed.
            let mut o = out(Some(0), false, false);
            o.stdout = b"x".to_vec();
            assert_eq!(o.complete_stdout().unwrap(), b"x");
            o.stdout_incomplete = true;
            let err = o.complete_stdout().unwrap_err();
            assert!(format!("{err:#}").contains("refusing to parse incomplete output"));
            assert!(o.diag_stdout().ends_with("[output incomplete]"));
            o.stdout_overflow = true;
            let err = o.complete_stdout().unwrap_err();
            assert!(format!("{err:#}").contains("refusing to parse truncated output"));
        }
    }
}
