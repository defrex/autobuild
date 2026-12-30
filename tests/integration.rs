use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::DateTime;
use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::{CONFIG_FILE, Config, DirectorMode, board_db_path};
use autobuild::git;
use autobuild::service::{BuildStartOptions, Service};
use autobuild::supervisor::Supervisor;

mod support;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_temp_repo(branch: &str) -> TempDir {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    run_git(root, &["init", "-b", branch]);
    run_git(root, &["config", "user.email", "test@autobuild.local"]);
    run_git(root, &["config", "user.name", "Autobuild Test"]);
    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial commit"]);
    tmp
}

fn write_config(repo: &Path, body: &str) {
    fs::write(repo.join("autobuild.toml"), body).unwrap();
    run_git(repo, &["add", "autobuild.toml"]);
    run_git(repo, &["commit", "-m", "add autobuild.toml"]);
}

fn stage_init_skills(repo: &Path) {
    run_git(repo, &["add", ".agents"]);
    if fs::symlink_metadata(repo.join(".claude")).is_ok() {
        run_git(repo, &["add", ".claude"]);
    }
}

fn wait_until_idle(sup: &mut Supervisor, max_ticks: usize) {
    let mut idle_streak = 0;
    for _ in 0..max_ticks {
        let launched = sup.tick_once().expect("tick_once");
        if launched == 0 && sup.active_count() == 0 {
            idle_streak += 1;
            if idle_streak >= 3 {
                return;
            }
        } else {
            idle_streak = 0;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn init_ticket_build_verify_and_local_merge_end_to_end() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[verify]
commands = ["test -f hello.txt"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let init = director.init(false).unwrap();
    assert!(Path::new(&init.db_path).exists());
    assert!(init.skills_installed.contains(&"ab-director".to_string()));
    assert!(init.skills_installed.contains(&"ab-tester".to_string()));
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let ticket = director
        .ticket_create(
            "Add hello file",
            "Create hello.txt with greeting",
            "ready",
            None,
        )
        .unwrap();
    assert_eq!(ticket.id, "T-1");

    let build = director
        .build_start(&ticket.id, Some("add-hello"), None)
        .unwrap();
    assert_eq!(build.slug, "add-hello");
    assert_eq!(build.target_branch.as_deref().unwrap(), "main-v2");
    assert!(Path::new(build.worktree_path.as_deref().unwrap()).exists());

    // Duplicate claim on the same ticket must fail due to lease.
    assert!(
        director
            .build_start(&ticket.id, Some("dup-hello"), None)
            .is_err()
    );

    // Non-director (`lead:add-hello`) cannot approve a merge.
    let lead = support::service_for_repo(
        root.clone(),
        "lead:add-hello".into(),
        Some("add-hello".into()),
    )
    .unwrap();
    assert!(lead.merge_approve("add-hello", None, false).is_err());

    // Director cannot merge before a clean passing Verify Receipt exists.
    assert!(director.merge_approve("add-hello", None, false).is_err());

    // Write hello.txt WITHOUT committing -> verify passes command, but receipt is marked dirty.
    let wt = Path::new(build.worktree_path.as_deref().unwrap());
    fs::write(wt.join("hello.txt"), "hello world\n").unwrap();
    let dirty_receipt = lead.verify_build(None).unwrap();
    assert!(dirty_receipt.passed);
    assert!(
        !dirty_receipt.clean,
        "uncommitted file must mark receipt dirty"
    );
    assert!(director.merge_approve("add-hello", None, false).is_err());

    // Commit cleanly and re-verify -> clean passing receipt.
    run_git(wt, &["add", "hello.txt"]);
    run_git(wt, &["commit", "-m", "add hello.txt"]);
    let clean_receipt = lead.verify_build(None).unwrap();
    assert!(clean_receipt.passed);
    assert!(clean_receipt.clean);

    assert!(
        director
            .merge_approve("add-hello", Some("  "), false)
            .is_err()
    );
    let board = director.open_board().unwrap();
    let key = board.path().with_file_name("evidence.key");
    let backup = key.with_extension("backup");
    fs::rename(&key, &backup).unwrap();
    let detail = director.build_show(Some("add-hello")).unwrap();
    assert!(detail.latest_receipt.is_none());
    assert_eq!(detail.evidence[0]["integrity"], "invalid");
    assert!(director.merge_approve("add-hello", None, false).is_err());
    assert!(!key.exists());
    fs::rename(backup, key).unwrap();
    // Director approves and executes local merge into main-v2.
    let merged = director.merge_approve("add-hello", None, false).unwrap();
    assert_eq!(merged.build.status, "merged");
    assert_eq!(
        merged.receipt_id.as_deref(),
        Some(clean_receipt.id.as_str())
    );
    assert!(root.join("hello.txt").exists());
    assert!(!wt.exists(), "worktree should be cleaned up after merge");

    board
        .conn()
        .execute(
            "UPDATE build_finalizations SET approval_context_json='{}' WHERE build_id=?",
            [&build.id],
        )
        .unwrap();
    assert!(board.get_build_finalization(&build.id).is_err());
    // Ticket transitions to done.
    let updated_ticket = director.ticket_show(&ticket.id).unwrap();
    assert_eq!(updated_ticket.status, "done");
}

#[test]
fn reactive_supervisor_lead_specialist_and_interactive_director_flow() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let ab_bin = env!("CARGO_BIN_EXE_ab");

    // Create a tiny deterministic fake runner script that drives `ab` based on AB_ROLE.
    let fake_runner = root.join("fake-runner.sh");
    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
AB="{ab_bin}"
cat >/dev/null # drain prompt stdin

if [ "$AB_ROLE" = "lead" ]; then
  STATUS=$("$AB" build show --json | grep -o '"verify_status": *"[^"]*"' | head -n1 | cut -d'"' -f4)
  if [ "$STATUS" != "passed" ]; then
    "$AB" build update --stage coding --summary "Spawning coder"
    "$AB" spawn coder --prompt "Create feature.txt and verify"
  else
    "$AB" build update --status ready_to_merge --stage merging --summary "Ready for Director merge"
    "$AB" msg post merges "@director Build $AB_BUILD verified and ready to merge."
  fi
elif [ "$AB_ROLE" = "coder" ]; then
  echo "built by specialist" > feature.txt
  git add feature.txt
  git commit -m "implement feature.txt"
  "$AB" verify
  "$AB" msg post "$AB_BUILD" "Implemented feature.txt and ab verify passed."
fi
"#
    );
    support::write_exec(&fake_runner, script);
    run_git(&root, &["add", "fake-runner.sh"]);
    run_git(&root, &["commit", "-m", "add fake runner"]);

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 60
poll_interval_ms = 50

[verify]
commands = ["test -f feature.txt"]

[roles.default]
runner = "cmd:{}"
"#,
            fake_runner.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);
    let ticket = director
        .ticket_create("Add feature file", "Create feature.txt", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("feature-file"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    wait_until_idle(&mut sup, 80);

    // Build Lead should have spawned coder, coder committed + verified, lead posted in #merges.
    let detail = director.build_show(Some(&build.slug)).unwrap();
    assert_eq!(detail.build.status, "ready_to_merge");
    assert_eq!(detail.build.verify_status.as_deref().unwrap(), "passed");
    assert_eq!(detail.specialist_jobs.len(), 1);
    assert_eq!(detail.specialist_jobs[0].status, "completed");

    // Because director mode is interactive, the director wake stays pending for `ab inbox`.
    let inbox = director.inbox(Some("director"), true).unwrap();
    assert!(
        inbox.unread.iter().any(|c| c.channel_id == "merges"
            && c.messages.iter().any(|m| m.body.contains("feature-file"))),
        "expected merge request in director inbox: {:?}",
        inbox
    );

    // Interactive Director approves and lands the build locally.
    let merged = director.merge_approve(&build.slug, None, false).unwrap();
    assert_eq!(merged.build.status, "merged");
    assert_eq!(
        fs::read_to_string(root.join("feature.txt")).unwrap().trim(),
        "built by specialist"
    );
}

/// T-42: a fresh `ab init` in a repo that tracks neither `.agents/skills` nor `.claude/skills`
/// (and has no `.gitignore`) must not block `ab merge approve`, while real dirt still refuses.
/// `ab init` adds no `/.autobuild/` line to `.git/info/exclude` when a committed `.gitignore`
/// already ignores `.autobuild/`, and `.autobuild` still never shows in `git status`.
#[test]
fn init_skips_info_exclude_when_gitignore_covers_autobuild() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    fs::write(root.join(".gitignore"), "node_modules/\n.autobuild/\n").unwrap();
    run_git(&root, &["add", ".gitignore"]);
    run_git(&root, &["commit", "-m", "ignore autobuild state"]);
    let exclude = root.join(".git/info/exclude");
    let before = fs::read_to_string(&exclude).unwrap_or_default();

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let init = director.init(false).unwrap();
    assert!(
        init.git_excludes_added.is_empty(),
        "{:?}",
        init.git_excludes_added
    );
    assert_eq!(fs::read_to_string(&exclude).unwrap_or_default(), before);
    assert!(!before.contains("/.autobuild/"), "{before}");
    assert!(root.join(".autobuild").is_dir(), "init created local state");
    let out = Command::new("git")
        .current_dir(&root)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    let porcelain = String::from_utf8_lossy(&out.stdout);
    assert!(!porcelain.contains(".autobuild"), "{porcelain}");

    // Re-running init stays idempotent.
    assert!(director.init(false).unwrap().git_excludes_added.is_empty());
    assert_eq!(fs::read_to_string(&exclude).unwrap_or_default(), before);
}

#[cfg(unix)]
#[test]
fn fresh_init_without_tracked_skills_merges_and_real_dirt_still_refuses() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    run_git(&root, &["init", "-b", "main-v2"]);
    run_git(&root, &["config", "user.email", "test@autobuild.local"]);
    run_git(&root, &["config", "user.name", "Autobuild Test"]);
    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    run_git(&root, &["add", "README.md"]);
    run_git(&root, &["commit", "-m", "initial commit"]);
    // `autobuild.toml` is repository policy and must be committed to be merge-ready.
    write_config(
        &root,
        r#"
base_branch = "main-v2"

[director]
runner = "claude"

[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let init = director.init(false).unwrap();
    assert_eq!(init.git_excludes_added, vec!["/.autobuild/".to_string()]);
    assert!(init.claude_skills_synced.contains(&"ab-coder".to_string()));
    let exclude = root.join(".git/info/exclude");
    let status = |root: &Path| {
        let out = Command::new("git")
            .current_dir(root)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let porcelain = status(&root);
    assert!(porcelain.contains("?? .agents/"), "{porcelain}");
    assert!(porcelain.contains("?? .claude/"), "{porcelain}");
    assert!(!porcelain.contains(".autobuild"), "{porcelain}");

    // Simulate a repo initialized before T-42 (no exclude line): `.autobuild/` shows untracked
    // and must still not block the merge.
    let original_exclude = fs::read_to_string(&exclude).unwrap();
    fs::write(&exclude, original_exclude.replace("/.autobuild/\n", "")).unwrap();
    assert!(status(&root).contains("?? .autobuild/"));

    let t1 = director
        .ticket_create("Add hello", "Create hello.txt", "ready", None)
        .unwrap();
    let b1 = director.build_start(&t1.id, Some("hello"), None).unwrap();
    let wt1 = Path::new(b1.worktree_path.as_deref().unwrap());
    fs::write(wt1.join("hello.txt"), "hello\n").unwrap();
    run_git(wt1, &["add", "hello.txt"]);
    run_git(wt1, &["commit", "-m", "hello"]);
    director.verify_build(Some("hello")).unwrap();
    director.merge_approve("hello", None, false).unwrap();
    assert_eq!(
        fs::read_to_string(root.join("hello.txt")).unwrap(),
        "hello\n"
    );
    assert_eq!(
        fs::read_link(root.join(".claude/skills/ab-coder")).unwrap(),
        PathBuf::from("../../.agents/skills/ab-coder")
    );

    let t2 = director
        .ticket_create("Add second", "Create second.txt", "ready", None)
        .unwrap();
    let b2 = director.build_start(&t2.id, Some("second"), None).unwrap();
    let wt2 = Path::new(b2.worktree_path.as_deref().unwrap());
    fs::write(wt2.join("second.txt"), "second\n").unwrap();
    run_git(wt2, &["add", "second.txt"]);
    run_git(wt2, &["commit", "-m", "second"]);
    director.verify_build(Some("second")).unwrap();

    let refuse = |needle: &str| {
        let err = director.merge_approve("second", None, false).unwrap_err();
        let dirty = err
            .downcast_ref::<git::DirtyTargetWorktreeError>()
            .unwrap_or_else(|| panic!("expected DirtyTargetWorktreeError, got: {err:#}"));
        assert!(dirty.detail.contains(needle), "{}", dirty.detail);
    };

    fs::write(root.join("scratch.txt"), "scratch\n").unwrap();
    refuse("scratch.txt");
    fs::remove_file(root.join("scratch.txt")).unwrap();

    fs::write(root.join("README.md"), "# Edited\n").unwrap();
    refuse("M README.md");
    run_git(&root, &["checkout", "--", "README.md"]);

    let skill = root.join(".agents/skills/ab-coder/SKILL.md");
    fs::write(&skill, "customized coder skill\n").unwrap();
    refuse(".agents/skills/ab-coder/SKILL.md");
    // Re-vendoring the default skill restores the pristine artifact.
    director.init(true).unwrap();

    let merges = director.msg_read("merges", None, None, 50).unwrap();
    assert!(
        !merges.iter().any(|m| m.body.contains("@lead:second")),
        "dirty target must not post a rebase wake"
    );

    director.merge_approve("second", None, false).unwrap();
    assert_eq!(
        fs::read_to_string(root.join("second.txt")).unwrap(),
        "second\n"
    );

    // `ab init` re-adds the exclude line exactly once.
    director.init(false).unwrap();
    director.init(false).unwrap();
    let exclude_text = fs::read_to_string(&exclude).unwrap();
    assert_eq!(
        exclude_text
            .lines()
            .filter(|l| *l == "/.autobuild/")
            .count(),
        1,
        "{exclude_text}"
    );
}

#[test]
fn turn_budget_pauses_build_escalates_and_resumes_after_top_up() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
default_turns_budget = 1
turn_timeout_seconds = 30

[verify]
commands = ["true"]

[roles.default]
runner = "sh:cat >/dev/null"
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Budget test", "Spec", "ready", None)
        .unwrap();
    let b = director
        .build_start(&t.id, Some("budget-cap"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    // Turn 1 runs cleanly (uses 1/1 budget).
    wait_until_idle(&mut sup, 40);
    let after_one = director.build_show(Some(&b.slug)).unwrap().build;
    assert_eq!(after_one.turns_used, 1);
    assert_eq!(after_one.status, "active");

    // Post another message to wake lead -> budget 1/1 exhausted -> pauses & escalates.
    director
        .msg_post("budget-cap", "@lead another turn please", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 40);

    let blocked = director.build_show(Some(&b.slug)).unwrap().build;
    assert_eq!(blocked.status, "blocked");
    assert!(
        blocked
            .blocked_reason
            .as_deref()
            .unwrap_or("")
            .contains("budget")
    );
    let escalations = director.msg_read("escalations", None, None, 20).unwrap();
    assert!(escalations.iter().any(|m| m.body.contains("budget-cap")));

    // Director tops up budget -> build unblocks and consumes turn 2.
    director.build_budget("budget-cap", 2).unwrap();
    wait_until_idle(&mut sup, 40);
    let resumed = director.build_show(Some(&b.slug)).unwrap().build;
    assert_eq!(resumed.status, "active");
    assert_eq!(resumed.turns_used, 2);
    assert_eq!(resumed.turns_budget, 3);
}

fn review_notice_config(interval: i64) -> String {
    format!(
        r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
default_turns_budget = 8
review_turns_interval = {interval}
turn_timeout_seconds = 30

[verify]
commands = ["true"]

[roles.default]
runner = "sh:cat >/dev/null"
"#
    )
}

/// `(id, body)` of every ADR 013 review notice in `#escalations`.
fn review_notices(root: &Path) -> Vec<(i64, String)> {
    let board = Board::open_and_init(&board_db_path(root)).unwrap();
    board
        .conn()
        .prepare(
            "SELECT id, body FROM messages WHERE channel_id = 'escalations'
             AND body LIKE '%Review whether it is making progress%' ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test]
fn review_mark_notifies_director_without_pausing_and_survives_restart() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, &review_notice_config(2));

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Review mark test", "Spec", "ready", None)
        .unwrap();
    let b = director
        .build_start(&t.id, Some("review-mark"), None)
        .unwrap();
    let show = |director: &Service| director.build_show(Some(&b.slug)).unwrap().build;
    let lead_turn = |sup: &mut Supervisor, director: &Service, n: i64| {
        director
            .msg_post("review-mark", &format!("@lead turn {n}"), None, &[])
            .unwrap();
        wait_until_idle(sup, 40);
        let build = director.build_show(Some("review-mark")).unwrap().build;
        assert_eq!(build.turns_used, n);
        assert_eq!(
            build.status, "active",
            "a review mark never pauses the build"
        );
    };

    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_until_idle(&mut sup, 40);
    assert_eq!(show(&director).turns_used, 1);
    assert!(review_notices(&root).is_empty());

    // Turn 2 reaches the 2/8 mark: one @director notice, the build keeps running.
    lead_turn(&mut sup, &director, 2);
    let notices = review_notices(&root);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0]
            .1
            .contains("Build `review-mark` has used 2/8 turns")
    );
    assert!(show(&director).blocked_reason.is_none());
    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    let wake_targets: Vec<String> = board
        .conn()
        .prepare("SELECT target FROM wakes WHERE message_id = ?1")
        .unwrap()
        .query_map([notices[0].0], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(wake_targets, vec!["director".to_string()]);
    drop(board);

    // Restart the daemon: the mark is not re-posted.
    drop(sup);
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_until_idle(&mut sup, 40);
    assert_eq!(show(&director).turns_used, 2);
    assert_eq!(review_notices(&root).len(), 1);

    // Hot reload: disabling the interval suppresses the below-cap mark at 4.
    fs::write(root.join(CONFIG_FILE), review_notice_config(0)).unwrap();
    lead_turn(&mut sup, &director, 3);
    lead_turn(&mut sup, &director, 4);
    assert_eq!(review_notices(&root).len(), 1);

    // Hot reload to a new interval: its next below-cap mark (6) fires; the cap (8) never does.
    fs::write(root.join(CONFIG_FILE), review_notice_config(3)).unwrap();
    lead_turn(&mut sup, &director, 5);
    lead_turn(&mut sup, &director, 6);
    fs::write(root.join(CONFIG_FILE), review_notice_config(2)).unwrap();
    lead_turn(&mut sup, &director, 7);
    lead_turn(&mut sup, &director, 8);
    let notices = review_notices(&root);
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices[1].1.contains("used 6/8 turns"));

    // The next wake hits the unchanged hard backstop.
    director
        .msg_post("review-mark", "@lead one more", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 40);
    let blocked = show(&director);
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.turns_used, 8);
    assert!(
        blocked
            .blocked_reason
            .as_deref()
            .unwrap_or("")
            .contains("budget")
    );
    assert_eq!(review_notices(&root).len(), 2);
}

#[test]
fn timer_wheel_fires_due_timer_into_wake_and_message() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"
[verify]
commands = ["true"]
[roles.default]
runner = "sh:cat >/dev/null"
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Timer test", "Spec", "ready", None)
        .unwrap();
    director
        .build_start(&t.id, Some("timer-check"), None)
        .unwrap();

    let lead = support::service_for_repo(
        root.clone(),
        "lead:timer-check".into(),
        Some("timer-check".into()),
    )
    .unwrap();
    lead.timer_set(1, "re-check merge queue", None, None)
        .unwrap();

    thread::sleep(Duration::from_millis(1200));
    let mut board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
    let fired = board.fire_due_timers().unwrap();
    assert_eq!(fired.len(), 1);

    let msgs = board
        .read_messages(Some("timer-check"), None, None, 50)
        .unwrap();
    assert!(msgs.iter().any(|m| m.body.contains("re-check merge queue")));
    let wakes = board.list_pending_wakes(Some("lead:timer-check")).unwrap();
    assert!(wakes.iter().any(|w| w.reason == "timer"));
}

#[test]
fn conflicting_local_merge_aborts_cleanly_and_notifies_lead() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"
[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);
    let t1 = director
        .ticket_create("Edit A", "Change README", "ready", None)
        .unwrap();
    let t2 = director
        .ticket_create("Edit B", "Change README differently", "ready", None)
        .unwrap();
    let b1 = director.build_start(&t1.id, Some("edit-a"), None).unwrap();
    let b2 = director.build_start(&t2.id, Some("edit-b"), None).unwrap();

    // Both builds modify line 1 of README.md differently.
    fs::write(
        Path::new(b1.worktree_path.as_deref().unwrap()).join("README.md"),
        "# Version A\n",
    )
    .unwrap();
    run_git(
        Path::new(b1.worktree_path.as_deref().unwrap()),
        &["add", "README.md"],
    );
    run_git(
        Path::new(b1.worktree_path.as_deref().unwrap()),
        &["commit", "-m", "version A"],
    );
    director.verify_build(Some("edit-a")).unwrap();

    fs::write(
        Path::new(b2.worktree_path.as_deref().unwrap()).join("README.md"),
        "# Version B\n",
    )
    .unwrap();
    run_git(
        Path::new(b2.worktree_path.as_deref().unwrap()),
        &["add", "README.md"],
    );
    run_git(
        Path::new(b2.worktree_path.as_deref().unwrap()),
        &["commit", "-m", "version B"],
    );
    director.verify_build(Some("edit-b")).unwrap();

    // Build A lands cleanly.
    director.merge_approve("edit-a", None, false).unwrap();

    // Build B conflicts -> refuses cleanly, leaves main checkout clean, notifies @lead:edit-b.
    let err = director.merge_approve("edit-b", None, false).unwrap_err();
    assert!(err.to_string().contains("conflicted") || err.to_string().contains("failed"));
    assert!(
        git::is_clean(&root).unwrap(),
        "main checkout must remain clean after aborted merge"
    );
    let merges = director.msg_read("merges", None, None, 20).unwrap();
    assert!(merges.iter().any(|m| m.body.contains("@lead:edit-b")));
}

#[test]
fn build_abort_enforces_authority_tears_down_state_and_allows_restart() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[verify]
commands = ["true"]

[roles.default]
runner = "sh:cat >/dev/null"
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let t1 = director
        .ticket_create("Abortable feature", "Spec 1", "ready", None)
        .unwrap();
    let t2 = director
        .ticket_create("Keeper feature", "Spec 2", "ready", None)
        .unwrap();

    let b1 = director
        .build_start(&t1.id, Some("abort-me"), None)
        .unwrap();
    let b2 = director.build_start(&t2.id, Some("keep-me"), None).unwrap();

    // Mark abort-me as blocked at stage `coding` so we verify stage preservation & blocker clearing.
    director
        .build_update(
            Some("abort-me"),
            Some("blocked"),
            Some("coding"),
            Some("Waiting on clarification"),
            Some(Some("needs product input")),
        )
        .unwrap();

    // Dirty the worktree AND create an unmerged commit on ab/abort-me.
    let wt1 = Path::new(b1.worktree_path.as_deref().unwrap());
    fs::write(wt1.join("committed.txt"), "unmerged commit\n").unwrap();
    run_git(wt1, &["add", "committed.txt"]);
    run_git(wt1, &["commit", "-m", "wip commit"]);
    fs::write(wt1.join("untracked.txt"), "dirty file\n").unwrap();

    // Seed queued & running specialist jobs, pending wakes, and timers.
    let lead1 = support::service_for_repo(
        root.clone(),
        "lead:abort-me".into(),
        Some("abort-me".into()),
    )
    .unwrap();
    let coder1 = support::service_for_repo(
        root.clone(),
        "coder:abort-me".into(),
        Some("abort-me".into()),
    )
    .unwrap();
    let lead2 =
        support::service_for_repo(root.clone(), "lead:keep-me".into(), Some("keep-me".into()))
            .unwrap();

    let queued_job = lead1
        .spawn_specialist("planner", "Draft plan", None, None, false)
        .unwrap();
    let running_job = lead1
        .spawn_specialist("coder", "In-flight work", None, None, false)
        .unwrap();
    {
        let mut board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        assert!(board.mark_specialist_running(&running_job.id).unwrap());
    }
    let keep_job = lead2
        .spawn_specialist("planner", "Keep plan", None, None, false)
        .unwrap();

    // Timer targeting lead:abort-me in another channel + timer targeting director in #abort-me
    // + unrelated control timer in #general.
    let tmr_lead = lead1
        .timer_set(300, "lead reminder", Some("general"), Some("lead:abort-me"))
        .unwrap();
    let tmr_channel = director
        .timer_set(300, "channel reminder", Some("abort-me"), Some("director"))
        .unwrap();
    let tmr_control = director
        .timer_set(300, "control reminder", Some("general"), Some("director"))
        .unwrap();

    // Unauthorized actors must be rejected without mutating build state.
    let lead_err = lead1.build_abort("abort-me", Some("nope")).unwrap_err();
    assert!(lead_err.to_string().contains("permission denied"));
    let coder_err = coder1.build_abort("abort-me", Some("nope")).unwrap_err();
    assert!(coder_err.to_string().contains("permission denied"));
    assert_eq!(
        director.build_show(Some("abort-me")).unwrap().build.status,
        "blocked"
    );

    // Abort as director.
    let res = director
        .build_abort("abort-me", Some("superseded by new approach"))
        .unwrap();
    assert_eq!(res.build.status, "aborted");
    assert_eq!(res.build.stage, "coding");
    assert!(res.build.blocked_reason.is_none());
    assert!(res.build.summary.contains("director"));
    assert!(res.build.summary.contains("superseded by new approach"));
    assert_eq!(res.reason.as_deref(), Some("superseded by new approach"));
    assert_eq!(res.cancelled_jobs, 1);
    assert!(res.cancelled_wakes >= 1);
    assert_eq!(res.cancelled_timers, 2);
    assert!(res.lease_released);
    assert!(res.ticket_reset);
    assert!(res.worktree_removed);
    assert!(res.branch_deleted);
    assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);

    // Inspect DB state after teardown.
    let mut board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
    let qj = board.get_specialist_job(&queued_job.id).unwrap().unwrap();
    assert_eq!(qj.status, "cancelled");
    assert!(qj.ended_at.is_some());
    let rj = board.get_specialist_job(&running_job.id).unwrap().unwrap();
    assert_eq!(rj.status, "running");
    assert!(rj.ended_at.is_none());
    let kj = board.get_specialist_job(&keep_job.id).unwrap().unwrap();
    assert_eq!(kj.status, "queued");

    assert!(
        board
            .list_pending_wakes(Some("lead:abort-me"))
            .unwrap()
            .is_empty(),
        "audit post must not create a zombie lead wake"
    );

    let all_timers = board.list_timers(None).unwrap();
    let timer_status = |id: &str| {
        all_timers
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.status.as_str())
    };
    assert_eq!(timer_status(&tmr_lead.id), Some("cancelled"));
    assert_eq!(timer_status(&tmr_channel.id), Some("cancelled"));
    assert_eq!(timer_status(&tmr_control.id), Some("pending"));

    assert!(
        board
            .get_active_lease(&format!("ticket:{}", t1.id))
            .unwrap()
            .is_none()
    );
    assert_eq!(director.ticket_show(&t1.id).unwrap().status, "ready");

    // Git worktree and branch removed; unrelated build remains intact.
    assert!(!wt1.exists());
    assert!(!git::branch_exists(&root, b1.branch.as_deref().unwrap()).unwrap());
    assert!(Path::new(b2.worktree_path.as_deref().unwrap()).exists());
    assert!(git::branch_exists(&root, b2.branch.as_deref().unwrap()).unwrap());

    // Audit posts exist in both #abort-me and #general with ticket attachment.
    let build_msgs = director.msg_read("abort-me", None, None, 50).unwrap();
    let build_audit = build_msgs
        .iter()
        .find(|m| m.body.contains("aborted by `director`") && m.body.contains("superseded"))
        .expect("expected audit post in #abort-me");
    assert!(
        build_audit
            .attachments
            .iter()
            .any(|a| a.kind == "ticket" && a.reference == t1.id)
    );

    let general_msgs = director.msg_read("general", None, None, 50).unwrap();
    assert!(
        general_msgs
            .iter()
            .any(|m| m.body.contains("abort-me") && m.body.contains("superseded"))
    );

    // Listing builds hides aborted by default and shows it with --all.
    let active_only = director.build_list(false).unwrap();
    assert!(!active_only.iter().any(|b| b.slug == "abort-me"));
    assert!(active_only.iter().any(|b| b.slug == "keep-me"));
    let all_builds = director.build_list(true).unwrap();
    assert!(all_builds.iter().any(|b| b.slug == "abort-me"));

    // Second abort must fail clearly.
    let repeat_err = director.build_abort("abort-me", None).unwrap_err();
    assert!(repeat_err.to_string().contains("already aborted"));

    // Merged build cannot be aborted.
    director.verify_build(Some("keep-me")).unwrap();
    director.merge_approve("keep-me", None, false).unwrap();
    let merged_err = director.build_abort("keep-me", None).unwrap_err();
    assert!(merged_err.to_string().contains("already merged"));

    // Even if an in-flight specialist finishes after abort and directly enqueues a wake,
    // supervisor drains it without launching a turn.
    board
        .enqueue_wake("lead:abort-me", "specialist_done", Some("abort-me"), None)
        .unwrap();
    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    let launched = sup.tick_once().unwrap();
    assert_eq!(launched, 0);
    assert!(
        board
            .list_pending_wakes(Some("lead:abort-me"))
            .unwrap()
            .is_empty()
    );

    // Restart T-1 cleanly, and verify aborting by build ID (`bld_...`) works.
    let restarted = director
        .build_start(&t1.id, Some("abort-me-retry"), None)
        .unwrap();
    assert_eq!(director.ticket_show(&t1.id).unwrap().status, "in_progress");
    let by_id = director.build_abort(&restarted.id, None).unwrap();
    assert_eq!(by_id.build.slug, "abort-me-retry");
    assert_eq!(by_id.build.status, "aborted");
    assert_eq!(director.ticket_show(&t1.id).unwrap().status, "ready");
}

#[test]
fn cli_build_abort_json_user_authority_and_edge_cases() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let ab_bin = env!("CARGO_BIN_EXE_ab");

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let t1 = director
        .ticket_create("CLI test 1", "Spec", "ready", None)
        .unwrap();
    let b1 = director.build_start(&t1.id, Some("demo"), None).unwrap();

    // Non-director/non-user actor via CLI exits non-zero with permission denied.
    let denied = support::ab_command(Path::new(ab_bin), &root)
        .env("AB_ACTOR", "coder:demo")
        .args(["build", "abort", "demo"])
        .output()
        .expect("run ab build abort");
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("permission denied"),
        "stderr: {}",
        String::from_utf8_lossy(&denied.stderr)
    );

    // Manually remove the worktree beforehand, then abort as `user` with `--json`.
    fs::remove_dir_all(b1.worktree_path.as_deref().unwrap()).unwrap();
    let ok = support::ab_command(Path::new(ab_bin), &root)
        .env("AB_ACTOR", "user")
        .args([
            "--json",
            "build",
            "abort",
            "demo",
            "--reason",
            "cleaned up manually",
        ])
        .output()
        .expect("run ab --json build abort");
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&ok.stdout).expect("valid JSON output from ab build abort");
    assert_eq!(parsed["build"]["status"], "aborted");
    assert_eq!(parsed["reason"], "cleaned up manually");
    assert_eq!(parsed["worktree_removed"], false);
    assert_eq!(parsed["branch_deleted"], true);
    assert_eq!(parsed["ticket_reset"], true);
    assert_eq!(parsed["warnings"], serde_json::json!([]));

    // Abort a build with whitespace-only `--reason` whose ticket was manually closed.
    let t2 = director
        .ticket_create("CLI test 2", "Spec", "ready", None)
        .unwrap();
    director
        .build_start(&t2.id, Some("closed-t"), None)
        .unwrap();
    director
        .ticket_update(&t2.id, None, None, Some("closed"), None)
        .unwrap();

    let closed_out = support::ab_command(Path::new(ab_bin), &root)
        .env("AB_ACTOR", "director")
        .args(["--json", "build", "abort", "closed-t", "--reason", "   "])
        .output()
        .expect("run ab --json build abort with blank reason");
    assert!(closed_out.status.success());
    let parsed2: serde_json::Value =
        serde_json::from_slice(&closed_out.stdout).expect("valid JSON");
    assert_eq!(parsed2["build"]["status"], "aborted");
    assert_eq!(parsed2["build"]["summary"], "Aborted by director");
    assert!(parsed2["reason"].is_null());
    assert_eq!(parsed2["ticket_reset"], false);
    assert_eq!(director.ticket_show(&t2.id).unwrap().status, "closed");

    // Human-readable output path (without --json).
    let t3 = director
        .ticket_create("CLI human output", "Spec", "ready", None)
        .unwrap();
    director
        .build_start(&t3.id, Some("human-out"), None)
        .unwrap();
    let human = support::ab_command(Path::new(ab_bin), &root)
        .env("AB_ACTOR", "user")
        .args(["build", "abort", "human-out"])
        .output()
        .expect("run ab build abort human");
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("Aborted build `human-out`"));
    assert!(stdout.contains(&format!("ticket {} reset to `ready`", t3.id)));
}

#[test]
fn build_abort_locked_worktree_warnings_foreign_lease_and_slug_collisions() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    // 1. Locked worktree: DB teardown commits and audit messages post, while Git cleanup
    //    errors are reported in `warnings`.
    let t_lock = director
        .ticket_create("Locked worktree test", "Spec", "ready", None)
        .unwrap();
    let b_lock = director
        .build_start(&t_lock.id, Some("locked-wt"), None)
        .unwrap();
    run_git(
        &root,
        &["worktree", "lock", b_lock.worktree_path.as_deref().unwrap()],
    );

    let lock_res = director
        .build_abort("locked-wt", Some("locked test"))
        .unwrap();
    assert_eq!(lock_res.build.status, "aborted");
    assert!(!lock_res.worktree_removed);
    assert!(!lock_res.branch_deleted);
    assert!(lock_res.lease_released);
    assert!(lock_res.ticket_reset);
    assert!(
        !lock_res.warnings.is_empty(),
        "expected cleanup warning for locked worktree"
    );
    assert!(
        lock_res
            .warnings
            .iter()
            .any(|w| w.contains("worktree cleanup warning"))
    );
    assert_eq!(director.ticket_show(&t_lock.id).unwrap().status, "ready");
    assert!(
        director
            .msg_read("locked-wt", None, None, 20)
            .unwrap()
            .iter()
            .any(|m| m.body.contains("aborted by `director`"))
    );
    assert!(
        director
            .msg_read("general", None, None, 20)
            .unwrap()
            .iter()
            .any(|m| m.body.contains("locked-wt"))
    );
    // Unlock so TempDir cleanup succeeds cleanly.
    run_git(
        &root,
        &[
            "worktree",
            "unlock",
            b_lock.worktree_path.as_deref().unwrap(),
        ],
    );

    // 2. Lease held by a different build remains intact on abort.
    let t_foreign = director
        .ticket_create("Foreign lease test", "Spec", "ready", None)
        .unwrap();
    let b_foreign = director
        .build_start(&t_foreign.id, Some("foreign-lease"), None)
        .unwrap();
    {
        let mut board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        let lease_key = format!("ticket:{}", t_foreign.id);
        board.release_lease(&lease_key, None).unwrap();
        assert!(
            board
                .acquire_lease(&lease_key, "build:other-owner", 3600)
                .unwrap()
        );
    }
    let foreign_res = director.build_abort(&b_foreign.slug, None).unwrap();
    assert!(!foreign_res.lease_released);
    {
        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        let active = board
            .get_active_lease(&format!("ticket:{}", t_foreign.id))
            .unwrap()
            .expect("foreign lease should remain active");
        assert_eq!(active.holder, "build:other-owner");
    }

    // 3. Long (40-character) implicit slug collisions including an occupied `-2`,
    //    plus explicit duplicate `--slug` still erroring.
    let t_long = director
        .ticket_create(
            "this is a very long ticket title exceeding forty characters cleanly",
            "Spec",
            "ready",
            None,
        )
        .unwrap();
    let s1 = director.build_start(&t_long.id, None, None).unwrap();
    assert_eq!(s1.slug.len(), 40);
    director.build_abort(&s1.slug, Some("first try")).unwrap();

    // Explicit duplicate `--slug` must still error even though `s1` is aborted.
    let dup_err = director
        .build_start(&t_long.id, Some(&s1.slug), None)
        .unwrap_err();
    assert!(dup_err.to_string().contains("already exists"));

    // Implicit restart gets `-2` within the 40-char cap.
    let s2 = director.build_start(&t_long.id, None, None).unwrap();
    assert!(s2.slug.ends_with("-2"), "got slug: {}", s2.slug);
    assert!(s2.slug.len() <= 40, "slug exceeded 40 chars: {}", s2.slug);
    assert_ne!(s2.slug, s1.slug);
    director.build_abort(&s2.slug, Some("second try")).unwrap();

    // With both base and `-2` occupied, implicit restart advances to `-3` within 40 chars.
    let s3 = director.build_start(&t_long.id, None, None).unwrap();
    assert!(s3.slug.ends_with("-3"), "got slug: {}", s3.slug);
    assert!(s3.slug.len() <= 40, "slug exceeded 40 chars: {}", s3.slug);
    assert_ne!(s3.slug, s2.slug);

    // Explicit duplicate `--slug` matching `-2` also errors.
    director.build_abort(&s3.slug, Some("third try")).unwrap();
    let dup_err2 = director
        .build_start(&t_long.id, Some(&s2.slug), None)
        .unwrap_err();
    assert!(dup_err2.to_string().contains("already exists"));

    // 4. Post-commit audit-post failure is reported explicitly in `warnings` so callers know
    //    DB teardown already committed.
    let t_audit = director
        .ticket_create("Audit warning test", "Spec", "ready", None)
        .unwrap();
    let b_audit = director
        .build_start(&t_audit.id, Some("audit-warn"), None)
        .unwrap();
    {
        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        board
            .conn()
            .execute_batch(
                "CREATE TRIGGER fail_general_audit
                 BEFORE INSERT ON messages
                 WHEN NEW.channel_id = 'general' AND NEW.body LIKE '%audit-warn%'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated general audit failure');
                 END;",
            )
            .unwrap();
    }
    let audit_res = director
        .build_abort(&b_audit.slug, Some("audit check"))
        .unwrap();
    assert_eq!(audit_res.build.status, "aborted");
    assert!(audit_res.worktree_removed);
    assert!(audit_res.branch_deleted);
    assert!(audit_res.ticket_reset);
    assert!(
        audit_res.warnings.iter().any(|w| {
            w.contains("audit message post to #general failed after build teardown committed")
        }),
        "expected explicit post-commit audit warning, got: {:?}",
        audit_res.warnings
    );
    assert!(
        director
            .msg_read("audit-warn", None, None, 20)
            .unwrap()
            .iter()
            .any(|m| m.body.contains("aborted by `director`"))
    );
}

#[test]
fn post_message_suppresses_wakes_for_merged_and_aborted_builds_only() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let t_active = director
        .ticket_create("Active build", "Spec", "ready", None)
        .unwrap();
    let t_aborted = director
        .ticket_create("Aborted build", "Spec", "ready", None)
        .unwrap();
    let t_merged = director
        .ticket_create("Merged build", "Spec", "ready", None)
        .unwrap();

    director
        .build_start(&t_active.id, Some("active-b"), None)
        .unwrap();
    director
        .build_start(&t_aborted.id, Some("aborted-b"), None)
        .unwrap();
    director
        .build_start(&t_merged.id, Some("merged-b"), None)
        .unwrap();

    director
        .build_abort("aborted-b", Some("not needed"))
        .unwrap();
    director.verify_build(Some("merged-b")).unwrap();
    director.merge_approve("merged-b", None, false).unwrap();

    // Drain all existing pending wakes so assertions test only new posts.
    let mut board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
    let existing_ids: Vec<i64> = board
        .list_pending_wakes(None)
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    board.complete_wakes(&existing_ids).unwrap();
    assert!(board.list_pending_wakes(None).unwrap().is_empty());

    // Posting to #aborted-b and mentioning @lead:aborted-b in #general must not wake lead:aborted-b.
    director
        .msg_post("aborted-b", "@lead post-mortem comment", None, &[])
        .unwrap();
    user.msg_post("general", "Checking in on @lead:aborted-b", None, &[])
        .unwrap();
    assert!(
        board
            .list_pending_wakes(Some("lead:aborted-b"))
            .unwrap()
            .is_empty()
    );
    // Director wake from user post in #general remains enabled.
    assert!(
        !board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .is_empty()
    );

    // Clear director wake before checking merged build.
    let dir_ids: Vec<i64> = board
        .list_pending_wakes(Some("director"))
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    board.complete_wakes(&dir_ids).unwrap();

    // Posting to #merged-b and mentioning @lead:merged-b in #general must not wake lead:merged-b.
    director
        .msg_post("merged-b", "@lead follow-up note", None, &[])
        .unwrap();
    user.msg_post("general", "Follow-up for @lead:merged-b", None, &[])
        .unwrap();
    assert!(
        board
            .list_pending_wakes(Some("lead:merged-b"))
            .unwrap()
            .is_empty()
    );
    assert!(
        !board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .is_empty()
    );

    // Active build wakes (both channel activity and cross-channel @lead:<slug> mentions) remain enabled.
    director
        .msg_post("active-b", "Status check", None, &[])
        .unwrap();
    let active_wakes = board.list_pending_wakes(Some("lead:active-b")).unwrap();
    assert_eq!(active_wakes.len(), 1);

    let act_ids: Vec<i64> = active_wakes.into_iter().map(|w| w.id).collect();
    board.complete_wakes(&act_ids).unwrap();

    user.msg_post("general", "Ping @lead:active-b and @director", None, &[])
        .unwrap();
    assert_eq!(
        board
            .list_pending_wakes(Some("lead:active-b"))
            .unwrap()
            .len(),
        1
    );
    assert!(
        !board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .is_empty()
    );
}

fn all_wakes_for_target(
    board: &autobuild::board::Board,
    target: &str,
) -> Vec<(i64, String, String)> {
    let mut stmt = board
        .conn()
        .prepare("SELECT id, reason, status FROM wakes WHERE target = ?1 ORDER BY id ASC")
        .unwrap();
    stmt.query_map([target], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn turn_runs_count_for_actor(board: &autobuild::board::Board, actor: &str) -> i64 {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = ?1",
            [actor],
            |r| r.get(0),
        )
        .unwrap()
}

fn tick_until<F>(sup: &mut Supervisor, timeout: Duration, mut pred: F)
where
    F: FnMut() -> bool,
{
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        let _ = sup.tick_once().expect("tick_once");
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "timed out after {:?} waiting for supervisor condition",
        timeout
    );
}

#[test]
fn duplicate_spawn_rejected_in_service_and_cli_with_force_override() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let ab_bin = env!("CARGO_BIN_EXE_ab");

    write_config(
        &root,
        r#"
base_branch = "main-v2"
[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Dup spawn guard", "Spec", "ready", None)
        .unwrap();
    let b = director
        .build_start(&t.id, Some("dup-guard"), None)
        .unwrap();

    // Clear initial kickoff wake so we can verify spawn_specialist suppresses lead wakes.
    {
        let mut board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        let wakes = board.list_pending_wakes(Some("lead:dup-guard")).unwrap();
        let ids: Vec<i64> = wakes.iter().map(|w| w.id).collect();
        board.complete_wakes(&ids).unwrap();
    }

    // Director spawning coder succeeds and must not wake lead prematurely.
    let first = director
        .spawn_specialist("coder", "first pass", None, Some(&b.slug), false)
        .unwrap();
    {
        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:dup-guard"))
                .unwrap()
                .is_empty(),
            "Queued specialist notice from director must suppress lead wake"
        );
    }

    let msgs_before = director
        .msg_read("dup-guard", None, None, 50)
        .unwrap()
        .len();

    // Duplicate via Service::spawn_specialist fails without creating a job or posting a message.
    let err = director
        .spawn_specialist("coder", "second pass", None, Some(&b.slug), false)
        .unwrap_err();
    assert!(err.to_string().contains(&first.id));
    assert!(err.to_string().contains("queued"));
    assert_eq!(
        director
            .msg_read("dup-guard", None, None, 50)
            .unwrap()
            .len(),
        msgs_before
    );

    // CLI duplicate without --force exits non-zero and names existing job ID + status.
    let dup_out = support::ab_command(Path::new(ab_bin), &root)
        .env("AB_ACTOR", "lead:dup-guard")
        .env("AB_BUILD", &b.slug)
        .args(["spawn", "coder", "--prompt", "cli duplicate"])
        .output()
        .expect("run ab spawn");
    assert!(!dup_out.status.success(), "expected non-zero exit");
    let stderr = String::from_utf8_lossy(&dup_out.stderr);
    assert!(
        stderr.contains(&first.id),
        "stderr missing job id: {stderr}"
    );
    assert!(stderr.contains("queued"), "stderr missing status: {stderr}");

    // CLI spawning a different role succeeds without --force.
    let other_role = support::ab_command(Path::new(ab_bin), &root)
        .env("AB_ACTOR", "lead:dup-guard")
        .env("AB_BUILD", &b.slug)
        .args(["spawn", "tester", "--prompt", "run acceptance"])
        .output()
        .expect("run ab spawn tester");
    assert!(
        other_role.status.success(),
        "different role should succeed: {}",
        String::from_utf8_lossy(&other_role.stderr)
    );

    // CLI duplicate WITH --force succeeds.
    let forced_out = support::ab_command(Path::new(ab_bin), &root)
        .env("AB_ACTOR", "lead:dup-guard")
        .env("AB_BUILD", &b.slug)
        .args(["spawn", "coder", "--prompt", "forced coder", "--force"])
        .output()
        .expect("run ab spawn --force");
    assert!(
        forced_out.status.success(),
        "--force should succeed: {}",
        String::from_utf8_lossy(&forced_out.stderr)
    );

    let detail = director.build_show(Some(&b.slug)).unwrap();
    assert_eq!(detail.specialist_jobs.len(), 3);
}

#[test]
fn verify_build_suppresses_lead_wake_while_specialist_running_or_when_run_by_lead() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"
[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let t = director
        .ticket_create("Verify wake test", "Spec", "ready", None)
        .unwrap();
    let b = director
        .build_start(&t.id, Some("verify-wake"), None)
        .unwrap();

    // Clear initial kickoff wake.
    let mut board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
    let kickoff_ids: Vec<i64> = board
        .list_pending_wakes(Some("lead:verify-wake"))
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    board.complete_wakes(&kickoff_ids).unwrap();

    // Mark a coder job as running.
    let job = board
        .enqueue_specialist_job(&b.id, "coder", None, "work", true, false)
        .unwrap();
    assert!(board.mark_specialist_running(&job.id).unwrap());

    // Coder running `ab verify` while running -> 0 lead wakes.
    let coder = support::service_for_repo(
        root.clone(),
        "coder:verify-wake".into(),
        Some("verify-wake".into()),
    )
    .unwrap();
    let r1 = coder.verify_build(None).unwrap();
    assert!(r1.passed && r1.clean);
    assert!(
        board
            .list_pending_wakes(Some("lead:verify-wake"))
            .unwrap()
            .is_empty(),
        "ab verify while specialist is running must not wake lead"
    );

    // Finish the coder job.
    board
        .finish_specialist_job(&job.id, true, Some(0), None, None)
        .unwrap();

    // Lead itself running `ab verify` -> 0 lead wakes.
    let lead = support::service_for_repo(
        root.clone(),
        "lead:verify-wake".into(),
        Some("verify-wake".into()),
    )
    .unwrap();
    let r2 = lead.verify_build(None).unwrap();
    assert!(r2.passed && r2.clean);
    assert!(
        board
            .list_pending_wakes(Some("lead:verify-wake"))
            .unwrap()
            .is_empty(),
        "ab verify invoked by lead itself must not wake lead"
    );

    // Director running `ab verify` with no running specialist -> wakes lead.
    let r3 = director.verify_build(Some("verify-wake")).unwrap();
    assert!(r3.passed && r3.clean);
    let wakes = board.list_pending_wakes(Some("lead:verify-wake")).unwrap();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].reason, "channel_activity");
}

#[test]
fn inbox_and_wait_filter_self_messages_and_ack_raw_last_id() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"
[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();

    // Director posts alone -> inbox is empty and wait_for times out (does not return empty block).
    director
        .msg_post("general", "director status note", None, &[])
        .unwrap();
    let inbox_self_only = director.inbox(Some("director"), false).unwrap();
    assert!(inbox_self_only.unread.is_empty());
    assert!(inbox_self_only.pending_wakes.is_empty());

    let wait_res = director
        .wait_for(
            Some("director"),
            Some(std::time::Duration::from_secs(1)),
            false,
        )
        .unwrap();
    assert!(
        wait_res.timed_out,
        "wait_for must time out when only self-authored messages exist"
    );

    // User posts #A, then director posts #B (interleaved) -> inbox returns only #A,
    // and ack advances cursor to raw last id #B.
    let user_msg = user
        .msg_post("general", "hello director", None, &[])
        .unwrap();
    let dir_msg = director
        .msg_post("general", "director reply", None, &[])
        .unwrap();

    let acked = director.inbox(Some("director"), true).unwrap();
    assert_eq!(acked.unread.len(), 1);
    assert_eq!(acked.unread[0].channel_id, "general");
    assert_eq!(acked.unread[0].messages.len(), 1);
    assert_eq!(acked.unread[0].messages[0].id, user_msg.id);

    let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
    assert_eq!(board.get_cursor("director", "general").unwrap(), dir_msg.id);

    // Subsequent inbox check is completely clean.
    let after_ack = director.inbox(Some("director"), false).unwrap();
    assert!(after_ack.unread.is_empty());
    assert!(after_ack.pending_wakes.is_empty());
}

#[test]
fn specialist_verify_and_report_produces_single_coalesced_lead_wake_deterministically() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let sync_tmp = TempDir::new().expect("sync tempdir");
    let sync_dir = sync_tmp.path().to_path_buf();
    let ab_bin = env!("CARGO_BIN_EXE_ab");

    let fake_runner = root.join("barrier-runner.sh");
    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
AB="{ab_bin}"
SYNC="{sync}"
PROMPT_CONTENT=$(cat)

if [ "$AB_ROLE" = "lead" ]; then
  TURN=1
  if [ -f "$SYNC/lead-turn.count" ]; then
    TURN=$(( $(cat "$SYNC/lead-turn.count") + 1 ))
  fi
  echo "$TURN" > "$SYNC/lead-turn.count"
  printf '%s' "$PROMPT_CONTENT" > "$SYNC/lead-prompt-$TURN.txt"

  STATUS=$("$AB" build show --json | grep -o '"verify_status": *"[^"]*"' | head -n1 | cut -d'"' -f4)
  if [ "$STATUS" != "passed" ]; then
    "$AB" build update --stage coding --summary "Spawning coder"
    "$AB" spawn coder --prompt "Create feature.txt and verify"
  else
    "$AB" build update --status ready_to_merge --stage merging --summary "Ready for Director merge"
    "$AB" msg post merges "@director Build $AB_BUILD verified and ready to merge."
  fi
elif [ "$AB_ROLE" = "coder" ]; then
  echo "deterministic feature" > feature.txt
  git add feature.txt
  git commit -m "implement feature.txt"
  "$AB" verify
  touch "$SYNC/after-verify.ready"
  while [ ! -f "$SYNC/allow-post.go" ]; do
    sleep 0.02
  done
  "$AB" msg post "$AB_BUILD" "@lead Implemented feature.txt and ab verify passed."
  touch "$SYNC/after-post.ready"
  while [ ! -f "$SYNC/allow-exit.go" ]; do
    sleep 0.02
  done
fi
"#,
        ab_bin = ab_bin,
        sync = sync_dir.display()
    );
    support::write_exec(&fake_runner, script);
    run_git(&root, &["add", "barrier-runner.sh"]);
    run_git(&root, &["commit", "-m", "add deterministic barrier runner"]);

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 4
default_turns_budget = 10
turn_timeout_seconds = 60
poll_interval_ms = 50

[verify]
commands = ["test -f feature.txt"]

[roles.default]
runner = "cmd:{}"
"#,
            fake_runner.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let ticket = director
        .ticket_create(
            "Deterministic wake test",
            "Create feature.txt",
            "ready",
            None,
        )
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("coalesced-wake"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);

    // 1. Wait until lead Turn 1 completes and coder reaches the post-verify barrier.
    tick_until(&mut sup, Duration::from_secs(15), || {
        sync_dir.join("after-verify.ready").exists()
    });

    // Tick repeatedly while coder is blocked right after `ab verify`:
    // zero premature lead wakes or lead turns may occur.
    for _ in 0..6 {
        let launched = sup.tick_once().unwrap();
        assert_eq!(launched, 0, "no new worker should launch after ab verify");
        thread::sleep(Duration::from_millis(20));
    }
    {
        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:coalesced-wake"))
                .unwrap()
                .is_empty(),
            "ab verify must not enqueue a pending lead wake while coder is running"
        );
        assert_eq!(
            turn_runs_count_for_actor(&board, "lead:coalesced-wake"),
            1,
            "lead must still have only 1 turn while coder is paused after ab verify"
        );
        assert_eq!(sup.active_count(), 1);
    }

    // 2. Release coder to post its `@lead` report and wait at the post-report barrier.
    fs::write(sync_dir.join("allow-post.go"), "go\n").unwrap();
    tick_until(&mut sup, Duration::from_secs(15), || {
        sync_dir.join("after-post.ready").exists()
    });

    // Tick repeatedly while coder is blocked after posting `@lead ...` (still running!):
    // still zero premature lead wakes or lead turns.
    for _ in 0..6 {
        let launched = sup.tick_once().unwrap();
        assert_eq!(
            launched, 0,
            "no new worker should launch while coder still runs"
        );
        thread::sleep(Duration::from_millis(20));
    }
    {
        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        assert!(
            board
                .list_pending_wakes(Some("lead:coalesced-wake"))
                .unwrap()
                .is_empty(),
            "coder's @lead report must not enqueue a premature lead wake while coder is running"
        );
        assert_eq!(
            turn_runs_count_for_actor(&board, "lead:coalesced-wake"),
            1,
            "lead must still have only 1 turn before coder exits"
        );
        assert_eq!(sup.active_count(), 1);
    }

    // 3. Release coder to exit, wait for build completion, and drain extra idle ticks.
    fs::write(sync_dir.join("allow-exit.go"), "go\n").unwrap();
    tick_until(&mut sup, Duration::from_secs(15), || {
        director
            .build_show(Some(&build.slug))
            .map(|d| d.build.status == "ready_to_merge")
            .unwrap_or(false)
    });
    wait_until_idle(&mut sup, 40);
    for _ in 0..5 {
        assert_eq!(sup.tick_once().unwrap(), 0);
        thread::sleep(Duration::from_millis(20));
    }

    // Verify exact turn counts, single coalesced specialist_done wake, and single merge request.
    let detail = director.build_show(Some(&build.slug)).unwrap();
    assert_eq!(detail.build.status, "ready_to_merge");
    assert_eq!(detail.build.verify_status.as_deref().unwrap(), "passed");
    assert_eq!(
        detail.build.turns_used, 3,
        "expected exactly 3 turns: lead -> coder -> lead"
    );
    assert_eq!(detail.specialist_jobs.len(), 1);
    assert_eq!(detail.specialist_jobs[0].status, "completed");

    let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
    assert_eq!(turn_runs_count_for_actor(&board, "lead:coalesced-wake"), 2);
    assert_eq!(turn_runs_count_for_actor(&board, "coder:coalesced-wake"), 1);

    let wakes = all_wakes_for_target(&board, "lead:coalesced-wake");
    let wake_reasons: Vec<&str> = wakes.iter().map(|(_, r, _)| r.as_str()).collect();
    assert_eq!(
        wake_reasons,
        vec!["mention", "specialist_done"],
        "expected only kickoff mention wake + single specialist_done wake, got: {:?}",
        wakes
    );

    let merges = director.msg_read("merges", None, None, 20).unwrap();
    assert_eq!(
        merges.len(),
        1,
        "expected exactly 1 merge request in #merges"
    );

    // Verify Turn 2 prompt contains ab verify + coder report, and excludes lead's own Queued notice.
    let turn2_prompt = fs::read_to_string(sync_dir.join("lead-prompt-2.txt")).unwrap();
    assert!(
        turn2_prompt.contains("`ab verify` PASSED"),
        "Turn 2 prompt missing ab verify result:\n{turn2_prompt}"
    );
    assert!(
        turn2_prompt.contains("Implemented feature.txt and ab verify passed."),
        "Turn 2 prompt missing coder report:\n{turn2_prompt}"
    );
    assert!(
        !turn2_prompt.contains("Queued specialist `coder`"),
        "Turn 2 prompt must not include lead's own Queued specialist message:\n{turn2_prompt}"
    );

    // Lead's cursor must leave zero unread messages in #coalesced-wake.
    let lead_cursor = board
        .get_cursor("lead:coalesced-wake", "coalesced-wake")
        .unwrap();
    let remaining = board
        .read_messages(Some("coalesced-wake"), None, Some(lead_cursor), 50)
        .unwrap();
    assert!(
        remaining.is_empty(),
        "expected zero unread messages remaining for lead: {:?}",
        remaining
    );
}

#[test]
fn director_message_wakes_lead_immediately_while_specialist_is_running() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let sync_tmp = TempDir::new().expect("sync tempdir");
    let sync_dir = sync_tmp.path().to_path_buf();
    let ab_bin = env!("CARGO_BIN_EXE_ab");

    let fake_runner = root.join("interrupt-runner.sh");
    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
AB="{ab_bin}"
SYNC="{sync}"
cat >/dev/null

if [ "$AB_ROLE" = "lead" ]; then
  if [ ! -f "$SYNC/spawned.flag" ]; then
    touch "$SYNC/spawned.flag"
    "$AB" spawn coder --prompt "Long running task"
  fi
elif [ "$AB_ROLE" = "coder" ]; then
  touch "$SYNC/coder-running.ready"
  while [ ! -f "$SYNC/coder-exit.go" ]; do
    sleep 0.02
  done
  "$AB" msg post "$AB_BUILD" "@lead Done after pause"
fi
"#,
        ab_bin = ab_bin,
        sync = sync_dir.display()
    );
    support::write_exec(&fake_runner, script);
    run_git(&root, &["add", "interrupt-runner.sh"]);
    run_git(&root, &["commit", "-m", "add interrupt runner"]);

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"
[director]
mode = "interactive"
[runtime]
max_concurrent_turns = 4
default_turns_budget = 10
turn_timeout_seconds = 60
poll_interval_ms = 50
[verify]
commands = ["true"]
[roles.default]
runner = "cmd:{}"
"#,
            fake_runner.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Immediate interrupt test", "Spec", "ready", None)
        .unwrap();
    let b = director
        .build_start(&t.id, Some("immediate-wake"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);

    // Wait until coder is actively running and paused.
    tick_until(&mut sup, Duration::from_secs(15), || {
        sync_dir.join("coder-running.ready").exists()
    });

    // Director posts while coder is running -> lead must wake and run Turn 2 immediately.
    director
        .msg_post(
            "immediate-wake",
            "Urgent scope note from director",
            None,
            &[],
        )
        .unwrap();
    tick_until(&mut sup, Duration::from_secs(15), || {
        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        turn_runs_count_for_actor(&board, "lead:immediate-wake") >= 2
    });

    // Release coder -> specialist_done triggers Turn 3.
    fs::write(sync_dir.join("coder-exit.go"), "go\n").unwrap();
    tick_until(&mut sup, Duration::from_secs(15), || {
        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        turn_runs_count_for_actor(&board, "lead:immediate-wake") >= 3
    });
    wait_until_idle(&mut sup, 40);

    let detail = director.build_show(Some(&b.slug)).unwrap();
    assert_eq!(detail.build.turns_used, 4); // lead(1) + coder(1) + lead(director msg) + lead(specialist_done)
    let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
    let wakes = all_wakes_for_target(&board, "lead:immediate-wake");
    let reasons: Vec<&str> = wakes.iter().map(|(_, r, _)| r.as_str()).collect();
    assert_eq!(
        reasons,
        vec!["mention", "channel_activity", "specialist_done"]
    );
}

#[test]
fn silent_nonzero_exit_and_launch_failure_each_produce_single_specialist_done_wake() {
    // Subcase A: Specialist exits non-zero without posting.
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path().to_path_buf();

        write_config(
            &root,
            r#"
base_branch = "main-v2"
[director]
mode = "interactive"
[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 30
[verify]
commands = ["true"]
[roles.default]
runner = "sh:cat >/dev/null"
[roles.coder]
runner = "sh:cat >/dev/null; echo boom >&2; exit 42"
"#,
        );

        let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
        director.init(false).unwrap();
        let t = director
            .ticket_create("Nonzero exit test", "Spec", "ready", None)
            .unwrap();
        let b = director
            .build_start(&t.id, Some("nonzero-exit"), None)
            .unwrap();

        let cfg = Config::load(&root).unwrap();
        let mut sup = Supervisor::new(root.clone(), cfg);
        // Drain initial kickoff turn first.
        wait_until_idle(&mut sup, 40);

        // Queue failing coder directly.
        director
            .spawn_specialist("coder", "fail silently", None, Some(&b.slug), false)
            .unwrap();
        wait_until_idle(&mut sup, 60);

        let detail = director.build_show(Some(&b.slug)).unwrap();
        assert_eq!(detail.specialist_jobs.len(), 1);
        assert_eq!(detail.specialist_jobs[0].status, "failed");
        assert_eq!(detail.specialist_jobs[0].exit_code, Some(42));

        let msgs = director.msg_read("nonzero-exit", None, None, 50).unwrap();
        assert!(
            msgs.iter()
                .any(|m| m.author == "system" && m.body.contains("failed (exit 42)")),
            "expected fallback system failure message: {:?}",
            msgs
        );

        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        let wakes = all_wakes_for_target(&board, "lead:nonzero-exit");
        let reasons: Vec<&str> = wakes.iter().map(|(_, r, _)| r.as_str()).collect();
        assert_eq!(
            reasons,
            vec!["mention", "specialist_done"],
            "fallback system post must not double-wake lead: {:?}",
            wakes
        );
    }

    // Subcase B: Specialist runner fails to launch (missing executable).
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path().to_path_buf();

        write_config(
            &root,
            r#"
base_branch = "main-v2"
[director]
mode = "interactive"
[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 30
[verify]
commands = ["true"]
[roles.default]
runner = "sh:cat >/dev/null"
[roles.coder]
runner = "cmd:/nonexistent/autobuild-missing-runner-binary"
"#,
        );

        let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
        director.init(false).unwrap();
        let t = director
            .ticket_create("Launch error test", "Spec", "ready", None)
            .unwrap();
        let b = director
            .build_start(&t.id, Some("launch-err"), None)
            .unwrap();

        let cfg = Config::load(&root).unwrap();
        let mut sup = Supervisor::new(root.clone(), cfg);
        wait_until_idle(&mut sup, 40);

        director
            .spawn_specialist("coder", "fail to launch", None, Some(&b.slug), false)
            .unwrap();
        wait_until_idle(&mut sup, 60);

        let detail = director.build_show(Some(&b.slug)).unwrap();
        assert_eq!(detail.specialist_jobs.len(), 1);
        assert_eq!(detail.specialist_jobs[0].status, "failed");
        assert_eq!(detail.specialist_jobs[0].exit_code, Some(-1));

        let msgs = director.msg_read("launch-err", None, None, 50).unwrap();
        assert!(
            msgs.iter()
                .any(|m| m.author == "system" && m.body.contains("failed to launch")),
            "expected launch failure system message: {:?}",
            msgs
        );

        let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        let wakes = all_wakes_for_target(&board, "lead:launch-err");
        let reasons: Vec<&str> = wakes.iter().map(|(_, r, _)| r.as_str()).collect();
        assert_eq!(
            reasons,
            vec!["mention", "specialist_done"],
            "launch failure system post must not double-wake lead: {:?}",
            wakes
        );
    }
}

#[test]
fn reactive_director_advances_cursors_across_all_repo_channels_including_initially_quiet_ones() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let ab_bin = env!("CARGO_BIN_EXE_ab");

    let fake_runner = root.join("director-runner.sh");
    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
AB="{ab_bin}"
cat >/dev/null
if [ "$AB_ROLE" = "director" ]; then
  "$AB" msg post intake "Acknowledged intake ticket."
  "$AB" msg post general "Broadcast update in previously quiet general channel."
fi
"#
    );
    support::write_exec(&fake_runner, script);
    run_git(&root, &["add", "director-runner.sh"]);
    run_git(&root, &["commit", "-m", "add reactive director runner"]);

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "reactive"
runner = "cmd:{}"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 30

[verify]
commands = ["true"]

[roles.default]
runner = "cmd:{}"
"#,
            fake_runner.display(),
            fake_runner.display()
        ),
    );

    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    // Only #intake has an initial unread message; #general starts completely empty.
    user.msg_post("intake", "@director New ticket ready", None, &[])
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    wait_until_idle(&mut sup, 60);

    let board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
    assert_eq!(turn_runs_count_for_actor(&board, "director"), 1);

    let general_latest = board.latest_message_id("general").unwrap();
    let intake_latest = board.latest_message_id("intake").unwrap();
    assert!(general_latest > 0);
    assert!(intake_latest > 0);
    assert_eq!(
        board.get_cursor("director", "general").unwrap(),
        general_latest
    );
    assert_eq!(
        board.get_cursor("director", "intake").unwrap(),
        intake_latest
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let inbox = director.inbox(Some("director"), false).unwrap();
    assert!(inbox.unread.is_empty());
    assert!(inbox.pending_wakes.is_empty());
}

fn write_executable_script(path: &Path, body: &str) {
    support::write_exec(path, body);
}

fn list_turn_runs(board: &Board) -> Vec<(String, String, Option<String>, Option<i32>)> {
    let mut stmt = board
        .conn()
        .prepare("SELECT actor, runner, model, exit_code FROM turn_runs ORDER BY rowid ASC")
        .unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

struct BarrierCleanupGuard {
    files: Vec<PathBuf>,
}

impl Drop for BarrierCleanupGuard {
    fn drop(&mut self) {
        for p in &self.files {
            let _ = fs::write(p, "release\n");
        }
    }
}

struct ShutdownGuard {
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<anyhow::Result<()>>>,
}

impl ShutdownGuard {
    fn stop(mut self) -> anyhow::Result<()> {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            return handle.join().expect("supervisor thread panicked");
        }
        Ok(())
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F, desc: &str) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for: {desc}");
}

#[test]
fn supervisor_hot_reloads_config_recovers_from_invalid_and_extreme_values() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    let marker_log = root.join("marker-runs.log");
    let marker_script = root.join("marker-runner.sh");
    write_executable_script(
        &marker_script,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
cat >/dev/null
printf '%s|%s\n' "$AB_ACTOR" "$*" >> "{}"
"#,
            marker_log.display()
        ),
    );
    run_git(&root, &["add", "marker-runner.sh"]);
    run_git(&root, &["commit", "-m", "add marker runner"]);

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[director]
mode = "interactive"
runner = "sh:cat >/dev/null"
model = "dir-v1"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 20
turn_timeout_seconds = 60
poll_interval_ms = 50
lease_ttl_seconds = 300

[verify]
commands = ["true"]

[roles.default]
runner = "sh:cat >/dev/null"
model = "model-v1"
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Hot reload test", "Verify live reload", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("reload-demo"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);

    // Tick 1: initial build_created wake runs with model-v1.
    wait_until_idle(&mut sup, 60);
    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    let runs = list_turn_runs(&board);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].0, format!("lead:{}", build.slug));
    assert_eq!(runs[0].2.as_deref(), Some("model-v1"));
    assert_eq!(runs[0].3, Some(0));

    // Malformed TOML: supervisor keeps running with last good config (model-v1).
    fs::write(root.join(CONFIG_FILE), "director = [broken toml").unwrap();
    director
        .msg_post("reload-demo", "@lead ping during malformed toml", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let runs = list_turn_runs(&board);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].2.as_deref(), Some("model-v1"));
    assert_eq!(runs[1].3, Some(0));

    // Extreme out-of-range lease_ttl_seconds: rejected cleanly, no panic, lease acquisition succeeds.
    fs::write(
        root.join(CONFIG_FILE),
        r#"
base_branch = "main-v2"
[runtime]
lease_ttl_seconds = 9223372036854775807
"#,
    )
    .unwrap();
    director
        .msg_post("reload-demo", "@lead ping extreme ttl", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let runs = list_turn_runs(&board);
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[2].2.as_deref(), Some("model-v1"));
    assert_eq!(runs[2].3, Some(0));

    // Extreme out-of-range turn_timeout_seconds: rejected cleanly, no panic, lease acquisition succeeds.
    fs::write(
        root.join(CONFIG_FILE),
        r#"
base_branch = "main-v2"
[runtime]
turn_timeout_seconds = 9223372036854775807
"#,
    )
    .unwrap();
    director
        .msg_post("reload-demo", "@lead ping extreme timeout", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let runs = list_turn_runs(&board);
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[3].2.as_deref(), Some("model-v1"));
    assert_eq!(runs[3].3, Some(0));

    // Valid live update: new runner/model/args, reactive director mode, updated runtime knobs.
    fs::write(
        root.join(CONFIG_FILE),
        format!(
            r#"
base_branch = "main-v2"

[director]
mode = "reactive"
runner = "cmd:{script}"
model = "dir-v2"
args = ["--dir-flag"]

[runtime]
max_concurrent_turns = 4
default_turns_budget = 20
turn_timeout_seconds = 120
poll_interval_ms = 75
lease_ttl_seconds = 600

[verify]
commands = ["true"]

[roles.default]
runner = "cmd:{script}"
model = "model-v2"
args = ["--lead-flag"]
"#,
            script = marker_script.display()
        ),
    )
    .unwrap();

    director
        .msg_post("reload-demo", "@lead run with v2 config", None, &[])
        .unwrap();
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.msg_post("general", "@director wake reactive director", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 80);

    let runs = list_turn_runs(&board);
    assert_eq!(
        runs.len(),
        6,
        "expected 4 v1 runs + 1 v2 lead + 1 reactive director"
    );
    let v2_lead = runs
        .iter()
        .find(|r| r.0 == "lead:reload-demo" && r.2.as_deref() == Some("model-v2"))
        .expect("expected v2 lead turn run");
    assert_eq!(v2_lead.1, format!("cmd:{}", marker_script.display()));
    assert_eq!(v2_lead.3, Some(0));

    let reactive_dir = runs
        .iter()
        .find(|r| r.0 == "director")
        .expect("expected reactive director turn run");
    assert_eq!(reactive_dir.1, format!("cmd:{}", marker_script.display()));
    assert_eq!(reactive_dir.2.as_deref(), Some("dir-v2"));
    assert_eq!(reactive_dir.3, Some(0));

    let marker_contents = fs::read_to_string(&marker_log).unwrap();
    assert!(
        marker_contents.contains("lead:reload-demo|--lead-flag"),
        "marker log missing lead args: {marker_contents}"
    );
    assert!(
        marker_contents.contains("director|--dir-flag"),
        "marker log missing director args: {marker_contents}"
    );
    assert_eq!(sup.config.director.mode, DirectorMode::Reactive);
    assert_eq!(sup.config.runtime.max_concurrent_turns, 4);
    assert_eq!(sup.config.runtime.turn_timeout_seconds, 120);
    assert_eq!(sup.config.runtime.poll_interval_ms, 75);
    assert_eq!(sup.config.runtime.lease_ttl_seconds, 600);

    // Deleting autobuild.toml falls back cleanly to Config::default().
    fs::remove_file(root.join(CONFIG_FILE)).unwrap();
    sup.tick_once().unwrap();
    assert_eq!(sup.config, Config::default());
}

#[test]
fn supervisor_live_lease_ttl_respects_floor_and_hot_reload() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    let release_file = root.join("release.gate");
    let _guard = BarrierCleanupGuard {
        files: vec![release_file.clone()],
    };
    let barrier_script = root.join("barrier-runner.sh");
    write_executable_script(
        &barrier_script,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
cat >/dev/null
i=0
while [ ! -f "{gate}" ] && [ "$i" -lt 200 ]; do
  sleep 0.05
  i=$((i + 1))
done
"#,
            gate = release_file.display()
        ),
    );
    run_git(&root, &["add", "barrier-runner.sh"]);
    run_git(&root, &["commit", "-m", "add barrier runner"]);

    // Case 1: lease_ttl_seconds (30) < turn_timeout_seconds + 60 (180) -> floor 180s applies.
    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 120
poll_interval_ms = 50
lease_ttl_seconds = 30

[roles.default]
runner = "cmd:{}"
"#,
            barrier_script.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Lease TTL test", "Spec", "ready", None)
        .unwrap();
    director
        .build_start(&ticket.id, Some("lease-check"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    let launched = sup.tick_once().unwrap();
    assert_eq!(launched, 1);
    wait_until(
        Duration::from_secs(5),
        || sup.active_count() == 1,
        "lead worker active (case 1)",
    );

    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    let lease = board
        .get_active_lease("turn:lead:lease-check")
        .unwrap()
        .expect("expected active lead lease");
    let acquired = DateTime::parse_from_rfc3339(&lease.acquired_at).unwrap();
    let expires = DateTime::parse_from_rfc3339(&lease.expires_at).unwrap();
    assert_eq!((expires - acquired).num_seconds(), 180);

    // Release barrier and wait for idle.
    fs::write(&release_file, "go\n").unwrap();
    wait_until_idle(&mut sup, 80);
    fs::remove_file(&release_file).unwrap();

    // Case 2: hot-reload lease_ttl_seconds (900) > turn_timeout_seconds + 60 (180) -> 900s applies.
    fs::write(
        root.join(CONFIG_FILE),
        format!(
            r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 120
poll_interval_ms = 50
lease_ttl_seconds = 900

[roles.default]
runner = "cmd:{}"
"#,
            barrier_script.display()
        ),
    )
    .unwrap();
    director
        .msg_post("lease-check", "@lead second turn for 900s lease", None, &[])
        .unwrap();
    let launched = sup.tick_once().unwrap();
    assert_eq!(launched, 1);
    wait_until(
        Duration::from_secs(5),
        || sup.active_count() == 1,
        "lead worker active (case 2)",
    );

    let lease2 = board
        .get_active_lease("turn:lead:lease-check")
        .unwrap()
        .expect("expected active lead lease after reload");
    let acquired2 = DateTime::parse_from_rfc3339(&lease2.acquired_at).unwrap();
    let expires2 = DateTime::parse_from_rfc3339(&lease2.expires_at).unwrap();
    assert_eq!((expires2 - acquired2).num_seconds(), 900);

    fs::write(&release_file, "go\n").unwrap();
    wait_until_idle(&mut sup, 80);
}

#[test]
fn supervisor_live_concurrency_limit_gates_active_dispatch() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    let slot1_dir = root.join("slot1.lock");
    let release_1 = root.join("release_1.gate");
    let release_2 = root.join("release_2.gate");
    let _guard = BarrierCleanupGuard {
        files: vec![release_1.clone(), release_2.clone()],
    };

    let barrier_script = root.join("slot-barrier.sh");
    write_executable_script(
        &barrier_script,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
cat >/dev/null
if mkdir "{slot1}" 2>/dev/null; then
  gate="{rel1}"
else
  gate="{rel2}"
fi
i=0
while [ ! -f "$gate" ] && [ "$i" -lt 200 ]; do
  sleep 0.05
  i=$((i + 1))
done
"#,
            slot1 = slot1_dir.display(),
            rel1 = release_1.display(),
            rel2 = release_2.display()
        ),
    );
    run_git(&root, &["add", "slot-barrier.sh"]);
    run_git(&root, &["commit", "-m", "add slot barrier runner"]);

    let make_config = |max_concurrent: usize| {
        format!(
            r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = {max_concurrent}
default_turns_budget = 20
turn_timeout_seconds = 60
poll_interval_ms = 50

[roles.default]
runner = "sh:cat >/dev/null"

[roles.planner]
runner = "cmd:{}"
"#,
            barrier_script.display()
        )
    };

    write_config(&root, &make_config(2));

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Concurrency cap test", "Spec", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("conc-cap"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    // Drain initial build_created lead wake cleanly before testing specialist concurrency.
    wait_until_idle(&mut sup, 60);

    // Queue 3 read-only planner jobs (using force=true to allow overlapping same-role jobs).
    let lead = support::service_for_repo(
        root.clone(),
        "lead:conc-cap".into(),
        Some("conc-cap".into()),
    )
    .unwrap();
    for i in 1..=3 {
        lead.spawn_specialist(
            "planner",
            &format!("task {i}"),
            None,
            Some(&build.slug),
            true,
        )
        .unwrap();
    }

    // Tick 1 (cap = 2): launches 2, job 3 stays queued.
    assert_eq!(sup.tick_once().unwrap(), 2);
    assert_eq!(sup.active_count(), 2);

    // Lower cap to 1 while both workers are active: Tick 2 launches 0 and keeps active workers alive.
    fs::write(root.join(CONFIG_FILE), make_config(1)).unwrap();
    assert_eq!(sup.tick_once().unwrap(), 0);
    assert_eq!(sup.config.runtime.max_concurrent_turns, 1);
    assert_eq!(sup.active_count(), 2);

    // Release slot 1 and wait until active_count drops to 1.
    fs::write(&release_1, "go\n").unwrap();
    wait_until(
        Duration::from_secs(5),
        || sup.active_count() == 1,
        "slot 1 worker to exit",
    );

    // Tick 3 (cap = 1, 1 specialist running): the lowered cap still blocks job 3. The Lead's
    // `specialist_done` wake is a coordinator turn and dispatches regardless (ADR 016 §1).
    sup.tick_once().unwrap();
    assert_eq!(sup.active_specialist_count(), 1);
    let queued = |d: &autobuild::service::BuildDetailResponse| {
        d.specialist_jobs
            .iter()
            .filter(|j| j.status == "queued")
            .count()
    };
    assert_eq!(queued(&director.build_show(Some(&build.slug)).unwrap()), 1);
    wait_until(
        Duration::from_secs(5),
        || sup.active_count() == 1,
        "lead turn to exit",
    );

    // Raise cap back to 2: Tick 4 immediately launches job 3.
    fs::write(root.join(CONFIG_FILE), make_config(2)).unwrap();
    assert_eq!(sup.tick_once().unwrap(), 1);
    assert_eq!(sup.active_specialist_count(), 2);
    assert_eq!(queued(&director.build_show(Some(&build.slug)).unwrap()), 0);

    // Release remaining workers and wait until idle; verify all 3 planner jobs completed.
    fs::write(&release_2, "go\n").unwrap();
    wait_until_idle(&mut sup, 80);

    let detail = director.build_show(Some(&build.slug)).unwrap();
    assert_eq!(detail.specialist_jobs.len(), 3);
    assert!(
        detail
            .specialist_jobs
            .iter()
            .all(|j| j.status == "completed"),
        "expected all 3 planner jobs completed: {:?}",
        detail.specialist_jobs
    );
}

#[test]
fn supervisor_run_until_shutdown_applies_live_config_reload() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[director]
mode = "interactive"
runner = "sh:cat >/dev/null"
model = "dir-initial"

[runtime]
max_concurrent_turns = 2
turn_timeout_seconds = 60
poll_interval_ms = 50
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_bg = Arc::clone(&shutdown);
    let handle = thread::spawn(move || sup.run_until_shutdown(shutdown_bg));
    let guard = ShutdownGuard {
        shutdown,
        handle: Some(handle),
    };

    // Post a wake for @director while interactive mode is active; should remain pending.
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.msg_post("general", "@director please check inbox", None, &[])
        .unwrap();
    thread::sleep(Duration::from_millis(200));

    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    assert!(
        list_turn_runs(&board).is_empty(),
        "director turn must not dispatch while mode=interactive"
    );

    // Live-edit autobuild.toml to reactive mode + new model + poll_interval_ms = 60.
    fs::write(
        root.join(CONFIG_FILE),
        r#"
base_branch = "main-v2"

[director]
mode = "reactive"
runner = "sh:cat >/dev/null"
model = "dir-reloaded"

[runtime]
max_concurrent_turns = 2
turn_timeout_seconds = 60
poll_interval_ms = 60
"#,
    )
    .unwrap();

    wait_until(
        Duration::from_secs(5),
        || {
            list_turn_runs(&board).iter().any(|r| {
                r.0 == "director" && r.2.as_deref() == Some("dir-reloaded") && r.3 == Some(0)
            })
        },
        "reactive director turn to finish after live config reload",
    );

    guard.stop().unwrap();
}

#[test]
fn code_quoted_and_fenced_mentions_create_zero_wakes() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"
[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Code-quoted mentions", "Spec", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("mention-guard"), None)
        .unwrap();
    let build_ch = build.slug.to_string();
    let lead_actor = format!("lead:{}", build.slug);

    // Drain initial kickoff wakes so subsequent assertions observe only new wakes.
    let mut board = Board::open_and_init(&board_db_path(&root)).unwrap();
    let initial_ids: Vec<i64> = board
        .list_pending_wakes(None)
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    board.complete_wakes(&initial_ids).unwrap();

    // Self-authored `#<slug>` fixture: lead posting to its own build channel triggers
    // neither channel_activity wakes for lead nor default wakes for director.
    let lead =
        support::service_for_repo(root.clone(), lead_actor.clone(), Some(build.slug.clone()))
            .unwrap();

    let quoted_posts = [
        "Inline single ticks: `@director` and `@lead:other`.",
        "Multi-backtick spans: ``@director`` and ```@lead:other```.",
        "Backtick fence:\n```rust\n// @director @lead:other\n```\nDone.",
        "Tilde fence:\n~~~bash\necho @director @lead:other\n~~~\nDone.",
        "- ~~~text\n  @director @lead:other\n  ~~~\nDone.",
        "- ```rust\n  // @director @lead:other\n  ```\nDone.",
        "1. ~~~text\n   @director @lead:other\n   ~~~\nDone.",
        "1) ```bash\n   echo @director @lead:other\n   ```\nDone.",
        "   ~~~text\n    ~~~\n@director @lead:other\n~~~\nDone.",
        "   ```rust\n    ```\n@director @lead:other\n```\nDone.",
        ">    ~~~text\n>     ~~~\n> @director @lead:other\n> ~~~\nDone.",
        "- intro\n     ~~~text\n      ~~~\n  @director @lead:other\n     ~~~\nDone.",
        r"Even-parity backslash code spans: \\` @director ` and \\\\`` @lead:other ``.",
    ];
    for body in quoted_posts {
        let msg = lead.msg_post(&build_ch, body, None, &[]).unwrap();
        assert!(
            msg.mentions.is_empty(),
            "expected no mentions for `{body}`, got {:?}",
            msg.mentions
        );
    }
    assert!(
        board.list_pending_wakes(None).unwrap().is_empty(),
        "code-quoted, fenced, list-item-fenced, indented-opener pseudo-closer, and even-parity backslash code spans must create zero wakes"
    );

    // List-item-opened fences, indented openers with 4-space pseudo-closers, and list-continuation
    // fences mentioning coordinators followed by a non-coordinator prose mention must ignore the
    // code-block mentions, preserve the following prose mention, and create zero coordinator wakes.
    for body in [
        "- ~~~text\n  @director\n  ~~~\n@user",
        "1. ```text\n   @director\n   ```\n@user",
        "   ~~~text\n    ~~~\n@director\n~~~\n@user",
        "  ```rust\n    ```\n@director\n  ```\n@user",
        "- intro\n  ~~~text\n  @director\n@user",
        "1. intro\n\n   ```rust\n   @director\n2. @user",
        "> - intro\n>   ~~~text\n>   @director\n> @user",
    ] {
        let msg = lead.msg_post(&build_ch, body, None, &[]).unwrap();
        assert_eq!(
            msg.mentions,
            vec!["user".to_string()],
            "fenced block should hide inner @director and keep trailing @user for `{body}`"
        );
    }
    assert!(
        board.list_pending_wakes(None).unwrap().is_empty(),
        "fenced block regressions must create zero spurious coordinator wakes"
    );

    // Odd-parity contrast check (1 and 3 preceding backslashes): backtick opener IS escaped,
    // so `@director` is prose and creates a `mention` wake for `director` (and none for lead).
    for body in [r"\` @director `", r"\\\` @director `"] {
        let msg = lead.msg_post(&build_ch, body, None, &[]).unwrap();
        assert_eq!(
            msg.mentions,
            vec!["director".to_string()],
            "odd-parity backslash should escape backtick opener for `{body}`"
        );
    }
    let dir_wakes = board.list_pending_wakes(Some("director")).unwrap();
    assert_eq!(dir_wakes.len(), 2);
    assert!(dir_wakes.iter().all(|w| w.reason == "mention"));
    assert!(
        board
            .list_pending_wakes(Some(&lead_actor))
            .unwrap()
            .is_empty()
    );
    let clear_ids: Vec<i64> = dir_wakes.iter().map(|w| w.id).collect();
    board.complete_wakes(&clear_ids).unwrap();

    // Director posting code-quoted and fenced `@lead:<slug>` in `#merges` creates zero lead wakes.
    let merges_quoted = format!(
        "Note `@lead:{}` and:\n```\n@lead:{}\n```\n~~~\n@lead:{}\n~~~",
        build.slug, build.slug, build.slug
    );
    let merges_msg = director
        .msg_post("merges", &merges_quoted, None, &[])
        .unwrap();
    assert!(merges_msg.mentions.is_empty());
    assert!(
        board
            .list_pending_wakes(Some(&lead_actor))
            .unwrap()
            .is_empty()
    );

    // Normal prose mentions in the same setup still enqueue wakes as expected.
    let prose_lead = director
        .msg_post(
            "merges",
            &format!("@lead:{} please rebase", build.slug),
            None,
            &[],
        )
        .unwrap();
    assert_eq!(prose_lead.mentions, vec![lead_actor.clone()]);
    let lead_wakes = board.list_pending_wakes(Some(&lead_actor)).unwrap();
    assert_eq!(lead_wakes.len(), 1);
    assert_eq!(lead_wakes[0].reason, "mention");
    assert_eq!(lead_wakes[0].message_id, Some(prose_lead.id));

    let prose_dir = lead
        .msg_post(&build_ch, "@director ready for review", None, &[])
        .unwrap();
    assert_eq!(prose_dir.mentions, vec!["director".to_string()]);
    let dir_wakes = board.list_pending_wakes(Some("director")).unwrap();
    assert_eq!(dir_wakes.len(), 1);
    assert_eq!(dir_wakes[0].reason, "mention");
    assert_eq!(dir_wakes[0].message_id, Some(prose_dir.id));
}

#[test]
fn cross_channel_merges_mention_delivers_message_to_lead_prompt() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let capture_dir = root.join(".autobuild-capture");
    fs::create_dir_all(&capture_dir).unwrap();

    let capture_script = root.join("capture-lead.sh");
    write_executable_script(
        &capture_script,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
DIR="{dir}"
shopt -s nullglob
files=("$DIR"/turn-*.txt)
N=$(( ${{#files[@]}} + 1 ))
cat > "$DIR/turn-${{N}}.txt"
"#,
            dir = capture_dir.display()
        ),
    );
    run_git(&root, &["add", "capture-lead.sh"]);
    run_git(&root, &["commit", "-m", "add capture runner"]);

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 60
poll_interval_ms = 50

[verify]
commands = ["true"]

[roles.default]
runner = "cmd:{}"
"#,
            capture_script.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Cross-channel lead test", "Spec", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("merges-wake"), None)
        .unwrap();
    let lead_actor = format!("lead:{}", build.slug);
    let build_ch = build.slug.to_string();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);

    // Drain kickoff Turn 1.
    wait_until_idle(&mut sup, 60);
    let turn1 = fs::read_to_string(capture_dir.join("turn-1.txt")).unwrap();
    assert!(!turn1.contains("## Cross-Channel Mentions / Directives"));

    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    let before_merges_cursor = board.get_cursor(&lead_actor, "merges").unwrap();

    // Post rebase directive to #merges while #merges-wake remains completely quiet.
    let directive_body =
        format!("@{lead_actor} rebase onto main-v2 and re-run ab verify (token-42)");
    let merges_msg = director
        .msg_post("merges", &directive_body, None, &[])
        .unwrap();

    // Turn 2 runs and receives the cross-channel directive.
    wait_until_idle(&mut sup, 60);
    let turn2 = fs::read_to_string(capture_dir.join("turn-2.txt")).unwrap();
    assert!(turn2.contains("## Cross-Channel Mentions / Directives"));
    assert!(turn2.contains(&format!("[#{}] #merges `director`", merges_msg.id)));
    assert!(turn2.contains(&directive_body));
    assert!(
        board
            .list_pending_wakes(Some(&lead_actor))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        board.get_cursor(&lead_actor, "merges").unwrap(),
        before_merges_cursor,
        "external-channel cursor on #merges must remain unchanged"
    );

    // Follow-up normal message in #<slug> triggers Turn 3 without repeating old #merges directive.
    director
        .msg_post(&build_ch, "@lead status check in build channel", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let turn3 = fs::read_to_string(capture_dir.join("turn-3.txt")).unwrap();
    assert!(turn3.contains("status check in build channel"));
    assert!(!turn3.contains("## Cross-Channel Mentions / Directives"));
    assert!(!turn3.contains("token-42"));
}

#[test]
fn cross_channel_in_flight_directive_retires_only_claimed_wakes_and_preserves_cursors() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let capture_dir = root.join(".autobuild-capture");
    fs::create_dir_all(&capture_dir).unwrap();

    let arm_file = root.join("arm.gate");
    let lock_dir = root.join("turn1.lock");
    let started_file = root.join("turn1.started");
    let release_file = root.join("turn1.release");
    // Declared after `tmp` so Drop releases the barrier before TempDir cleanup if an assert fails.
    let _guard = BarrierCleanupGuard {
        files: vec![release_file.clone()],
    };

    let runner_script = root.join("in-flight-runner.sh");
    write_executable_script(
        &runner_script,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
DIR="{dir}"
shopt -s nullglob
files=("$DIR"/turn-*.txt)
N=$(( ${{#files[@]}} + 1 ))
cat > "$DIR/turn-${{N}}.txt"
if [ -f "{arm}" ] && mkdir "{lock}" 2>/dev/null; then
  touch "{started}"
  i=0
  while [ ! -f "{release}" ] && [ "$i" -lt 200 ]; do
    sleep 0.05
    i=$((i + 1))
  done
fi
"#,
            dir = capture_dir.display(),
            arm = arm_file.display(),
            lock = lock_dir.display(),
            started = started_file.display(),
            release = release_file.display(),
        ),
    );
    run_git(&root, &["add", "in-flight-runner.sh"]);
    run_git(&root, &["commit", "-m", "add in-flight runner"]);

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 60
poll_interval_ms = 50

[verify]
commands = ["true"]

[roles.default]
runner = "cmd:{}"
"#,
            runner_script.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("In-flight directive test", "Spec", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("in-flight"), None)
        .unwrap();
    let lead_actor = format!("lead:{}", build.slug);

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);

    // Drain kickoff turn (turn-1.txt) before arming the barrier.
    wait_until_idle(&mut sup, 60);
    assert!(capture_dir.join("turn-1.txt").exists());

    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    let before_merges_cursor = board.get_cursor(&lead_actor, "merges").unwrap();

    // Arm barrier for Directive 1 turn and post Directive 1.
    fs::write(&arm_file, "arm\n").unwrap();
    let dir1_body = format!("@{lead_actor} DIRECTIVE-ONE-ALPHA");
    director.msg_post("merges", &dir1_body, None, &[]).unwrap();
    let wakes_after_1 = board.list_pending_wakes(Some(&lead_actor)).unwrap();
    assert_eq!(wakes_after_1.len(), 1);
    let wake1_id = wakes_after_1[0].id;

    // Launch Directive 1 turn and wait (bounded deadline) until the fake runner is active inside it.
    assert_eq!(sup.tick_once().unwrap(), 1);
    wait_until(
        Duration::from_secs(5),
        || started_file.exists(),
        "directive turn 1 sentinel file",
    );

    // While Turn 1 is actively running, post Directive 2.
    let dir2_body = format!("@{lead_actor} DIRECTIVE-TWO-BETA");
    director.msg_post("merges", &dir2_body, None, &[]).unwrap();
    let pending_while_running = board.list_pending_wakes(Some(&lead_actor)).unwrap();
    assert_eq!(pending_while_running.len(), 1);
    let wake2_id = pending_while_running[0].id;
    assert_ne!(wake2_id, wake1_id);

    // Supervisor must not launch a second concurrent turn while the turn lease is held.
    assert_eq!(sup.tick_once().unwrap(), 0);
    assert_eq!(
        board.list_pending_wakes(Some(&lead_actor)).unwrap().len(),
        1
    );

    // Release Turn 1 and wait (bounded deadline) for Turn 1 worker to finish BEFORE ticking again.
    fs::write(&release_file, "go\n").unwrap();
    wait_until(
        Duration::from_secs(5),
        || sup.active_count() == 0,
        "directive turn 1 worker to exit",
    );

    let all_after_t1 = all_wakes_for_target(&board, &lead_actor);
    let status_of = |id: i64| -> String {
        all_after_t1
            .iter()
            .find(|(wid, _, _)| *wid == id)
            .map(|(_, _, st)| st.clone())
            .expect("wake id present")
    };
    assert_eq!(status_of(wake1_id), "done", "Wake 1 must be retired");
    assert_eq!(
        status_of(wake2_id),
        "pending",
        "Wake 2 posted in-flight must remain pending"
    );

    let prompt_dir1 = fs::read_to_string(capture_dir.join("turn-2.txt")).unwrap();
    assert!(prompt_dir1.contains("## Cross-Channel Mentions / Directives"));
    assert!(prompt_dir1.contains("DIRECTIVE-ONE-ALPHA"));
    assert!(!prompt_dir1.contains("DIRECTIVE-TWO-BETA"));
    assert_eq!(
        board.get_cursor(&lead_actor, "merges").unwrap(),
        before_merges_cursor
    );

    // Now run supervisor until idle so Turn 2 delivers Directive 2.
    wait_until_idle(&mut sup, 60);
    let prompt_dir2 = fs::read_to_string(capture_dir.join("turn-3.txt")).unwrap();
    assert!(prompt_dir2.contains("## Cross-Channel Mentions / Directives"));
    assert!(prompt_dir2.contains("DIRECTIVE-TWO-BETA"));
    assert!(!prompt_dir2.contains("DIRECTIVE-ONE-ALPHA"));

    let all_after_t2 = all_wakes_for_target(&board, &lead_actor);
    assert_eq!(
        all_after_t2
            .iter()
            .find(|(wid, _, _)| *wid == wake2_id)
            .map(|(_, _, st)| st.as_str()),
        Some("done")
    );
    assert!(
        board
            .list_pending_wakes(Some(&lead_actor))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        board.get_cursor(&lead_actor, "merges").unwrap(),
        before_merges_cursor
    );
}

#[test]
fn cross_channel_build_mention_delivers_to_reactive_director_and_inbox() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let capture_dir = root.join(".autobuild-capture");
    fs::create_dir_all(&capture_dir).unwrap();

    let dir_script = root.join("capture-director.sh");
    write_executable_script(
        &dir_script,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
DIR="{dir}"
shopt -s nullglob
files=("$DIR"/dir-*.txt)
N=$(( ${{#files[@]}} + 1 ))
cat > "$DIR/dir-${{N}}.txt"
"#,
            dir = capture_dir.display()
        ),
    );
    run_git(&root, &["add", "capture-director.sh"]);
    run_git(&root, &["commit", "-m", "add director capture runner"]);

    let make_config = |mode: &str| {
        format!(
            r#"
base_branch = "main-v2"

[director]
mode = "{mode}"
runner = "cmd:{dir_script}"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 60
poll_interval_ms = 50

[verify]
commands = ["true"]

[roles.default]
runner = "sh:cat >/dev/null"
"#,
            dir_script = dir_script.display()
        )
    };

    write_config(&root, &make_config("interactive"));

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Director cross-channel test", "Spec", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("dir-wake"), None)
        .unwrap();
    let build_ch = build.slug.to_string();
    let lead_actor = format!("lead:{}", build.slug);
    let lead =
        support::service_for_repo(root.clone(), lead_actor.clone(), Some(build.slug.clone()))
            .unwrap();

    // Acknowledge any initial repo-channel activity (e.g., #intake ticket ready notice) so
    // repo channels are completely quiet when testing cross-channel #<slug> mentions.
    let _ = director.inbox(Some("director"), true).unwrap();

    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    let before_build_cursor = board.get_cursor("director", &build_ch).unwrap();

    // Subcase A: interactive `ab inbox` surfaces non-repo wake messages and clears on --ack
    // without advancing director's external-channel cursor.
    let inbox_msg = lead
        .msg_post(
            &build_ch,
            "@director please check build-channel escalation A",
            None,
            &[],
        )
        .unwrap();

    let peek = director.inbox(Some("director"), false).unwrap();
    assert_eq!(peek.pending_wakes.len(), 1);
    assert!(
        peek.unread.iter().any(|ch| {
            ch.channel_id == build_ch
                && ch
                    .messages
                    .iter()
                    .any(|m| m.id == inbox_msg.id && m.body.contains("build-channel escalation A"))
        }),
        "expected #{build_ch} message in director inbox: {peek:?}"
    );

    let acked = director.inbox(Some("director"), true).unwrap();
    assert_eq!(acked.pending_wakes.len(), 1);
    assert!(
        acked
            .unread
            .iter()
            .any(|ch| ch.channel_id == build_ch && ch.messages.len() == 1)
    );

    let after_ack = director.inbox(Some("director"), false).unwrap();
    assert!(after_ack.unread.is_empty());
    assert!(after_ack.pending_wakes.is_empty());
    assert_eq!(
        board.get_cursor("director", &build_ch).unwrap(),
        before_build_cursor,
        "ab inbox --ack must not advance non-repo actor_cursors"
    );

    // Subcase B: reactive Director wakes on non-repo `@director` mention and receives the
    // message under `## Cross-Channel Mentions / Directives` without advancing non-repo cursors.
    fs::write(root.join(CONFIG_FILE), make_config("reactive")).unwrap();
    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    // Drain initial lead kickoff turn first so only the reactive director turn runs next.
    wait_until_idle(&mut sup, 60);
    assert!(!capture_dir.join("dir-1.txt").exists());

    let reactive_body = "@director need reactive guidance in build channel B";
    let reactive_msg = lead.msg_post(&build_ch, reactive_body, None, &[]).unwrap();

    wait_until_idle(&mut sup, 60);
    let captured = fs::read_to_string(capture_dir.join("dir-1.txt")).unwrap();
    assert!(captured.contains("## Cross-Channel Mentions / Directives"));
    assert!(captured.contains(&format!(
        "[#{}] #{build_ch} `{lead_actor}`",
        reactive_msg.id
    )));
    assert!(captured.contains(reactive_body));
    assert!(
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        board.get_cursor("director", &build_ch).unwrap(),
        before_build_cursor,
        "reactive director dispatch must not mutate non-repo actor_cursors"
    );
}

#[test]
fn integration_branch_end_to_end_child_merges_parent_wakes_guard_and_final_merge() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    // 1. Start parent integration branch build, commit an initial scaffold, verify cleanly, and mark ready_to_merge.
    let t_parent = director
        .ticket_create("Parent epic", "Integration branch parent", "ready", None)
        .unwrap();
    let parent = director
        .build_start(&t_parent.id, Some("parent"), None)
        .unwrap();
    let parent_wt = PathBuf::from(parent.worktree_path.as_deref().unwrap());
    fs::write(parent_wt.join("epic.txt"), "parent scaffold\n").unwrap();
    run_git(&parent_wt, &["add", "epic.txt"]);
    run_git(&parent_wt, &["commit", "-m", "parent scaffold"]);
    let initial_parent_verify = director.verify_build(Some("parent")).unwrap();
    assert!(initial_parent_verify.clean && initial_parent_verify.passed);
    director
        .build_update(
            Some("parent"),
            Some("ready_to_merge"),
            Some("merging"),
            Some("Verified initial parent"),
            None,
        )
        .unwrap();

    // 2. Start 2 child builds targeting `ab/parent`.
    let t_c1 = director
        .ticket_create("Child 1", "Add part 1", "ready", parent.branch.as_deref())
        .unwrap();
    let t_c2 = director
        .ticket_create("Child 2", "Add part 2", "ready", parent.branch.as_deref())
        .unwrap();
    let child1 = director
        .build_start(&t_c1.id, Some("child-1"), parent.branch.as_deref())
        .unwrap();
    let child2 = director
        .build_start(&t_c2.id, Some("child-2"), parent.branch.as_deref())
        .unwrap();

    // Drain prior pending wakes for lead:parent so we assert specifically on the child-1 landing wake.
    let mut board = Board::open_and_init(&board_db_path(&root)).unwrap();
    let prior_wakes: Vec<i64> = board
        .list_pending_wakes(Some("lead:parent"))
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    board.complete_wakes(&prior_wakes).unwrap();

    // 3. Commit + verify + merge child-1 into ab/parent while parent worktree exists.
    let c1_wt = Path::new(child1.worktree_path.as_deref().unwrap());
    fs::write(c1_wt.join("part1.txt"), "child 1 feature\n").unwrap();
    run_git(c1_wt, &["add", "part1.txt"]);
    run_git(c1_wt, &["commit", "-m", "add part1"]);
    let c1_receipt = director.verify_build(Some("child-1")).unwrap();
    assert!(c1_receipt.clean && c1_receipt.passed);

    let c1_merge = director.merge_approve("child-1", None, false).unwrap();
    assert_eq!(c1_merge.build.status, "merged");
    assert_eq!(c1_merge.parent_build_slug.as_deref(), Some("parent"));
    assert!(c1_merge.parent_verify_invalidated);
    assert_eq!(c1_merge.parent_update_error, None);
    assert!(!c1_wt.exists(), "child-1 worktree should be cleaned up");
    assert!(
        parent_wt.exists(),
        "parent worktree must remain intact after child merge"
    );
    assert_eq!(
        git::head_sha(&parent_wt).unwrap(),
        c1_merge.merged_sha.clone().unwrap(),
        "parent worktree HEAD must match merged SHA"
    );
    assert_eq!(
        fs::read_to_string(parent_wt.join("part1.txt")).unwrap(),
        "child 1 feature\n"
    );

    // Parent build record updated: head_sha synced, verify invalidated, status reverted from ready_to_merge -> active.
    let parent_after_c1 = director.build_show(Some("parent")).unwrap().build;
    assert_eq!(
        parent_after_c1.head_sha.as_deref(),
        c1_merge.merged_sha.as_deref()
    );
    assert_eq!(parent_after_c1.verify_status.as_deref().unwrap(), "none");
    assert_eq!(parent_after_c1.verify_sha, None);
    assert_eq!(parent_after_c1.verify_receipt_id, None);
    assert_eq!(parent_after_c1.status, "active");

    // `#parent` received landing notification mentioning `@lead:parent`, `child-1`, short SHA, and `1/2`.
    let parent_msgs = director.msg_read("parent", None, None, 50).unwrap();
    let c1_sha = c1_merge.merged_sha.as_deref().unwrap();
    let short_sha = &c1_sha[..10];
    let landing_msg = parent_msgs
        .iter()
        .find(|m| {
            m.body.contains("@lead:parent")
                && m.body.contains("child-1")
                && m.body.contains(short_sha)
                && m.body.contains("1/2")
        })
        .expect("expected child-1 landing message in #parent");
    assert!(
        landing_msg.body.contains("stale"),
        "landing notice should warn about stale verification/in-flight runs"
    );

    // `lead:parent` has a pending wake pointing at the landing message.
    let parent_wakes = board.list_pending_wakes(Some("lead:parent")).unwrap();
    assert!(
        parent_wakes
            .iter()
            .any(|w| w.message_id == Some(landing_msg.id) && w.reason == "mention"),
        "expected pending mention wake for lead:parent, got: {parent_wakes:?}"
    );
    assert!(board.get_active_lease("merge:ab/parent").unwrap().is_none());
    assert!(
        board
            .get_active_lease("worktree-write:parent")
            .unwrap()
            .is_none()
    );

    // 4. Attempting `ab merge approve parent` while child-2 is still active fails listing child-2
    //    (even though parent's verify_status is now `none`, because the active-children guard runs first).
    let guard_err = director.merge_approve("parent", None, false).unwrap_err();
    let guard_msg = guard_err.to_string();
    assert!(
        guard_msg.contains("child-2") && guard_msg.contains("--allow-active-children"),
        "expected active-children guard listing child-2, got: {guard_msg}"
    );

    // 5. Commit + verify + merge child-2 into ab/parent.
    let c2_wt = Path::new(child2.worktree_path.as_deref().unwrap());
    fs::write(c2_wt.join("part2.txt"), "child 2 feature\n").unwrap();
    run_git(c2_wt, &["add", "part2.txt"]);
    run_git(c2_wt, &["commit", "-m", "add part2"]);
    director.verify_build(Some("child-2")).unwrap();

    let c2_merge = director.merge_approve("child-2", None, false).unwrap();
    assert_eq!(c2_merge.build.status, "merged");
    assert_eq!(c2_merge.parent_build_slug.as_deref(), Some("parent"));
    assert_eq!(c2_merge.parent_update_error, None);
    assert_eq!(
        git::head_sha(&parent_wt).unwrap(),
        c2_merge.merged_sha.clone().unwrap()
    );

    let parent_msgs_after_c2 = director.msg_read("parent", None, None, 50).unwrap();
    assert!(
        parent_msgs_after_c2.iter().any(|m| {
            m.body.contains("@lead:parent") && m.body.contains("child-2") && m.body.contains("2/2")
        }),
        "expected 2/2 landing message in #parent"
    );

    // 6. Parent still cannot merge before re-verifying the integrated HEAD.
    let unverified_err = director.merge_approve("parent", None, false).unwrap_err();
    assert!(
        unverified_err
            .to_string()
            .contains("no clean passing Verify Receipt"),
        "expected verify receipt failure before parent re-verify, got: {unverified_err}"
    );

    // 7. Re-verify parent and land cleanly onto main-v2.
    let parent_reverify = director.verify_build(Some("parent")).unwrap();
    assert!(parent_reverify.clean && parent_reverify.passed);

    let parent_merge = director.merge_approve("parent", None, false).unwrap();
    assert_eq!(parent_merge.build.status, "merged");
    assert_eq!(parent_merge.target_branch, "main-v2");
    assert_eq!(
        fs::read_to_string(root.join("epic.txt")).unwrap(),
        "parent scaffold\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("part1.txt")).unwrap(),
        "child 1 feature\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("part2.txt")).unwrap(),
        "child 2 feature\n"
    );
    assert!(!parent_wt.exists());
}

#[test]
fn integration_branch_aborting_remaining_child_unblocks_parent_merge_and_override_flag() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    // Subcase A: Aborting child-2 unblocks parent merge without `--allow-active-children`.
    let t_p = director
        .ticket_create("Parent A", "Epic A", "ready", None)
        .unwrap();
    let parent_a = director
        .build_start(&t_p.id, Some("parent-a"), None)
        .unwrap();
    let t_c1 = director
        .ticket_create("Child A1", "Part 1", "ready", parent_a.branch.as_deref())
        .unwrap();
    let t_c2 = director
        .ticket_create("Child A2", "Part 2", "ready", parent_a.branch.as_deref())
        .unwrap();
    let c1 = director
        .build_start(&t_c1.id, Some("child-a1"), parent_a.branch.as_deref())
        .unwrap();
    let _c2 = director
        .build_start(&t_c2.id, Some("child-a2"), parent_a.branch.as_deref())
        .unwrap();

    let c1_wt = Path::new(c1.worktree_path.as_deref().unwrap());
    fs::write(c1_wt.join("a1.txt"), "part a1\n").unwrap();
    run_git(c1_wt, &["add", "a1.txt"]);
    run_git(c1_wt, &["commit", "-m", "add a1"]);
    director.verify_build(Some("child-a1")).unwrap();
    director.merge_approve("child-a1", None, false).unwrap();

    // Parent blocked while child-a2 is active.
    let err = director.merge_approve("parent-a", None, false).unwrap_err();
    assert!(err.to_string().contains("child-a2"));

    // Abort child-a2 -> trying to merge an aborted build fails clearly; parent-a is unblocked once re-verified.
    director
        .build_abort("child-a2", Some("dropped from scope"))
        .unwrap();
    let aborted_merge_err = director.merge_approve("child-a2", None, false).unwrap_err();
    assert!(aborted_merge_err.to_string().contains("aborted"));

    director.verify_build(Some("parent-a")).unwrap();
    let merged_a = director.merge_approve("parent-a", None, false).unwrap();
    assert_eq!(merged_a.build.status, "merged");
    assert_eq!(
        fs::read_to_string(root.join("a1.txt")).unwrap(),
        "part a1\n"
    );

    // Subcase B: `--allow-active-children` explicitly overrides the guard and logs it to `#merges`.
    let t_pb = director
        .ticket_create("Parent B", "Epic B", "ready", None)
        .unwrap();
    let parent_b = director
        .build_start(&t_pb.id, Some("parent-b"), None)
        .unwrap();
    let t_cb = director
        .ticket_create(
            "Child B1",
            "Still open",
            "ready",
            parent_b.branch.as_deref(),
        )
        .unwrap();
    let _cb = director
        .build_start(&t_cb.id, Some("child-b1"), parent_b.branch.as_deref())
        .unwrap();

    let pb_wt = Path::new(parent_b.worktree_path.as_deref().unwrap());
    fs::write(pb_wt.join("b.txt"), "parent b work\n").unwrap();
    run_git(pb_wt, &["add", "b.txt"]);
    run_git(pb_wt, &["commit", "-m", "parent b"]);
    director.verify_build(Some("parent-b")).unwrap();

    assert!(director.merge_approve("parent-b", None, false).is_err());
    let merged_b = director.merge_approve("parent-b", None, true).unwrap();
    assert_eq!(merged_b.build.status, "merged");
    let merges = director.msg_read("merges", None, None, 50).unwrap();
    assert!(
        merges.iter().any(|m| {
            m.body.contains("parent-b")
                && m.body.contains("--allow-active-children")
                && m.body.contains("child-b1")
        }),
        "expected --allow-active-children override audit message in #merges"
    );
}

#[test]
fn integration_branch_conflicting_and_dirty_parent_worktree_handling() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let t_parent = director
        .ticket_create("Parent", "Integration parent", "ready", None)
        .unwrap();
    let parent = director
        .build_start(&t_parent.id, Some("parent"), None)
        .unwrap();
    let parent_wt = PathBuf::from(parent.worktree_path.as_deref().unwrap());

    let t_c1 = director
        .ticket_create(
            "Child 1",
            "Edit README A",
            "ready",
            parent.branch.as_deref(),
        )
        .unwrap();
    let t_c2 = director
        .ticket_create(
            "Child 2",
            "Edit README B",
            "ready",
            parent.branch.as_deref(),
        )
        .unwrap();
    let c1 = director
        .build_start(&t_c1.id, Some("child-1"), parent.branch.as_deref())
        .unwrap();
    let c2 = director
        .build_start(&t_c2.id, Some("child-2"), parent.branch.as_deref())
        .unwrap();

    // Commit + verify child-1 and child-2 editing the same file differently.
    let c1_wt = Path::new(c1.worktree_path.as_deref().unwrap());
    fs::write(c1_wt.join("README.md"), "# Test Repo\nChild 1 line\n").unwrap();
    run_git(c1_wt, &["add", "README.md"]);
    run_git(c1_wt, &["commit", "-m", "child 1 edit"]);
    director.verify_build(Some("child-1")).unwrap();

    let c2_wt = Path::new(c2.worktree_path.as_deref().unwrap());
    fs::write(
        c2_wt.join("README.md"),
        "# Test Repo\nChild 2 conflicting line\n",
    )
    .unwrap();
    run_git(c2_wt, &["add", "README.md"]);
    run_git(c2_wt, &["commit", "-m", "child 2 edit"]);
    director.verify_build(Some("child-2")).unwrap();

    let mut board = Board::open_and_init(&board_db_path(&root)).unwrap();

    // 1. Dirty parent worktree (tracked uncommitted change): fails without bogus rebase wake, releases both leases.
    fs::write(parent_wt.join("README.md"), "# Dirty tracked edit\n").unwrap();
    let dirty_tracked = director.merge_approve("child-1", None, false).unwrap_err();
    assert!(
        dirty_tracked.to_string().contains("uncommitted changes"),
        "expected dirty worktree error, got: {dirty_tracked}"
    );
    assert!(board.get_active_lease("merge:ab/parent").unwrap().is_none());
    assert!(
        board
            .get_active_lease("worktree-write:parent")
            .unwrap()
            .is_none()
    );
    let merges_after_tracked = director.msg_read("merges", None, None, 50).unwrap();
    assert!(
        !merges_after_tracked
            .iter()
            .any(|m| m.body.contains("@lead:child-1") && m.body.contains("please rebase")),
        "dirty parent worktree must not post misleading rebase wake to child-1"
    );
    run_git(&parent_wt, &["checkout", "--", "README.md"]);

    // 2. Dirty parent worktree (untracked file): fails without bogus rebase wake, releases both leases.
    fs::write(parent_wt.join("untracked_note.txt"), "scratch\n").unwrap();
    let dirty_untracked = director.merge_approve("child-1", None, false).unwrap_err();
    assert!(
        dirty_untracked.to_string().contains("uncommitted changes"),
        "expected dirty worktree error for untracked file, got: {dirty_untracked}"
    );
    assert!(board.get_active_lease("merge:ab/parent").unwrap().is_none());
    assert!(
        board
            .get_active_lease("worktree-write:parent")
            .unwrap()
            .is_none()
    );
    let merges_after_untracked = director.msg_read("merges", None, None, 50).unwrap();
    assert!(
        !merges_after_untracked
            .iter()
            .any(|m| m.body.contains("@lead:child-1") && m.body.contains("please rebase")),
        "untracked file in parent worktree must not post misleading rebase wake to child-1"
    );
    fs::remove_file(parent_wt.join("untracked_note.txt")).unwrap();

    // 3. Active `worktree-write:parent` lease contention: fails cleanly, releases `merge:ab/parent`, leaves specialist lease intact.
    assert!(
        board
            .acquire_lease("worktree-write:parent", "coder:parent", 300)
            .unwrap()
    );
    let lease_err = director.merge_approve("child-1", None, false).unwrap_err();
    assert!(
        lease_err.to_string().contains("worktree-write:parent"),
        "expected worktree-write lease contention error, got: {lease_err}"
    );
    assert!(
        board.get_active_lease("merge:ab/parent").unwrap().is_none(),
        "merge:ab/parent lease must be released on worktree-write contention"
    );
    assert_eq!(
        board
            .get_active_lease("worktree-write:parent")
            .unwrap()
            .map(|l| l.holder),
        Some("coder:parent".to_string())
    );
    board
        .release_lease("worktree-write:parent", Some("coder:parent"))
        .unwrap();

    // 4. Child-1 now merges cleanly into parent.
    let c1_res = director.merge_approve("child-1", None, false).unwrap();
    let parent_head_after_c1 = git::head_sha(&parent_wt).unwrap();
    assert_eq!(parent_head_after_c1, c1_res.merged_sha.clone().unwrap());

    // 5. Conflicting merge of child-2 into parent worktree aborts cleanly, leaves zero markers,
    //    keeps parent HEAD unchanged, notifies `@lead:child-2` in `#merges`, and releases both leases.
    let conflict_err = director.merge_approve("child-2", None, false).unwrap_err();
    assert!(
        conflict_err.to_string().contains("aborted cleanly"),
        "expected clean abort error, got: {conflict_err}"
    );
    assert!(
        git::is_clean(&parent_wt).unwrap(),
        "parent worktree must be completely clean after aborted conflict"
    );
    assert_eq!(git::head_sha(&parent_wt).unwrap(), parent_head_after_c1);
    let readme = fs::read_to_string(parent_wt.join("README.md")).unwrap();
    assert!(
        !readme.contains("<<<<<<<") && !readme.contains("=======") && !readme.contains(">>>>>>>"),
        "conflict markers must not remain in parent worktree"
    );
    assert!(board.get_active_lease("merge:ab/parent").unwrap().is_none());
    assert!(
        board
            .get_active_lease("worktree-write:parent")
            .unwrap()
            .is_none()
    );
    let merges = director.msg_read("merges", None, None, 50).unwrap();
    assert!(
        merges
            .iter()
            .any(|m| m.body.contains("@lead:child-2") && m.body.contains("please rebase")),
        "expected conflict rebase directive for @lead:child-2 in #merges"
    );
}

#[test]
fn integration_branch_parent_bookkeeping_failure_does_not_fail_committed_merge() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[verify]
commands = ["true"]
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let t_parent = director
        .ticket_create("Parent", "Integration parent", "ready", None)
        .unwrap();
    let parent = director
        .build_start(&t_parent.id, Some("parent"), None)
        .unwrap();
    let parent_wt = PathBuf::from(parent.worktree_path.as_deref().unwrap());

    let t_child = director
        .ticket_create("Child", "Add feature", "ready", parent.branch.as_deref())
        .unwrap();
    let child = director
        .build_start(&t_child.id, Some("child-1"), parent.branch.as_deref())
        .unwrap();
    let c_wt = Path::new(child.worktree_path.as_deref().unwrap());
    fs::write(c_wt.join("child.txt"), "committed child change\n").unwrap();
    run_git(c_wt, &["add", "child.txt"]);
    run_git(c_wt, &["commit", "-m", "add child.txt"]);
    director.verify_build(Some("child-1")).unwrap();

    // Force parent bookkeeping (`record_integration_child_merged`) to fail AFTER the git merge
    // and `mark_build_merged` on child-1 have already committed.
    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    board
        .conn()
        .execute_batch(&format!(
            "CREATE TRIGGER fail_parent_bookkeeping
             BEFORE UPDATE ON builds
             WHEN NEW.id = '{}'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated parent bookkeeping failure');
             END;",
            parent.id
        ))
        .unwrap();

    let res = director
        .merge_approve("child-1", None, false)
        .expect("committed merge must still return Ok when post-merge parent bookkeeping fails");
    assert_eq!(res.build.status, "merged");
    assert_eq!(res.parent_build_slug.as_deref(), Some("parent"));
    assert!(
        res.parent_update_error
            .as_deref()
            .unwrap_or("")
            .contains("simulated parent bookkeeping failure"),
        "expected parent_update_error to record bookkeeping failure, got: {:?}",
        res.parent_update_error
    );
    assert_eq!(
        fs::read_to_string(parent_wt.join("child.txt")).unwrap(),
        "committed child change\n"
    );
    assert!(board.get_active_lease("merge:ab/parent").unwrap().is_none());
    assert!(
        board
            .get_active_lease("worktree-write:parent")
            .unwrap()
            .is_none()
    );

    let merges = director.msg_read("merges", None, None, 50).unwrap();
    assert!(
        merges.iter().any(|m| {
            m.body.contains("Warning:")
                && m.body.contains("parent")
                && m.body.contains("simulated parent bookkeeping failure")
        }),
        "expected warning posted to #merges on parent bookkeeping failure"
    );
}

#[test]
fn init_defaults_to_reactive_project_lead_and_briefing_cli_end_to_end() {
    use std::io::Write;
    use std::process::Stdio;

    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let ab_bin = env!("CARGO_BIN_EXE_ab");

    let turn = std::cell::OnceCell::<String>::new();
    let run_ab = |args: &[&str], actor: Option<&str>, stdin_bytes: Option<&[u8]>| {
        let mut cmd = support::ab_command(Path::new(ab_bin), &root);
        cmd.args(args);
        if let Some(a) = actor {
            cmd.env("AB_ACTOR", a);
            if a == "project-lead" {
                cmd.env("AB_ROLE", a).env("AB_TURN_ID", turn.get().unwrap());
            }
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin_bytes.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        let mut child = cmd.spawn().expect("spawn ab");
        if let Some(bytes) = stdin_bytes {
            child
                .stdin
                .take()
                .expect("stdin piped")
                .write_all(bytes)
                .expect("write stdin");
        }
        child.wait_with_output().expect("wait ab")
    };

    // 1. `ab init` writes mode = "reactive" into the (personal, fresh-checkout) starter and
    //    `ab status --json` reports director_mode = "reactive".
    let init_out = run_ab(&["init"], None, None);
    assert!(
        init_out.status.success(),
        "ab init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(
        !root.join(CONFIG_FILE).exists(),
        "a fresh checkout is personal"
    );
    let cfg_raw = fs::read_to_string(root.join(".autobuild").join(CONFIG_FILE)).unwrap();
    assert!(
        cfg_raw.contains("mode = \"reactive\""),
        "expected mode = \"reactive\" in generated .autobuild/autobuild.toml:\n{cfg_raw}"
    );
    let status_out = run_ab(&["status", "--json"], None, None);
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["director_mode"], "reactive");

    assert_eq!(status_json["project_leads"][0]["address"], "project-lead");
    let mut board = autobuild::board::Board::open(&root.join(".autobuild/board.db")).unwrap();
    turn.set(
        board
            .start_turn_run(None, "project-lead", None, "sh:true", None, None)
            .unwrap()
            .id,
    )
    .unwrap();

    // 2. Empty `ab briefing show` (human and --json).
    let show_empty = run_ab(&["briefing", "show"], None, None);
    assert!(show_empty.status.success());
    assert_eq!(
        String::from_utf8_lossy(&show_empty.stdout).trim(),
        "(no briefing set)"
    );
    let show_empty_json = run_ab(&["briefing", "show", "--json"], None, None);
    assert!(show_empty_json.status.success());
    let show_empty_val: serde_json::Value =
        serde_json::from_slice(&show_empty_json.stdout).unwrap();
    assert_eq!(
        show_empty_val,
        serde_json::json!({"channel": "general", "briefing": null})
    );

    // 3. Inline `ab briefing set` as `project-lead` (human + --json) and leading-hyphen inline text.
    let brief_v1 = "NEEDS YOUR INPUT\n1. auth — choose OAuth vs PAT\n\nFYI\n- T-10 landed";
    let set_inline = run_ab(&["briefing", "set", brief_v1], Some("project-lead"), None);
    assert!(
        set_inline.status.success(),
        "briefing set failed: {}",
        String::from_utf8_lossy(&set_inline.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&set_inline.stdout).trim(),
        "Updated Director Briefing."
    );
    let show_v1 = run_ab(&["briefing", "show"], None, None);
    assert!(show_v1.status.success());
    assert_eq!(
        String::from_utf8_lossy(&show_v1.stdout).trim_end(),
        brief_v1
    );

    let set_hyphen = run_ab(
        &["briefing", "set", "- merged T-10 cleanly", "--json"],
        None,
        None,
    );
    assert!(
        set_hyphen.status.success(),
        "leading-hyphen briefing set failed: {}",
        String::from_utf8_lossy(&set_hyphen.stderr)
    );
    let hyphen_val: serde_json::Value = serde_json::from_slice(&set_hyphen.stdout).unwrap();
    assert_eq!(
        hyphen_val,
        serde_json::json!({"channel": "general", "briefing": "- merged T-10 cleanly"})
    );

    // 4. `--file` (valid, missing file, non-UTF-8 file) — errors leave stored briefing untouched.
    let brief_file = root.join("briefing.md");
    fs::write(&brief_file, "FYI\n- loaded from file\n").unwrap();
    let set_file = run_ab(
        &["briefing", "set", "--file", brief_file.to_str().unwrap()],
        Some("project-lead"),
        None,
    );
    assert!(set_file.status.success());
    let show_file: serde_json::Value =
        serde_json::from_slice(&run_ab(&["briefing", "show", "--json"], None, None).stdout)
            .unwrap();
    assert_eq!(show_file["briefing"], "FYI\n- loaded from file");

    let missing_file = root.join("does-not-exist.md");
    let err_missing = run_ab(
        &["briefing", "set", "--file", missing_file.to_str().unwrap()],
        Some("project-lead"),
        None,
    );
    assert!(!err_missing.status.success());

    let bad_utf8_file = root.join("bad-utf8.bin");
    fs::write(&bad_utf8_file, [0xffu8, 0xfe, 0x00]).unwrap();
    let err_utf8_file = run_ab(
        &["briefing", "set", "--file", bad_utf8_file.to_str().unwrap()],
        Some("project-lead"),
        None,
    );
    assert!(!err_utf8_file.status.success());
    let still_file: serde_json::Value =
        serde_json::from_slice(&run_ab(&["briefing", "show", "--json"], None, None).stdout)
            .unwrap();
    assert_eq!(still_file["briefing"], "FYI\n- loaded from file");

    // 5. `--stdin` (valid and non-UTF-8).
    let set_stdin = run_ab(
        &["briefing", "set", "--stdin", "--json"],
        Some("project-lead"),
        Some(b"NEEDS YOUR INPUT\n1. Ship v2?\n"),
    );
    assert!(set_stdin.status.success());
    let stdin_val: serde_json::Value = serde_json::from_slice(&set_stdin.stdout).unwrap();
    assert_eq!(
        stdin_val,
        serde_json::json!({"channel": "general", "briefing": "NEEDS YOUR INPUT\n1. Ship v2?"})
    );

    let err_stdin_utf8 = run_ab(
        &["briefing", "set", "--stdin"],
        Some("project-lead"),
        Some(&[0xffu8, 0xfe]),
    );
    assert!(!err_stdin_utf8.status.success());

    // 6. Authority checks: `lead:*` and `coder:*` rejected without mutating state,
    //    and `--stdin` rejects BEFORE reading stdin (does not hang on an open pipe).
    for unauthorized in ["lead:demo", "coder:demo"] {
        let rejected = run_ab(
            &["briefing", "set", "unauthorized overwrite"],
            Some(unauthorized),
            None,
        );
        assert!(
            !rejected.status.success(),
            "expected `{unauthorized}` to be rejected"
        );
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains("permission denied"),
            "expected permission denied for `{unauthorized}`"
        );
    }

    // Spawn `AB_ACTOR=lead:demo ab briefing set --stdin` while keeping stdin pipe OPEN.
    {
        let mut child = support::ab_command(Path::new(ab_bin), &root)
            .args(["briefing", "set", "--stdin"])
            .env("AB_ACTOR", "lead:demo")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn unauthorized stdin test");
        let _keep_stdin_open = child.stdin.take().expect("piped stdin");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "unauthorized `ab briefing set --stdin` hung waiting on stdin"
            );
            thread::sleep(Duration::from_millis(20));
        };
        assert!(!status.success());
    }

    // Stored briefing must still be intact after all rejected attempts.
    let intact: serde_json::Value =
        serde_json::from_slice(&run_ab(&["briefing", "show", "--json"], None, None).stdout)
            .unwrap();
    assert_eq!(intact["briefing"], "NEEDS YOUR INPUT\n1. Ship v2?");

    // 7. Whitespace-only input and `--clear` clear to SQL NULL.
    let ws_clear = run_ab(
        &["briefing", "set", "   \n\t  "],
        Some("project-lead"),
        None,
    );
    assert!(ws_clear.status.success());
    assert_eq!(
        String::from_utf8_lossy(&ws_clear.stdout).trim(),
        "Cleared Director Briefing."
    );
    let board = Board::open_and_init(&board_db_path(&root)).unwrap();
    assert_eq!(
        board
            .get_channel("general")
            .unwrap()
            .unwrap()
            .pinned_summary,
        None
    );

    let set_again = run_ab(&["briefing", "set", "FYI\n- temporary"], None, None);
    assert!(set_again.status.success());
    let cleared = run_ab(&["briefing", "set", "--clear", "--json"], None, None);
    assert!(cleared.status.success());
    let cleared_val: serde_json::Value = serde_json::from_slice(&cleared.stdout).unwrap();
    assert_eq!(
        cleared_val,
        serde_json::json!({"channel": "general", "briefing": null})
    );
    assert_eq!(
        board
            .get_channel("general")
            .unwrap()
            .unwrap()
            .pinned_summary,
        None
    );

    // 8. Interop with `ab msg pin-summary general`.
    let pin_out = run_ab(
        &["msg", "pin-summary", "general", "FYI\n- pinned via msg"],
        Some("project-lead"),
        None,
    );
    assert!(pin_out.status.success());
    let via_briefing: serde_json::Value =
        serde_json::from_slice(&run_ab(&["briefing", "show", "--json"], None, None).stdout)
            .unwrap();
    assert_eq!(via_briefing["briefing"], "FYI\n- pinned via msg");

    let pin_blank = run_ab(
        &["msg", "pin-summary", "general", "   "],
        Some("project-lead"),
        None,
    );
    assert!(pin_blank.status.success());
    let blank_briefing: serde_json::Value =
        serde_json::from_slice(&run_ab(&["briefing", "show", "--json"], None, None).stdout)
            .unwrap();
    assert_eq!(blank_briefing["briefing"], serde_json::Value::Null);
}

#[test]
fn reactive_director_supervisor_injects_and_bounds_current_briefing() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let capture_dir = root.join("captured-briefing-prompts");
    fs::create_dir_all(&capture_dir).unwrap();
    let dir_counter = capture_dir.join("count.txt");
    let fake_director = root.join("capture-director-briefing.sh");

    write_executable_script(
        &fake_director,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
count=0
if [ -f "{counter}" ]; then
  count=$(cat "{counter}")
fi
count=$((count + 1))
echo "$count" > "{counter}"
cat > "{dir}/turn-${{count}}.txt"
"#,
            counter = dir_counter.display(),
            dir = capture_dir.display(),
        ),
    );
    run_git(&root, &["add", "capture-director-briefing.sh"]);
    run_git(&root, &["commit", "-m", "add briefing capture script"]);

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "reactive"
runner = "cmd:{}"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
turn_timeout_seconds = 30
poll_interval_ms = 50

[roles.default]
runner = "sh:cat >/dev/null"
"#,
            fake_director.display()
        ),
    );

    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);

    // Turn 1: No briefing set yet -> prompt renders placeholder under `## Current Briefing`.
    user.msg_post("general", "hello director, first turn", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let turn1 = fs::read_to_string(capture_dir.join("turn-1.txt")).unwrap();
    assert!(
        turn1.contains("## Current Briefing\n(empty — leave empty during normal build progress")
    );
    assert!(turn1.contains("Do NOT use `FYI` to repeat basic ongoing build status"));
    assert!(turn1.contains("Do NOT repeat basic ongoing build status"));
    assert!(turn1.contains("non-obvious, high-signal `FYI`s"));
    assert!(turn1.contains("omit `FYI` by default when builds are progressing normally"));
    assert!(turn1.contains("do not rewrite the Briefing if its content is unchanged"));

    // Turn 2: Set Briefing via Service (`ab briefing set` path) -> injected verbatim.
    let updated_briefing = "NEEDS YOUR INPUT\n1. api-auth — choose OAuth vs API key\n\nFYI\n- Held sibling merges while api-auth rebases";
    director.briefing_set(Some(updated_briefing)).unwrap();
    user.msg_post("general", "checking in after briefing update", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let turn2 = fs::read_to_string(capture_dir.join("turn-2.txt")).unwrap();
    let start2 = turn2.find("## Current Briefing\n").unwrap() + "## Current Briefing\n".len();
    let end2 = turn2[start2..].find("\n\n## Unread Messages\n").unwrap() + start2;
    assert_eq!(&turn2[start2..end2], updated_briefing);

    // Turn 3: Oversized multi-byte Briefing -> bounded <= PROMPT_BRIEFING_MAX_BYTES with notice.
    let oversized = "• éλ✓🚀 ".repeat(2_500);
    assert!(oversized.len() > autobuild::runner::PROMPT_BRIEFING_MAX_BYTES * 3);
    director.briefing_set(Some(&oversized)).unwrap();
    user.msg_post("general", "checking oversized briefing bounds", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let turn3 = fs::read_to_string(capture_dir.join("turn-3.txt")).unwrap();
    let start3 = turn3.find("## Current Briefing\n").unwrap() + "## Current Briefing\n".len();
    let end3 = turn3[start3..].find("\n\n## Unread Messages\n").unwrap() + start3;
    let briefing_section = &turn3[start3..end3];
    assert!(
        briefing_section.len() <= autobuild::runner::PROMPT_BRIEFING_MAX_BYTES,
        "briefing section {} > {}",
        briefing_section.len(),
        autobuild::runner::PROMPT_BRIEFING_MAX_BYTES
    );
    assert!(briefing_section.contains("ab briefing show"));
}

struct ProcessChildGuard(Option<std::process::Child>);

impl ProcessChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }
}

impl Drop for ProcessChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn verify_command_injects_branch_env_and_overrides_stale_parent_env() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let canonical_root = root.canonicalize().unwrap();
    let capture_tmp = TempDir::new().unwrap();
    let capture_dir = capture_tmp.path();

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[verify]
commands = [
  "printf 'AB_BUILD=%s\\nAB_BUILD_BRANCH=%s\\nAB_TARGET_BRANCH=%s\\nAB_REPO_ROOT=%s\\n' \"$AB_BUILD\" \"$AB_BUILD_BRANCH\" \"$AB_TARGET_BRANCH\" \"$AB_REPO_ROOT\" > '{cap}/cmd1-'\"$AB_BUILD\"'.env'",
  "printf 'AB_BUILD=%s\\nAB_BUILD_BRANCH=%s\\nAB_TARGET_BRANCH=%s\\nAB_REPO_ROOT=%s\\nDIFF=%s\\n' \"$AB_BUILD\" \"$AB_BUILD_BRANCH\" \"$AB_TARGET_BRANCH\" \"$AB_REPO_ROOT\" \"$(git diff --name-only \"$AB_TARGET_BRANCH\"...HEAD | tr '\\n' ',')\" > '{cap}/cmd2-'\"$AB_BUILD\"'.env'"
]
"#,
            cap = capture_dir.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    // 1. Create parent integration build targeting `main-v2` and commit `parent-only.txt` on `ab/parent`
    // BEFORE spawning the child build from `ab/parent`.
    let t_parent = director
        .ticket_create("Parent integration", "Parent spec", "ready", None)
        .unwrap();
    let parent = director
        .build_start(&t_parent.id, Some("parent"), None)
        .unwrap();
    assert_eq!(parent.branch.as_deref().unwrap(), "ab/parent");
    assert_eq!(parent.target_branch.as_deref().unwrap(), "main-v2");

    let parent_wt = PathBuf::from(parent.worktree_path.as_deref().unwrap());
    fs::write(parent_wt.join("parent-only.txt"), "parent change\n").unwrap();
    run_git(&parent_wt, &["add", "parent-only.txt"]);
    run_git(&parent_wt, &["commit", "-m", "add parent-only.txt"]);

    // 2. Create child build targeting `ab/parent` and commit `child-only.txt` on `ab/child-1`.
    let t_child = director
        .ticket_create("Child feature", "Child spec", "ready", None)
        .unwrap();
    let child = director
        .build_start(&t_child.id, Some("child-1"), Some("ab/parent"))
        .unwrap();
    assert_eq!(child.branch.as_deref().unwrap(), "ab/child-1");
    assert_eq!(child.target_branch.as_deref().unwrap(), "ab/parent");

    let child_wt = PathBuf::from(child.worktree_path.as_deref().unwrap());
    fs::write(child_wt.join("child-only.txt"), "child change\n").unwrap();
    run_git(&child_wt, &["add", "child-only.txt"]);
    run_git(&child_wt, &["commit", "-m", "add child-only.txt"]);

    // 3. Run compiled `ab verify --build child-1` from child worktree with poisoned parent env.
    let ab_bin = env!("CARGO_BIN_EXE_ab");
    // Sanitized baseline first, then deliberately inject stale context.
    let child_out = support::sanitized_command(ab_bin)
        .current_dir(&child_wt)
        .args(["verify", "--build", "child-1"])
        .env("AB_ACTOR", "coder:child-1")
        .env("AB_BUILD", "stale-build")
        .env("AB_BUILD_BRANCH", "ab/stale")
        .env("AB_TARGET_BRANCH", "stale-target")
        .output()
        .expect("spawn ab verify child-1");
    assert!(
        child_out.status.success(),
        "ab verify child-1 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&child_out.stdout),
        String::from_utf8_lossy(&child_out.stderr)
    );

    let expected_child_cmd1 = format!(
        "AB_BUILD=child-1\nAB_BUILD_BRANCH=ab/child-1\nAB_TARGET_BRANCH=ab/parent\nAB_REPO_ROOT={}\n",
        canonical_root.display()
    );
    let expected_child_cmd2 = format!(
        "AB_BUILD=child-1\nAB_BUILD_BRANCH=ab/child-1\nAB_TARGET_BRANCH=ab/parent\nAB_REPO_ROOT={}\nDIFF=child-only.txt,\n",
        canonical_root.display()
    );
    assert_eq!(
        fs::read_to_string(capture_dir.join("cmd1-child-1.env")).unwrap(),
        expected_child_cmd1
    );
    assert_eq!(
        fs::read_to_string(capture_dir.join("cmd2-child-1.env")).unwrap(),
        expected_child_cmd2
    );

    let child_detail = director.build_show(Some("child-1")).unwrap();
    let child_receipt = child_detail
        .latest_receipt
        .expect("child-1 verify receipt must exist");
    assert!(child_receipt.clean && child_receipt.passed);

    // 4. Run compiled `ab verify --build parent` from repo root with poisoned parent env.
    let parent_out = support::ab_command(Path::new(ab_bin), &root)
        .args(["verify", "--build", "parent"])
        .env("AB_ACTOR", "coder:parent")
        .env("AB_BUILD", "stale-build")
        .env("AB_BUILD_BRANCH", "ab/stale")
        .env("AB_TARGET_BRANCH", "stale-target")
        .output()
        .expect("spawn ab verify parent");
    assert!(
        parent_out.status.success(),
        "ab verify parent failed: stdout={} stderr={}",
        String::from_utf8_lossy(&parent_out.stdout),
        String::from_utf8_lossy(&parent_out.stderr)
    );

    let expected_parent_cmd1 = format!(
        "AB_BUILD=parent\nAB_BUILD_BRANCH=ab/parent\nAB_TARGET_BRANCH=main-v2\nAB_REPO_ROOT={}\n",
        canonical_root.display()
    );
    let expected_parent_cmd2 = format!(
        "AB_BUILD=parent\nAB_BUILD_BRANCH=ab/parent\nAB_TARGET_BRANCH=main-v2\nAB_REPO_ROOT={}\nDIFF=parent-only.txt,\n",
        canonical_root.display()
    );
    assert_eq!(
        fs::read_to_string(capture_dir.join("cmd1-parent.env")).unwrap(),
        expected_parent_cmd1
    );
    assert_eq!(
        fs::read_to_string(capture_dir.join("cmd2-parent.env")).unwrap(),
        expected_parent_cmd2
    );

    let parent_detail = director.build_show(Some("parent")).unwrap();
    let parent_receipt = parent_detail
        .latest_receipt
        .expect("parent verify receipt must exist");
    assert!(parent_receipt.clean && parent_receipt.passed);
}

#[test]
fn supervisor_turns_inject_branch_env_for_lead_and_specialist_and_clear_for_director() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let canonical_root = root.canonicalize().unwrap();
    let capture_tmp = TempDir::new().unwrap();
    let capture_dir = capture_tmp.path();

    let runner_script = capture_dir.join("record-env-runner.sh");
    write_executable_script(
        &runner_script,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
cat >/dev/null
cat > "{cap}/${{AB_TURN_ID}}.env" <<EOF
AB_ACTOR=${{AB_ACTOR-<unset>}}
AB_ROLE=${{AB_ROLE-<unset>}}
AB_REPO_ROOT=${{AB_REPO_ROOT-<unset>}}
AB_TURN_ID=${{AB_TURN_ID-<unset>}}
AB_BUILD=${{AB_BUILD-<unset>}}
AB_BUILD_BRANCH=${{AB_BUILD_BRANCH-<unset>}}
AB_TARGET_BRANCH=${{AB_TARGET_BRANCH-<unset>}}
EOF
"#,
            cap = capture_dir.display()
        ),
    );

    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "reactive"
runner = "cmd:{script}"

[runtime]
max_concurrent_turns = 4
default_turns_budget = 10
turn_timeout_seconds = 30
poll_interval_ms = 50

[roles.default]
runner = "cmd:{script}"
"#,
            script = runner_script.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    // 1. Start parent integration build (`ab/parent` -> `main-v2`) and commit a file on `ab/parent`.
    let t_parent = director
        .ticket_create("Parent env", "Parent env spec", "ready", None)
        .unwrap();
    let parent = director
        .build_start(&t_parent.id, Some("parent"), None)
        .unwrap();
    let parent_wt = PathBuf::from(parent.worktree_path.as_deref().unwrap());
    fs::write(parent_wt.join("parent.txt"), "parent\n").unwrap();
    run_git(&parent_wt, &["add", "parent.txt"]);
    run_git(&parent_wt, &["commit", "-m", "parent commit"]);

    // 2. Start child build (`ab/child-1` -> `ab/parent`) and queue a `coder` specialist job on it.
    let t_child = director
        .ticket_create("Child env", "Child env spec", "ready", None)
        .unwrap();
    let _child = director
        .build_start(&t_child.id, Some("child-1"), Some("ab/parent"))
        .unwrap();
    let child_lead =
        support::service_for_repo(root.clone(), "lead:child-1".into(), Some("child-1".into()))
            .unwrap();
    child_lead
        .spawn_specialist(
            "coder",
            "Record turn environment",
            None,
            Some("child-1"),
            false,
        )
        .unwrap();

    // 3. Trigger a reactive `director` wake via a user post in `#general`.
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.msg_post("general", "check director turn environment", None, &[])
        .unwrap();

    // 4. Launch `ab up --no-ui` with poisoned parent env vars to verify override + removal end-to-end.
    let ab_bin = env!("CARGO_BIN_EXE_ab");
    let up_child = support::ab_command(Path::new(ab_bin), &root)
        .args(["up", "--no-ui"])
        .env("AB_ACTOR", "stale-actor")
        .env("AB_ROLE", "stale-role")
        .env("AB_TURN_ID", "trn_stale")
        .env("AB_BUILD", "stale-build")
        .env("AB_BUILD_BRANCH", "ab/stale")
        .env("AB_TARGET_BRANCH", "stale-target")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn ab up --no-ui");
    let _up_guard = ProcessChildGuard::new(up_child);

    let db_path = board_db_path(&root);
    let expected_actors = ["lead:parent", "lead:child-1", "coder:child-1", "director"];
    wait_until(
        Duration::from_secs(15),
        || {
            let Ok(board) = Board::open_and_init(&db_path) else {
                return false;
            };
            let Ok(runs) = board.list_turn_runs(None, 50) else {
                return false;
            };
            expected_actors.iter().all(|actor| {
                runs.iter()
                    .any(|r| r.actor == *actor && r.ended_at.is_some())
            })
        },
        "lead:parent, lead:child-1, coder:child-1, and reactive director turns to finish",
    );

    drop(_up_guard);

    let board = Board::open_and_init(&db_path).unwrap();
    let runs = board.list_turn_runs(None, 50).unwrap();

    let assert_actor_env = |actor: &str,
                            role: &str,
                            build: &str,
                            build_branch: &str,
                            target_branch: &str| {
        let run = runs
            .iter()
            .find(|r| r.actor == actor && r.ended_at.is_some())
            .unwrap_or_else(|| panic!("missing finished turn_run for actor {actor}"));
        assert_eq!(run.exit_code, Some(0), "turn failed for actor {actor}");
        let recorded = fs::read_to_string(capture_dir.join(format!("{}.env", run.id)))
            .unwrap_or_else(|e| panic!("missing env capture for {actor} ({}): {e}", run.id));
        let expected = format!(
            "AB_ACTOR={actor}\nAB_ROLE={role}\nAB_REPO_ROOT={}\nAB_TURN_ID={}\nAB_BUILD={build}\nAB_BUILD_BRANCH={build_branch}\nAB_TARGET_BRANCH={target_branch}\n",
            canonical_root.display(),
            run.id
        );
        assert_eq!(recorded, expected, "env mismatch for actor {actor}");
    };

    assert_actor_env("lead:parent", "lead", "parent", "ab/parent", "main-v2");
    assert_actor_env("lead:child-1", "lead", "child-1", "ab/child-1", "ab/parent");
    assert_actor_env(
        "coder:child-1",
        "coder",
        "child-1",
        "ab/child-1",
        "ab/parent",
    );
    assert_actor_env("director", "director", "<unset>", "<unset>", "<unset>");
}

#[test]
fn cli_config_warnings_human_stderr_and_clean_json_stdout() {
    use std::process::Stdio;

    // 1.x fixture omits `base_branch` (uses `baseBranch`), so 2.0 defaults `base_branch` to "main".
    let tmp = init_temp_repo("main");
    let root = tmp.path().to_path_buf();
    let ab_bin = env!("CARGO_BIN_EXE_ab");

    let run_ab = |args: &[&str], actor: Option<&str>| {
        let mut cmd = support::ab_command(Path::new(ab_bin), &root);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(a) = actor {
            cmd.env("AB_ACTOR", a);
        }
        cmd.output().expect("run ab")
    };

    let legacy_1x = r#"
baseBranch = "main"
capacity = 5

[ui]
enabled = true

[roles.default]
runtime = "antigravity"
alternates = [{ runtime = "claude" }]

[roles.plan-review]
runtime = "claude"

[verify]
steps = [["unit"]]

[verify.unit]
kind = "check"
command = "true"

[policy]
stallRounds = 3

[[merge]]
from = "leaf"
mode = "auto"
"#;
    write_config(&root, legacy_1x);

    // 1. `ab init` (human, non-TTY): succeeds; the migration hints are in the doctor report on
    // stdout (never repeated on stderr), and the [ui].enabled notice appears once.
    let init_human = run_ab(&["init"], None);
    let init_stderr = String::from_utf8_lossy(&init_human.stderr);
    let init_stdout = String::from_utf8_lossy(&init_human.stdout);
    assert!(init_human.status.success(), "ab init failed: {init_stderr}");
    assert!(
        init_stdout.contains("Autobuild doctor: legacy_1x"),
        "{init_stdout}"
    );
    assert!(init_stdout.contains("`baseBranch`") && init_stdout.contains("`base_branch`"));
    assert!(
        init_stdout.contains("`capacity`")
            && init_stdout.contains("`[runtime].max_concurrent_turns`")
    );
    assert!(
        init_stdout.contains("`roles.default.runtime`")
            && init_stdout.contains("\"agy\" instead of \"antigravity\"")
    );
    assert!(init_stdout.contains("`roles.default.alternates`"));
    assert!(
        init_stdout.contains("`roles.plan-review`")
            && init_stdout.contains("`[roles.plan-reviewer]`")
    );
    assert!(init_stdout.contains("`verify.steps`") && init_stdout.contains("`[verify].commands`"));
    assert!(init_stdout.contains("`[verify.unit]`"));
    assert!(init_stdout.contains("`[policy]`"));
    assert!(init_stdout.contains("`[[merge]]`"));
    assert_eq!(
        init_stdout
            .matches(autobuild::config::DEPRECATED_UI_ENABLED_NOTICE)
            .count(),
        1,
        "expected [ui].enabled notice exactly once, got:\n{init_stdout}"
    );
    assert!(
        !init_stdout.contains("unknown key `ui.enabled`"),
        "must not duplicate [ui].enabled as generic unknown key:\n{init_stdout}"
    );
    assert!(
        !init_stderr.contains("`baseBranch`"),
        "config warnings must not be repeated on stderr:\n{init_stderr}"
    );

    // 2. `ab init --json`: stdout is strictly valid JSON and stderr has no config warnings.
    let init_json = run_ab(&["init", "--json"], None);
    assert!(init_json.status.success());
    let init_val: serde_json::Value =
        serde_json::from_slice(&init_json.stdout).unwrap_or_else(|e| {
            panic!(
                "ab init --json produced invalid JSON ({e}): {}",
                String::from_utf8_lossy(&init_json.stdout)
            )
        });
    assert!(init_val["db_path"].is_string());
    assert!(
        String::from_utf8_lossy(&init_json.stderr).trim().is_empty(),
        "expected clean stderr on ab init --json, got: {}",
        String::from_utf8_lossy(&init_json.stderr)
    );

    // 3. `ab status` (human) emits warnings to stderr; `ab status --json` keeps stdout pure JSON.
    let status_human = run_ab(&["status"], None);
    let status_stderr = String::from_utf8_lossy(&status_human.stderr);
    assert!(status_human.status.success());
    assert!(status_stderr.contains("`baseBranch`"));
    assert!(status_stderr.contains("`verify.steps`"));

    let status_json = run_ab(&["status", "--json"], None);
    assert!(status_json.status.success());
    let status_val: serde_json::Value =
        serde_json::from_slice(&status_json.stdout).unwrap_or_else(|e| {
            panic!(
                "ab status --json produced invalid JSON ({e}): {}",
                String::from_utf8_lossy(&status_json.stdout)
            )
        });
    assert_eq!(status_val["base_branch"], "main");
    assert!(
        String::from_utf8_lossy(&status_json.stderr)
            .trim()
            .is_empty(),
        "expected clean stderr on ab status --json, got: {}",
        String::from_utf8_lossy(&status_json.stderr)
    );

    // 4. `ab build start` (human & `--json`): human prints warnings to stderr; --json stays pure JSON.
    let t1 = run_ab(
        &[
            "ticket",
            "create",
            "Human build test",
            "--body",
            "Test build start warnings",
            "--status",
            "ready",
        ],
        Some("director"),
    );
    assert!(t1.status.success());
    let t2 = run_ab(
        &[
            "ticket",
            "create",
            "JSON build test",
            "--body",
            "Test build start json",
            "--status",
            "ready",
        ],
        Some("director"),
    );
    assert!(t2.status.success());

    let start_human = run_ab(
        &["build", "start", "T-1", "--slug", "warn-human"],
        Some("director"),
    );
    let start_human_stderr = String::from_utf8_lossy(&start_human.stderr);
    assert!(
        start_human.status.success(),
        "ab build start failed: {start_human_stderr}"
    );
    assert!(start_human_stderr.contains("`baseBranch`"));

    let start_json = run_ab(
        &["build", "start", "T-2", "--slug", "warn-json", "--json"],
        Some("director"),
    );
    assert!(
        start_json.status.success(),
        "ab build start --json failed: {}",
        String::from_utf8_lossy(&start_json.stderr)
    );
    let start_val: serde_json::Value =
        serde_json::from_slice(&start_json.stdout).unwrap_or_else(|e| {
            panic!(
                "ab build start --json produced invalid JSON ({e}): {}",
                String::from_utf8_lossy(&start_json.stdout)
            )
        });
    assert_eq!(start_val["slug"], "warn-json");
    assert!(
        String::from_utf8_lossy(&start_json.stderr)
            .trim()
            .is_empty(),
        "expected clean stderr on ab build start --json, got: {}",
        String::from_utf8_lossy(&start_json.stderr)
    );

    // 5. `ab verify` (human): even though 1.x config has no `[verify].commands` and fails,
    // stderr surfaces the `verify.steps` and `[verify.unit]` migration hints first.
    let verify_human = run_ab(&["verify", "--build", "warn-human"], None);
    let verify_stderr = String::from_utf8_lossy(&verify_human.stderr);
    assert!(
        !verify_human.status.success(),
        "expected ab verify to fail when no 2.0 [verify].commands are set"
    );
    assert!(
        verify_stderr.contains("`verify.steps`")
            && verify_stderr.contains("`[verify].commands`")
            && verify_stderr.contains("`[verify.unit]`"),
        "expected verify migration hints on stderr, got:\n{verify_stderr}"
    );

    // 6. Clean 2.0 config produces zero warnings on stderr for `ab init` and `ab status`.
    write_config(&root, &Config::default_toml("main", &["true"]));

    let clean_init = run_ab(&["init"], None);
    assert!(clean_init.status.success());
    assert!(
        String::from_utf8_lossy(&clean_init.stderr)
            .trim()
            .is_empty(),
        "expected zero warnings on clean ab init, got: {}",
        String::from_utf8_lossy(&clean_init.stderr)
    );

    let clean_status = run_ab(&["status"], None);
    assert!(clean_status.status.success());
    assert!(
        String::from_utf8_lossy(&clean_status.stderr)
            .trim()
            .is_empty(),
        "expected zero warnings on clean ab status, got: {}",
        String::from_utf8_lossy(&clean_status.stderr)
    );
}

fn create_test_dir_symlink(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("create symlink");
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, link).expect("create symlink");
}

fn isolated_ab_cmd(root: &Path) -> Command {
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

#[test]
fn init_syncs_claude_symlinks_for_claude_runner_and_existing_claude_dir() {
    // 1. Fresh shared repo (`ab init --shared --json`): starter autobuild.toml sets director
    //    runner = "claude" and creates a valid relative `.claude/skills/ab-*` symlink for every
    //    distributed skill (the 8 roles plus `ab-guide`).
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path();

        let out = isolated_ab_cmd(root)
            .args(["init", "--shared", "--json"])
            .output()
            .expect("ab init --json");
        assert!(
            out.status.success(),
            "ab init --json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("valid JSON stdout");
        assert_eq!(parsed["config_created"], true);
        assert!(parsed["repo_root"].is_string());
        assert!(parsed["db_path"].is_string());
        assert_eq!(
            parsed["skills_installed"].as_array().unwrap().len(),
            autobuild::skills::distributed_skill_names().len()
        );
        assert_eq!(
            parsed["claude_skills_synced"].as_array().unwrap().len(),
            autobuild::skills::distributed_skill_names().len()
        );
        assert_eq!(
            parsed["legacy_skills_detected"].as_array().unwrap().len(),
            0
        );
        assert_eq!(parsed["warnings"].as_array().unwrap().len(), 0);

        for skill in autobuild::skills::distributed_skill_names() {
            let link = root.join(".claude").join("skills").join(&skill);
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::read_link(&link).unwrap(),
                PathBuf::from(format!("../../.agents/skills/{skill}"))
            );
            assert!(link.join("SKILL.md").exists());
        }
    }

    // 2. Non-claude config without `.claude/` does NOT create `.claude/`.
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path();
        write_config(
            root,
            r#"
base_branch = "main-v2"

[director]
runner = "agy"

[roles.default]
runner = "agy"
"#,
        );

        let out = isolated_ab_cmd(root)
            .args(["init", "--json"])
            .output()
            .expect("ab init --json");
        assert!(out.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["claude_skills_synced"].as_array().unwrap().len(), 0);
        assert!(
            fs::symlink_metadata(root.join(".claude")).is_err(),
            ".claude/ must not be created when no claude runner is configured and .claude/ does not exist"
        );
    }

    // 3. Non-claude config WITH pre-existing `.claude/` directory creates every symlink.
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path();
        write_config(
            root,
            r#"
base_branch = "main-v2"

[director]
runner = "agy"

[roles.default]
runner = "agy"
"#,
        );
        fs::create_dir_all(root.join(".claude")).unwrap();

        let out = isolated_ab_cmd(root)
            .args(["init", "--json"])
            .output()
            .expect("ab init --json");
        assert!(out.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            parsed["claude_skills_synced"].as_array().unwrap().len(),
            autobuild::skills::distributed_skill_names().len()
        );
        for skill in autobuild::skills::distributed_skill_names() {
            let link = root.join(".claude").join("skills").join(&skill);
            assert_eq!(
                fs::read_link(&link).unwrap(),
                PathBuf::from(format!("../../.agents/skills/{skill}"))
            );
        }
    }

    // 4. Non-claude default + single role override (`plan-reviewer = "claude"`) without `.claude/`
    //    creates every `.claude/skills/ab-*` symlink.
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path();
        write_config(
            root,
            r#"
base_branch = "main-v2"

[director]
runner = "agy"

[roles.default]
runner = "agy"

[roles.plan-reviewer]
runner = "claude"
"#,
        );

        let out = isolated_ab_cmd(root)
            .args(["init", "--json"])
            .output()
            .expect("ab init --json");
        assert!(out.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            parsed["claude_skills_synced"].as_array().unwrap().len(),
            autobuild::skills::distributed_skill_names().len()
        );
        for skill in autobuild::skills::distributed_skill_names() {
            let link = root.join(".claude").join("skills").join(&skill);
            assert_eq!(
                fs::read_link(&link).unwrap(),
                PathBuf::from(format!("../../.agents/skills/{skill}"))
            );
        }
    }
}

#[test]
fn init_preserves_custom_non_symlink_claude_skill_until_overwrite_skills() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path();

    let claude_skills = root.join(".claude").join("skills");
    fs::create_dir_all(&claude_skills).unwrap();
    let custom_file = claude_skills.join("ab-director");
    fs::write(&custom_file, "my custom director file").unwrap();
    let custom_dir = claude_skills.join("ab-coder");
    fs::create_dir_all(&custom_dir).unwrap();
    fs::write(custom_dir.join("SKILL.md"), "my custom coder skill").unwrap();

    // First run (human mode, without --overwrite-skills): preserves custom entries and warns on stderr.
    let first = isolated_ab_cmd(root)
        .args(["init"])
        .output()
        .expect("ab init");
    assert!(first.status.success());
    let stdout = String::from_utf8_lossy(&first.stdout);
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(stdout.contains("claude skills:"));
    assert!(stderr.contains("warning:"));
    assert!(stderr.contains("ab-director"));
    assert!(stderr.contains("ab-coder"));
    assert!(stderr.contains("`ab init --overwrite-skills`"), "{stderr}");
    assert!(
        !stderr.contains("re-run with --overwrite-skills"),
        "{stderr}"
    );
    assert!(
        !fs::symlink_metadata(&custom_file)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(&custom_file).unwrap(),
        "my custom director file"
    );
    assert!(
        !fs::symlink_metadata(&custom_dir)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(custom_dir.join("SKILL.md")).unwrap(),
        "my custom coder skill"
    );
    for &role in autobuild::skills::ALL_ROLES {
        if matches!(role, "director" | "coder") {
            continue;
        }
        let link = claude_skills.join(format!("ab-{role}"));
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from(format!("../../.agents/skills/ab-{role}"))
        );
    }

    // Second run with --overwrite-skills replaces both custom entries with relative symlinks.
    let second = isolated_ab_cmd(root)
        .args(["init", "--overwrite-skills"])
        .output()
        .expect("ab init --overwrite-skills");
    assert!(second.status.success());
    let stderr2 = String::from_utf8_lossy(&second.stderr);
    assert!(stderr2.trim().is_empty(), "unexpected stderr: {stderr2}");
    assert_eq!(
        fs::read_link(&custom_file).unwrap(),
        PathBuf::from("../../.agents/skills/ab-director")
    );
    assert_eq!(
        fs::read_link(&custom_dir).unwrap(),
        PathBuf::from("../../.agents/skills/ab-coder")
    );
}

#[test]
fn init_handles_symlinked_claude_dirs_safely_with_and_without_overwrite() {
    // Case A: `.claude/skills -> ../.agents/skills` + leftover `.agents/skills/ab-plan/`
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path();

        fs::create_dir_all(root.join(".agents").join("skills").join("ab-plan")).unwrap();
        fs::write(
            root.join(".agents")
                .join("skills")
                .join("ab-plan")
                .join("SKILL.md"),
            "legacy 1.x plan skill",
        )
        .unwrap();
        fs::create_dir_all(root.join(".claude")).unwrap();
        create_test_dir_symlink(
            Path::new("../.agents/skills"),
            &root.join(".claude").join("skills"),
        );

        for args in [
            &["init", "--json"][..],
            &["init", "--overwrite-skills", "--json"][..],
        ] {
            let out = isolated_ab_cmd(root).args(args).output().expect("ab init");
            assert!(
                out.status.success(),
                "ab {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(parsed["claude_skills_synced"].as_array().unwrap().len(), 0);
            assert_eq!(
                parsed["legacy_skills_detected"],
                serde_json::json!([".agents/skills/ab-plan"])
            );
            // Only the single legacy-skills warning should exist (no skip/preservation warning).
            let warnings = parsed["warnings"].as_array().unwrap();
            assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
            assert!(
                warnings[0]
                    .as_str()
                    .unwrap()
                    .contains(".agents/skills/ab-plan")
            );

            for &role in autobuild::skills::ALL_ROLES {
                let skill_md = root
                    .join(".agents")
                    .join("skills")
                    .join(format!("ab-{role}"))
                    .join("SKILL.md");
                assert!(
                    skill_md.exists(),
                    "missing {} after {:?}",
                    skill_md.display(),
                    args
                );
            }
        }
    }

    // Case B: `.claude` symlinked to an external temp directory + non-claude config.
    {
        let tmp = init_temp_repo("main-v2");
        let ext = TempDir::new().unwrap();
        let root = tmp.path();
        write_config(
            root,
            r#"
base_branch = "main-v2"

[director]
runner = "agy"

[roles.default]
runner = "agy"
"#,
        );
        create_test_dir_symlink(ext.path(), &root.join(".claude"));

        let out = isolated_ab_cmd(root)
            .args(["init", "--overwrite-skills", "--json"])
            .output()
            .expect("ab init --overwrite-skills --json");
        assert!(out.status.success());
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["claude_skills_synced"].as_array().unwrap().len(), 0);
        let warnings = parsed["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].as_str().unwrap().contains(".claude"));
        assert!(
            fs::read_dir(ext.path()).unwrap().next().is_none(),
            "external .claude target must remain completely untouched"
        );
    }
}

#[test]
fn init_warns_on_leftover_1x_skills_without_deleting_or_breaking_json() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path();

    let agents_skills = root.join(".agents").join("skills");
    let claude_skills = root.join(".claude").join("skills");
    // A 1.x baseline entry (`.ab-pristine/ab-plan`); 2.0 role baselines are not leftovers.
    fs::create_dir_all(agents_skills.join(".ab-pristine").join("ab-plan")).unwrap();
    fs::write(
        agents_skills
            .join(".ab-pristine")
            .join("ab-plan")
            .join("SKILL.md"),
        "1.x plan baseline",
    )
    .unwrap();
    fs::create_dir_all(agents_skills.join("ab-plan")).unwrap();
    fs::write(agents_skills.join("ab-plan").join("SKILL.md"), "1.x plan").unwrap();
    fs::create_dir_all(agents_skills.join("ab-operate")).unwrap();
    fs::write(
        agents_skills.join("ab-operate").join("SKILL.md"),
        "1.x operate",
    )
    .unwrap();
    fs::create_dir_all(agents_skills.join("verify-acceptance")).unwrap();
    fs::write(
        agents_skills.join("verify-acceptance").join("SKILL.md"),
        "custom repo acceptance skill",
    )
    .unwrap();
    fs::create_dir_all(&claude_skills).unwrap();
    create_test_dir_symlink(
        Path::new("../../.agents/skills/ab-spec"),
        &claude_skills.join("ab-spec"),
    );

    // JSON mode: valid JSON on stdout, all 4 leftover paths reported, nothing deleted.
    let json_out = isolated_ab_cmd(root)
        .args(["init", "--json"])
        .output()
        .expect("ab init --json");
    assert!(
        json_out.status.success(),
        "ab init --json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    assert!(
        json_out.stderr.is_empty(),
        "ab init --json should not leak warnings to stderr: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("valid JSON output");
    assert_eq!(
        parsed["legacy_skills_detected"],
        serde_json::json!([
            ".agents/skills/.ab-pristine/ab-plan",
            ".agents/skills/ab-operate",
            ".agents/skills/ab-plan",
            ".claude/skills/ab-spec",
        ])
    );
    let warnings = parsed["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| {
            let s = w.as_str().unwrap();
            s.contains(".agents/skills/.ab-pristine")
                && s.contains(".agents/skills/ab-operate")
                && s.contains(".agents/skills/ab-plan")
                && s.contains(".claude/skills/ab-spec")
        }),
        "expected descriptive legacy warning, got: {warnings:?}"
    );
    assert!(agents_skills.join(".ab-pristine").exists());
    assert!(agents_skills.join("ab-plan").join("SKILL.md").exists());
    assert!(agents_skills.join("ab-operate").join("SKILL.md").exists());
    assert!(fs::symlink_metadata(claude_skills.join("ab-spec")).is_ok());
    assert!(
        agents_skills
            .join("verify-acceptance")
            .join("SKILL.md")
            .exists()
    );

    // Human mode with --overwrite-skills: warning printed on stderr, leftover 1.x files still untouched.
    let human_out = isolated_ab_cmd(root)
        .args(["init", "--overwrite-skills"])
        .output()
        .expect("ab init --overwrite-skills");
    assert!(human_out.status.success());
    let stderr = String::from_utf8_lossy(&human_out.stderr);
    assert!(stderr.contains("warning:"));
    assert!(stderr.contains(".agents/skills/.ab-pristine"));
    assert!(stderr.contains(".agents/skills/ab-plan"));
    assert!(stderr.contains(".agents/skills/ab-operate"));
    assert!(stderr.contains(".claude/skills/ab-spec"));
    assert!(!stderr.contains("verify-acceptance"));

    assert!(agents_skills.join(".ab-pristine").exists());
    assert!(agents_skills.join("ab-plan").join("SKILL.md").exists());
    assert!(agents_skills.join("ab-operate").join("SKILL.md").exists());
    assert!(fs::symlink_metadata(claude_skills.join("ab-spec")).is_ok());
}

#[test]
fn ticket_update_transition_to_ready_posts_intake_and_wakes_reactive_director() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, "base_branch='main-v2'\n[director]");
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    // Shared: the test writes `autobuild.toml` below.
    user.init_with(&autobuild::init::InitOptions {
        shared: true,
        ..Default::default()
    })
    .unwrap();

    // 1. Creating a triage ticket must NOT post to #intake or wake director.
    let t1 = user
        .ticket_create("Promoted from triage", "Spec", "triage", None)
        .unwrap();
    let board = user.open_board().unwrap();
    assert!(
        board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .is_empty()
    );
    assert!(
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .is_empty()
    );

    // 2. Promoting triage -> ready via CLI posts to #intake and enqueues a director wake.
    let update_out = isolated_ab_cmd(&root)
        .args(["ticket", "update", &t1.id, "--status", "ready"])
        .output()
        .expect("ab ticket update --status ready");
    assert!(
        update_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&update_out.stderr)
    );
    let intake_msgs = board.read_messages(Some("intake"), None, None, 20).unwrap();
    assert_eq!(intake_msgs.len(), 1);
    assert!(intake_msgs[0].body.contains(&t1.id));
    assert!(intake_msgs[0].body.contains("Promoted from triage"));
    assert_eq!(intake_msgs[0].attachments.len(), 1);
    assert_eq!(intake_msgs[0].attachments[0].kind, "ticket");
    assert_eq!(intake_msgs[0].attachments[0].reference, t1.id);
    assert_eq!(board.list_pending_wakes(Some("director")).unwrap().len(), 1);

    // 3. Updating an already-ready ticket (title edit or redundant --status ready) must NOT
    //    duplicate the #intake announcement or enqueue another wake.
    user.ticket_update(
        &t1.id,
        Some("Promoted from triage (edited)"),
        None,
        Some("ready"),
        None,
    )
    .unwrap();
    assert_eq!(
        board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(board.list_pending_wakes(Some("director")).unwrap().len(), 1);

    // 4. Transitioning closed -> ready also posts to #intake and wakes director.
    let t2 = user
        .ticket_create("Reopened ticket", "Spec 2", "closed", None)
        .unwrap();
    user.ticket_update(&t2.id, None, None, Some("ready"), None)
        .unwrap();
    let intake_msgs = board.read_messages(Some("intake"), None, None, 20).unwrap();
    assert_eq!(intake_msgs.len(), 2);
    assert!(intake_msgs[1].body.contains(&t2.id));
    assert_eq!(board.list_pending_wakes(Some("director")).unwrap().len(), 2);

    // 5. Director-authored triage -> ready posts to #intake for auditability without self-waking.
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let t3 = director
        .ticket_create("Director groomed", "Spec 3", "triage", None)
        .unwrap();
    let wakes_before = board.list_pending_wakes(Some("director")).unwrap().len();
    director
        .ticket_update(&t3.id, None, None, Some("ready"), None)
        .unwrap();
    assert_eq!(
        board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        board.list_pending_wakes(Some("director")).unwrap().len(),
        wakes_before
    );

    // 6. Reactive Supervisor dispatches a director turn on the wake and includes the unstarted
    //    ready tickets section in the composed prompt.
    let prompt_capture = root.join(".autobuild/director_prompt.txt");
    let cfg = format!(
        "base_branch = \"main-v2\"\n\
         [director]\n\
         mode = \"reactive\"\n\
         runner = \"sh:cat > '{}'\"\n\
         [runtime]\n\
         max_concurrent_turns = 2\n",
        prompt_capture.display()
    );
    fs::write(root.join("autobuild.toml"), cfg).unwrap();

    let config = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), config);
    let work = sup.tick_once().unwrap();
    assert!(work > 0, "expected reactive director turn to launch");
    wait_until_idle(&mut sup, 40);

    let captured = fs::read_to_string(&prompt_capture).unwrap();
    assert!(captured.contains("## Ready Tickets (Unstarted)"));
    assert!(captured.contains(&t1.id));
    assert!(captured.contains(&t2.id));
    assert!(captured.contains(&t3.id));
    assert!(captured.contains("Promoted from triage"));
}

#[test]
fn non_local_ticket_source_fails_closed_on_writes_and_allows_reads() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let missing_bin = root.join("nonexistent-ticket-adapter-binary");
    let missing_bin_str = missing_bin.display().to_string();

    for source in ["github", "command"] {
        let sub_tmp = init_temp_repo("main-v2");
        let sub_root = sub_tmp.path().to_path_buf();
        write_config(
            &sub_root,
            &format!(
                "base_branch = \"main-v2\"\n\n[tickets]\nsource = \"{source}\"\ncommand = [\"{missing_bin_str}\"]\n"
            ),
        );
        let svc = support::service_for_repo(sub_root.clone(), "director".into(), None).unwrap();
        svc.init(false).unwrap();

        // Seed a mirrored ticket directly into the Board mirror table.
        let mut board = svc.open_board().unwrap();
        let mirrored = autobuild::board::Ticket {
            id: "#42".to_string(),
            title: "Mirrored issue".to_string(),
            body: "Synced from external tracker".to_string(),
            status: "ready".to_string(),
            target_branch: "main-v2".to_string(),
            labels: vec!["backend".into()],
            priority: "high".to_string(),
            assignees: vec!["alice".into()],
            blocked_by: Vec::new(),
            blockers_resolved: true,
            unresolved_blockers: Vec::new(),
            kind: "work".to_string(),
            parent_id: None,
            external_url: Some("https://github.com/org/repo/issues/42".into()),
            source: source.to_string(),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-01T00:00:00Z".to_string(),
        };
        board.upsert_mirrored_ticket(&mirrored).unwrap();
        drop(board);

        // Missing external adapter must fail cleanly on adapter-routed calls without mutating DB
        // or posting to #intake.
        let create_err = svc
            .ticket_create("Should fail", "Spec", "ready", None)
            .unwrap_err();
        assert!(
            create_err.to_string().contains("not found")
                || create_err.to_string().contains(&missing_bin_str),
            "unexpected error for {source}: {create_err}"
        );
        assert!(
            svc.ticket_update("#42", Some("Mutated"), None, None, None)
                .is_err()
        );
        assert!(svc.ticket_block("#42", "#42").is_err());
        assert!(svc.ticket_unblock("#42", "#42").is_err());
        assert!(svc.ticket_list(None, false).is_err());
        assert!(svc.ticket_show("#42").is_err());

        let board = svc.open_board().unwrap();
        assert!(
            board
                .read_messages(Some("intake"), None, None, 20)
                .unwrap()
                .is_empty()
        );
        assert_eq!(board.get_ticket("#42").unwrap().unwrap(), mirrored);
        drop(board);

        // Offline status read path continues reading exclusively from the local Board mirror.
        let status = svc.status(false).unwrap();
        assert_eq!(status.open_tickets.len(), 1);
        assert_eq!(status.open_tickets[0].id, "#42");
    }
}

#[test]
fn ticket_create_labels_assignee_intake_gating_mentions_and_best_effort() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(
        &root,
        r#"
base_branch = "main-v2"

[tickets]
source = "local"
create_labels = ["autobuild", "triage-pool"]
ready_labels = ["autobuild-ready"]
create_assignee = "default-dev"
ready_assignee = "alice"
intake_wake = true

[verify]
commands = ["true"]
"#,
    );
    let svc = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    svc.init(false).unwrap();

    // 1. create_labels union preserves caller label casing first; create_assignee applies when omitted.
    let t_def = svc
        .ticket_create_with_options(
            "Default assignee ticket",
            "Spec",
            "triage",
            None,
            autobuild::board::CreateTicketOptions {
                labels: vec!["Backend".into(), "AUTOBUILD".into()],
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(t_def.labels, vec!["Backend", "AUTOBUILD", "triage-pool"]);
    assert_eq!(t_def.assignees, vec!["default-dev"]);

    // Explicit assignee suppresses create_assignee.
    let t_explicit = svc
        .ticket_create_with_options(
            "Explicit assignee ticket",
            "Spec",
            "icebox",
            None,
            autobuild::board::CreateTicketOptions {
                assignees: vec!["alice".into()],
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert_eq!(t_explicit.assignees, vec!["alice"]);

    // Neither triage nor icebox posted to #intake.
    let board = svc.open_board().unwrap();
    assert!(
        board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .is_empty()
    );
    drop(board);

    // 2. Ready ticket missing ready_labels or ready_assignee or blocked does NOT post to #intake.
    let blocker = svc
        .ticket_create("Blocker prereq", "Spec", "triage", None)
        .unwrap();
    let t_gated = svc
        .ticket_create_with_options(
            "Inject `code` @lead:other-build @director",
            "Spec",
            "ready",
            None,
            autobuild::board::CreateTicketOptions {
                labels: vec!["AUTOBUILD-READY".into()],
                assignees: vec!["bob".into()],
                blocked_by: vec![blocker.id.clone()],
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert!(!t_gated.blockers_resolved);
    let board = svc.open_board().unwrap();
    assert!(
        board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .is_empty()
    );
    drop(board);

    // Fix assignee -> still blocked -> still no #intake notice.
    svc.ticket_update_with_options(
        &t_gated.id,
        autobuild::board::UpdateTicketOptions {
            assignees: Some(vec!["Alice".into()]),
            ..autobuild::board::UpdateTicketOptions::default()
        },
    )
    .unwrap();
    let board = svc.open_board().unwrap();
    assert!(
        board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .is_empty()
    );
    drop(board);

    // Unblock via ticket_unblock -> becomes eligible -> posts ONCE to #intake with ticket_ready wake
    // and ZERO parsed mentions / ZERO wakes for lead:other-build (NB5).
    svc.ticket_unblock(&t_gated.id, &blocker.id).unwrap();
    let board = svc.open_board().unwrap();
    let intake_msgs = board.read_messages(Some("intake"), None, None, 20).unwrap();
    assert_eq!(intake_msgs.len(), 1);
    assert!(intake_msgs[0].mentions.is_empty());
    assert!(intake_msgs[0].body.contains(&t_gated.id));
    assert!(
        intake_msgs[0]
            .body
            .contains("``Inject `code` @lead:other-build @director``")
    );
    assert!(
        board
            .list_pending_wakes(Some("lead:other-build"))
            .unwrap()
            .is_empty()
    );
    let dir_wakes = board.list_pending_wakes(Some("director")).unwrap();
    assert_eq!(dir_wakes.len(), 1);
    assert_eq!(dir_wakes[0].reason, "ticket_ready");
    drop(board);

    // Subsequent update while already eligible does NOT duplicate #intake post.
    svc.ticket_update_with_options(
        &t_gated.id,
        autobuild::board::UpdateTicketOptions {
            priority: Some("urgent".into()),
            ..autobuild::board::UpdateTicketOptions::default()
        },
    )
    .unwrap();
    let board = svc.open_board().unwrap();
    assert_eq!(
        board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .len(),
        1
    );
    drop(board);

    // 3. intake_wake = false posts to #intake with zero director wakes.
    write_config(
        &root,
        r#"
base_branch = "main-v2"

[tickets]
source = "local"
intake_wake = false

[verify]
commands = ["true"]
"#,
    );
    let svc_no_wake = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    let mut board = svc_no_wake.open_board().unwrap();
    let wake_ids: Vec<i64> = board
        .list_pending_wakes(Some("director"))
        .unwrap()
        .iter()
        .map(|w| w.id)
        .collect();
    board.complete_wakes(&wake_ids).unwrap();
    drop(board);

    let _t_quiet = svc_no_wake
        .ticket_create("Quiet ready ticket", "Spec", "ready", None)
        .unwrap();
    let board = svc_no_wake.open_board().unwrap();
    assert_eq!(
        board
            .read_messages(Some("intake"), None, None, 20)
            .unwrap()
            .len(),
        2
    );
    assert!(
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .is_empty()
    );
    drop(board);

    // 4. Merge approve unblocks downstream ticket and posts to #intake; deleting #intake channel
    //    never fails ticket_create or merge_approve (B3).
    write_config(
        &root,
        r#"
base_branch = "main-v2"

[tickets]
source = "local"
intake_wake = true

[verify]
commands = ["true"]
"#,
    );
    fs::write(root.join(".gitignore"), ".autobuild/\n.agents/\n.claude/\n").unwrap();
    run_git(&root, &["add", "autobuild.toml", ".gitignore"]);
    run_git(&root, &["commit", "-m", "Commit autobuild config"]);
    let dir_svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let t_up = dir_svc
        .ticket_create("Upstream task", "Spec", "ready", None)
        .unwrap();
    let t_down = dir_svc
        .ticket_create_with_options(
            "Downstream task",
            "Spec",
            "ready",
            None,
            autobuild::board::CreateTicketOptions {
                blocked_by: vec![t_up.id.clone()],
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();
    let t_down2 = dir_svc
        .ticket_create_with_options(
            "Second downstream task",
            "Spec",
            "ready",
            None,
            autobuild::board::CreateTicketOptions {
                blocked_by: vec![t_down.id.clone()],
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();

    // Happy-path merge approve unblocks t_down and posts it to #intake with a `ticket_ready` wake.
    let b_up = dir_svc
        .build_start(&t_up.id, Some("upstream-task"), None)
        .unwrap();
    let wt = PathBuf::from(b_up.worktree_path.as_deref().unwrap());
    fs::write(wt.join("upstream.txt"), "done\n").unwrap();
    run_git(&wt, &["add", "upstream.txt"]);
    run_git(&wt, &["commit", "-m", "Add upstream"]);
    dir_svc.verify_build(Some(&b_up.slug)).unwrap();

    let merged_up = dir_svc.merge_approve(&b_up.slug, None, false).unwrap();
    assert_eq!(merged_up.build.status, "merged");
    let t_down_after = dir_svc.ticket_show(&t_down.id).unwrap();
    assert!(t_down_after.blockers_resolved);
    let board = dir_svc.open_board().unwrap();
    let intake_after_merge = board.read_messages(Some("intake"), None, None, 20).unwrap();
    assert!(
        intake_after_merge
            .iter()
            .any(|m| m.author == "system" && m.body.contains(&t_down.id)),
        "expected system #intake notice for unblocked {}, got: {intake_after_merge:?}",
        t_down.id
    );
    assert!(
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .iter()
            .any(|w| w.reason == "ticket_ready" && w.channel_id.as_deref() == Some("intake"))
    );
    drop(board);

    // Delete #intake channel to verify B3 best-effort resilience on merge_approve & ticket_create.
    let b_down = dir_svc
        .build_start(&t_down.id, Some("downstream-task"), None)
        .unwrap();
    let wt2 = PathBuf::from(b_down.worktree_path.as_deref().unwrap());
    fs::write(wt2.join("downstream.txt"), "done\n").unwrap();
    run_git(&wt2, &["add", "downstream.txt"]);
    run_git(&wt2, &["commit", "-m", "Add downstream"]);
    dir_svc.verify_build(Some(&b_down.slug)).unwrap();

    let board = dir_svc.open_board().unwrap();
    board
        .conn()
        .execute("DELETE FROM channels WHERE id = 'intake'", [])
        .unwrap();
    drop(board);

    let merged = dir_svc
        .merge_approve(&b_down.slug, None, false)
        .expect("merge_approve must succeed even when #intake is missing");
    assert_eq!(merged.build.status, "merged");
    assert!(!wt2.exists(), "worktree cleanup must still complete");

    // Second downstream ticket was unblocked in DB, and #merges notice still posted.
    let t_down2_after = dir_svc.ticket_show(&t_down2.id).unwrap();
    assert!(t_down2_after.blockers_resolved);
    let board = dir_svc.open_board().unwrap();
    let merges_msgs = board.read_messages(Some("merges"), None, None, 20).unwrap();
    assert!(
        merges_msgs
            .iter()
            .any(|m| m.body.contains("Merged `downstream-task`"))
    );
    drop(board);

    // ticket_create also succeeds when #intake channel is missing.
    let t_resilient = dir_svc
        .ticket_create("Resilient ready ticket", "Spec", "ready", None)
        .expect("ticket_create must succeed even when #intake is missing");
    assert_eq!(t_resilient.status, "ready");
}

#[test]
fn build_start_warns_on_icebox_and_blocked_tickets_and_status_excludes_icebox() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, "base_branch='main-v2'\n[director]");
    let init_svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    init_svc.init(false).unwrap();
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();

    let blocker = svc
        .ticket_create("Open blocker", "Spec", "ready", None)
        .unwrap();
    let icebox_blocked = svc
        .ticket_create_with_options(
            "Parked blocked ticket",
            "Spec",
            "icebox",
            None,
            autobuild::board::CreateTicketOptions {
                blocked_by: vec![blocker.id.clone()],
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();
    let _done = svc
        .ticket_create("Done item", "Spec", "done", None)
        .unwrap();
    let _closed = svc
        .ticket_create("Closed item", "Spec", "closed", None)
        .unwrap();

    // StatusResponse.open_tickets excludes icebox, done, and closed.
    let st = svc.status(false).unwrap();
    let open_ids: Vec<&str> = st.open_tickets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(open_ids, vec![blocker.id.as_str()]);

    // A blocked ticket is refused by default (ADR 016 §3).
    let err = svc
        .build_start(&icebox_blocked.id, Some("parked-blocked"), None)
        .unwrap_err();
    assert!(format!("{err:#}").contains("--ignore-blockers"), "{err:#}");

    // With the override, starting a build on an icebox + blocked ticket succeeds and records both
    // in a warning in #<slug> (NB9).
    let b = svc
        .build_start_with_options(
            &icebox_blocked.id,
            Some("parked-blocked"),
            None,
            &BuildStartOptions {
                project_lead: None,
                ignore_blockers: true,
                ..Default::default()
            },
        )
        .unwrap();
    let board = svc.open_board().unwrap();
    let msgs = board
        .read_messages(Some(&b.slug.to_string()), None, None, 10)
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].body.contains("> **Warning:**"));
    assert!(msgs[0].body.contains("icebox"));
    assert!(msgs[0].body.contains(&format!(
        "ticket `{}` was started with `--ignore-blockers` despite unresolved blocker(s): {}",
        icebox_blocked.id, blocker.id
    )));
}

#[test]
fn build_start_refuses_unresolved_blockers_without_side_effects() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, "base_branch = \"main-v2\"\n");
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();

    let t1 = svc
        .ticket_create("Prerequisite", "Spec", "ready", None)
        .unwrap();
    let t3 = svc
        .ticket_create("Other prerequisite", "Spec", "triage", None)
        .unwrap();
    let t2 = svc
        .ticket_create_with_options(
            "Dependent",
            "Spec",
            "ready",
            None,
            autobuild::board::CreateTicketOptions {
                blocked_by: vec![t1.id.clone(), t3.id.clone()],
                ..autobuild::board::CreateTicketOptions::default()
            },
        )
        .unwrap();
    assert!(!t2.blockers_resolved);

    let err = svc
        .build_start(&t2.id, Some("dependent"), None)
        .unwrap_err();
    assert_eq!(
        format!("{err:#}"),
        format!(
            "ticket `{}` has unresolved blocker(s): {}, {}; resolve them first, or pass --ignore-blockers and log your rationale",
            t2.id, t1.id, t3.id
        )
    );

    // No worktree, branch, lease, build row or channel; the ticket stays `ready`.
    assert!(
        !svc.build_worktrees_root()
            .unwrap()
            .join("dependent")
            .exists()
    );
    let branches = Command::new("git")
        .current_dir(&root)
        .args(["branch", "--list", "ab/dependent"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&branches.stdout).trim().is_empty());
    let board = svc.open_board().unwrap();
    assert!(
        board
            .get_active_lease(&format!("ticket:{}", t2.id))
            .unwrap()
            .is_none()
    );
    assert!(board.get_build_by_slug("dependent").unwrap().is_none());
    assert!(board.get_channel("dependent").unwrap().is_none());
    assert_eq!(board.get_ticket(&t2.id).unwrap().unwrap().status, "ready");
    drop(board);

    // The CLI refuses too, naming the blockers and the override.
    let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root)
        .env("AB_ACTOR", "director")
        .args(["build", "start", &t2.id, "--slug", "dependent"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&t1.id) && stderr.contains("--ignore-blockers"),
        "{stderr}"
    );

    // With the override it starts, and the kickoff post records it.
    let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root)
        .env("AB_ACTOR", "director")
        .args([
            "build",
            "start",
            &t2.id,
            "--slug",
            "dependent",
            "--ignore-blockers",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let board = svc.open_board().unwrap();
    let msgs = board
        .read_messages(Some("dependent"), None, None, 10)
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].body.contains("--ignore-blockers"));
    assert!(msgs[0].body.contains(&t1.id) && msgs[0].body.contains(&t3.id));
}

/// `ab ticket create/update --body-file <path|->` and `--body -` read the body from a file or
/// stdin byte-exact; a failed read changes nothing.
#[test]
fn cli_ticket_body_file_and_stdin() {
    use std::io::Write as _;
    use std::process::Stdio;

    let tmp = init_temp_repo("main-v2");
    let root = tmp.path();
    assert!(
        isolated_ab_cmd(root)
            .args(["init"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let piped = |args: &[&str], input: &[u8]| {
        let mut child = isolated_ab_cmd(root)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    };
    let body_of = |id: &str| -> String {
        let out = isolated_ab_cmd(root)
            .args(["--json", "ticket", "show", id])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["ticket"]["body"].as_str().unwrap().to_string()
    };
    let spec_text = "# Spec\n\n- keeps `backticks` and $(dollars)\n  trailing spaces  \n";
    let spec = root.join("spec.md");
    fs::write(&spec, spec_text).unwrap();

    let out = isolated_ab_cmd(root)
        .args(["--json", "ticket", "create", "From file", "--body-file"])
        .arg(&spec)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(body_of(&id), spec_text);

    let out = piped(
        &["--json", "ticket", "create", "From stdin", "--body", "-"],
        b"multi\nline",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id2 = serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(body_of(&id2), "multi\nline");

    let out = piped(
        &["ticket", "update", &id, "--body-file", "-"],
        b"replaced\n",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(body_of(&id), "replaced\n");

    // A title-only update leaves the body alone.
    assert!(
        isolated_ab_cmd(root)
            .args(["ticket", "update", &id, "--title", "Renamed"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(body_of(&id), "replaced\n");

    // Conflicting flags and unreadable input fail before anything is written.
    let out = isolated_ab_cmd(root)
        .args(["ticket", "create", "Both", "--body", "a", "--body-file"])
        .arg(&spec)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let bad = root.join("bad.bin");
    fs::write(&bad, [0xff, 0xfe, 0x00]).unwrap();
    let out = isolated_ab_cmd(root)
        .args([
            "ticket",
            "update",
            &id,
            "--title",
            "Not applied",
            "--body-file",
        ])
        .arg(&bad)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to read --body-file"), "{stderr}");
    let show = isolated_ab_cmd(root)
        .args(["--json", "ticket", "show", &id])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(v["ticket"]["title"], "Renamed");
    assert_eq!(v["ticket"]["body"], "replaced\n");
    let out = isolated_ab_cmd(root)
        .args(["ticket", "create", "Missing", "--body-file", "nope.md"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let list = isolated_ab_cmd(root)
        .args(["--json", "ticket", "list", "--all"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(v["tickets"].as_array().unwrap().len(), 2, "nothing created");
}

#[test]
fn cli_ticket_primitives_end_to_end_human_and_json() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path();

    let init = isolated_ab_cmd(root).args(["init"]).output().unwrap();
    assert!(init.status.success());

    // Create a node ticket (JSON).
    let node_out = isolated_ab_cmd(root)
        .args([
            "ticket",
            "create",
            "Auth epic",
            "--body",
            "Parent integration node",
            "--status",
            "ready",
            "--kind",
            "node",
            "--priority",
            "high",
            "--label",
            "auth",
            "--assignee",
            "alice",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        node_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&node_out.stderr)
    );
    let node_json: serde_json::Value = serde_json::from_slice(&node_out.stdout).unwrap();
    assert_eq!(node_json["id"], "T-1");
    assert_eq!(node_json["kind"], "node");
    assert_eq!(node_json["priority"], "high");
    assert_eq!(node_json["labels"], serde_json::json!(["auth"]));
    assert_eq!(node_json["assignees"], serde_json::json!(["alice"]));

    // Create child ticket blocked by T-1 and an icebox + closed ticket.
    let child_out = isolated_ab_cmd(root)
        .args([
            "ticket",
            "create",
            "Login endpoint",
            "--status",
            "ready",
            "--parent",
            "T-1",
            "--blocked-by",
            "T-1",
            "--label",
            "api",
        ])
        .output()
        .unwrap();
    assert!(
        child_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&child_out.stderr)
    );
    let child_stdout = String::from_utf8_lossy(&child_out.stdout);
    assert!(child_stdout.contains("[labels: api]"));
    assert!(child_stdout.contains("[blocked: T-1]"));

    assert!(
        isolated_ab_cmd(root)
            .args(["ticket", "create", "Someday idea", "--status", "icebox"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        isolated_ab_cmd(root)
            .args(["ticket", "create", "Archived work", "--status", "closed"])
            .output()
            .unwrap()
            .status
            .success()
    );

    // Default `ab ticket list --json` hides closed/done but includes icebox.
    let list_def = isolated_ab_cmd(root)
        .args(["ticket", "list", "--json"])
        .output()
        .unwrap();
    assert!(list_def.status.success());
    let list_def_val: serde_json::Value = serde_json::from_slice(&list_def.stdout).unwrap();
    assert_eq!(list_def_val["tickets"].as_array().unwrap().len(), 3);
    assert_eq!(list_def_val["diagnostics"], serde_json::json!([]));

    // `ab ticket list --all --json` includes closed.
    let list_all = isolated_ab_cmd(root)
        .args(["ticket", "list", "--all", "--json"])
        .output()
        .unwrap();
    assert!(list_all.status.success());
    let list_all_val: serde_json::Value = serde_json::from_slice(&list_all.stdout).unwrap();
    assert_eq!(list_all_val["tickets"].as_array().unwrap().len(), 4);
    assert_eq!(list_all_val["diagnostics"], serde_json::json!([]));

    // `ab ticket list --status icebox` lists only parked items.
    let list_icebox = isolated_ab_cmd(root)
        .args(["ticket", "list", "--status", "icebox", "--json"])
        .output()
        .unwrap();
    assert!(list_icebox.status.success());
    let icebox_val: serde_json::Value = serde_json::from_slice(&list_icebox.stdout).unwrap();
    assert_eq!(icebox_val["tickets"].as_array().unwrap().len(), 1);
    assert_eq!(icebox_val["tickets"][0]["status"], "icebox");
    assert_eq!(icebox_val["diagnostics"], serde_json::json!([]));

    // `ab ticket show --json` wraps the ticket in the `{ticket, diagnostics}` envelope.
    let show_json = isolated_ab_cmd(root)
        .args(["ticket", "show", "T-2", "--json"])
        .output()
        .unwrap();
    assert!(show_json.status.success());
    let show_val: serde_json::Value = serde_json::from_slice(&show_json.stdout).unwrap();
    assert_eq!(show_val["ticket"]["id"], "T-2");
    assert_eq!(show_val["diagnostics"], serde_json::json!([]));

    // A missing ticket prints the null envelope and exits nonzero.
    let show_missing = isolated_ab_cmd(root)
        .args(["ticket", "show", "T-99", "--json"])
        .output()
        .unwrap();
    assert_eq!(show_missing.status.code(), Some(1));
    let missing_val: serde_json::Value = serde_json::from_slice(&show_missing.stdout).unwrap();
    assert_eq!(
        missing_val,
        serde_json::json!({"ticket": null, "diagnostics": []})
    );
    assert!(String::from_utf8_lossy(&show_missing.stderr).contains("ticket not found: T-99"));

    // `ab ticket show T-2` displays rich metadata in human mode.
    let show_human = isolated_ab_cmd(root)
        .args(["ticket", "show", "T-2"])
        .output()
        .unwrap();
    assert!(show_human.status.success());
    let show_txt = String::from_utf8_lossy(&show_human.stdout);
    assert!(show_txt.contains("parent: T-1"));
    assert!(show_txt.contains("labels: api"));
    assert!(show_txt.contains("blocked_by: T-1 (unresolved: T-1)"));

    // Update with `--labels ""` and `--clear-parent`, then unblock & block.
    let upd_out = isolated_ab_cmd(root)
        .args([
            "ticket",
            "update",
            "T-2",
            "--labels",
            "",
            "--clear-parent",
            "--priority",
            "urgent",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        upd_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&upd_out.stderr)
    );
    let upd_val: serde_json::Value = serde_json::from_slice(&upd_out.stdout).unwrap();
    assert_eq!(upd_val["labels"], serde_json::json!([]));
    assert!(upd_val["parent_id"].is_null());
    assert_eq!(upd_val["priority"], "urgent");

    let unblk = isolated_ab_cmd(root)
        .args(["ticket", "unblock", "T-2", "--by", "T-1", "--json"])
        .output()
        .unwrap();
    assert!(unblk.status.success());
    let unblk_val: serde_json::Value = serde_json::from_slice(&unblk.stdout).unwrap();
    assert_eq!(unblk_val["blockers_resolved"], true);
    assert_eq!(unblk_val["blocked_by"], serde_json::json!([]));

    let blk = isolated_ab_cmd(root)
        .args(["ticket", "block", "T-2", "--by", "T-3", "--json"])
        .output()
        .unwrap();
    assert!(blk.status.success());
    let blk_val: serde_json::Value = serde_json::from_slice(&blk.stdout).unwrap();
    assert_eq!(blk_val["blockers_resolved"], false);
    assert_eq!(blk_val["unresolved_blockers"], serde_json::json!(["T-3"]));
}

fn git_porcelain(dir: &Path) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `.autobuild/local.toml` lives in the main checkout's state dir, so commands run from a build
/// worktree layer it like `board.db`, attribute its diagnostics to it, and never dirty Git.
#[test]
fn worktree_commands_read_main_checkout_local_toml() {
    let ab_bin = Path::new(env!("CARGO_BIN_EXE_ab"));
    let tmp = init_temp_repo("main");
    let root = fs::canonicalize(tmp.path()).unwrap();

    // Legacy overlays warn about unknown roles. Explicit rosters reject them.
    write_config(&root, "base_branch='main'");
    let init = support::ab_command(ab_bin, &root)
        .args(["init", "--shared"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "ab init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    run_git(&root, &["add", "-A"]);
    run_git(&root, &["commit", "-m", "ab init"]);
    assert_eq!(git_porcelain(&root), "", "baseline must be clean");

    // Build worktrees live outside the checkout (runtime.md §3).
    let outside = TempDir::new().unwrap();
    let worktree = fs::canonicalize(outside.path()).unwrap().join("x");
    run_git(
        &root,
        &["worktree", "add", "-b", "ab/x", worktree.to_str().unwrap()],
    );
    let status_in_worktree = || {
        support::sanitized_command(ab_bin)
            .current_dir(&worktree)
            .args(["status"])
            .output()
            .unwrap()
    };
    let assert_clean = || {
        assert_eq!(git_porcelain(&root), "");
        assert_eq!(git_porcelain(&worktree), "");
    };

    let local_path = root.join(".autobuild/local.toml");
    fs::write(&local_path, "[roles.foo]\nrunner = \"claude\"\n").unwrap();
    let out = status_in_worktree();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "ab status failed: {stderr}");
    assert!(
        stderr.contains("unknown role `roles.foo` in .autobuild/local.toml"),
        "{stderr}"
    );
    assert_clean();

    fs::write(&local_path, "[forge]\nmerge_policy = \"human\"\n").unwrap();
    let out = status_in_worktree();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "disallowed key must fail: {stderr}");
    assert!(
        stderr.contains("`forge.merge_policy`") && stderr.contains(".autobuild/local.toml"),
        "{stderr}"
    );
    assert_clean();
}

#[cfg(unix)]
#[test]
fn checkout_leads_use_pinned_homes_and_wait_for_setup() -> anyhow::Result<()> {
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    let outside = TempDir::new()?;
    let research = root.join("research");
    fs::create_dir(&research)?;
    run_git(&research, &["init", "-q", "nested"]);
    let runner = root.join("runner");
    support::write_exec(
        &runner,
        format!(
            r#"#!/bin/sh
set -eu
cat > "$AB_BOARD_STATE/$AB_BUILD.prompt"
test "$PWD" = "$AB_HOME"
case "$AB_BUILD" in
  bound)
    test "$AB_REPO" = default && test -f ready-marker || exit 1
    export XDG_STATE_HOME="$AB_BOARD_STATE/test-state"
    if "{ab}" worktree create forbidden --build subdir; then exit 5; fi
    "{ab}" worktree create extra
    "{ab}" worktree list | grep extra
    ;;
  linked)
    test -z "${{AB_REPO-}}${{AB_REPO_ROOT-}}"
    "{ab}" worktree register own --path .
    "{ab}" worktree list | grep own
    ;;
  *)
    test -z "${{AB_REPO-}}${{AB_REPO_ROOT-}}"
    if AB_REPO=default AB_REPO_ROOT="{}" "{}" msg post "$AB_BUILD" forged; then exit 2; fi
    if (cd .. && "{}" msg post "$AB_BUILD" escaped); then exit 3; fi
    if test -d nested && (cd nested && "{}" msg post "$AB_BUILD" nested); then exit 4; fi
    ;;
esac
"{}" msg read "$AB_BUILD" | grep 'Build started'
"{}" build update --stage investigating
"{}" msg post "$AB_BUILD" "Ready in $PWD"
"#,
            root.display(),
            env!("CARGO_BIN_EXE_ab"),
            env!("CARGO_BIN_EXE_ab"),
            env!("CARGO_BIN_EXE_ab"),
            env!("CARGO_BIN_EXE_ab"),
            env!("CARGO_BIN_EXE_ab"),
            env!("CARGO_BIN_EXE_ab"),
            ab = env!("CARGO_BIN_EXE_ab")
        ),
    );
    write_config(
        root,
        &format!(
            r#"base_branch="main"
[director]
mode="interactive"
[commands]
setup="touch ready-marker"
[roles.default]
runner="cmd:{}"
"#,
            runner.display()
        ),
    );
    let svc = support::service_for_repo(root.into(), "user".into(), None)?;
    svc.init(false)?;
    let mut ctx = autobuild::context::RuntimeContext::legacy(root)?;
    let admission = ctx.admit(&[])?;
    let linked = outside.path().join("linked");
    run_git(
        root,
        &["worktree", "add", "-b", "feature", linked.to_str().unwrap()],
    );
    for (slug, plan_first, lead_dir) in [
        ("linked", true, Some(linked)),
        ("subdir", true, Some(research.clone())),
        ("outside", true, Some(outside.path().into())),
        ("alternate", false, Some(outside.path().into())),
        ("bound", false, None),
    ] {
        let ticket = svc.ticket_create(slug, "Spec", "triage", None)?;
        let start = svc.build_start_detailed(
            &ticket.id,
            Some(slug),
            None,
            &BuildStartOptions {
                plan_first,
                lead_dir,
                ..Default::default()
            },
        )?;
        assert_eq!(start.build.branch.is_none(), plan_first);
        assert_eq!(
            git::branch_exists(root, &format!("ab/{slug}"))?,
            !plan_first
        );
    }
    let alias = outside.path().join("checkout");
    std::os::unix::fs::symlink(root, &alias)?;
    let mut supervisor = Supervisor::new(alias, Config::load(root)?).with_admission(admission);
    wait_until_idle(&mut supervisor, 160);
    for build in svc.build_list(false)? {
        let detail = svc.build_show(Some(&build.slug))?;
        let messages = svc
            .open_board()?
            .read_messages(Some(&build.slug), None, None, 20)?;
        assert!(
            messages
                .iter()
                .any(|m| m.body == format!("Ready in {}", detail.lead_home)),
            "{}: {messages:?} {:?}",
            build.slug,
            detail.recent_turns
        );
        assert_eq!(build.stage, "investigating");
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m.body.as_str(), "nested" | "escaped" | "forged"))
        );
        match build.slug.as_str() {
            "bound" => assert_eq!(build.change_count, 2),
            "linked" => assert_eq!(build.change_count, 1),
            "subdir" => assert_eq!(build.change_count, 0),
            _ => {}
        }
        if build.change_count == 0 {
            let prompt =
                fs::read_to_string(root.join(format!(".autobuild/{}.prompt", build.slug)))?;
            assert!(prompt.contains("Planning only") && !prompt.contains("- Target branch:"));
        }
    }
    Ok(())
}

#[test]
fn atomic_kickoff_failure_and_cleanup_hold() -> anyhow::Result<()> {
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    write_config(root, "base_branch='main'");
    let mut svc = support::service_for_repo(root.into(), "user".into(), None)?;
    svc.init(false)?;
    let ticket = svc.ticket_create("Retry", "Spec", "triage", None)?;
    let db = svc.open_board()?;
    db.conn().execute_batch("CREATE TRIGGER reject_kickoff BEFORE INSERT ON messages WHEN NEW.body LIKE '@lead Build started%' BEGIN SELECT raise(ABORT,'no kickoff'); END;")?;
    let start = |s: &Service| s.build_start(&ticket.id, Some("retry"), None);
    assert!(start(&svc).unwrap_err().to_string().contains("no kickoff"));
    assert!(!git::branch_exists(root, "ab/retry")?);
    assert!(db.get_build_by_slug("retry")?.is_none() && db.instance("lead:retry")?.is_none());
    assert!(
        db.get_active_lease(&format!("ticket:{}", ticket.id))?
            .is_none()
    );
    db.conn().execute_batch("DROP TRIGGER reject_kickoff")?;
    svc.config.commands.setup = Some("exit 3".into());
    assert!(start(&svc).is_err());
    assert!(!git::branch_exists(root, "ab/retry")?);
    svc.config.commands.setup = Some("echo preserve > unexpected; exit 3".into());
    assert!(
        start(&svc)
            .unwrap_err()
            .to_string()
            .contains("reconcile manually")
    );
    assert!(
        svc.build_worktrees_root()?
            .join("retry/unexpected")
            .exists()
    );
    assert!(
        svc.build_start(&ticket.id, None, None)
            .unwrap_err()
            .to_string()
            .contains("cleanup_failed")
    );
    assert!(db.list_pending_wakes(Some("lead:retry"))?.is_empty());
    Ok(())
}

#[test]
fn expired_setup_reuses_matching_work_without_replaying_commands() -> anyhow::Result<()> {
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    write_config(
        root,
        "base_branch='main'\n[commands]\nsetup='echo setup >> marker'",
    );
    let svc = support::service_for_repo(root.into(), "user".into(), None)?;
    svc.init(false)?;
    let board = svc.open_board()?;
    for phase in ["created", "setup_done", "tracker_done", "setup_running"] {
        let slug = phase.replace('_', "-");
        let ticket = svc.ticket_create(phase, "Spec", "triage", None)?;
        // Fence the creator exactly at a durable boundary, before its next effect.
        board.conn().execute_batch(&format!("CREATE TRIGGER lose_start AFTER UPDATE OF phase ON start_intents
            WHEN NEW.phase='{phase}' BEGIN UPDATE leases SET expires_at='2000' WHERE holder=NEW.token; END;"))?;
        assert!(svc.build_start(&ticket.id, Some(&slug), None).is_err());
        board.conn().execute_batch("DROP TRIGGER lose_start")?;
        assert!(board.get_build_by_slug(&slug)?.is_none());
        assert!(board.instance(&format!("lead:{slug}"))?.is_none());
        assert!(svc.build_start(&ticket.id, Some("other"), None).is_err());
        let retry = svc.build_start(&ticket.id, Some(&slug), None);
        let marker = svc.build_worktrees_root()?.join(&slug).join("marker");
        if phase == "setup_running" {
            assert!(retry.unwrap_err().to_string().contains("setup_running"));
            assert!(svc.build_start(&ticket.id, None, None).is_err());
            svc.dismiss_start(&slug, &svc.pending_start(&slug)?.attempt)?;
        } else {
            let b = retry?;
            assert_eq!(b.slug, slug);
            assert_eq!(
                board
                    .list_pending_wakes(Some(&format!("lead:{slug}")))?
                    .len(),
                1
            );
            assert_eq!(fs::read_to_string(marker)?, "setup\n");
            let lease = board
                .get_active_lease(&format!("ticket:{}", ticket.id))?
                .unwrap();
            assert_eq!(lease.holder, format!("build:{slug}"));
            assert!(
                DateTime::parse_from_rfc3339(&lease.expires_at)?
                    > chrono::Utc::now() + chrono::Duration::hours(23)
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn killed_setup_is_renewed_while_live_and_never_replayed() -> anyhow::Result<()> {
    use std::process::Stdio;
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    write_config(
        root,
        r#"base_branch="main"
[runtime]
lease_ttl_seconds=2
[commands]
setup="echo once >> calls; for i in $(seq 1 200); do test -e release && break; sleep 0.05; done"
"#,
    );
    let svc = support::service_for_repo(root.into(), "user".into(), None)?;
    svc.init(false)?;
    let ticket = svc.ticket_create("Interrupted", "Spec", "triage", None)?;
    let db = svc.open_board()?;
    let path = svc.build_worktrees_root()?.join("interrupted");
    let mut child = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root)
        .args(["build", "start", &ticket.id, "--slug", "interrupted"])
        .stdout(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(12);
    while !path.join("calls").exists() {
        assert!(child.try_wait()?.is_none() && Instant::now() < deadline);
        thread::sleep(Duration::from_millis(25));
    }
    thread::sleep(Duration::from_millis(2200));
    let key = format!("ticket:{}", ticket.id);
    let live = db.get_active_lease(&key)?.is_some();
    child.kill()?;
    child.wait()?;
    let attempt = svc.pending_start("interrupted")?.attempt;
    assert!(live, "setup reservation expired while creator was live");
    db.conn().execute(
        "UPDATE leases SET expires_at='2000' WHERE holder LIKE 'setup:%'",
        [],
    )?;
    let err = svc.dismiss_start("interrupted", &attempt).err().unwrap();
    fs::write(path.join("release"), "")?;
    assert!(err.to_string().contains("creator still running"), "{err}");
    assert!(
        svc.build_start(&ticket.id, Some("interrupted"), None)
            .unwrap_err()
            .to_string()
            .contains("setup_running")
    );
    assert!(db.list_builds(true)?.is_empty());
    assert!(db.list_pending_wakes(Some("lead:interrupted"))?.is_empty());
    assert_eq!(fs::read_to_string(path.join("calls"))?, "once\n");
    Ok(())
}

fn planned_worktree(setup: &str) -> anyhow::Result<(TempDir, Service)> {
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    write_config(
        root,
        &format!("base_branch='main'\n[runtime]\nlease_ttl_seconds=2\n[commands]\nsetup={setup:?}"),
    );
    let svc = support::service_for_repo(root.into(), "user".into(), None)?;
    svc.init(false)?;
    let t = svc.ticket_create("Work", "Spec", "triage", None)?;
    svc.build_start_detailed(
        &t.id,
        Some("work"),
        None,
        &BuildStartOptions {
            plan_first: true,
            ..Default::default()
        },
    )?;
    Ok((tmp, svc))
}
fn named(root: &Path, args: &[&str]) -> Command {
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
    cmd.env("AB_BUILD", "work")
        .args(["--json", "worktree"])
        .args(args);
    cmd
}
fn named_ok(root: &Path, args: &[&str]) -> serde_json::Value {
    let out = named(root, args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn named_worktree_adoption_and_refused_retries_preserve_evidence() -> anyhow::Result<()> {
    let (tmp, svc) = planned_worktree("echo once >> marker")?;
    let root = tmp.path();
    let db = svc.open_board()?;
    for phase in ["created", "setup_done", "setup_running"] {
        db.conn().execute_batch(&format!("CREATE TRIGGER fence AFTER UPDATE OF phase ON change_intents WHEN NEW.phase='{phase}' BEGIN UPDATE leases SET expires_at='2000' WHERE holder=NEW.token; END;"))?;
        let create = ["create", phase, "--repo", "default", "--base", "main~1"];
        assert!(!named(root, &create).output()?.status.success());
        db.conn().execute_batch("DROP TRIGGER fence")?;
        let listing = named_ok(root, &["list"]);
        let pending = &listing["pending"][0];
        assert_eq!(pending["phase"], phase);
        assert!(pending.get("token").is_none() && pending.get("setup").is_none());
        let path = Path::new(pending["worktree_path"].as_str().unwrap());
        let evidence = || {
            db.conn()
                .query_row(
                    "SELECT token||phase||worktree_pin||start_sha FROM change_intents",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .unwrap()
        };
        let before = evidence();
        assert!(!named(root, &["create", phase]).output()?.status.success());
        if phase == "created" {
            // Simulate a crash after worktree add, before the created checkpoint.
            db.conn()
                .execute("UPDATE change_intents SET phase='creating'", [])?;
            let before = evidence();
            fs::write(path.join("keep"), "sentinel")?;
            assert!(!named(root, &create).output()?.status.success());
            assert_eq!(fs::read_to_string(path.join("keep"))?, "sentinel");
            fs::remove_file(path.join("keep"))?;
            let moved = path.with_file_name("moved");
            fs::rename(path, &moved)?;
            assert!(!named(root, &create).output()?.status.success());
            assert!(git::branch_exists(root, "ab/work-created")?);
            assert_eq!(before, evidence());
            fs::rename(moved, path)?;
        } else {
            assert_eq!(before, evidence())
        }
        if phase == "setup_running" {
            assert!(!named(root, &create).output()?.status.success());
            assert!(!path.join("marker").exists());
            let attempt = pending["attempt"].as_str().unwrap();
            let dismiss = ["dismiss", phase, "--attempt", attempt];
            assert!(
                !named(root, &["dismiss", phase, "--attempt", "stale"])
                    .output()?
                    .status
                    .success()
            );
            assert_eq!(named_ok(root, &dismiss)["dismissed"]["attempt"], attempt);
            assert!(path.exists());
            assert!(!named(root, &dismiss).output()?.status.success());
        } else {
            let result = named_ok(root, &create);
            assert_eq!(result["change"]["head_sha"], result["change"]["base_sha"]);
            assert_ne!(result["change"]["head_sha"], git::head_sha(root)?);
            assert_eq!(fs::read_to_string(path.join("marker"))?, "once\n");
        }
    }
    let listing = named_ok(root, &["list"]);
    assert_eq!(listing["changes"].as_array().unwrap().len(), 2);
    assert_eq!(listing["pending"], serde_json::json!([]));
    Ok(())
}

#[cfg(unix)]
#[test]
fn named_worktree_parallel_setups_and_live_abort_fence() -> anyhow::Result<()> {
    use std::process::Stdio;
    let (tmp, svc) = planned_worktree(
        "touch ready; for i in $(seq 1 240); do test -e release && exit 0; sleep 0.05; done; exit 1",
    )?;
    let root = tmp.path();
    let dir = svc.build_worktrees_root()?;
    let db = svc.open_board()?;
    let launch = |name: &str| {
        named(root, &["create", name])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut a = launch("a");
    let mut b = launch("b");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(dir.join("work-a/ready").exists() && dir.join("work-b/ready").exists()) {
        assert!(
            a.try_wait().unwrap().is_none()
                && b.try_wait().unwrap().is_none()
                && Instant::now() < deadline
        );
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(2200));
    for p in named_ok(root, &["list"])["pending"].as_array().unwrap() {
        assert!(
            db.get_active_lease(&format!("change:{}", p["attempt"].as_str().unwrap()))
                .unwrap()
                .is_some()
        );
    }
    assert!(svc.build_abort("work", None).is_err());
    assert!(
        !named(root, &["create", "a"])
            .output()
            .unwrap()
            .status
            .success()
    );
    a.kill().unwrap();
    a.wait().unwrap();
    db.conn().execute("UPDATE leases SET expires_at='2000' WHERE holder=(SELECT token FROM change_intents WHERE name='a')",[]).unwrap();
    let attempt: String = db
        .conn()
        .query_row(
            "SELECT attempt FROM change_intents WHERE name='a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !named(root, &["dismiss", "a", "--attempt", &attempt])
            .output()
            .unwrap()
            .status
            .success()
    );
    for name in ["work-a", "work-b"] {
        fs::write(dir.join(name).join("release"), "").unwrap();
    }
    assert!(b.wait()?.success());
    assert!(
        svc.merge_approve("work", None, false)
            .unwrap_err()
            .to_string()
            .contains("pending")
    );
    let result = svc.build_abort("work", None)?;
    assert!(result.warnings.iter().any(|s| s.contains("work-a")));
    assert!(dir.join("work-a/ready").exists());
    assert!(git::branch_exists(root, "ab/work-a")?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn named_worktree_registration_alias_and_ownership() -> anyhow::Result<()> {
    let (tmp, svc) = planned_worktree("exit 1")?;
    let root = tmp.path();
    let external = tempfile::tempdir()?;
    let tree = external.path().join("linked");
    run_git(
        root,
        &["worktree", "add", "-b", "linked", tree.to_str().unwrap()],
    );
    run_git(root, &["commit", "--allow-empty", "-m", "advance"]);
    let alias = external.path().join("alias");
    std::os::unix::fs::symlink(&tree, &alias)?;
    let path = alias.to_str().unwrap();
    let register = ["register", "bad", "--path", path];
    run_git(&tree, &["switch", "--detach"]);
    assert!(!named(root, &register).output()?.status.success());
    run_git(&tree, &["switch", "linked"]);
    let admin = root.join(".git/worktrees/linked/gitdir");
    let original = fs::read(&admin)?;
    fs::write(&admin, "/missing/worktree/.git\n")?;
    assert!(support::fixture_git(root, &["worktree", "list", "--porcelain"]).contains("prunable"));
    assert!(!named(root, &register).output()?.status.success());
    fs::write(admin, original)?;
    for args in [
        vec!["register", "bad", "--path", "."],
        vec!["register", "bad", "--path", path, "--branch", "wrong"],
        vec!["register", "bad", "--path", path, "--target", "linked"],
        vec!["register", "bad", "--path", path, "--base", "absent"],
    ] {
        assert!(!named(root, &args).output()?.status.success());
    }
    let result = named_ok(
        root,
        &["register", "first", "--path", path, "--base", "main"],
    );
    assert_eq!(result["change"]["worktree_path"], tree.to_str().unwrap());
    assert_eq!(result["change"]["base_sha"], git::head_sha(root)?);
    assert_ne!(result["change"]["base_sha"], result["change"]["head_sha"]);
    assert!(
        !named(
            root,
            &[
                "register",
                "other",
                "--path",
                tree.to_str().unwrap(),
                "--take-ownership"
            ]
        )
        .output()?
        .status
        .success()
    );
    svc.build_abort("work", None)?;
    assert!(tree.exists() && git::branch_exists(root, "linked")?);
    let ticket = svc.ticket_create("Again", "Spec", "triage", None)?;
    svc.build_start_detailed(
        &ticket.id,
        Some("again"),
        None,
        &BuildStartOptions {
            plan_first: true,
            ..Default::default()
        },
    )?;
    let owned = named_ok(
        root,
        &[
            "register",
            "second",
            "--path",
            path,
            "--take-ownership",
            "--build",
            "again",
        ],
    );
    assert_eq!(owned["change"]["owns_worktree"], true);
    svc.build_abort("again", None)?;
    assert!(!tree.exists() && !git::branch_exists(root, "linked")?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn named_worktree_collision_races_and_placement() -> anyhow::Result<()> {
    let (tmp, svc) = planned_worktree("true")?;
    let root = tmp.path();
    let dir = svc.build_worktrees_root()?;
    fs::create_dir_all(dir.join("exists"))?;
    std::os::unix::fs::symlink(dir.join("missing"), dir.join("dangling"))?;
    for path in [
        dir.join("exists"),
        dir.join("dangling"),
        dir.join("_merge-x"),
        root.join("outside"),
    ] {
        assert!(
            !named(root, &["create", "x", "--path", path.to_str().unwrap()])
                .output()?
                .status
                .success()
        );
    }
    assert!(
        !named(root, &["create", "x"])
            .env_remove("XDG_STATE_HOME")
            .env_remove("HOME")
            .output()?
            .status
            .success()
    );
    let alias = root.join(".autobuild/alias");
    std::os::unix::fs::symlink(&dir, &alias)?;
    for (a, b) in [
        (
            vec!["create", "same", "--branch", "first"],
            vec!["create", "same", "--branch", "second"],
        ),
        (
            vec!["create", "one", "--branch", "shared"],
            vec!["create", "two", "--branch", "shared"],
        ),
        (
            vec![
                "create",
                "left",
                "--path",
                dir.join("alias").to_str().unwrap(),
            ],
            vec![
                "create",
                "right",
                "--path",
                alias.join("alias").to_str().unwrap(),
            ],
        ),
    ] {
        let left = named(root, &a)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let right = named(root, &b).output().unwrap();
        let left = left.wait_with_output()?;
        assert_ne!(
            left.status.success(),
            right.status.success(),
            "{left:?} {right:?}"
        );
    }
    let list = named_ok(root, &["list"]);
    assert_eq!(list["pending"], serde_json::json!([]));
    assert_eq!(list["changes"].as_array().unwrap().len(), 3);
    Ok(())
}

#[test]
fn named_worktree_failed_dirty_setup_requires_manual_recovery() -> anyhow::Result<()> {
    for abort in [false, true] {
        let (tmp, svc) = planned_worktree("echo preserve >> dirty; exit 3")?;
        let root = tmp.path();
        let create = ["create", "failed"];
        assert!(!named(root, &create).output()?.status.success());
        let list = named_ok(root, &["list"]);
        let pending = &list["pending"][0];
        assert_eq!(pending["phase"], "cleanup_failed");
        let path = Path::new(pending["worktree_path"].as_str().unwrap());
        let sha = git::head_sha(path)?;
        assert!(!named(root, &create).output()?.status.success());
        assert_eq!(list, named_ok(root, &["list"]));
        if abort {
            assert!(
                svc.build_abort("work", None)?
                    .warnings
                    .iter()
                    .any(|w| w.contains("work-failed"))
            );
        } else {
            named_ok(
                root,
                &[
                    "dismiss",
                    "failed",
                    "--attempt",
                    pending["attempt"].as_str().unwrap(),
                ],
            );
        }
        assert_eq!(named_ok(root, &["list"])["pending"], serde_json::json!([]));
        assert_eq!(fs::read_to_string(path.join("dirty"))?, "preserve\n");
        assert_eq!(git::head_sha(path)?, sha);
        assert!(git::branch_exists(root, "ab/work-failed")?);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn named_worktree_independent_tampering_preserves_intent_and_git() -> anyhow::Result<()> {
    for fault in [
        "pin",
        "reflog",
        "detached",
        "commit",
        "setup",
        "parent",
        "registration",
    ] {
        let (tmp, svc) = planned_worktree("touch replayed")?;
        let root = tmp.path();
        let board = svc.open_board()?;
        let db = board.conn();
        db.execute_batch(
            "CREATE TRIGGER fence AFTER UPDATE OF phase ON change_intents WHEN NEW.phase='created'
            BEGIN UPDATE leases SET expires_at='2000' WHERE holder=NEW.token; END;",
        )?;
        let create = ["create", "test"];
        assert!(!named(root, &create).output()?.status.success());
        db.execute_batch("DROP TRIGGER fence")?;
        let list = named_ok(root, &["list"]);
        assert_eq!(list["pending"][0]["phase"], "created");
        let path = Path::new(list["pending"][0]["worktree_path"].as_str().unwrap());
        let parent = path.parent().unwrap();
        let admin = root.join(".git/worktrees/work-test");
        match fault {
            "pin" => {
                let old = parent.join("original");
                fs::rename(path, &old)?;
                fs::create_dir(path)?;
                for entry in fs::read_dir(&old)? {
                    let entry = entry?;
                    fs::rename(entry.path(), path.join(entry.file_name()))?;
                }
            }
            "reflog" => {
                let sha = git::head_sha(path)?;
                run_git(root, &["update-ref", "-d", "refs/heads/ab/work-test"]);
                run_git(root, &["update-ref", "refs/heads/ab/work-test", &sha]);
            }
            "detached" => run_git(path, &["switch", "--detach"]),
            "commit" => run_git(path, &["commit", "--allow-empty", "-m", "extra"]),
            "setup" => fs::write(
                root.join(CONFIG_FILE),
                "base_branch='main'\n[commands]\nsetup='touch changed'",
            )?,
            "parent" => {
                let moved = parent.with_file_name("moved");
                fs::rename(parent, &moved)?;
                std::os::unix::fs::symlink(moved, parent)?;
            }
            "registration" => fs::write(admin.join("gitdir"), "/missing/.git\n")?,
            _ => unreachable!(),
        }
        fs::write(parent.join("keep"), "sentinel")?;
        let evidence = || -> anyhow::Result<_> {
            let row = db.query_row("SELECT * FROM change_intents", [], |r| {
                (0..r.as_ref().column_count())
                    .map(|i| r.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })?;
            Ok((
                row,
                support::snapshot_tree(parent),
                support::fixture_git(root, &["show-ref"]),
                fs::read(admin.join("HEAD"))?,
                fs::read(admin.join("gitdir"))?,
                fs::read(root.join(".git/logs/refs/heads/ab/work-test"))?,
                fs::read_link(parent).ok(),
            ))
        };
        let before = evidence()?;
        assert!(!named(root, &create).output()?.status.success(), "{fault}");
        assert_eq!(before, evidence()?, "{fault}");
    }
    Ok(())
}

#[test]
fn named_worktree_inspectors_cannot_mutate() -> anyhow::Result<()> {
    let (tmp, svc) = planned_worktree("true")?;
    let root = tmp.path();
    named_ok(root, &["create", "first"]);
    support::managed_turn(root, "planner", "work", "trn_read");
    for actor in ["planner:work", "external:assistant"] {
        let run = |args: &[&str]| {
            let mut c = named(root, args);
            c.env("AB_ACTOR", actor);
            if actor.starts_with("planner") {
                c.env("AB_ROLE", "planner").env("AB_TURN_ID", "trn_read");
            }
            c.output().unwrap()
        };
        let out = run(&["list"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out.stdout)?["changes"][0]["name"],
            "first"
        );
        for args in [
            &["create", "bad"][..],
            &["register", "bad", "--path", "."],
            &["dismiss", "bad", "--attempt", "stale"],
        ] {
            let out = run(args);
            assert!(
                !out.status.success()
                    && String::from_utf8_lossy(&out.stderr).contains("permission denied"),
                "{actor} {out:?}"
            );
        }
    }
    assert_eq!(
        svc.open_board()?
            .get_build_by_slug("work")?
            .unwrap()
            .change_count,
        1
    );
    Ok(())
}

#[test]
fn named_worktree_reservation_excludes_writers_holds_and_landing() -> anyhow::Result<()> {
    let (tmp, svc) = planned_worktree("true")?;
    let root = tmp.path();
    named_ok(root, &["create", "first"]);
    let mut db = svc.open_board()?;
    let id = db.get_build_by_slug("work")?.unwrap().id;
    let refused = || {
        let out = named(root, &["create", "next"]).output().unwrap();
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("active writer/landing"),
            "{out:?}"
        );
        assert_eq!(named_ok(root, &["list"])["pending"], serde_json::json!([]));
        assert!(!git::branch_exists(root, "ab/work-next").unwrap());
    };
    for lease in ["worktree-write:work", "finalize:work"] {
        assert!(db.acquire_lease(lease, "busy", 60)?);
        refused();
        db.release_lease(lease, Some("busy"))?;
    }
    let turn = db.start_turn_run(None, "lead:work", Some(&id), "sh:true", None, None)?;
    assert!(db.place_hold(&turn.id, "test orphan", None)?);
    refused();
    db.conn().execute(
        "UPDATE turn_runs SET reconcile_hold=NULL,ended_at='done' WHERE id=?",
        [turn.id],
    )?;
    let job = db.enqueue_specialist_job(&id, "coder", None, "write", true, false)?;
    refused();
    db.conn().execute(
        "UPDATE specialist_jobs SET status='running' WHERE id=?",
        [job.id],
    )?;
    refused();
    Ok(())
}

#[test]
fn named_worktree_and_start_reservations_exclude_each_other() -> anyhow::Result<()> {
    let (tmp, svc) = planned_worktree("true")?;
    let root = tmp.path();
    let db = svc.open_board()?;
    let ticket = svc.ticket_create("Other", "Spec", "triage", None)?;
    let repo = git::common_dir(root)?;
    let dir = svc.build_worktrees_root()?;
    for by_branch in [false, true] {
        let branch = if by_branch {
            "ab/work-next"
        } else {
            "ab/unrelated"
        };
        let path = dir.join(if by_branch { "unrelated" } else { "work-next" });
        let args = rusqlite::params![ticket.id, repo.to_str(), branch, path.to_str()];
        db.conn().execute("INSERT INTO start_intents(ticket_id,attempt,token,slug,request,prior_status,repository_id,branch,worktree_path,phase)
            VALUES(?,'start','token','start','{}','triage',?,?,?,'reserved')",args)?;
        let out = named(root, &["create", "next"]).output()?;
        assert!(
            !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("pending start"),
            "{out:?}"
        );
        db.conn().execute("DELETE FROM start_intents", [])?;
        db.conn().execute("INSERT INTO change_intents(build_id,attempt,token,name,request,repository_id,branch,physical_path,phase)
            SELECT id,'change','token','next','{}',?,?,?,'reserved' FROM builds WHERE slug='work'",rusqlite::params![repo.to_str(),branch,path.to_str()])?;
        let err = svc
            .build_start(&ticket.id, Some("work-next"), None)
            .unwrap_err();
        assert!(format!("{err:#}").contains("already taken"), "{err:#}");
        db.conn().execute("DELETE FROM change_intents", [])?;
        assert!(!dir.join("work-next").exists());
        assert!(!git::branch_exists(root, "ab/work-next")?);
    }
    Ok(())
}

#[test]
fn explicit_completion_releases_claim_and_announces_dependents_once() -> anyhow::Result<()> {
    use autobuild::service::BuildStartOptions;
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path();
    write_config(root, "base_branch='main-v2'\n[verify]\ncommands=['true']\n");
    let svc = support::service_for_repo(root.to_owned(), "user".into(), None)?;
    svc.init(false)?;
    let parent = svc.ticket_create("Decision", "Spec", "ready", None)?;
    let child = svc.ticket_create("Implementation", "Spec", "ready", None)?;
    svc.ticket_block(&child.id, &parent.id)?;
    let b = svc.build_start_with_options(
        &parent.id,
        Some("decision"),
        None,
        &BuildStartOptions {
            plan_first: true,
            ..Default::default()
        },
    )?;
    let before = svc.msg_read("intake", None, None, 100)?.len();
    let db = svc.open_board()?;
    db.conn().execute(
        "INSERT INTO turn_runs(id,actor,build_id,runner,started_at,transcript_path,reconcile_hold)
        VALUES('trn_held','lead:decision',?,'test','2026-01-01T00:00:00Z','x','held')",
        [&b.id],
    )?;
    let res = svc.build_complete("decision", "Accepted")?;
    assert!(res.effects_pending && res.landed.is_empty());
    assert_eq!(res.build.status, "merged");
    assert_eq!(svc.ticket_show(&parent.id)?.status, "done");
    assert!(svc.ticket_show(&child.id)?.blockers_resolved);
    assert!(
        db.get_active_lease(&format!("ticket:{}", parent.id))?
            .is_none()
    );
    assert_eq!(svc.msg_read("intake", None, None, 100)?.len(), before);
    assert!(svc.build_start(&parent.id, Some("second"), None).is_err());
    db.conn().execute("UPDATE turn_runs SET reconcile_hold=NULL,ended_at='2026-01-01T01:00:00Z',outcome='interrupted' WHERE id='trn_held'",[])?;
    for _ in 0..2 {
        let result = svc.build_complete("decision", "retry")?;
        assert!(!result.effects_pending);
        assert_eq!(result.build.summary, "Accepted");
    }
    assert_eq!(svc.msg_read("intake", None, None, 100)?.len(), before + 1);
    assert!(
        !db.conn()
            .prepare("SELECT 1 FROM build_finalizations")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn automatic_build_extended_to_two_waits_for_explicit_completion() -> anyhow::Result<()> {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path();
    write_config(root, "base_branch='main-v2'\n[verify]\ncommands=['true']\n");
    let svc = support::service_for_repo(root.to_owned(), "user".into(), None)?;
    svc.init(false)?;
    stage_init_skills(root);
    run_git(root, &["commit", "-m", "commit vendored skills"]);
    let t = svc.ticket_create("Pair", "Spec", "ready", None)?;
    let b = svc.build_start(&t.id, Some("pair"), None)?;
    let db = svc.open_board()?;
    let first = db.single_change(&b.id)?;
    let ab = || support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
    let run = |args: &[&str]| {
        let output = ab().env("AB_ACTOR", "user").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["worktree", "create", "second", "--build", "pair"]);
    run(&[
        "merge",
        "complete",
        "pair",
        "--change",
        &first.name,
        "--force",
    ]);
    assert!(svc.build_complete("pair", "too soon").is_err());
    run(&["merge", "complete", "pair", "--change", "second", "--force"]);
    assert_eq!(db.get_build_by_slug("pair")?.unwrap().status, "active");
    let result = svc.build_complete("pair", "Accepted")?;
    assert!(!result.effects_pending);
    assert_eq!(result.landed.len(), 2);
    assert_eq!(svc.ticket_show(&t.id)?.status, "done");
    Ok(())
}

#[test]
fn dismiss_failed_checkout_start_preserves_files_and_unlocks_ticket() -> anyhow::Result<()> {
    let tmp = init_temp_repo("main");
    let root = tmp.path();
    write_config(
        root,
        "base_branch='main'\n[commands]\nsetup='echo ignored > .gitignore; echo keep > ignored; echo preserve > unexpected; echo secret-stderr >&2; exit 3'",
    );
    let svc = support::service_for_repo(root.into(), "user".into(), None)?;
    svc.init(false)?;
    let ticket = svc.ticket_create("Stranded", "Spec", "triage", None)?;
    let run = |args: &[&str], ok: bool| {
        let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), ok, "{args:?}: {out:?}");
        String::from_utf8(if ok { out.stdout } else { out.stderr }).unwrap()
    };
    for cmd in ["pending-start", "dismiss-start"] {
        assert!(run(&["build", cmd, "--help"], true).contains("SLUG"));
    }
    let start = ["build", "start", &ticket.id, "--slug", "stuck"];
    assert!(run(&start, false).contains("reconcile manually"));
    let hint = run(&start, false);
    assert!(
        hint.contains("ab build pending-start stuck")
            && hint.contains("ab build dismiss-start stuck --attempt")
            && !hint.contains("secret-stderr"),
        "{hint}"
    );
    let inspect = ["build", "pending-start", "stuck"];
    // Admission persists a Board identity even for later unmanaged CLI calls.
    let mut context = autobuild::context::RuntimeContext::legacy_for_up(root)?;
    let _admission = context.admit(&[])?;
    let child = context.identity.child(root.into(), Some("default".into()));
    let text = run(&inspect, true);
    assert!(text.contains("cleanup_failed") && !text.contains("secret-stderr"));
    let json = run(&["--json", "build", "pending-start", "stuck"], true);
    let p = &serde_json::from_str::<serde_json::Value>(&json)?["pending"];
    assert_eq!(p.as_object().unwrap().len(), 6);
    assert_eq!(p["branch"], "ab/stuck");
    let path = Path::new(p["worktree_path"].as_str().unwrap());
    let attempt = p["attempt"].as_str().unwrap();
    let dismiss = [
        "build",
        "dismiss-start",
        "stuck",
        "--attempt",
        attempt,
        "--json",
    ];
    for args in [&inspect[..], &dismiss[..]] {
        let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
        child.apply(&mut cmd);
        let out = cmd.env("AB_ACTOR", "user").args(args).output()?;
        assert!(
            !out.status.success()
                && out.stdout.is_empty()
                && String::from_utf8_lossy(&out.stderr).contains("permission denied"),
            "{out:?}"
        );
        for (key, value) in [
            ("AB_ACTOR", "lead:other"),
            ("AB_HOOK", "setup"),
            ("AB_ROLE", "coder"),
        ] {
            let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root)
                .env(key, value)
                .args(args)
                .output()?;
            assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        }
    }
    assert!(
        run(
            &[
                "build",
                "dismiss-start",
                "stuck",
                "--attempt",
                &uuid::Uuid::new_v4().to_string()
            ],
            false
        )
        .contains("stale")
    );
    let result: serde_json::Value = serde_json::from_str(&run(&dismiss, true))?;
    assert_eq!(&result["dismissed"], p);
    assert!(result["warnings"].to_string().contains("--slug FRESH"));
    run(&dismiss, false);
    assert_eq!(fs::read_to_string(path.join("ignored"))?, "keep\n");
    assert_eq!(fs::read_to_string(path.join("unexpected"))?, "preserve\n");
    assert!(git::branch_exists(root, "ab/stuck")?);
    write_config(root, "base_branch='main'");
    run(&["build", "start", &ticket.id, "--slug", "fresh"], true);
    assert!(svc.open_board()?.get_build_by_slug("fresh")?.is_some());
    Ok(())
}
