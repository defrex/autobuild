//! Product: reactive custom role dispatch with fake runners (ADR 024 §2–§3).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use autobuild::board::Board;
use autobuild::config::{Config, board_db_path};
use autobuild::runner::CancelReason;
use autobuild::service::{ReconcileStatus, Service};
use autobuild::supervisor::Supervisor;
use tempfile::TempDir;

mod support;

const WAIT: Duration = Duration::from_secs(60);

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed");
}

fn init_repo(root: &Path, config: &str) {
    run_git(root, &["init", "-q", "-b", "main"]);
    run_git(root, &["config", "user.email", "t@example.com"]);
    run_git(root, &["config", "user.name", "T"]);
    fs::write(root.join("README.md"), "# t\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(root.join("autobuild.toml"), config).unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "init"]);
}

fn svc(root: &Path, actor: &str) -> Service {
    support::service_for_repo(root.to_path_buf(), actor.into(), None).unwrap()
}

fn board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

fn wait_until(desc: &str, mut pred: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !pred() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {desc}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_idle(sup: &mut Supervisor) {
    let mut streak = 0;
    for _ in 0..600 {
        if sup.tick_once().unwrap() == 0 && sup.active_count() == 0 {
            streak += 1;
            if streak >= 3 {
                return;
            }
        } else {
            streak = 0;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("supervisor never became idle");
}

fn count(root: &Path, sql: &str) -> i64 {
    board(root).conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn read_done(path: &Path) -> String {
    let mut out = String::new();
    wait_until(&path.display().to_string(), || {
        fs::read_to_string(path)
            .map(|s| {
                let done = s.ends_with('\n');
                out = s;
                done
            })
            .unwrap_or(false)
    });
    out
}

/// A runner that records env + prompt per turn, then blocks until `release-<actor>` exists.
fn blocking_runner(side: &Path) -> PathBuf {
    let d = side.display();
    let script = side.join("fake-role.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             cat > {d}/$AB_TURN_ID.prompt\n\
             printf 'pwd=%s\\nactor=%s\\nrole=%s\\nroot=%s\\nturn=%s\\nbuild=%s\\n' \"$(pwd -P)\" \"$AB_ACTOR\" \"$AB_ROLE\" \"$AB_REPO_ROOT\" \"$AB_TURN_ID\" \"${{AB_BUILD-unset}}\" > {d}/$AB_ACTOR.env.tmp\n\
             echo \"$AB_TURN_ID\" >> {d}/$AB_ACTOR.env.tmp && mv {d}/$AB_ACTOR.env.tmp {d}/$AB_ACTOR.env\n\
             while [ ! -e {d}/release-$AB_ACTOR ]; do sleep 0.05; done\n\
             rm -f {d}/release-$AB_ACTOR {d}/$AB_ACTOR.env\n"
        ),
    );
    script
}

fn base_config(role_runner: &str, extra: &str) -> String {
    format!(
        "base_branch = \"main\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nmax_concurrent_turns = 1\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"sh:cat >/dev/null\"\n\n[channels.user-feedback]\ndescription = \"Feedback inbox\"\nresponder = \"feedback\"\n\n[roles.feedback]\nkind = \"reactive\"\nprompt = \"You triage feedback.\"\nallow = [\"briefing\"]\nrunner = \"{role_runner}\"\n\n[roles.other]\nkind = \"reactive\"\nprompt = \"Other bot.\"\nrunner = \"{role_runner}\"\n{extra}"
    )
}

#[test]
fn reactive_role_runs_in_main_checkout_uncapped_with_one_turn_per_role() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let script = blocking_runner(side.path());
    init_repo(
        &root,
        &base_config(&format!("cmd:{}", script.display()), ""),
    );
    svc(&root, "director").init(false).unwrap();
    let user = svc(&root, "user");
    let hello = user
        .msg_post("user-feedback", "hello from a user", None, &[])
        .unwrap();
    user.msg_post("general", "@other ping from general", None, &[])
        .unwrap();

    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    // Both roles launch in one tick although `max_concurrent_turns = 1`.
    assert_eq!(sup.tick_once().unwrap(), 2);
    let env = read_done(&side.path().join("feedback.env"));
    read_done(&side.path().join("other.env"));
    assert_eq!(sup.active_specialist_count(), 0, "no IC slot consumed");
    for needle in [
        format!("pwd={}", root.display()),
        "actor=feedback".into(),
        "role=feedback".into(),
        format!("root={}", root.display()),
        "build=unset".into(),
    ] {
        assert!(env.contains(&needle), "missing {needle}:\n{env}");
    }
    let turn = env.lines().last().unwrap().to_string();
    let prompt = fs::read_to_string(side.path().join(format!("{turn}.prompt"))).unwrap();
    for needle in [
        "You triage feedback.",
        "## Autobuild Setup",
        "## Display Timezone",
        "## Role Capabilities\n- Actor: `feedback`",
        "Responder for: `#user-feedback`",
        "Granted `allow` capabilities: `briefing`",
        "### #user-feedback\nFeedback inbox",
        "hello from a user",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}:\n{prompt}");
    }
    let other_env = fs::read_to_string(side.path().join("other.env")).unwrap();
    let other_turn = other_env.lines().last().unwrap();
    let other_prompt =
        fs::read_to_string(side.path().join(format!("{other_turn}.prompt"))).unwrap();
    assert!(other_prompt.contains("## Cross-Channel Mentions / Directives"));
    assert!(other_prompt.contains("@other ping from general"));
    assert!(other_prompt.contains("Responder for: none"));

    // A new post while `feedback` runs waits for the lease: no overlapping turn.
    let second = user
        .msg_post("user-feedback", "second message", None, &[])
        .unwrap();
    assert_eq!(sup.tick_once().unwrap(), 0);
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'feedback'"
        ),
        1
    );
    // The mid-turn inbox check sees the new post in the responder channel, not repo backlog.
    let inbox = svc(&root, "feedback").inbox(None, false).unwrap();
    let channels: Vec<&str> = inbox.unread.iter().map(|c| c.channel_id.as_str()).collect();
    assert_eq!(channels, ["user-feedback"], "{channels:?}");
    assert!(inbox.unread[0].messages.iter().any(|m| m.id == second.id));
    assert_eq!(inbox.pending_wakes.len(), 1);

    fs::write(side.path().join("release-feedback"), "").unwrap();
    wait_until("first feedback turn to finish", || {
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'feedback' AND ended_at IS NOT NULL",
        ) == 1
    });
    let b = board(&root);
    assert!(b.get_cursor("feedback", "user-feedback").unwrap() >= hello.id);
    drop(b);
    wait_until("follow-up feedback turn", || {
        sup.tick_once().unwrap();
        side.path().join("feedback.env").exists()
    });
    let env = read_done(&side.path().join("feedback.env"));
    let turn2 = env.lines().last().unwrap().to_string();
    let prompt2 = fs::read_to_string(side.path().join(format!("{turn2}.prompt"))).unwrap();
    assert!(prompt2.contains("second message"), "{prompt2}");
    assert!(
        !prompt2.contains("hello from a user"),
        "cursor advanced past delivered messages"
    );
    assert!(second.id > hello.id);
    fs::write(side.path().join("release-feedback"), "").unwrap();
    fs::write(side.path().join("release-other"), "").unwrap();
    wait_idle(&mut sup);
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE build_id IS NULL AND outcome != 'succeeded'"
        ),
        0
    );
}

#[test]
fn own_timer_and_disabled_role_routing() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(&root, &base_config("sh:cat >/dev/null", ""));
    svc(&root, "director").init(false).unwrap();
    let timer = svc(&root, "feedback")
        .timer_set(1, "follow up", None, None)
        .unwrap();
    assert_eq!(timer.target, "feedback");
    thread::sleep(Duration::from_millis(1100));
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(
        sup.tick_once().unwrap(),
        1,
        "the fired timer wakes its role"
    );
    wait_idle(&mut sup);
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'feedback' AND outcome = 'succeeded'"
        ),
        1
    );

    // A disabled role keeps old wakes pending and dispatches nothing until re-enabled.
    let user = svc(&root, "user");
    user.msg_post("general", "@feedback before disable", None, &[])
        .unwrap();
    let disabled = base_config("sh:cat >/dev/null", "").replacen(
        "allow = [\"briefing\"]\n",
        "allow = [\"briefing\"]\nenabled = false\n",
        1,
    );
    fs::write(root.join("autobuild.toml"), &disabled).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 0);
    assert_eq!(
        board(&root)
            .list_pending_wakes(Some("feedback"))
            .unwrap()
            .len(),
        1
    );
    // Inspecting the disabled role still reads its configured responder channel.
    let quiet = user
        .msg_post("user-feedback", "while disabled", None, &[])
        .unwrap();
    // (`#general` also appears: it carries the still-pending cross-channel @feedback wake.)
    let inbox = svc(&root, "feedback").inbox(None, false).unwrap();
    let own = inbox
        .unread
        .iter()
        .find(|c| c.channel_id == "user-feedback")
        .expect("disabled role inbox covers its responder channel");
    assert!(own.messages.iter().any(|m| m.id == quiet.id));
    fs::write(
        root.join("autobuild.toml"),
        base_config("sh:cat >/dev/null", ""),
    )
    .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 1, "re-enabling drains old wakes");
    wait_idle(&mut sup);
}

#[test]
fn breaker_trips_once_keeps_wakes_and_resume_admits_without_retrip() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(
        &root,
        &base_config("sh:cat >/dev/null", "").replacen(
            "allow = [\"briefing\"]\n",
            "allow = [\"briefing\"]\nmax_turns_per_hour = 1\n",
            1,
        ),
    );
    svc(&root, "director").init(false).unwrap();
    let user = svc(&root, "user");
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    user.msg_post("user-feedback", "one", None, &[]).unwrap();
    assert_eq!(sup.tick_once().unwrap(), 1);
    wait_idle(&mut sup);

    user.msg_post("user-feedback", "two", None, &[]).unwrap();
    for _ in 0..3 {
        assert_eq!(sup.tick_once().unwrap(), 0, "paused role never launches");
    }
    let b = board(&root);
    let state = b.role_circuit_breaker("feedback").unwrap().unwrap();
    assert!(state.paused);
    assert_eq!(state.turns_in_window, 1);
    assert_eq!(b.list_pending_wakes(Some("feedback")).unwrap().len(), 1);
    drop(b);
    let notices = "SELECT COUNT(*) FROM messages WHERE channel_id = 'escalations' AND author = 'system' AND body LIKE '%Reactive role `feedback` paused%'";
    assert_eq!(count(&root, notices), 1, "exactly one escalation");
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM wakes WHERE target = 'director' AND channel_id = 'escalations'"
        ),
        1
    );
    let roles = user.role_list().unwrap();
    let feedback = roles.iter().find(|r| r["name"] == "feedback").unwrap();
    assert_eq!(feedback["paused"], true);

    let resumed = user.role_resume("feedback").unwrap();
    assert!(!resumed.paused);
    assert_eq!(
        sup.tick_once().unwrap(),
        1,
        "resume admits the pending wake"
    );
    wait_idle(&mut sup);
    assert_eq!(count(&root, notices), 1, "no immediate re-trip");
    assert!(
        !board(&root)
            .role_circuit_breaker("feedback")
            .unwrap()
            .unwrap()
            .paused
    );
    // The post-resume launch counts against the fresh window.
    user.msg_post("user-feedback", "three", None, &[]).unwrap();
    assert_eq!(sup.tick_once().unwrap(), 0);
    assert_eq!(count(&root, notices), 2);
}

#[test]
fn failed_turn_escalates_once_to_director_with_mentions_suppressed() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(
        &root,
        &base_config("sh:cat >/dev/null; echo '@other @lead boom'; exit 3", ""),
    );
    svc(&root, "director").init(false).unwrap();
    svc(&root, "user")
        .msg_post("user-feedback", "please fail", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 1);
    wait_until("failed turn to finish", || {
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'feedback' AND outcome = 'failed'",
        ) == 1
    });
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM messages WHERE channel_id = 'escalations' AND body LIKE '@director Reactive role `feedback` turn%failed%'"
        ),
        1
    );
    let b = board(&root);
    assert_eq!(b.list_pending_wakes(Some("director")).unwrap().len(), 1);
    assert!(b.list_pending_wakes(Some("other")).unwrap().is_empty());
    assert!(b.get_active_lease("turn:feedback").unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn interrupted_role_turn_resumes_its_native_session() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-resume.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ \"$AB_ACTOR\" = feedback:west ]; then cat >/dev/null; echo 'ab-session-id: W1'; exit 0; fi\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               cat > {d}/resumed.prompt\n\
               echo \"$AB_RESUME_SESSION_ID $AB_RESUME_FROM_TURN_ID $AB_TURN_ID\" > {d}/r.tmp && mv {d}/r.tmp {d}/resumed.env\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             echo 'ab-session-id: F1'\n\
             echo go > {d}/r.tmp && mv {d}/r.tmp {d}/first.ready\n\
             sleep 1000 &\nwait\n"
        ),
    );
    init_repo(
        &root,
        &base_config(&format!("cmd+resume:{}", script.display()), ""),
    );
    svc(&root, "director").init(false).unwrap();
    let user = svc(&root, "user");
    let mut b = user.open_board().unwrap();
    b.create_reactive_instance("feedback", "west", &root)
        .unwrap();
    b.set_timer("feedback:west", "general", "independent", 0)
        .unwrap();
    assert_eq!(b.fire_due_timers().unwrap().len(), 1);
    assert!(b.fire_due_timers().unwrap().is_empty());
    user.msg_post("user-feedback", "first post", None, &[])
        .unwrap();
    let run = |root: PathBuf| {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        (rx.recv().unwrap(), handle)
    };
    let (signal, handle) = run(root.clone());
    read_done(&side.path().join("first.ready"));
    let first: String = {
        let mut id = String::new();
        wait_until("session capture", || {
            board(&root)
                .conn()
                .query_row(
                    "SELECT id, runner_session_id FROM turn_runs WHERE actor = 'feedback'",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .map(|(t, s)| {
                    id = t;
                    s.as_deref() == Some("F1")
                })
                .unwrap_or(false)
        });
        id
    };
    wait_until("sibling completion", || {
        count(
            &root,
            "SELECT count(*) FROM turn_runs WHERE instance_id='feedback:west' AND ended_at IS NOT NULL AND runner_session_id='W1'",
        ) == 1
    });
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'feedback' AND outcome_cause = 'shutdown'"
        ),
        1
    );
    user.msg_post("user-feedback", "posted while stopped", None, &[])
        .unwrap();

    let (signal, handle) = run(root.clone());
    let env = read_done(&side.path().join("resumed.env"));
    let parts: Vec<&str> = env.split_whitespace().collect();
    assert_eq!(
        count(
            &root,
            "SELECT count(*) FROM turn_runs WHERE instance_id='feedback:west'"
        ),
        1
    );
    assert_eq!(parts[0], "F1");
    assert_eq!(parts[1], first);
    let prompt = fs::read_to_string(side.path().join("resumed.prompt")).unwrap();
    for needle in [
        "session resumed",
        "posted while stopped",
        "## Role Capabilities\n- Actor: `feedback`",
        "## Display Timezone",
        "### #user-feedback\nFeedback inbox",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}:\n{prompt}");
    }
    assert!(
        !prompt.contains("first post"),
        "already delivered:\n{prompt}"
    );
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
}

fn seed_held(root: &Path, actor: &str) {
    let holder = autobuild::supervisor::lifecycle::SupervisorHolder {
        hostname: "other-host".into(),
        boot_id: None,
        pid: 1,
        starttime: None,
        nonce: "n".into(),
    }
    .encode();
    let mut b = board(root);
    b.conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, runner, started_at, supervisor_holder, proc_pgid, proc_starttime)
             VALUES (?1, ?2, 'sh:true', '2026-01-01T00:00:00Z', ?3, 4242, 1)",
            rusqlite::params![format!("trn_{actor}"), actor, holder],
        )
        .unwrap();
    assert!(
        b.place_hold(&format!("trn_{actor}"), "seeded unverifiable", None)
            .unwrap()
    );
}

#[test]
fn held_role_blocks_only_itself_and_role_reconcile_releases_it() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(&root, &base_config("sh:cat >/dev/null", ""));
    svc(&root, "director").init(false).unwrap();
    seed_held(&root, "feedback");
    let user = svc(&root, "user");
    user.msg_post("general", "@feedback @other hi", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 1, "only the unheld role launches");
    wait_idle(&mut sup);
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'other'"
        ),
        1
    );
    assert_eq!(
        board(&root)
            .list_pending_wakes(Some("feedback"))
            .unwrap()
            .len(),
        1
    );

    // Specialist-capability actors and unknown targets are refused.
    let err = svc(&root, "other")
        .role_reconcile_assume_dead("feedback", "why", Duration::from_secs(1))
        .unwrap_err();
    assert!(format!("{err:#}").contains("permission denied"), "{err:#}");
    assert!(
        user.role_reconcile_assume_dead("nobody", "why", Duration::from_secs(1))
            .is_err()
    );
    assert_eq!(
        user.role_reconcile_assume_dead("other", "why", Duration::from_secs(1))
            .unwrap()
            .status,
        ReconcileStatus::NothingToDo
    );

    // A removed role must be restored (disabled is enough) before reconciliation.
    let removed = base_config("sh:cat >/dev/null", "")
        .replace("responder = \"feedback\"", "")
        .replace(
            "[roles.feedback]\nkind = \"reactive\"\nprompt = \"You triage feedback.\"\nallow = [\"briefing\"]\nrunner = \"sh:cat >/dev/null\"\n",
            "",
        );
    fs::write(root.join("autobuild.toml"), &removed).unwrap();
    let err = svc(&root, "user")
        .role_reconcile_assume_dead("feedback", "gone", Duration::from_secs(1))
        .unwrap_err();
    assert!(format!("{err:#}").contains("enabled = false"), "{err:#}");
    fs::write(
        root.join("autobuild.toml"),
        removed + "\n[roles.feedback]\nkind = \"reactive\"\nenabled = false\nprompt = \"x\"\n",
    )
    .unwrap();
    let res = svc(&root, "user")
        .role_reconcile_assume_dead("feedback", "host decommissioned", Duration::from_secs(1))
        .unwrap();
    assert_eq!(res.status, ReconcileStatus::Queued);
    assert_eq!(res.target, "feedback");
    assert_eq!(res.turns.len(), 1);
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    sup.startup().unwrap();
    let b = board(&root);
    let cause: Option<String> = b
        .conn()
        .query_row(
            "SELECT outcome_cause FROM turn_runs WHERE id = 'trn_feedback'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cause.as_deref(), Some("assumed-dead"));
    assert!(b.launch_hold("feedback", None).unwrap().is_none());
    assert!(b.get_active_lease("turn:feedback").unwrap().is_none());
    sup.shutdown_signal().trigger(CancelReason::Shutdown);
}

#[test]
fn reactive_director_prompt_discovers_custom_channels_and_roles() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let config = base_config("sh:cat >/dev/null", "").replace(
        "[director]\nmode = \"interactive\"\n",
        &format!(
            "[director]\nmode = \"reactive\"\nhealth_check_interval_seconds = 0\nrunner = \"sh:cat > {}/director.prompt\"\n",
            side.path().display()
        ),
    );
    init_repo(&root, &config);
    svc(&root, "director").init(false).unwrap();
    svc(&root, "user")
        .msg_post("general", "hello director", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 1);
    wait_idle(&mut sup);
    let prompt = fs::read_to_string(side.path().join("director.prompt")).unwrap();
    for needle in [
        "## Custom Channels & Roles",
        "- `#user-feedback` (responder `feedback`): Feedback inbox",
        "- `@feedback` (reactive)",
        "- `@other` (reactive)",
    ] {
        assert!(prompt.contains(needle), "missing {needle:?}:\n{prompt}");
    }
}

#[test]
fn same_role_instances_coalesce_by_identity_and_share_breaker() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let script = blocking_runner(side.path());
    let config = base_config(
        &format!("cmd:{}", script.display()),
        "[channels.alerts]\n[channels.west]\nresponder='feedback:west'\n",
    )
    .replace(
        "allow = [\"briefing\"]",
        "allow = [\"briefing\"]\nmax_turns_per_hour=2",
    );
    init_repo(&root, &config);
    let user = svc(&root, "user");
    user.init(false).unwrap();
    let mut b = user.open_board().unwrap();
    b.create_reactive_instance("feedback", "west", &root)
        .unwrap();
    b.add_instance_alias("feedback:west", "feedback:w").unwrap();
    assert!(b.add_instance_alias("feedback", "feedback:w").is_err());
    let a = user.dm_open("feedback").unwrap();
    let w = user.dm_open("feedback:w").unwrap();
    assert_ne!(a.id, w.id);
    assert_eq!(w.id, user.dm_open("feedback:west").unwrap().id);
    user.msg_post("west", "@feedback:w @feedback:west:", None, &[])
        .unwrap();
    user.msg_post("alerts", "@feedback:west ping", None, &[])
        .unwrap();
    user.msg_post("user-feedback", "default only", None, &[])
        .unwrap();
    assert_eq!(
        user.inbox(Some("feedback:w"), false)
            .unwrap()
            .pending_wakes
            .len(),
        2
    );
    assert_eq!(
        user.inbox(Some("feedback"), false)
            .unwrap()
            .pending_wakes
            .len(),
        1
    );
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 2);
    for actor in ["feedback", "feedback:west"] {
        let env = read_done(&side.path().join(format!("{actor}.env")));
        assert!(env.contains("role=feedback\n"));
        assert!(
            b.get_active_lease(&format!("turn:{actor}"))
                .unwrap()
                .is_some()
        );
    }
    assert_eq!(
        count(
            &root,
            "SELECT count(*) FROM wakes w JOIN turn_runs t ON t.id=w.claimed_by_turn_id WHERE t.instance_id=w.target_instance_id"
        ),
        3
    );
    for actor in ["feedback", "feedback:west"] {
        fs::write(side.path().join(format!("release-{actor}")), "").unwrap();
    }
    wait_idle(&mut sup);
    assert!(b.get_cursor("feedback:w", "west").unwrap() > 0);
    assert_eq!(b.get_cursor("feedback", "west").unwrap(), 0);
    user.msg_post("alerts", "@feedback:w again", None, &[])
        .unwrap();
    assert_eq!(sup.tick_once().unwrap(), 0);
    assert!(b.role_circuit_breaker("feedback").unwrap().unwrap().paused);
}

#[test]
fn qualified_contact_cli_and_atomic_refusal() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(
        &root,
        &base_config("sh:true", "[channels.alerts]\n").replace("feedback", "ops"),
    );
    let user = svc(&root, "user");
    user.init(false).unwrap();
    let mut b = user.open_board().unwrap();
    b.create_reactive_instance("ops", "west", &root).unwrap();
    let cli = |args: &[&str]| {
        let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let post = ["msg", "post", "alerts", "@ops:west check queue"];
    cli(&post);
    cli(&["wait", "--for", "ops:west", "--ack", "--timeout", "1"]);
    assert!(b.list_pending_wakes(Some("ops:west")).unwrap().is_empty());
    cli(&post);
    cli(&["inbox", "--actor", "ops:west", "--ack"]);
    assert!(b.list_pending_wakes(None).unwrap().is_empty());
    assert_eq!(b.get_cursor("ops", "alerts").unwrap(), 0);
    b.conn()
        .execute(
            "UPDATE instances SET lifecycle='retired' WHERE id='ops:west'",
            [],
        )
        .unwrap();
    let before = b.latest_event_id().unwrap();
    for name in ["ops:missing", "ops:west", "ops::", "lead:missing"] {
        assert!(
            user.msg_post("general", &format!("@director @{name}"), None, &[])
                .is_err()
        );
        assert!(user.dm_open(name).is_err());
        assert!(b.enqueue_wake(name, "test", None, None).is_err());
        assert!(b.set_timer(name, "general", "test", 5).is_err());
    }
    assert!(b.instance("ops:missing").unwrap().is_none());
    assert_eq!(before, b.latest_event_id().unwrap());
}

#[test]
fn held_assignment_keeps_its_wakes_while_the_default_progresses() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(&root, &base_config("sh:cat >/dev/null", ""));
    let user = svc(&root, "user");
    user.init(false).unwrap();
    let mut b = user.open_board().unwrap();
    b.create_reactive_instance("feedback", "west", &root)
        .unwrap();
    seed_held(&root, "feedback:west");
    user.msg_post("general", "@feedback:west @feedback ping", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 1);
    wait_idle(&mut sup);
    assert_eq!(
        b.list_pending_wakes(Some("feedback:west")).unwrap().len(),
        1
    );
    assert!(b.list_pending_wakes(Some("feedback")).unwrap().is_empty());
    assert!(b.launch_hold("feedback:west", None).unwrap().is_some());
    assert!(b.launch_hold("feedback", None).unwrap().is_none());
}

#[test]
fn alias_owns_messages_dm_hold_and_reconciliation() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(
        &root,
        &base_config("sh:true", "[channels.west]\nresponder='feedback:west'\n"),
    );
    let user = svc(&root, "user");
    user.init(false).unwrap();
    let mut b = user.open_board().unwrap();
    let id = b
        .create_reactive_instance("feedback", "west", &root)
        .unwrap();
    let alias = "feedback:w";
    b.add_instance_alias(&id, alias).unwrap();
    // A current roster and channel set need no write lock.
    b.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
    user.open_board().unwrap();
    b.conn().execute_batch("ROLLBACK").unwrap();

    // An earlier unread post prevents automatic cursor advancement over the reply.
    user.msg_post("west", "question", None, &[]).unwrap();
    let reply = svc(&root, alias)
        .msg_post("west", "reply", None, &[])
        .unwrap();
    assert_eq!(reply.author, alias);
    assert!(reply.authored_by(&id));
    let inbox = user.inbox(Some(&id), false).unwrap();
    assert_eq!(inbox.unread[0].messages.len(), 1);
    let read = autobuild::resume::read_channel(&b, &id, "west", 0).unwrap();
    assert_eq!(read.delta.messages.len(), 1);
    assert_eq!(read.through, reply.id);
    let wake = b
        .enqueue_wake(&id, "mention", Some("west"), Some(reply.id))
        .unwrap();
    assert!(
        b.cross_channel_wake_messages(&[wake], &id, &[])
            .unwrap()
            .is_empty()
    );
    user.inbox(Some(alias), true).unwrap();
    // Simulate a persisted cursor preceding only the alias reply.
    b.conn().execute("UPDATE actor_cursors SET last_read_message_id=? WHERE actor_instance_id='feedback:west' AND channel_id='west'",[reply.id-1]).unwrap();
    assert!(
        user.wait_for(Some(&id), Some(Duration::ZERO), false)
            .unwrap()
            .timed_out
    );

    let dm = user.dm_open(&id).unwrap();
    b.conn()
        .execute("UPDATE channels SET peer=?1 WHERE id=?2", [alias, &dm.id])
        .unwrap();
    svc(&root, &id)
        .msg_post(&dm.id, "hello", None, &[])
        .unwrap();
    svc(&root, &id).msg_pin_summary(&dm.id, "summary").unwrap();
    user.msg_post(&dm.id, "ping", None, &[]).unwrap();
    assert_eq!(user.dm_archive(&id).unwrap().wakes_dropped, 1);
    assert!(user.dm_open(alias).unwrap().archived_at.is_none());

    seed_held(&root, alias);
    assert!(b.launch_hold(alias, None).unwrap().is_some());
    assert!(b.launch_hold(&id, None).unwrap().is_some());
    assert!(b.get_active_lease("turn:feedback:west").unwrap().is_some());
    let res = svc(&root, "director")
        .role_reconcile_assume_dead(alias, "gone", Duration::from_secs(1))
        .unwrap();
    assert_eq!(res.target, id);
    assert_eq!(
        count(
            &root,
            "SELECT count(*) FROM reconcile_requests WHERE actor='director' AND instance_id='feedback:west'"
        ),
        1
    );
}
