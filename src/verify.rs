use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::board::{Board, Build, CommandResultRecord, VerifyReceipt, new_verify_receipt_id};
use crate::config::Config;
#[cfg(test)]
use crate::config::artifacts_dir;
use crate::git;
use crate::skill_upgrade;
use crate::skills::SkillDistribution;

/// Recorded command name for the automatic skills check.
pub const SKILLS_CHECK_CMD: &str = "ab skills upgrade --check";
const SKILLS_PATHSPEC: &str = ".agents/skills/";

fn build_verify_command(
    cmd: &str,
    repo_root: &Path,
    build: &Build,
    change: &crate::board::Change,
    child: Option<&crate::context::Child>,
) -> Result<Command> {
    let worktree_dir = Path::new(&change.worktree_path);
    let mut command = Command::new("sh");
    if let Some(child) = child {
        child.apply(&mut command)
    } else {
        crate::context::legacy_child(&mut command, repo_root, worktree_dir)?;
    }
    command
        .env_remove("AB_INTERACTIVE_TOKEN")
        .arg("-lc")
        .arg(cmd)
        .current_dir(worktree_dir)
        .env("AB_BUILD", &build.slug)
        .env("AB_BUILD_BRANCH", &change.branch)
        .env("AB_TARGET_BRANCH", &change.target_branch);
    Ok(command)
}

/// Executes the repository's configured verification commands inside `worktree_dir`
/// and writes an immutable, commit-bound `VerifyReceipt` to the Board. `primary_label` names the
/// primary config `config` came from (`autobuild.toml` or `.autobuild/autobuild.toml`).
pub fn run_verify(
    repo_root: &Path,
    config: &Config,
    primary_label: &str,
    board: &mut Board,
    build: &Build,
    worktree_dir: &Path,
) -> Result<VerifyReceipt> {
    let change = board.single_change(&build.id)?;
    anyhow::ensure!(
        worktree_dir == Path::new(&change.worktree_path),
        "wrong verification worktree"
    );
    run_change(
        repo_root,
        &config.verify,
        primary_label,
        board,
        build,
        &change,
        None,
    )
}

pub(crate) fn run_change(
    repo_root: &Path,
    config: &crate::config::VerifyConfig,
    primary_label: &str,
    board: &mut Board,
    build: &Build,
    change: &crate::board::Change,
    child: Option<&crate::context::Child>,
) -> Result<VerifyReceipt> {
    change.check_root(repo_root)?;
    change.check_live(board.conn())?;
    crate::board::evidence::ready(board.conn())?;
    let worktree_dir = Path::new(&change.worktree_path);
    let commands = config.resolved_commands();
    if commands.is_empty() || commands.iter().any(|c| c.trim().is_empty()) {
        bail!("no verification commands configured in {primary_label} under [verify]");
    }

    let clean_before = git::is_clean(worktree_dir)?;
    let commit_before = git::head_sha(worktree_dir)?;
    let tree_before = git::head_tree_sha(worktree_dir)?;

    // Mint the receipt ID up front so the log is named after it (runtime.md §4).
    let receipt_id = new_verify_receipt_id();
    let rel_log = format!("verify/{receipt_id}.log");
    let state = board
        .path()
        .parent()
        .context("missing Board state")?
        .canonicalize()?;
    for dir in [state.join("artifacts"), state.join("artifacts/verify")] {
        if !dir.try_exists()? {
            fs::create_dir_all(&dir)?;
        }
        anyhow::ensure!(dir.canonicalize()? == dir, "unsafe verification directory");
    }
    let full_log = log_file(&state, &rel_log);
    let mut log_file = File::create_new(&full_log)
        .with_context(|| format!("failed to create verify log {}", full_log.display()))?;

    writeln!(log_file, "# Autobuild Verify Run")?;
    writeln!(log_file, "receipt_id: {receipt_id}")?;
    writeln!(log_file, "build_id: {}", build.id)?;
    writeln!(log_file, "worktree: {}", worktree_dir.display())?;
    writeln!(log_file, "commit_before: {commit_before}")?;
    writeln!(log_file, "tree_before: {tree_before}")?;
    writeln!(log_file, "clean_before: {clean_before}\n")?;

    let mut results = Vec::with_capacity(commands.len() + 1);
    let mut all_passed = true;

    // ADR 017 §4.5: validate vendored skills when the build touches them.
    let probe = git::diff_touches(worktree_dir, &change.target_branch, SKILLS_PATHSPEC);
    let run_skills_check = match &probe {
        Ok(touches) => *touches,
        Err(_) => true,
    };
    if run_skills_check {
        match &probe {
            Ok(_) => writeln!(
                log_file,
                "==> $ {SKILLS_CHECK_CMD} (auto: diff touches {SKILLS_PATHSPEC})"
            )?,
            Err(err) => writeln!(
                log_file,
                "==> $ {SKILLS_CHECK_CMD} (auto: diff probe failed: {err:#}; running check conservatively)"
            )?,
        }
        let started = Instant::now();
        // Shared tree and shared evidence store only: personal skills are Git-ignored and never
        // appear in a build diff (docs/design/setup.md §3).
        let passed = match skill_upgrade::check(
            &crate::skills::SkillTree::shared(worktree_dir),
            &SkillDistribution::embedded(),
            Some(repo_root),
        ) {
            Ok(report) => {
                for v in &report.violations {
                    writeln!(log_file, "{} [{}] {}", v.path, v.rule, v.problem)?;
                }
                for note in &report.notes {
                    writeln!(log_file, "note: {note}")?;
                }
                report.ok
            }
            Err(err) => {
                writeln!(log_file, "error: {err:#}")?;
                false
            }
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        let exit_code = if passed { 0 } else { 1 };
        writeln!(
            log_file,
            "\n<== exit_code={exit_code} duration_ms={duration_ms}\n"
        )?;
        results.push(CommandResultRecord {
            cmd: SKILLS_CHECK_CMD.to_string(),
            exit_code,
            duration_ms,
        });
        if !passed {
            all_passed = false;
        }
    }

    // A failed skills check skips the configured commands (the receipt is still recorded).
    let configured: &[String] = if all_passed { &commands } else { &[] };
    for cmd in configured {
        writeln!(log_file, "==> $ {cmd}")?;
        let started = Instant::now();
        change.check_live(board.conn())?;
        let output = build_verify_command(cmd, repo_root, build, change, child)?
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

    board.record_change_receipt(
        change,
        &receipt_id,
        &commit_before,
        &tree_before,
        clean,
        all_passed,
        &results,
        &rel_log,
        Some(commit_before == commit_after && tree_before == tree_after),
    )
}
pub(crate) fn log_file(state: &Path, relative: &str) -> std::path::PathBuf {
    state.join("artifacts").join(relative)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;
    use crate::config::{CONFIG_FILE, board_db_path};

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

        let cmd = build_verify_command(
            "cargo test",
            &repo_root,
            &build,
            &board.single_change(&build.id).unwrap(),
            None,
        )
        .unwrap();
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

        let receipt = run_verify(
            repo_root,
            &config,
            CONFIG_FILE,
            &mut board,
            &build,
            repo_root,
        )
        .unwrap();
        assert!(receipt.clean, "verify receipt must be clean");
        assert!(receipt.passed, "verify receipt must pass");

        let expected = format!(
            "AB_BUILD=child-1\nAB_BUILD_BRANCH=ab/child-1\nAB_TARGET_BRANCH=ab/parent\nAB_REPO_ROOT={}\n",
            repo_root.display()
        );
        assert_eq!(fs::read_to_string(&out1).unwrap(), expected);
        assert_eq!(fs::read_to_string(&out2).unwrap(), expected);
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    struct SkillsFx {
        _tmp: TempDir,
        _marker_dir: TempDir,
        root: PathBuf,
        marker: PathBuf,
        board: Board,
        build: Build,
        config: Config,
    }

    /// A repo on branch `feat` cut from `main`, a build targeting `target`, and one configured
    /// command that records whether it ran.
    fn skills_fx(target: &str) -> SkillsFx {
        let tmp = TempDir::new().unwrap();
        let marker_dir = TempDir::new().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        init_git_repo(&root, "main");
        git(&root, &["checkout", "-q", "-b", "feat"]);
        let mut board = Board::open_and_init(&board_db_path(&root)).unwrap();
        let head = git::head_sha(&root).unwrap();
        let build = board
            .create_build(
                "feat",
                None,
                target,
                "feat",
                &root.to_string_lossy(),
                Some(&head),
                10,
            )
            .unwrap();
        let marker = marker_dir.path().join("ran");
        let mut config = Config::default();
        config.verify.commands = vec![format!("touch '{}'", marker.display())];
        SkillsFx {
            _tmp: tmp,
            _marker_dir: marker_dir,
            root,
            marker,
            board,
            build,
            config,
        }
    }

    #[test]
    fn late_result_and_moving_head_cannot_replace_current_evidence() {
        let mut f = skills_fx("main");
        let first = f.board.single_change(&f.build.id).unwrap();
        let (newer, _) = f.verify();
        f.board
            .record_change_receipt(
                &first,
                "late",
                &newer.commit_sha,
                &newer.tree_sha,
                true,
                false,
                &[],
                "late.log",
                Some(true),
            )
            .unwrap();
        f.config.verify.commands = vec!["git commit --allow-empty -qm advance".into()];
        let moving = run_verify(
            &f.root,
            &f.config,
            CONFIG_FILE,
            &mut f.board,
            &f.build,
            &f.root,
        )
        .unwrap();
        assert!(moving.passed && !moving.clean);
        assert_eq!(moving.commit_sha, newer.commit_sha);
        let current = f.board.single_change(&f.build.id).unwrap();
        assert_eq!(current.verify_receipt_id.as_ref(), Some(&newer.id));
        assert!(
            f.board
                .latest_clean_passing_for(
                    &current,
                    &git::head_sha(&f.root).unwrap(),
                    &newer.tree_sha
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(
            f.board.list_verify_receipts(&f.build.id, 10).unwrap().len(),
            3
        );
    }

    fn queued_waiver() -> (
        SkillsFx,
        Build,
        crate::board::finalize::ApprovalContext,
        String,
    ) {
        use crate::board::{
            finalize::ApprovalContext,
            forge::{PrIdentity, PrLinkUpdate, QueuedMergeRequest},
        };
        let mut f = skills_fx("main");
        let b = f
            .board
            .set_build_pr(
                "feat",
                PrLinkUpdate::Set {
                    url: None,
                    number: Some(42),
                },
            )
            .unwrap();
        let approval = ApprovalContext {
            waived_reason: Some("manual check".into()),
            waived_by: Some("director".into()),
            ..Default::default()
        };
        let head = git::head_sha(&f.root).unwrap();
        let req = QueuedMergeRequest {
            build_id: &b.id,
            actor: "director",
            head_sha: &head,
            approval: &approval,
            requested: &PrIdentity::of(&b),
            notices: &[],
        };
        f.board.record_merge_queued(&req).unwrap();
        assert_eq!(
            f.board.queued_merge_approval(&b.id).unwrap().as_ref(),
            Some(&approval)
        );
        (f, b, approval, head)
    }

    #[test]
    fn unsigned_legacy_queue_migrates_waiver_into_forge_event_journal() {
        use crate::board::finalize::{FinalizeCommit, FinalizeSource, ShaKind};
        let (mut f, b, approval, head) = queued_waiver();
        // Run the v4/v5 unsigned evidence migration on a waiver-only queue.
        let db = f.board.conn();
        let triggers = db.prepare("SELECT name FROM sqlite_schema WHERE type='trigger' AND sql LIKE '%ab_change_writer_v6%'").unwrap()
            .query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        for trigger in triggers {
            db.execute_batch(&format!("DROP TRIGGER {trigger}"))
                .unwrap();
        }
        db.execute_batch("DROP TABLE evidence; DELETE FROM change_pins")
            .unwrap();
        f.board.migrate().unwrap();
        let mut commit = FinalizeCommit::local_merge(&b.id, "forge:octo", &head);
        commit.source = FinalizeSource::ForgeEvent;
        commit.sha_kind = ShaKind::ForgeMergeCommit;
        commit.pr_backed = true;
        commit.pr_number = b.pr_number;
        f.board.commit_build_finalization(None, &commit).unwrap();
        assert_eq!(
            f.board
                .get_build_finalization(&b.id)
                .unwrap()
                .unwrap()
                .approval,
            approval
        );
        assert_eq!(
            f.board.single_change(&b.id).unwrap().merge_approved_sha,
            Some(head)
        );
    }

    #[test]
    fn queued_waiver_requires_known_number_and_approved_head() {
        use crate::board::finalize::{ApprovalContext, FinalizeCommit, FinalizeSource, ShaKind};
        for (number, wrong_head) in [(Some(43), false), (None, false), (Some(42), true)] {
            let (mut f, b, _, head) = queued_waiver();
            let mut commit = FinalizeCommit::local_merge(&b.id, "forge:octo", &head);
            commit.source = FinalizeSource::ForgeEvent;
            commit.sha_kind = ShaKind::ForgeMergeCommit;
            commit.pr_backed = true;
            commit.pr_number = number;
            if wrong_head {
                commit.approved_sha = Some("different".into());
            }
            f.board.commit_build_finalization(None, &commit).unwrap();
            let journal = f.board.get_build_finalization(&b.id).unwrap().unwrap();
            assert_eq!(journal.approval, ApprovalContext::default());
            let landed = f.board.single_change(&b.id).unwrap();
            assert_eq!(landed.merge_approved_by.as_deref(), Some("forge:octo"));
            assert!(landed.merge_approved_sha.is_none());
            assert!(landed.merge_approved_at.is_none());
        }
    }

    #[test]
    fn finalization_retires_queue_and_forced_completion_gets_no_waiver() {
        use crate::board::finalize::{ApprovalContext, FinalizeCommit, FinalizeSource, ShaKind};
        for forced in [false, true] {
            let (mut f, b, approval, head) = queued_waiver();
            let mut commit = FinalizeCommit::local_merge(&b.id, "user", &head);
            commit.source = FinalizeSource::MergeComplete;
            commit.pr_backed = true;
            commit.pr_number = b.pr_number;
            // Even a matching cached source cannot authorize a forced landing.
            commit.sha_kind = if forced {
                ShaKind::Forced
            } else {
                ShaKind::ForgeMergeCommit
            };
            f.board.commit_build_finalization(None, &commit).unwrap();
            let journal = f.board.get_build_finalization(&b.id).unwrap().unwrap();
            assert_eq!(
                journal.approval,
                if forced {
                    ApprovalContext::default()
                } else {
                    approval
                }
            );
            let change = f.board.single_change(&b.id).unwrap();
            assert_eq!(change.merge_approved_sha.is_none(), forced);
            assert!(
                !f.board
                    .conn()
                    .prepare("SELECT 1 FROM evidence WHERE kind='queue' AND subject=?")
                    .unwrap()
                    .exists([change.id])
                    .unwrap()
            );
        }
    }

    #[test]
    fn waiver_is_scoped_to_the_original_queue_source_and_target() {
        use crate::board::forge::{PrIdentity, PrObservation, QueuedMergeRequest};
        let (mut f, b, approval, head) = queued_waiver();
        let req = QueuedMergeRequest {
            build_id: &b.id,
            actor: "director",
            head_sha: &head,
            approval: &approval,
            requested: &PrIdentity::of(&b),
            notices: &[],
        };
        f.board
            .apply_forge_pr_observation(
                None,
                &b.id,
                &PrObservation {
                    head_sha: Some("new"),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(f.board.queued_merge_approval(&b.id).unwrap().is_none());
        f.board.record_merge_queued(&req).unwrap();
        f.board
            .conn()
            .execute_batch("DROP TRIGGER change_identity; UPDATE changes SET target_branch='other'")
            .unwrap();
        assert!(f.board.queued_merge_approval(&b.id).is_err());
    }

    impl SkillsFx {
        fn commit_all(&self, msg: &str) {
            git(&self.root, &["add", "-A"]);
            git(&self.root, &["commit", "-q", "-m", msg]);
        }
        fn verify(&mut self) -> (VerifyReceipt, String) {
            let _ = fs::remove_file(&self.marker);
            let r = run_verify(
                &self.root,
                &self.config,
                CONFIG_FILE,
                &mut self.board,
                &self.build,
                &self.root,
            )
            .unwrap();
            assert_log_named_after_receipt(&self.root, &self.board, &self.build, &r);
            let log = fs::read_to_string(artifacts_dir(&self.root).join(&r.log_path)).unwrap();
            (r, log)
        }
        fn skills_record(r: &VerifyReceipt) -> Option<&CommandResultRecord> {
            r.commands.iter().find(|c| c.cmd == SKILLS_CHECK_CMD)
        }
    }

    /// runtime.md §4: the run's log is `verify/<receipt_id>.log`, and that ID is
    /// the one recorded on the build (and printed by `ab verify`).
    fn assert_log_named_after_receipt(
        root: &Path,
        board: &Board,
        build: &Build,
        r: &VerifyReceipt,
    ) {
        assert_eq!(r.log_path, format!("verify/{}.log", r.id));
        let full = artifacts_dir(root).join(&r.log_path);
        assert!(full.is_file(), "verify log missing at {}", full.display());
        assert_eq!(
            full.file_stem().and_then(|s| s.to_str()),
            Some(r.id.as_str())
        );
        let stored = board.get_build_by_slug(&build.slug).unwrap().unwrap();
        assert_eq!(stored.verify_receipt_id.as_deref(), Some(r.id.as_str()));
    }

    #[test]
    fn verify_log_file_is_named_after_receipt_id() {
        let mut fx = skills_fx("main");
        let (r1, log1) = fx.verify();
        assert!(r1.id.starts_with("vfy_"), "unexpected receipt id {}", r1.id);
        assert!(log1.contains(&format!("receipt_id: {}", r1.id)));
        // A second run mints a fresh ID and a fresh log; the build points at the latest.
        let (r2, _) = fx.verify();
        assert_ne!(r1.id, r2.id);
        assert!(artifacts_dir(&fx.root).join(&r1.log_path).is_file());
        assert_log_named_after_receipt(&fx.root, &fx.board, &fx.build, &r2);
    }

    #[test]
    fn verify_skips_skills_check_when_diff_does_not_touch_skills() {
        let mut fx = skills_fx("main");
        fs::write(fx.root.join("x.txt"), "x\n").unwrap();
        fx.commit_all("x");
        let (r, log) = fx.verify();
        assert!(r.passed && r.clean);
        assert!(SkillsFx::skills_record(&r).is_none());
        assert!(!log.contains(SKILLS_CHECK_CMD));
        assert!(fx.marker.exists());
    }

    #[test]
    fn verify_runs_skills_check_when_diff_touches_skills() {
        let mut fx = skills_fx("main");
        crate::skills::install_default_skills(&crate::skills::SkillTree::shared(&fx.root), false)
            .unwrap();
        fx.commit_all("skills");
        let (r, log) = fx.verify();
        assert!(r.passed, "{log}");
        assert_eq!(SkillsFx::skills_record(&r).unwrap().exit_code, 0);
        assert_eq!(r.commands[0].cmd, SKILLS_CHECK_CMD);
        assert!(log.contains("(auto: diff touches .agents/skills/)"));
        assert!(fx.marker.exists());

        // A baseline mismatch fails, skips configured commands, and still records a receipt.
        fs::write(
            fx.root
                .join(".agents/skills/.ab-pristine/ab-coder/SKILL.md"),
            "old baseline\n",
        )
        .unwrap();
        fx.commit_all("rewind baseline");
        let (r, log) = fx.verify();
        assert!(!r.passed && r.clean);
        assert_eq!(SkillsFx::skills_record(&r).unwrap().exit_code, 1);
        assert_eq!(r.commands.len(), 1, "configured commands skipped");
        assert!(!fx.marker.exists());
        assert!(log.contains("differs from embedded default"), "{log}");

        // A conflict marker fails too.
        fs::write(
            fx.root
                .join(".agents/skills/.ab-pristine/ab-coder/SKILL.md"),
            crate::skills::default_skill_content("coder").unwrap(),
        )
        .unwrap();
        let live = fx.root.join(".agents/skills/ab-coder/SKILL.md");
        let mut text = fs::read_to_string(&live).unwrap();
        text.push_str("<<<<<<< live\n");
        fs::write(&live, text).unwrap();
        fx.commit_all("marker");
        let (r, log) = fx.verify();
        assert!(!r.passed);
        assert!(log.contains("[conflict_marker]"), "{log}");
    }

    #[test]
    fn verify_probe_failure_runs_check_conservatively() {
        let mut fx = skills_fx("no-such-branch");
        let (r, log) = fx.verify();
        assert!(r.passed, "{log}");
        assert!(log.contains("auto: diff probe failed"), "{log}");
        assert_eq!(SkillsFx::skills_record(&r).unwrap().exit_code, 0);
    }

    #[test]
    fn verify_fails_on_malformed_pending_evidence() {
        let mut fx = skills_fx("no-such-branch");
        let pending = fx.root.join(".autobuild/skills-upgrade/pending");
        fs::create_dir_all(&pending).unwrap();
        fs::write(pending.join("bad.json"), "{").unwrap();
        let (r, log) = fx.verify();
        assert!(!r.passed);
        assert!(
            log.contains("[clean_regions]") && log.contains("malformed"),
            "{log}"
        );
        assert!(!fx.marker.exists());
    }

    #[test]
    fn verify_fails_on_committed_out_of_hunk_edit_with_pending_evidence() {
        let mut fx = skills_fx("main");
        let root = fx.root.clone();
        crate::skills::install_default_skills(&crate::skills::SkillTree::shared(&root), false)
            .unwrap();
        let embedded = crate::skills::default_skill_content("coder").unwrap();
        let lines: Vec<&str> = embedded.split_inclusive('\n').collect();
        // Two distant, distinct, non-empty body lines before the customization section.
        let heading = lines
            .iter()
            .position(|l| l.starts_with("## Repository Customizations"))
            .unwrap();
        let candidates: Vec<usize> = (6..heading)
            .filter(|&i| {
                lines[i].trim().len() > 10 && lines.iter().filter(|l| **l == lines[i]).count() == 1
            })
            .collect();
        let (conflict_line, clean_line) = (candidates[candidates.len() / 2], candidates[0]);
        assert!(conflict_line > clean_line + 3);
        let with = |edits: &[(usize, &str)]| {
            let mut out = lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
            for (i, t) in edits {
                out[*i] = format!("{t}\n");
            }
            out.concat()
        };
        let live = root.join(".agents/skills/ab-coder/SKILL.md");
        let base = root.join(".agents/skills/.ab-pristine/ab-coder/SKILL.md");
        // Rewind the baseline to OLD and conflict on the OLD-changed line.
        let old = with(&[(conflict_line, "OLD VARIANT")]);
        fs::write(&base, &old).unwrap();
        fs::write(&live, with(&[(conflict_line, "LOCAL VARIANT")])).unwrap();
        let report = crate::skill_upgrade::upgrade(
            &crate::skills::SkillTree::shared(&root),
            &crate::skills::SkillDistribution::embedded(),
            &root,
        )
        .unwrap();
        let f = report.files.iter().find(|f| f.skill == "ab-coder").unwrap();
        assert_eq!(f.outcome, crate::skill_upgrade::Outcome::Conflicted);
        // Resolve inside the hunk AND change a clean line; copy incoming.
        fs::write(
            &live,
            with(&[(conflict_line, "RESOLVED"), (clean_line, "SNEAKY EDIT")]),
        )
        .unwrap();
        fs::write(&base, embedded).unwrap();
        fx.commit_all("resolve");
        let (r, log) = fx.verify();
        assert!(!r.passed, "{log}");
        assert!(
            log.contains("[clean_regions]") && log.contains("clean lines"),
            "{log}"
        );

        // Fix the clean line: passes.
        fs::write(&live, with(&[(conflict_line, "RESOLVED")])).unwrap();
        fx.commit_all("fix");
        let (r, log) = fx.verify();
        assert!(r.passed, "{log}");
    }
}
