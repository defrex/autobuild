use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use uuid::Uuid;

use crate::board::{Board, Build, CommandResultRecord, VerifyReceipt};
use crate::config::{Config, artifacts_dir};
use crate::git;

fn build_verify_command(
    cmd: &str,
    repo_root: &Path,
    build: &Build,
    worktree_dir: &Path,
) -> Command {
    let mut command = Command::new("sh");
    command
        .arg("-lc")
        .arg(cmd)
        .current_dir(worktree_dir)
        .env("AB_BUILD", &build.slug)
        .env("AB_BUILD_BRANCH", &build.branch)
        .env("AB_TARGET_BRANCH", &build.target_branch)
        .env("AB_REPO_ROOT", repo_root);
    command
}

/// Executes the repository's configured verification commands inside `worktree_dir`
/// and writes an immutable, commit-bound `VerifyReceipt` to the Board.
pub fn run_verify(
    repo_root: &Path,
    config: &Config,
    board: &mut Board,
    build: &Build,
    worktree_dir: &Path,
) -> Result<VerifyReceipt> {
    let commands = config.verify.resolved_commands();
    if commands.is_empty() {
        bail!("no verification commands configured in autobuild.toml under [verify]");
    }

    let clean_before = git::is_clean(worktree_dir)?;
    let commit_before = git::head_sha(worktree_dir)?;
    let tree_before = git::head_tree_sha(worktree_dir)?;

    let log_id = format!("vfy_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let rel_log = format!("verify/{log_id}.log");
    let full_log = artifacts_dir(repo_root).join(&rel_log);
    if let Some(parent) = full_log.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut log_file = File::create(&full_log)
        .with_context(|| format!("failed to create verify log {}", full_log.display()))?;

    writeln!(log_file, "# Autobuild Verify Run")?;
    writeln!(log_file, "build_id: {}", build.id)?;
    writeln!(log_file, "worktree: {}", worktree_dir.display())?;
    writeln!(log_file, "commit_before: {commit_before}")?;
    writeln!(log_file, "tree_before: {tree_before}")?;
    writeln!(log_file, "clean_before: {clean_before}\n")?;

    let mut results = Vec::with_capacity(commands.len());
    let mut all_passed = true;

    for cmd in &commands {
        writeln!(log_file, "==> $ {cmd}")?;
        let started = Instant::now();
        let output = build_verify_command(cmd, repo_root, build, worktree_dir)
            .output()
            .with_context(|| format!("failed to invoke verification command `{cmd}`"))?;
        let duration_ms = started.elapsed().as_millis() as u64;
        let exit_code = output.status.code().unwrap_or(-1);

        log_file.write_all(&output.stdout)?;
        if !output.stderr.is_empty() {
            writeln!(log_file, "\n--- stderr ---")?;
            log_file.write_all(&output.stderr)?;
        }
        writeln!(
            log_file,
            "\n<== exit_code={exit_code} duration_ms={duration_ms}\n"
        )?;

        results.push(CommandResultRecord {
            cmd: cmd.clone(),
            exit_code,
            duration_ms,
        });

        if exit_code != 0 {
            all_passed = false;
            break;
        }
    }

    let clean_after = git::is_clean(worktree_dir)?;
    let commit_after = git::head_sha(worktree_dir)?;
    let tree_after = git::head_tree_sha(worktree_dir)?;

    let clean =
        clean_before && clean_after && commit_before == commit_after && tree_before == tree_after;

    writeln!(
        log_file,
        "summary: passed={all_passed} clean={clean} commit_after={commit_after} tree_after={tree_after}"
    )?;

    board.record_verify_receipt(
        &build.id,
        &commit_before,
        &tree_before,
        clean,
        all_passed,
        &results,
        &rel_log,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;

    use tempfile::TempDir;

    use super::*;
    use crate::config::board_db_path;

    fn init_git_repo(dir: &Path, branch: &str) {
        for args in [
            vec!["init", "-b", branch],
            vec!["config", "user.email", "test@autobuild.local"],
            vec!["config", "user.name", "Autobuild Test"],
        ] {
            let out = Command::new("git")
                .current_dir(dir)
                .args(&args)
                .output()
                .expect("git failed to spawn");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        fs::write(dir.join("README.md"), "# Test\n").unwrap();
        fs::write(dir.join(".gitignore"), ".autobuild/\n").unwrap();
        for args in [vec!["add", "."], vec!["commit", "-m", "init"]] {
            let out = Command::new("git")
                .current_dir(dir)
                .args(&args)
                .output()
                .expect("git failed to spawn");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn build_verify_command_sets_and_overrides_env_vars() {
        let tmp = TempDir::new().unwrap();
        let repo_root = tmp.path().join("repo with spaces");
        let worktree = repo_root.join(".autobuild/worktrees/child-1");
        fs::create_dir_all(&worktree).unwrap();

        let mut board = Board::open_and_init(&board_db_path(&repo_root)).unwrap();
        let build = board
            .create_build(
                "child-1",
                None,
                "ab/parent",
                "ab/child-1",
                &worktree.to_string_lossy(),
                Some("deadbeef"),
                10,
            )
            .unwrap();

        let cmd = build_verify_command("cargo test", &repo_root, &build, &worktree);
        assert_eq!(cmd.get_program(), "sh");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![OsStr::new("-lc"), OsStr::new("cargo test")]
        );
        assert_eq!(cmd.get_current_dir(), Some(worktree.as_path()));

        let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(OsStr::new("AB_BUILD")),
            Some(&Some(OsStr::new("child-1")))
        );
        assert_eq!(
            envs.get(OsStr::new("AB_BUILD_BRANCH")),
            Some(&Some(OsStr::new("ab/child-1")))
        );
        assert_eq!(
            envs.get(OsStr::new("AB_TARGET_BRANCH")),
            Some(&Some(OsStr::new("ab/parent")))
        );
        assert_eq!(
            envs.get(OsStr::new("AB_REPO_ROOT")),
            Some(&Some(repo_root.as_os_str()))
        );
    }

    #[test]
    fn run_verify_injects_branch_env_vars_across_all_commands() {
        let tmp = TempDir::new().unwrap();
        let capture_tmp = TempDir::new().unwrap();
        let repo_root = tmp.path();
        init_git_repo(repo_root, "ab/child-1");

        let mut board = Board::open_and_init(&board_db_path(repo_root)).unwrap();
        let head = git::head_sha(repo_root).unwrap();
        let build = board
            .create_build(
                "child-1",
                None,
                "ab/parent",
                "ab/child-1",
                &repo_root.to_string_lossy(),
                Some(&head),
                10,
            )
            .unwrap();

        let out1 = capture_tmp.path().join("cmd1.env");
        let out2 = capture_tmp.path().join("cmd2.env");

        let mut config = Config::default();
        config.verify.commands = vec![
            format!(
                "printf 'AB_BUILD=%s\\nAB_BUILD_BRANCH=%s\\nAB_TARGET_BRANCH=%s\\nAB_REPO_ROOT=%s\\n' \"$AB_BUILD\" \"$AB_BUILD_BRANCH\" \"$AB_TARGET_BRANCH\" \"$AB_REPO_ROOT\" > '{}'",
                out1.display()
            ),
            format!(
                "printf 'AB_BUILD=%s\\nAB_BUILD_BRANCH=%s\\nAB_TARGET_BRANCH=%s\\nAB_REPO_ROOT=%s\\n' \"$AB_BUILD\" \"$AB_BUILD_BRANCH\" \"$AB_TARGET_BRANCH\" \"$AB_REPO_ROOT\" > '{}'",
                out2.display()
            ),
        ];

        let receipt = run_verify(repo_root, &config, &mut board, &build, repo_root).unwrap();
        assert!(receipt.clean, "verify receipt must be clean");
        assert!(receipt.passed, "verify receipt must pass");

        let expected = format!(
            "AB_BUILD=child-1\nAB_BUILD_BRANCH=ab/child-1\nAB_TARGET_BRANCH=ab/parent\nAB_REPO_ROOT={}\n",
            repo_root.display()
        );
        assert_eq!(fs::read_to_string(&out1).unwrap(), expected);
        assert_eq!(fs::read_to_string(&out2).unwrap(), expected);
    }
}
