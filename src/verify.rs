use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use uuid::Uuid;

use crate::board::{Board, CommandResultRecord, VerifyReceipt};
use crate::config::{Config, artifacts_dir};
use crate::git;

/// Executes the repository's configured verification commands inside `worktree_dir`
/// and writes an immutable, commit-bound `VerifyReceipt` to the Board.
pub fn run_verify(
    repo_root: &Path,
    config: &Config,
    board: &mut Board,
    build_id: &str,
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
    writeln!(log_file, "build_id: {build_id}")?;
    writeln!(log_file, "worktree: {}", worktree_dir.display())?;
    writeln!(log_file, "commit_before: {commit_before}")?;
    writeln!(log_file, "tree_before: {tree_before}")?;
    writeln!(log_file, "clean_before: {clean_before}\n")?;

    let mut results = Vec::with_capacity(commands.len());
    let mut all_passed = true;

    for cmd in &commands {
        writeln!(log_file, "==> $ {cmd}")?;
        let started = Instant::now();
        let output = Command::new("sh")
            .arg("-lc")
            .arg(cmd)
            .current_dir(worktree_dir)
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
        build_id,
        &commit_before,
        &tree_before,
        clean,
        all_passed,
        &results,
        &rel_log,
    )
}
