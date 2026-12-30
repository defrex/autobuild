//! ADR 016: IC-only concurrency cap and the periodic Director health check, exercised through
//! the real supervisor tick.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::{CONFIG_FILE, Config, board_db_path};
use autobuild::runner::CancelReason;
use autobuild::service::Service;
use autobuild::supervisor::{Supervisor, SupervisorLogBuffer, SupervisorLogSink};

mod support;

const OLD: &str = "2020-01-01T00:00:00Z";
/// The prompt section itself (the Director skill text has its own `## Health Check` heading).
const SECTION: &str = "## Health Check\nPeriodic health check";

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Temp repo with `autobuild.toml` committed, `ab init` done and skills committed.
fn setup(config: &str) -> (TempDir, PathBuf, Service) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    run_git(&root, &["init", "-b", "main-v2"]);
    run_git(&root, &["config", "user.email", "test@autobuild.local"]);
    run_git(&root, &["config", "user.name", "Autobuild Test"]);
    fs::write(root.join("README.md"), "# Test\n").unwrap();
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n*.gate\n*.lock\n*.txt\n",
    )
    .unwrap();
    fs::write(root.join(CONFIG_FILE), config).unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-m", "initial"]);
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    svc.init(false).unwrap();
    run_git(&root, &["add", "-A"]);
    run_git(&root, &["commit", "-m", "skills"]);
    (tmp, root, svc)
}

fn board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

fn supervisor(root: &Path) -> (Supervisor, Arc<SupervisorLogBuffer>) {
    let buffer = Arc::new(SupervisorLogBuffer::new(500));
    let sink = SupervisorLogSink::buffered(Arc::clone(&buffer), root.join("supervisor-test.log"));
    let sup = Supervisor::with_log_sink(root.to_path_buf(), Config::load(root).unwrap(), sink);
    (sup, buffer)
}

fn logs(buffer: &SupervisorLogBuffer) -> Vec<String> {
    buffer.snapshot().into_iter().map(|e| e.message).collect()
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
    panic!("supervisor never went idle");
}

/// Makes the health check due now: every anchor (`#general` creation, Director launches, prior
/// health wakes) moves far into the past and no Director wake is pending.
fn make_due(root: &Path) {
    board(root)
        .conn()
        .execute_batch(&format!(
            "UPDATE channels SET created_at = '{OLD}' WHERE id = 'general';
             UPDATE turn_runs SET started_at = '{OLD}' WHERE actor = 'director';
             UPDATE wakes SET created_at = '{OLD}'
                 WHERE target = 'director' AND reason = 'health_check';
             UPDATE wakes SET status = 'done' WHERE target = 'director';"
        ))
        .unwrap();
}

fn health_wakes(root: &Path, status: Option<&str>) -> Vec<(i64, String)> {
    let b = board(root);
    let mut stmt = b
        .conn()
        .prepare(
            "SELECT id, status FROM wakes
             WHERE target = 'director' AND reason = 'health_check'
               AND (?1 IS NULL OR status = ?1)
             ORDER BY id",
        )
        .unwrap();
    stmt.query_map([status], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn director_turns(root: &Path) -> i64 {
    board(root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'director'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

fn interactive_config(interval: u64) -> String {
    format!(
        r#"base_branch = "main-v2"

[director]
mode = "interactive"
health_check_interval_seconds = {interval}

[runtime]
poll_interval_ms = 50
turn_timeout_seconds = 60

[roles.default]
runner = "sh:cat >/dev/null"
"#
    )
}

fn write_executable(path: &Path, body: &str) {
    support::write_exec(path, body);
}

/// Runner script that blocks until `gate` exists (bounded), after recording `ready`.
fn barrier_script(root: &Path, name: &str, gate: &Path) -> PathBuf {
    let script = root.join(format!("{name}.sh"));
    let ready = root.join(format!("{name}.ready.txt"));
    write_executable(
        &script,
        &format!(
            "#!/usr/bin/env bash\ncat >/dev/null\ntouch \"{ready}\"\ni=0\nwhile [ ! -f \"{gate}\" ] && [ \"$i\" -lt 600 ]; do sleep 0.05; i=$((i + 1)); done\n",
            ready = ready.display(),
            gate = gate.display()
        ),
    );
    script
}

struct ReleaseOnDrop(Vec<PathBuf>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::write(p, "go\n");
        }
    }
}

// --- R1: IC-only concurrency cap ----------------------------------------------------------------

#[test]
fn coordinator_wakes_dispatch_while_specialist_cap_saturated() {
    let tmp_side = TempDir::new().unwrap();
    let gate = tmp_side.path().join("planner.gate");
    let _release = ReleaseOnDrop(vec![gate.clone()]);
    let planner = barrier_script(tmp_side.path(), "planner", &gate);
    let (_tmp, root, director) = setup(&format!(
        r#"base_branch = "main-v2"

[director]
runner = "sh:cat >/dev/null"
health_check_interval_seconds = 0

[runtime]
max_concurrent_turns = 1
poll_interval_ms = 50
turn_timeout_seconds = 60

[roles.default]
runner = "sh:cat >/dev/null"

[roles.planner]
runner = "cmd:{}"
"#,
        planner.display()
    ));
    let ticket = director
        .ticket_create("Cap", "Spec", "ready", None)
        .unwrap();
    director.build_start(&ticket.id, Some("cap"), None).unwrap();
    let (mut sup, _logs) = supervisor(&root);
    wait_until_idle(&mut sup, 80);

    let lead =
        support::service_for_repo(root.clone(), "lead:cap".into(), Some("cap".into())).unwrap();
    lead.spawn_specialist("planner", "plan", None, Some("cap"), false)
        .unwrap();
    assert_eq!(sup.tick_once().unwrap(), 1);
    assert_eq!(sup.active_specialist_count(), 1);
    wait_until(
        Duration::from_secs(10),
        || tmp_side.path().join("planner.ready.txt").exists(),
        "planner running",
    );

    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.msg_post("general", "status please", None, &[])
        .unwrap();
    user.msg_post("cap", "@lead:cap ping", None, &[]).unwrap();
    let before_director = director_turns(&root);
    let before_lead: i64 = board(&root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'lead:cap'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    // The specialist cap is saturated, yet both coordinator turns launch in one tick.
    assert_eq!(sup.tick_once().unwrap(), 2);
    assert_eq!(sup.active_specialist_count(), 1, "planner still running");
    assert_eq!(director_turns(&root), before_director + 1);
    let after_lead: i64 = board(&root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'lead:cap'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(after_lead, before_lead + 1);

    fs::write(&gate, "go\n").unwrap();
    wait_until_idle(&mut sup, 200);
}

#[test]
fn coordinator_turns_do_not_consume_specialist_slots() {
    let tmp_side = TempDir::new().unwrap();
    let gate = tmp_side.path().join("lead.gate");
    let _release = ReleaseOnDrop(vec![gate.clone()]);
    let lead_script = barrier_script(tmp_side.path(), "lead", &gate);
    let (_tmp, root, director) = setup(&format!(
        r#"base_branch = "main-v2"

[director]
mode = "interactive"
health_check_interval_seconds = 0

[runtime]
max_concurrent_turns = 1
poll_interval_ms = 50
turn_timeout_seconds = 60

[roles.default]
runner = "sh:cat >/dev/null"

[roles.lead]
runner = "cmd:{}"
"#,
        lead_script.display()
    ));
    let ticket = director
        .ticket_create("Slots", "Spec", "ready", None)
        .unwrap();
    director
        .build_start(&ticket.id, Some("slots"), None)
        .unwrap();
    let (mut sup, _logs) = supervisor(&root);

    // The kickoff wake launches the (blocking) Lead.
    assert_eq!(sup.tick_once().unwrap(), 1);
    wait_until(
        Duration::from_secs(10),
        || tmp_side.path().join("lead.ready.txt").exists(),
        "lead running",
    );
    assert_eq!(sup.active_count(), 1);
    assert_eq!(sup.active_specialist_count(), 0);

    let lead =
        support::service_for_repo(root.clone(), "lead:slots".into(), Some("slots".into())).unwrap();
    lead.spawn_specialist("planner", "plan", None, Some("slots"), false)
        .unwrap();
    // cap = 1 and one coordinator is running: the planner still gets the slot.
    assert_eq!(sup.tick_once().unwrap(), 1);
    assert_eq!(sup.active_specialist_count(), 1);

    fs::write(&gate, "go\n").unwrap();
    wait_until_idle(&mut sup, 200);
}

// --- R2: health-check trigger -------------------------------------------------------------------

// Start the first interval after setup, regardless of how long the initial ticks took.
fn start_interactive_health_checks(root: &Path) {
    board(root)
        .conn()
        .execute(
            "UPDATE channels SET created_at = ?1 WHERE id = 'general'",
            [chrono::Utc::now().to_rfc3339()],
        )
        .unwrap();
    fs::write(root.join(CONFIG_FILE), interactive_config(60)).unwrap();
}

#[test]
fn health_check_enqueued_on_tick_when_due() {
    let (_tmp, root, svc) = setup(&interactive_config(0));
    let ticket = svc.ticket_create("Work", "Spec", "ready", None).unwrap();
    svc.build_start(&ticket.id, Some("work"), None).unwrap();
    let (mut sup, buffer) = supervisor(&root);
    wait_until_idle(&mut sup, 80);

    start_interactive_health_checks(&root);
    sup.tick_once().unwrap();
    assert_eq!(sup.config.director.health_check_interval_seconds, 60);
    assert!(health_wakes(&root, None).is_empty());

    // 1. An active build is work.
    make_due(&root);
    sup.tick_once().unwrap();
    let pending = health_wakes(&root, Some("pending"));
    assert_eq!(pending.len(), 1);
    assert!(
        logs(&buffer).iter().any(|l| l
            == &format!(
                "[ab up] director health check enqueued (wake {})",
                pending[0].0
            )),
        "{:?}",
        logs(&buffer)
    );

    // 2. Only an unblocked ready ticket (the aborted build's ticket is `ready` again).
    svc.build_abort("work", Some("test")).unwrap();
    assert!(svc.build_list(false).unwrap().is_empty());
    make_due(&root);
    sup.tick_once().unwrap();
    assert_eq!(health_wakes(&root, Some("pending")).len(), 1);

    // 3. Only a blocked ready ticket: no work, no wake.
    let prereq = svc.ticket_create("Prereq", "Spec", "triage", None).unwrap();
    svc.ticket_block(&ticket.id, &prereq.id).unwrap();
    make_due(&root);
    sup.tick_once().unwrap();
    assert!(health_wakes(&root, Some("pending")).is_empty());
}

#[test]
fn health_check_disabled_when_interval_zero() {
    let (_tmp, root, svc) = setup(&interactive_config(0));
    let ticket = svc.ticket_create("Work", "Spec", "ready", None).unwrap();
    svc.build_start(&ticket.id, Some("work"), None).unwrap();
    let (mut sup, _logs) = supervisor(&root);
    wait_until_idle(&mut sup, 80);
    make_due(&root);
    for _ in 0..3 {
        sup.tick_once().unwrap();
    }
    assert!(health_wakes(&root, None).is_empty());

    // Hot reload 0 -> 5 takes effect on the next tick.
    fs::write(root.join(CONFIG_FILE), interactive_config(5)).unwrap();
    sup.tick_once().unwrap();
    assert_eq!(sup.config.director.health_check_interval_seconds, 5);
    assert_eq!(health_wakes(&root, Some("pending")).len(), 1);
}

fn assert_single_pending_health_wake(root: &Path, sup: &mut Supervisor) {
    // Setup can span an interval. make_due completes any earlier wakes but retains them.
    let mut expected = health_wakes(root, None);
    assert!(expected.iter().all(|(_, status)| status == "done"));

    sup.tick_once().unwrap();
    let pending = health_wakes(root, Some("pending"));
    assert_eq!(pending.len(), 1);
    expected.extend(pending);
    assert_eq!(health_wakes(root, None), expected);

    // Cross the one-second interval with the same wake still pending.
    for _ in 0..4 {
        thread::sleep(Duration::from_millis(300));
        sup.tick_once().unwrap();
        assert_eq!(health_wakes(root, None), expected);
    }
}

#[test]
fn pending_health_wake_does_not_multiply() {
    let (_tmp, root, svc) = setup(&interactive_config(1));
    let ticket = svc.ticket_create("Work", "Spec", "ready", None).unwrap();
    svc.build_start(&ticket.id, Some("work"), None).unwrap();
    let (mut sup, _logs) = supervisor(&root);
    wait_until_idle(&mut sup, 80);
    make_due(&root);
    assert_single_pending_health_wake(&root, &mut sup);
}

#[test]
fn pending_health_wake_does_not_multiply_under_director_fallback_hold() {
    let config = r#"base_branch = "main-v2"

[director]
runner = "sh:cat >/dev/null"
health_check_interval_seconds = 1

[runtime]
poll_interval_ms = 50
turn_timeout_seconds = 60

[roles.default]
runner = "sh:cat >/dev/null"
"#;
    let (_tmp, root, svc) = setup(config);
    let ticket = svc.ticket_create("Work", "Spec", "ready", None).unwrap();
    svc.build_start(&ticket.id, Some("work"), None).unwrap();
    let (mut sup, _logs) = supervisor(&root);
    wait_until_idle(&mut sup, 80);
    board(&root)
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES ('director:fallback-hold', 'timer:tmr_x', '2099-01-01T00:00:00+00:00', ?1)",
            [OLD],
        )
        .unwrap();
    make_due(&root);
    let turns_before = director_turns(&root);
    assert_single_pending_health_wake(&root, &mut sup);
    assert_eq!(
        director_turns(&root),
        turns_before,
        "held: no Director turn"
    );
}

/// Starts a fenced supervisor, ticks `ticks` times, then shuts it down cleanly (lease released).
fn run_supervisor_session(root: &Path, ticks: usize) {
    let (mut sup, _logs) = supervisor(root);
    sup.startup().unwrap();
    for _ in 0..ticks {
        sup.tick_once().unwrap();
    }
    sup.shutdown_signal().trigger(CancelReason::Shutdown);
    sup.run().unwrap();
}

#[test]
fn health_check_no_double_fire_across_restart() {
    let (_tmp, root, svc) = setup(&interactive_config(0));
    let ticket = svc.ticket_create("Work", "Spec", "ready", None).unwrap();
    svc.build_start(&ticket.id, Some("work"), None).unwrap();
    {
        let (mut sup, _logs) = supervisor(&root);
        wait_until_idle(&mut sup, 80);
    }

    start_interactive_health_checks(&root);
    // Before the first fire: restarts do not reset the clock into "due".
    run_supervisor_session(&root, 2);
    run_supervisor_session(&root, 2);
    assert!(health_wakes(&root, None).is_empty());

    // After a fire + ack, a restarted supervisor does not fire again.
    make_due(&root);
    run_supervisor_session(&root, 2);
    assert_eq!(health_wakes(&root, None).len(), 1);
    svc.inbox(Some("director"), true).unwrap();
    assert_eq!(health_wakes(&root, Some("done")).len(), 1);
    run_supervisor_session(&root, 3);
    assert_eq!(health_wakes(&root, None).len(), 1);

    // Once that wake is an interval old, exactly one more fires.
    board(&root)
        .conn()
        .execute(
            "UPDATE wakes SET created_at = ?1 WHERE reason = 'health_check'",
            [OLD],
        )
        .unwrap();
    run_supervisor_session(&root, 3);
    assert_eq!(health_wakes(&root, None).len(), 2);
}

// --- R2: prompt -----------------------------------------------------------------------------------

fn reactive_capture_config(capture_dir: &Path, interval: u64) -> String {
    format!(
        r#"base_branch = "main-v2"

[director]
runner = "sh:cat > {}/director-$AB_TURN_ID.prompt.txt"
health_check_interval_seconds = {interval}

[runtime]
max_concurrent_turns = 3
poll_interval_ms = 50
turn_timeout_seconds = 60

[roles.default]
runner = "sh:cat >/dev/null"
"#,
        capture_dir.display()
    )
}

fn captured_prompts(dir: &Path) -> Vec<String> {
    let mut out: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(".prompt.txt"))
        .collect();
    out.sort();
    out.into_iter()
        .map(|p| fs::read_to_string(p).unwrap())
        .collect()
}

#[test]
fn reactive_director_health_check_prompt_contains_section() {
    let capture = TempDir::new().unwrap();
    let (_tmp, root, svc) = setup(&reactive_capture_config(capture.path(), 0));
    let ticket = svc.ticket_create("Work", "Spec", "ready", None).unwrap();
    svc.build_start(&ticket.id, Some("work"), None).unwrap();
    let queued = svc
        .ticket_create("Queued next", "Spec", "ready", None)
        .unwrap();
    let (mut sup, _logs) = supervisor(&root);
    wait_until_idle(&mut sup, 80);
    let before = captured_prompts(capture.path()).len();

    fs::write(
        root.join(CONFIG_FILE),
        reactive_capture_config(capture.path(), 60),
    )
    .unwrap();
    make_due(&root);
    // The wake is enqueued and dispatched in the same tick.
    assert_eq!(sup.tick_once().unwrap(), 1);
    wait_until_idle(&mut sup, 80);
    let prompts = captured_prompts(capture.path());
    assert_eq!(prompts.len(), before + 1);
    let prompt = prompts
        .iter()
        .find(|p| p.contains(SECTION))
        .expect("a prompt with the health section");
    assert!(prompt.contains("Periodic health check — no other trigger this turn."));
    assert!(
        prompt.contains("Capacity: 1 non-terminal builds / 3 (max_concurrent_turns) — room for 2"),
        "{prompt}"
    );
    assert!(prompt.contains(&format!("1. `{}` [normal] created ", queued.id)));
    let build_line = prompt
        .lines()
        .find(|l| l.starts_with("- `work` (ticket "))
        .expect("build line");
    assert!(build_line.contains("[active, "), "{build_line}");
    assert!(build_line.contains("**ORPHANED**"), "{build_line}");
    assert_eq!(health_wakes(&root, Some("done")).len(), 1);
}

#[test]
fn mixed_health_check_and_user_wake_keep_both_triggers() {
    let capture = TempDir::new().unwrap();
    let (_tmp, root, svc) = setup(&reactive_capture_config(capture.path(), 0));
    let ticket = svc.ticket_create("Work", "Spec", "ready", None).unwrap();
    svc.build_start(&ticket.id, Some("work"), None).unwrap();
    let (mut sup, _logs) = supervisor(&root);
    wait_until_idle(&mut sup, 80);
    let turns_before = director_turns(&root);
    let before = captured_prompts(capture.path()).len();

    let hc = board(&root)
        .enqueue_wake("director", "health_check", None, None)
        .unwrap();
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    let msg = user
        .msg_post("general", "please look at the queue ordering", None, &[])
        .unwrap();
    assert_eq!(sup.tick_once().unwrap(), 1);
    wait_until_idle(&mut sup, 80);

    assert_eq!(director_turns(&root), turns_before + 1, "one Director turn");
    let prompts = captured_prompts(capture.path());
    assert_eq!(prompts.len(), before + 1);
    let prompt = prompts
        .iter()
        .find(|p| p.contains(SECTION))
        .expect("health section");
    assert!(prompt.contains("please look at the queue ordering"));
    assert!(prompt.contains("Periodic health check coalesced with other wakes this turn."));
    let b = board(&root);
    let statuses: Vec<String> = b
        .conn()
        .prepare(
            "SELECT status FROM wakes WHERE target = 'director' AND (id = ?1 OR message_id = ?2)",
        )
        .unwrap()
        .query_map(rusqlite::params![hc.id, msg.id], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(statuses, vec!["done".to_string(), "done".to_string()]);
}

// --- A7: message-less wakes in `ab inbox` / `ab wait` ---------------------------------------------

#[test]
fn inbox_and_wait_show_and_ack_messageless_health_wake() {
    let (_tmp, root, _svc) = setup(&interactive_config(60));
    let wake = board(&root)
        .enqueue_wake("director", "health_check", None, None)
        .unwrap();
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_ab"));
    let ab = |args: &[&str]| {
        let out = support::ab_command(&bin, &root)
            .env("AB_ACTOR", "director")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ab {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let text = ab(&["inbox", "--actor", "director"]);
    assert!(
        text.contains(&format!("  wake #{}: health_check (no message)", wake.id)),
        "{text}"
    );

    let json: serde_json::Value =
        serde_json::from_str(&ab(&["--json", "inbox", "--actor", "director"])).unwrap();
    let w = &json["pending_wakes"][0];
    assert_eq!(w["reason"], "health_check");
    assert!(
        w["channel_id"].is_null() && w["message_id"].is_null(),
        "{w}"
    );

    let waited = ab(&["wait", "--for", "director", "--timeout", "1"]);
    assert!(waited.contains("1 wake(s)"), "{waited}");
    assert!(
        waited.contains(&format!("wake #{}: health_check (no message)", wake.id)),
        "{waited}"
    );

    ab(&["inbox", "--actor", "director", "--ack"]);
    assert_eq!(health_wakes(&root, Some("done")).len(), 1);
    let after = ab(&["inbox", "--actor", "director"]);
    assert!(after.contains("(pending wakes: 0)"), "{after}");
}

/// ADR 019 §1: pending `external:*` wakes are never dispatched (even with a reactive Director),
/// stay pending until the external agent acks them, and never block the health check.
#[test]
fn external_agent_wakes_are_never_dispatched() {
    let config = |interval: u64| {
        format!(
            r#"base_branch = "main-v2"

[director]
mode = "reactive"
health_check_interval_seconds = {interval}

[runtime]
poll_interval_ms = 50
turn_timeout_seconds = 60

[roles.default]
runner = "sh:cat >/dev/null"
"#
        )
    };
    let (_tmp, root, svc) = setup(&config(0));
    let ticket = svc.ticket_create("Work", "Spec", "ready", None).unwrap();
    svc.build_start(&ticket.id, Some("work"), None).unwrap();
    let (mut sup, buffer) = supervisor(&root);
    wait_until_idle(&mut sup, 80);
    let turns_before: i64 = board(&root)
        .conn()
        .query_row("SELECT COUNT(*) FROM turn_runs", [], |r| r.get(0))
        .unwrap();

    {
        let mut b = board(&root);
        for target in ["external:claude", "external", "external:work"] {
            b.enqueue_wake(target, "mention", Some("general"), None)
                .unwrap();
        }
    }
    for _ in 0..3 {
        assert_eq!(sup.tick_once().unwrap(), 0);
    }
    let turns_after: i64 = board(&root)
        .conn()
        .query_row("SELECT COUNT(*) FROM turn_runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(turns_after, turns_before, "{:?}", logs(&buffer));
    let pending: Vec<String> = board(&root)
        .list_pending_wakes(None)
        .unwrap()
        .into_iter()
        .map(|w| w.target)
        .collect();
    assert_eq!(
        pending,
        vec!["external:claude", "external", "external:work"]
    );

    // The health check is still enqueued when due despite the pending external wakes.
    fs::write(root.join(CONFIG_FILE), config(60)).unwrap();
    make_due(&root);
    sup.tick_once().unwrap();
    assert_eq!(health_wakes(&root, None).len(), 1);
}
