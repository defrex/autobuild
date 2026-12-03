use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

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

/// Resolves the main repository root (even when invoked from inside a linked Git worktree).
pub fn resolve_main_repo_root(start: &Path) -> Result<PathBuf> {
    if let Ok(env_root) = std::env::var("AB_REPO_ROOT") {
        let p = PathBuf::from(env_root);
        if p.exists() {
            return Ok(p);
        }
    }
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

pub fn create_worktree(
    repo_root: &Path,
    target_branch: &str,
    new_branch: &str,
    worktree_path: &Path,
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
        &["worktree", "add", "-b", new_branch, wt_str, target_branch],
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

/// Safely merges `source_branch` into local `target_branch`.
/// Returns the resulting commit SHA on `target_branch`.
pub fn merge_branch_locally(
    repo_root: &Path,
    target_branch: &str,
    source_branch: &str,
    commit_message: &str,
) -> Result<String> {
    if !branch_exists(repo_root, target_branch)? {
        bail!("target branch `{target_branch}` does not exist locally");
    }
    if !branch_exists(repo_root, source_branch)? {
        bail!("source branch `{source_branch}` does not exist locally");
    }

    let root_branch = current_branch(repo_root)?;
    if root_branch == target_branch {
        // Target branch is checked out in repo_root; require a clean tree before merging.
        if !is_clean(repo_root)? {
            bail!(
                "cannot merge into `{target_branch}` because main checkout at {} has uncommitted changes",
                repo_root.display()
            );
        }
        let out = run_git(
            repo_root,
            &["merge", "--no-edit", "-m", commit_message, source_branch],
        )?;
        if !out.status.success() {
            let _ = run_git(repo_root, &["merge", "--abort"]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            bail!(
                "merge of `{source_branch}` into `{target_branch}` conflicted or failed (aborted cleanly): {} {}",
                stdout.trim(),
                stderr.trim()
            );
        }
        return head_sha(repo_root);
    }

    // Target branch is NOT checked out in repo_root: perform merge in a short-lived temporary worktree.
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
