use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use tempfile::TempDir;

use autobuild::config::{Config, board_db_path};
use autobuild::git;
use autobuild::service::Service;
use autobuild::supervisor::Supervisor;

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

fn wait_until_idle(sup: &Supervisor, max_ticks: usize) {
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

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    let init = director.init(false).unwrap();
    assert!(Path::new(&init.db_path).exists());
    assert!(init.skills_installed.contains(&"ab-director".to_string()));
    assert!(init.skills_installed.contains(&"ab-tester".to_string()));
    run_git(&root, &["add", ".agents"]);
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
    assert_eq!(build.target_branch, "main-v2");
    assert!(Path::new(&build.worktree_path).exists());

    // Duplicate claim on the same ticket must fail due to lease.
    assert!(
        director
            .build_start(&ticket.id, Some("dup-hello"), None)
            .is_err()
    );

    // Non-director (`lead:add-hello`) cannot approve a merge.
    let lead = Service::for_repo(
        root.clone(),
        "lead:add-hello".into(),
        Some("add-hello".into()),
    )
    .unwrap();
    assert!(lead.merge_approve("add-hello", None).is_err());

    // Director cannot merge before a clean passing Verify Receipt exists.
    assert!(director.merge_approve("add-hello", None).is_err());

    // Write hello.txt WITHOUT committing -> verify passes command, but receipt is marked dirty.
    let wt = Path::new(&build.worktree_path);
    fs::write(wt.join("hello.txt"), "hello world\n").unwrap();
    let dirty_receipt = lead.verify_build(None).unwrap();
    assert!(dirty_receipt.passed);
    assert!(
        !dirty_receipt.clean,
        "uncommitted file must mark receipt dirty"
    );
    assert!(director.merge_approve("add-hello", None).is_err());

    // Commit cleanly and re-verify -> clean passing receipt.
    run_git(wt, &["add", "hello.txt"]);
    run_git(wt, &["commit", "-m", "add hello.txt"]);
    let clean_receipt = lead.verify_build(None).unwrap();
    assert!(clean_receipt.passed);
    assert!(clean_receipt.clean);

    // Director approves and executes local merge into main-v2.
    let merged = director.merge_approve("add-hello", None).unwrap();
    assert_eq!(merged.build.status, "merged");
    assert_eq!(
        merged.receipt_id.as_deref(),
        Some(clean_receipt.id.as_str())
    );
    assert!(root.join("hello.txt").exists());
    assert!(!wt.exists(), "worktree should be cleaned up after merge");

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
  "$AB" msg post "build-$AB_BUILD" "Implemented feature.txt and ab verify passed."
fi
"#
    );
    fs::write(&fake_runner, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_runner).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_runner, perms).unwrap();
    }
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

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    run_git(&root, &["add", ".agents"]);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);
    let ticket = director
        .ticket_create("Add feature file", "Create feature.txt", "ready", None)
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("feature-file"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let sup = Supervisor::new(root.clone(), cfg);
    wait_until_idle(&sup, 80);

    // Build Lead should have spawned coder, coder committed + verified, lead posted in #merges.
    let detail = director.build_show(Some(&build.slug)).unwrap();
    assert_eq!(detail.build.status, "ready_to_merge");
    assert_eq!(detail.build.verify_status, "passed");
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
    let merged = director.merge_approve(&build.slug, None).unwrap();
    assert_eq!(merged.build.status, "merged");
    assert_eq!(
        fs::read_to_string(root.join("feature.txt")).unwrap().trim(),
        "built by specialist"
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

[runtime]
default_turns_budget = 1
turn_timeout_seconds = 30

[verify]
commands = ["true"]

[roles.default]
runner = "sh:cat >/dev/null"
"#,
    );

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Budget test", "Spec", "ready", None)
        .unwrap();
    let b = director
        .build_start(&t.id, Some("budget-cap"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let sup = Supervisor::new(root.clone(), cfg);
    // Turn 1 runs cleanly (uses 1/1 budget).
    wait_until_idle(&sup, 40);
    let after_one = director.build_show(Some(&b.slug)).unwrap().build;
    assert_eq!(after_one.turns_used, 1);
    assert_eq!(after_one.status, "active");

    // Post another message to wake lead -> budget 1/1 exhausted -> pauses & escalates.
    director
        .msg_post("build-budget-cap", "@lead another turn please", None, &[])
        .unwrap();
    wait_until_idle(&sup, 40);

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
    wait_until_idle(&sup, 40);
    let resumed = director.build_show(Some(&b.slug)).unwrap().build;
    assert_eq!(resumed.status, "active");
    assert_eq!(resumed.turns_used, 2);
    assert_eq!(resumed.turns_budget, 3);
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

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Timer test", "Spec", "ready", None)
        .unwrap();
    director
        .build_start(&t.id, Some("timer-check"), None)
        .unwrap();

    let lead = Service::for_repo(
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
        .read_messages(Some("build-timer-check"), None, None, 50)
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

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    run_git(&root, &["add", ".agents"]);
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
        Path::new(&b1.worktree_path).join("README.md"),
        "# Version A\n",
    )
    .unwrap();
    run_git(Path::new(&b1.worktree_path), &["add", "README.md"]);
    run_git(Path::new(&b1.worktree_path), &["commit", "-m", "version A"]);
    director.verify_build(Some("edit-a")).unwrap();

    fs::write(
        Path::new(&b2.worktree_path).join("README.md"),
        "# Version B\n",
    )
    .unwrap();
    run_git(Path::new(&b2.worktree_path), &["add", "README.md"]);
    run_git(Path::new(&b2.worktree_path), &["commit", "-m", "version B"]);
    director.verify_build(Some("edit-b")).unwrap();

    // Build A lands cleanly.
    director.merge_approve("edit-a", None).unwrap();

    // Build B conflicts -> refuses cleanly, leaves main checkout clean, notifies @lead:edit-b.
    let err = director.merge_approve("edit-b", None).unwrap_err();
    assert!(err.to_string().contains("conflicted") || err.to_string().contains("failed"));
    assert!(
        git::is_clean(&root).unwrap(),
        "main checkout must remain clean after aborted merge"
    );
    let merges = director.msg_read("merges", None, None, 20).unwrap();
    assert!(merges.iter().any(|m| m.body.contains("@lead:edit-b")));
}
