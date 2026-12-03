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

#[test]
fn build_abort_enforces_authority_tears_down_state_and_allows_restart() {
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
    run_git(&root, &["add", ".agents"]);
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
    let wt1 = Path::new(&b1.worktree_path);
    fs::write(wt1.join("committed.txt"), "unmerged commit\n").unwrap();
    run_git(wt1, &["add", "committed.txt"]);
    run_git(wt1, &["commit", "-m", "wip commit"]);
    fs::write(wt1.join("untracked.txt"), "dirty file\n").unwrap();

    // Seed queued & running specialist jobs, pending wakes, and timers.
    let lead1 = Service::for_repo(
        root.clone(),
        "lead:abort-me".into(),
        Some("abort-me".into()),
    )
    .unwrap();
    let coder1 = Service::for_repo(
        root.clone(),
        "coder:abort-me".into(),
        Some("abort-me".into()),
    )
    .unwrap();
    let lead2 =
        Service::for_repo(root.clone(), "lead:keep-me".into(), Some("keep-me".into())).unwrap();

    let queued_job = lead1
        .spawn_specialist("planner", "Draft plan", None, None)
        .unwrap();
    let running_job = lead1
        .spawn_specialist("coder", "In-flight work", None, None)
        .unwrap();
    {
        let mut board = autobuild::board::Board::open_and_init(&board_db_path(&root)).unwrap();
        assert!(board.mark_specialist_running(&running_job.id).unwrap());
    }
    let keep_job = lead2
        .spawn_specialist("planner", "Keep plan", None, None)
        .unwrap();

    // Timer targeting lead:abort-me in another channel + timer targeting director in #build-abort-me
    // + unrelated control timer in #general.
    let tmr_lead = lead1
        .timer_set(300, "lead reminder", Some("general"), Some("lead:abort-me"))
        .unwrap();
    let tmr_channel = director
        .timer_set(
            300,
            "channel reminder",
            Some("build-abort-me"),
            Some("director"),
        )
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
    assert!(!git::branch_exists(&root, &b1.branch).unwrap());
    assert!(Path::new(&b2.worktree_path).exists());
    assert!(git::branch_exists(&root, &b2.branch).unwrap());

    // Audit posts exist in both #build-abort-me and #general with ticket attachment.
    let build_msgs = director.msg_read("build-abort-me", None, None, 50).unwrap();
    let build_audit = build_msgs
        .iter()
        .find(|m| m.body.contains("aborted by `director`") && m.body.contains("superseded"))
        .expect("expected audit post in #build-abort-me");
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
    director.merge_approve("keep-me", None).unwrap();
    let merged_err = director.build_abort("keep-me", None).unwrap_err();
    assert!(merged_err.to_string().contains("already merged"));

    // Even if an in-flight specialist finishes after abort and directly enqueues a wake,
    // supervisor drains it without launching a turn.
    board
        .enqueue_wake(
            "lead:abort-me",
            "specialist_done",
            Some("build-abort-me"),
            None,
        )
        .unwrap();
    let cfg = Config::load(&root).unwrap();
    let sup = Supervisor::new(root.clone(), cfg);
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

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    run_git(&root, &["add", ".agents"]);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    let t1 = director
        .ticket_create("CLI test 1", "Spec", "ready", None)
        .unwrap();
    let b1 = director.build_start(&t1.id, Some("demo"), None).unwrap();

    // Non-director/non-user actor via CLI exits non-zero with permission denied.
    let denied = Command::new(ab_bin)
        .current_dir(&root)
        .env_remove("AB_REPO_ROOT")
        .env_remove("AB_BUILD")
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
    fs::remove_dir_all(&b1.worktree_path).unwrap();
    let ok = Command::new(ab_bin)
        .current_dir(&root)
        .env_remove("AB_REPO_ROOT")
        .env_remove("AB_BUILD")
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

    let closed_out = Command::new(ab_bin)
        .current_dir(&root)
        .env_remove("AB_REPO_ROOT")
        .env_remove("AB_BUILD")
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
    let human = Command::new(ab_bin)
        .current_dir(&root)
        .env_remove("AB_REPO_ROOT")
        .env_remove("AB_BUILD")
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

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    run_git(&root, &["add", ".agents"]);
    run_git(&root, &["commit", "-m", "commit vendored skills"]);

    // 1. Locked worktree: DB teardown commits and audit messages post, while Git cleanup
    //    errors are reported in `warnings`.
    let t_lock = director
        .ticket_create("Locked worktree test", "Spec", "ready", None)
        .unwrap();
    let b_lock = director
        .build_start(&t_lock.id, Some("locked-wt"), None)
        .unwrap();
    run_git(&root, &["worktree", "lock", &b_lock.worktree_path]);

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
            .msg_read("build-locked-wt", None, None, 20)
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
    run_git(&root, &["worktree", "unlock", &b_lock.worktree_path]);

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
            .msg_read("build-audit-warn", None, None, 20)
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

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    let user = Service::for_repo(root.clone(), "user".into(), None).unwrap();
    director.init(false).unwrap();
    run_git(&root, &["add", ".agents"]);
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
    director.merge_approve("merged-b", None).unwrap();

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

    // Posting to #build-aborted-b and mentioning @lead:aborted-b in #general must not wake lead:aborted-b.
    director
        .msg_post("build-aborted-b", "@lead post-mortem comment", None, &[])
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

    // Posting to #build-merged-b and mentioning @lead:merged-b in #general must not wake lead:merged-b.
    director
        .msg_post("build-merged-b", "@lead follow-up note", None, &[])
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
        .msg_post("build-active-b", "Status check", None, &[])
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
