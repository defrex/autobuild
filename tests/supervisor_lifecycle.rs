//! T-41 CP4: fenced supervisor startup, bounded shutdown drain and lease release.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::{Config, board_db_path};
use autobuild::runner::CancelReason;
use autobuild::supervisor::Supervisor;
use autobuild::test_support::run_in_pid_namespace;

mod support;

fn run_git(dir: &Path, args: &[&str]) {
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

fn init_repo(root: &Path, config: &str) {
    run_git(root, &["init", "-q", "-b", "main-v2"]);
    run_git(root, &["config", "user.email", "t@example.com"]);
    run_git(root, &["config", "user.name", "T"]);
    fs::write(root.join("README.md"), "# t\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(root.join("autobuild.toml"), config).unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "init"]);
}

/// `Alive`, `Zombie` or `Gone` (zombie-aware death check).
fn proc_dead(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.trim_start().starts_with(['Z', 'X']))
            .unwrap_or(false),
    }
}

fn wait_for(path: &Path, limit: Duration) -> String {
    let t0 = Instant::now();
    loop {
        if let Ok(s) = fs::read_to_string(path)
            && s.ends_with('\n')
        {
            return s;
        }
        assert!(
            t0.elapsed() < limit,
            "timed out waiting for {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn supervisor_shutdown_drains_running_turn_and_releases_lease() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let ready = side.path().join("lead.ready");
    let script = side.path().join("fake-lead.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\ncat >/dev/null\nsleep 1000 &\necho \"$$ $!\" > {}.tmp && mv {}.tmp {}\nwait\n",
            ready.display(),
            ready.display(),
            ready.display()
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Drain", "drain test", "ready", None)
        .unwrap();
    director
        .build_start(&ticket.id, Some("drain"), None)
        .unwrap();

    let (tx, rx) = mpsc::channel();
    let sup_root = root.clone();
    let handle = thread::spawn(move || {
        let mut sup = Supervisor::new(sup_root.clone(), Config::load(&sup_root).unwrap());
        tx.send(sup.shutdown_signal()).unwrap();
        sup.run()
    });
    let signal = rx.recv().unwrap();

    let pids: Vec<i32> = wait_for(&ready, Duration::from_secs(30))
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    {
        let b = Board::open_and_init(&board_db_path(&root)).unwrap();
        let lease = b
            .observe_supervisor_lease()
            .unwrap()
            .expect("supervisor lease held");
        assert!(lease.holder.starts_with("sup|"), "{}", lease.holder);
    }

    let t0 = Instant::now();
    signal.trigger(CancelReason::Shutdown);
    let res = handle.join().unwrap();
    let elapsed = t0.elapsed();
    assert!(res.is_ok(), "{res:?}");
    assert!(elapsed < Duration::from_secs(17), "drain took {elapsed:?}");
    for pid in pids {
        assert!(proc_dead(pid), "pid {pid} survived the drain");
    }
    let b = Board::open_and_init(&board_db_path(&root)).unwrap();
    assert!(
        b.observe_supervisor_lease().unwrap().is_none(),
        "lease must be released after a complete drain"
    );
    let (outcome, cause, ended): (Option<String>, Option<String>, Option<String>) = b
        .conn()
        .query_row(
            "SELECT outcome, outcome_cause, ended_at FROM turn_runs WHERE actor = 'lead:drain'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(outcome.as_deref(), Some("interrupted"));
    assert_eq!(cause.as_deref(), Some("shutdown"));
    assert!(ended.is_some());
    let (pending, running): (i64, i64) = b
        .conn()
        .query_row(
            "SELECT SUM(status = 'pending'), SUM(status = 'running') FROM wakes WHERE target = 'lead:drain'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(pending >= 1, "interrupted lead wakes are requeued");
    assert_eq!(running, 0);
    let turn_leases: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM leases WHERE resource = 'turn:lead:drain'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(turn_leases, 0, "turn: lease released");
    let transcript = fs::read_to_string(
        root.join(".autobuild/artifacts/runs")
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path(),
    )
    .unwrap();
    assert!(transcript.contains("interrupted: shutdown"), "{transcript}");
}

#[cfg(target_os = "linux")]
#[test]
fn second_supervisor_refuses_while_first_is_live() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    init_repo(&root, "base_branch = \"main-v2\"\n");
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();

    let mut first = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    first.startup().unwrap();
    let mut second = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let err = second.startup().unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("pid {}", std::process::id())),
        "{err}"
    );
    // The loser's run() fails before ticking anything.
    assert!(second.run().is_err());

    let signal = first.shutdown_signal();
    signal.trigger(CancelReason::Shutdown);
    first.run().unwrap();
    let b = Board::open_and_init(&board_db_path(&root)).unwrap();
    assert!(b.observe_supervisor_lease().unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn shutdown_interrupts_specialist_with_successor_and_no_specialist_done() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let dir = side.path();
    let script = dir.join("fake.sh");
    // Each role writes `<role>.ready` with its leader and grandchild PIDs, then blocks.
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\ncat >/dev/null\nsleep 1000 &\necho \"$$ $!\" > {d}/$AB_ROLE.tmp && mv {d}/$AB_ROLE.tmp {d}/$AB_ROLE.ready\nwait\n",
            d = dir.display()
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Drain2", "drain test", "ready", None)
        .unwrap();
    director
        .build_start(&ticket.id, Some("drain2"), None)
        .unwrap();
    let job = director
        .spawn_specialist("coder", "implement it", None, Some("drain2"), false)
        .unwrap();

    let (tx, rx) = mpsc::channel();
    let sup_root = root.clone();
    let handle = thread::spawn(move || {
        let mut sup = Supervisor::new(sup_root.clone(), Config::load(&sup_root).unwrap());
        tx.send(sup.shutdown_signal()).unwrap();
        sup.run()
    });
    let signal = rx.recv().unwrap();
    let pids: Vec<i32> = wait_for(&dir.join("coder.ready"), Duration::from_secs(30))
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    let b = Board::open_and_init(&board_db_path(&root)).unwrap();
    let done_before: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = 'lead:drain2' AND reason = 'specialist_done'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
    for pid in pids {
        assert!(proc_dead(pid), "pid {pid} survived the drain");
    }
    let (status, successor_mode): (String, Option<String>) = b
        .conn()
        .query_row(
            "SELECT j.status, s.retry_mode FROM specialist_jobs j
             LEFT JOIN specialist_jobs s ON s.retry_of_job_id = j.id WHERE j.id = ?1",
            [&job.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "interrupted");
    // The plain `cmd:` runner cannot resume, so the successor is a fresh continuation.
    assert!(successor_mode.is_some(), "a queued successor exists");
    let done_after: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = 'lead:drain2' AND reason = 'specialist_done'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        done_after, done_before,
        "no specialist_done for an interrupted job"
    );
    let write_leases: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM leases WHERE resource = 'worktree-write:drain2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(write_leases, 0, "write lease released");
}

#[cfg(target_os = "linux")]
#[test]
fn interrupted_lead_resumes_native_session_on_next_startup() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-resume.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               cat > {d}/resumed.prompt\n\
               echo \"$AB_RESUME_SESSION_ID $AB_RESUME_FROM_TURN_ID $AB_TURN_ID\" > {d}/resumed.tmp && mv {d}/resumed.tmp {d}/resumed.env\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             echo 'ab-session-id: S1'\n\
             echo \"$$\" > {d}/lead.tmp && mv {d}/lead.tmp {d}/lead.ready\n\
             sleep 1000 &\nwait\n"
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd+resume:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Resume", "resume test", "ready", None)
        .unwrap();
    let build = director.build_start(&ticket.id, Some("res"), None).unwrap();

    let run_supervisor = |root: std::path::PathBuf| {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        (rx.recv().unwrap(), handle)
    };

    // First supervisor: the lead captures session S1, then shutdown interrupts it.
    let (signal, handle) = run_supervisor(root.clone());
    wait_for(&side.path().join("lead.ready"), Duration::from_secs(30));
    let db = board_db_path(&root);
    let t0 = Instant::now();
    let first_turn: String = loop {
        let b = Board::open_and_init(&db).unwrap();
        let row: Option<(String, Option<String>)> = b
            .conn()
            .query_row(
                "SELECT id, runner_session_id FROM turn_runs WHERE actor = 'lead:res'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        if let Some((id, Some(s))) = row {
            assert_eq!(s, "S1");
            break id;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "session never captured"
        );
        thread::sleep(Duration::from_millis(25));
    };
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();

    // Evidence recorded between turns must reach the resumed session.
    Board::open_and_init(&db)
        .unwrap()
        .record_verify_receipt(
            &build.id,
            "vfy_between_turns",
            "sha",
            "tree",
            true,
            true,
            &[],
            "log",
        )
        .unwrap();

    // Second supervisor: the requeued lead wake resumes S1 with a continuation prompt.
    let (signal, handle) = run_supervisor(root.clone());
    let env = wait_for(&side.path().join("resumed.env"), Duration::from_secs(30));
    let parts: Vec<&str> = env.split_whitespace().collect();
    assert_eq!(parts[0], "S1");
    assert_eq!(parts[1], first_turn);
    let prompt = fs::read_to_string(side.path().join("resumed.prompt")).unwrap();
    assert!(prompt.contains("session resumed"), "{prompt}");
    assert!(prompt.contains(&first_turn));
    let (_, evidence) = prompt
        .split_once("## Verification by change")
        .expect("resumed Lead evidence");
    assert!(evidence.contains("vfy_between_turns"), "{prompt}");
    let t0 = Instant::now();
    loop {
        let b = Board::open_and_init(&db).unwrap();
        let row: (Option<String>, Option<String>, Option<String>) = b
            .conn()
            .query_row(
                "SELECT resumed_from_turn_id, session_source, outcome FROM turn_runs WHERE id = ?1",
                [parts[2]],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        if row.2.is_some() {
            assert_eq!(row.0.as_deref(), Some(first_turn.as_str()));
            assert_eq!(row.1.as_deref(), Some("resumed"));
            assert_eq!(row.2.as_deref(), Some("succeeded"));
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "resumed turn never completed"
        );
        thread::sleep(Duration::from_millis(25));
    }
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn resumed_director_turn_gets_health_check_section() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-director.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               cat > {d}/resumed.prompt\n\
               echo \"$AB_RESUME_SESSION_ID $AB_RESUME_FROM_TURN_ID $AB_TURN_ID\" > {d}/resumed.tmp && mv {d}/resumed.tmp {d}/resumed.env\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             echo 'ab-session-id: D1'\n\
             echo \"$$\" > {d}/director.tmp && mv {d}/director.tmp {d}/director.ready\n\
             sleep 1000 &\nwait\n"
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nrunner = \"cmd+resume:{}\"\nhealth_check_interval_seconds = 0\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"sh:cat >/dev/null\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.msg_post("general", "hello director", None, &[])
        .unwrap();

    let run_supervisor = |root: std::path::PathBuf| {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        (rx.recv().unwrap(), handle)
    };

    // First supervisor: the Director captures session D1, then shutdown interrupts it.
    let (signal, handle) = run_supervisor(root.clone());
    wait_for(&side.path().join("director.ready"), Duration::from_secs(30));
    let db = board_db_path(&root);
    let t0 = Instant::now();
    let first_turn: String = loop {
        let b = Board::open_and_init(&db).unwrap();
        let row: Option<(String, Option<String>)> = b
            .conn()
            .query_row(
                "SELECT id, runner_session_id FROM turn_runs WHERE actor = 'director'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        if let Some((id, Some(s))) = row {
            assert_eq!(s, "D1");
            break id;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "session never captured"
        );
        thread::sleep(Duration::from_millis(25));
    };
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();

    // A health-check wake arrives while no supervisor runs.
    Board::open_and_init(&db)
        .unwrap()
        .enqueue_wake("director", "health_check", None, None)
        .unwrap();

    // Second supervisor: the resumed Director turn's continuation prompt carries the section.
    let (signal, handle) = run_supervisor(root.clone());
    let env = wait_for(&side.path().join("resumed.env"), Duration::from_secs(30));
    let parts: Vec<&str> = env.split_whitespace().collect();
    assert_eq!(parts[0], "D1");
    assert_eq!(parts[1], first_turn);
    let prompt = fs::read_to_string(side.path().join("resumed.prompt")).unwrap();
    assert!(prompt.contains("session resumed"), "{prompt}");
    assert!(
        prompt.contains("## Health Check\nPeriodic health check"),
        "{prompt}"
    );
    assert!(
        prompt.contains("Periodic health check coalesced with other wakes this turn."),
        "{prompt}"
    );
    assert!(
        prompt.contains("Capacity: 0 non-terminal builds / "),
        "{prompt}"
    );
    let resumed_from: Option<String> = Board::open_and_init(&db)
        .unwrap()
        .conn()
        .query_row(
            "SELECT resumed_from_turn_id FROM turn_runs WHERE id = ?1",
            [parts[2]],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(resumed_from.as_deref(), Some(first_turn.as_str()));
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
}

/// Interrupts a resumable Director turn, optionally sets a repo-wide `coder` override (a
/// non-Director scope, so the Director's resolved runner stays resume-eligible), wakes it, and
/// returns the resumed continuation prompt.
#[cfg(target_os = "linux")]
fn resumed_director_prompt(set_override: bool) -> String {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-director.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               cat > {d}/resumed.prompt\n\
               echo \"$AB_RESUME_SESSION_ID\" > {d}/resumed.tmp && mv {d}/resumed.tmp {d}/resumed.env\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             echo 'ab-session-id: D1'\n\
             echo \"$$\" > {d}/director.tmp && mv {d}/director.tmp {d}/director.ready\n\
             sleep 1000 &\nwait\n"
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nrunner = \"cmd+resume:{}\"\nhealth_check_interval_seconds = 0\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"sh:cat >/dev/null\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.msg_post("general", "hello director", None, &[])
        .unwrap();

    let run_supervisor = |root: std::path::PathBuf| {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        (rx.recv().unwrap(), handle)
    };

    let (signal, handle) = run_supervisor(root.clone());
    wait_for(&side.path().join("director.ready"), Duration::from_secs(30));
    let db = board_db_path(&root);
    let t0 = Instant::now();
    loop {
        let b = Board::open_and_init(&db).unwrap();
        let session: Option<Option<String>> = b
            .conn()
            .query_row(
                "SELECT runner_session_id FROM turn_runs WHERE actor = 'director'",
                [],
                |r| r.get(0),
            )
            .ok();
        if let Some(Some(s)) = session {
            assert_eq!(s, "D1");
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "session never captured"
        );
        thread::sleep(Duration::from_millis(25));
    }
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();

    if set_override {
        director
            .runner_override("coder", "codex", Some("gpt-x"), &[], "1h", Some("quota"))
            .unwrap();
    }
    Board::open_and_init(&db)
        .unwrap()
        .enqueue_wake("director", "health_check", None, None)
        .unwrap();

    let (signal, handle) = run_supervisor(root.clone());
    let env = wait_for(&side.path().join("resumed.env"), Duration::from_secs(30));
    assert_eq!(env.trim(), "D1");
    let prompt = fs::read_to_string(side.path().join("resumed.prompt")).unwrap();
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
    assert!(prompt.contains("session resumed"), "{prompt}");
    prompt
}

#[cfg(target_os = "linux")]
#[test]
fn resumed_director_turn_lists_active_runner_overrides_only_when_present() {
    let without = resumed_director_prompt(false);
    // The heading line, not the skill text that mentions it.
    assert!(
        !without.contains("\n## Active Runner Overrides\n"),
        "{without}"
    );

    let with = resumed_director_prompt(true);
    assert!(
        with.contains(
            "\n## Active Runner Overrides\n- repo coder → codex (model gpt-x) by director, expires in "
        ),
        "{with}"
    );
    assert!(with.contains("— quota\n"), "{with}");
    assert!(with.contains("`ab runner clear <scope>`"), "{with}");
}

#[cfg(target_os = "linux")]
#[test]
fn interrupted_specialist_resume_successor_resumes_its_session() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-resume.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               cat > {d}/$AB_ROLE.prompt\n\
               echo \"$AB_RESUME_SESSION_ID $AB_RESUME_FROM_TURN_ID\" > {d}/$AB_ROLE.tmp && mv {d}/$AB_ROLE.tmp {d}/$AB_ROLE.resumed\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             echo \"ab-session-id: S-$AB_ROLE\"\n\
             echo \"$$\" > {d}/$AB_ROLE.tmp && mv {d}/$AB_ROLE.tmp {d}/$AB_ROLE.ready\n\
             sleep 1000 &\nwait\n"
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd+resume:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("SpecResume", "resume test", "ready", None)
        .unwrap();
    director
        .build_start(&ticket.id, Some("sres"), None)
        .unwrap();
    let job = director
        .spawn_specialist("coder", "implement it", None, Some("sres"), false)
        .unwrap();
    let db = board_db_path(&root);

    let run_supervisor = |root: std::path::PathBuf| {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        (rx.recv().unwrap(), handle)
    };

    let (signal, handle) = run_supervisor(root.clone());
    wait_for(&side.path().join("coder.ready"), Duration::from_secs(30));
    let t0 = Instant::now();
    let first_turn: String = loop {
        let b = Board::open_and_init(&db).unwrap();
        let row: Option<(String, Option<String>)> = b
            .conn()
            .query_row(
                "SELECT t.id, t.runner_session_id FROM turn_runs t
                 JOIN specialist_jobs j ON j.turn_id = t.id WHERE j.id = ?1",
                [&job.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        if let Some((id, Some(_))) = row {
            break id;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "session never captured"
        );
        thread::sleep(Duration::from_millis(25));
    };
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
    {
        let b = Board::open_and_init(&db).unwrap();
        let mode: String = b
            .conn()
            .query_row(
                "SELECT retry_mode FROM specialist_jobs WHERE retry_of_job_id = ?1",
                [&job.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mode, "resume");
    }

    let (signal, handle) = run_supervisor(root.clone());
    let env = wait_for(&side.path().join("coder.resumed"), Duration::from_secs(30));
    assert_eq!(env.trim(), format!("S-coder {first_turn}"));
    let prompt = fs::read_to_string(side.path().join("coder.prompt")).unwrap();
    assert!(prompt.contains("session resumed"), "{prompt}");
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
}

#[test]
fn ab_spawn_continues_only_the_latest_interrupted_job() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    init_repo(
        &root,
        "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n",
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("D2", "d2", "ready", None).unwrap();
    director
        .build_start(&ticket.id, Some("dtwo"), None)
        .unwrap();
    let db = board_db_path(&root);
    let set_status = |id: &str, status: &str| {
        Board::open_and_init(&db)
            .unwrap()
            .conn()
            .execute(
                "UPDATE specialist_jobs SET status = ?2 WHERE id = ?1",
                [id, status],
            )
            .unwrap();
    };

    let first = director
        .spawn_specialist("coder", "original assignment", Some(1), Some("dtwo"), false)
        .unwrap();
    set_status(&first.id, "interrupted");

    // No --prompt: reuse the interrupted job's assignment and thread. No linked turn means
    // it cannot resume, so it is a fresh continuation.
    let cont = director
        .spawn_specialist_with("coder", None, None, Some("dtwo"), false, false)
        .unwrap();
    assert_eq!(cont.prompt, "original assignment");
    assert_eq!(cont.thread_id, Some(1));
    assert_eq!(cont.retry_of_job_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(cont.retry_mode.as_deref(), Some("fresh_continuation"));
    assert!(!cont.assignment_updated);

    // The continuation completes; now the latest job is not interrupted: --prompt is required.
    set_status(&cont.id, "completed");
    let err = director
        .spawn_specialist_with("coder", None, None, Some("dtwo"), false, false)
        .unwrap_err();
    assert!(err.to_string().contains("--prompt is required"), "{err}");

    // An older interrupted job never revives once a newer job exists (D2).
    let fresh = director
        .spawn_specialist_with("coder", Some("new work"), None, Some("dtwo"), false, false)
        .unwrap();
    assert_eq!(fresh.retry_of_job_id, None);

    // --prompt on an interrupted latest job updates the assignment of the continuation.
    set_status(&fresh.id, "interrupted");
    let updated = director
        .spawn_specialist_with("coder", Some("revised"), None, Some("dtwo"), false, true)
        .unwrap();
    assert_eq!(updated.prompt, "revised");
    assert!(updated.assignment_updated);
    assert_eq!(updated.retry_of_job_id.as_deref(), Some(fresh.id.as_str()));
    assert_eq!(updated.retry_mode.as_deref(), Some("fresh_continuation"));
}

/// Acceptance (d): a runner that rejects the resume args fails the resumed turn (resume
/// failure). The lineage gets exactly one `fresh_retry` that runs fresh with the original
/// assignment, never escalates, and enqueues exactly one `specialist_done` once it ends.
#[cfg(target_os = "linux")]
#[test]
fn rejected_resume_gets_exactly_one_fresh_retry_then_one_wake() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-reject.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ \"$AB_ROLE\" != coder ]; then cat >/dev/null; exit 0; fi\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               cat >/dev/null\n\
               echo resume >> {d}/attempts\n\
               echo 'error: unknown session' >&2\n\
               exit 3\n\
             fi\n\
             if [ -f {d}/first ]; then\n\
               cat > {d}/retry.prompt\n\
               echo fresh >> {d}/attempts\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             echo 'ab-session-id: S-coder'\n\
             touch {d}/first\n\
             echo \"$$\" > {d}/coder.tmp && mv {d}/coder.tmp {d}/coder.ready\n\
             sleep 1000 &\nwait\n"
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd+resume:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director
        .ticket_create("Reject", "reject test", "ready", None)
        .unwrap();
    director.build_start(&ticket.id, Some("rej"), None).unwrap();
    let job = director
        .spawn_specialist("coder", "implement it", None, Some("rej"), false)
        .unwrap();
    let db = board_db_path(&root);

    let run_supervisor = |root: std::path::PathBuf| {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        (rx.recv().unwrap(), handle)
    };

    // Run 1: the coder captures its session, then shutdown interrupts it.
    let (signal, handle) = run_supervisor(root.clone());
    wait_for(&side.path().join("coder.ready"), Duration::from_secs(30));
    let t0 = Instant::now();
    loop {
        let b = Board::open_and_init(&db).unwrap();
        let sid: Option<String> = b
            .conn()
            .query_row(
                "SELECT t.runner_session_id FROM turn_runs t
                 JOIN specialist_jobs j ON j.turn_id = t.id WHERE j.id = ?1",
                [&job.id],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        if sid.is_some() {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "session never captured"
        );
        thread::sleep(Duration::from_millis(25));
    }
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();

    // Run 2: the resume successor is rejected, then exactly one fresh retry succeeds.
    let (signal, handle) = run_supervisor(root.clone());
    let t0 = Instant::now();
    let jobs = loop {
        let b = Board::open_and_init(&db).unwrap();
        let mut st = b
            .conn()
            .prepare(
                "SELECT COALESCE(retry_mode, ''), status FROM specialist_jobs
                 WHERE role = 'coder' ORDER BY created_at, rowid",
            )
            .unwrap();
        let rows: Vec<(String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        if rows
            .iter()
            .any(|(m, s)| m == "fresh_retry" && s == "completed")
        {
            break rows;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "fresh retry never completed: {rows:?}"
        );
        thread::sleep(Duration::from_millis(50));
    };
    // Give a (wrong) second retry a chance to appear before asserting there is none.
    thread::sleep(Duration::from_millis(300));
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();

    assert_eq!(
        jobs,
        vec![
            ("".to_string(), "interrupted".to_string()),
            ("resume".to_string(), "failed".to_string()),
            ("fresh_retry".to_string(), "completed".to_string()),
        ]
    );
    let attempts = fs::read_to_string(side.path().join("attempts")).unwrap();
    assert_eq!(
        attempts, "resume\nfresh\n",
        "exactly one resume and one fresh attempt"
    );
    let retry_prompt = fs::read_to_string(side.path().join("retry.prompt")).unwrap();
    assert!(retry_prompt.contains("implement it"), "{retry_prompt}");
    assert!(!retry_prompt.contains("session resumed"));
    let b = Board::open_and_init(&db).unwrap();
    let done: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(done, 1, "one wake, only after the lineage ends");
    let escalations: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = 'escalations'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(escalations, 0, "a resume failure never escalates");
}

/// Acceptance (a): after a specialist times out, the Lead runs `ab spawn coder --prompt …`
/// through real CLI parsing (`AB_ACTOR=lead:<slug>`). The continuation keeps the thread,
/// resumes the captured session (argv/env), and its prompt carries the resume notice, the
/// Updated Assignment and only Board messages after the interrupted launch.
#[cfg(target_os = "linux")]
#[test]
fn ab_spawn_cli_resumes_timed_out_specialist_with_updated_assignment() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-a.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ \"$AB_ROLE\" != coder ]; then cat >/dev/null; exit 0; fi\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               cat > {d}/resumed.prompt\n\
               echo \"$AB_RESUME_SESSION_ID $AB_RESUME_FROM_TURN_ID\" > {d}/r.tmp && mv {d}/r.tmp {d}/resumed.env\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             echo 'ab-session-id: S-a'\n\
             sleep 1000 &\nwait\n"
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 2\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd+resume:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("A", "a", "ready", None).unwrap();
    director.build_start(&ticket.id, Some("acc"), None).unwrap();
    let thread_root = Board::open_and_init(&board_db_path(&root))
        .unwrap()
        .post_message("acc", None, "user", "OLD-BEFORE-LAUNCH", &[])
        .unwrap()
        .id;
    let job = director
        .spawn_specialist("coder", "original", Some(thread_root), Some("acc"), false)
        .unwrap();
    let db = board_db_path(&root);

    let (tx, rx) = mpsc::channel();
    let sup_root = root.clone();
    let handle = thread::spawn(move || {
        let mut sup = Supervisor::new(sup_root.clone(), Config::load(&sup_root).unwrap());
        tx.send(sup.shutdown_signal()).unwrap();
        sup.run()
    });
    let signal = rx.recv().unwrap();

    // The coder captures S-a, then times out: interrupted, no successor (the Lead decides).
    let t0 = Instant::now();
    let first_turn: String = loop {
        let b = Board::open_and_init(&db).unwrap();
        let row: Option<(String, String)> = b
            .conn()
            .query_row(
                "SELECT j.status, t.id FROM specialist_jobs j JOIN turn_runs t ON t.id = j.turn_id
                 WHERE j.id = ?1 AND t.ended_at IS NOT NULL",
                [&job.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        if let Some((status, turn)) = row {
            assert_eq!(status, "interrupted");
            break turn;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "coder never timed out"
        );
        thread::sleep(Duration::from_millis(50));
    };
    Board::open_and_init(&db)
        .unwrap()
        .post_message("acc", Some(thread_root), "user", "NEW-AFTER-INTERRUPT", &[])
        .unwrap();

    // T-31: never inherit the caller's AB_* turn identity.
    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root);
    let out = cmd
        .current_dir(&root)
        .env("AB_REPO_ROOT", &root)
        .env("AB_ACTOR", "lead:acc")
        .env("AB_BUILD", "acc")
        .args(["spawn", "coder", "--prompt", "REVISED-ASSIGNMENT"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ab spawn: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    {
        let b = Board::open_and_init(&db).unwrap();
        let (mode, thread, prompt, updated): (String, Option<i64>, String, bool) = b
            .conn()
            .query_row(
                "SELECT retry_mode, thread_id, prompt, assignment_updated FROM specialist_jobs
                 WHERE retry_of_job_id = ?1",
                [&job.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(mode, "resume");
        assert_eq!(thread, Some(thread_root), "thread unchanged");
        assert_eq!(prompt, "REVISED-ASSIGNMENT");
        assert!(updated);
    }

    let env = wait_for(&side.path().join("resumed.env"), Duration::from_secs(30));
    assert_eq!(env.trim(), format!("S-a {first_turn}"));
    let prompt = fs::read_to_string(side.path().join("resumed.prompt")).unwrap();
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
    assert!(prompt.contains("session resumed"), "{prompt}");
    assert!(prompt.contains("## Updated Assignment"), "{prompt}");
    assert!(prompt.contains("REVISED-ASSIGNMENT"), "{prompt}");
    assert!(prompt.contains("NEW-AFTER-INTERRUPT"), "{prompt}");
    assert!(!prompt.contains("OLD-BEFORE-LAUNCH"), "{prompt}");
}

/// Acceptance (f), subprocess: a real `ab up --no-ui` receives SIGTERM while a lead and a
/// coder are running. It drains and exits; every runner PID is dead; the coder job is
/// `interrupted` with a successor and no `specialist_done`; coordinator cursors are unchanged.
#[cfg(target_os = "linux")]
#[test]
fn ab_up_subprocess_sigterm_drains_and_exits() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let dir = side.path();
    let script = dir.join("fake.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\ncat >/dev/null\nsleep 1000 &\necho \"$$ $!\" > {d}/$AB_ROLE.tmp && mv {d}/$AB_ROLE.tmp {d}/$AB_ROLE.ready\nwait\n",
            d = dir.display()
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("F", "f", "ready", None).unwrap();
    director
        .build_start(&ticket.id, Some("fsub"), None)
        .unwrap();
    let job = director
        .spawn_specialist("coder", "work", None, Some("fsub"), false)
        .unwrap();
    let db = board_db_path(&root);
    let cursors = |db: &Path| -> Vec<(String, String, i64)> {
        let b = Board::open_and_init(db).unwrap();
        let mut st = b
            .conn()
            .prepare(
                "SELECT actor, channel_id, last_read_message_id FROM actor_cursors
                 WHERE actor = 'director' OR actor LIKE 'lead:%' ORDER BY 1, 2",
            )
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let before = cursors(&db);

    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root);
    let mut child = cmd
        .current_dir(&root)
        .env("AB_REPO_ROOT", &root)
        .args(["up", "--no-ui"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let coder = wait_for(&dir.join("coder.ready"), Duration::from_secs(30));
    let lead = wait_for(&dir.join("lead.ready"), Duration::from_secs(30));
    let pids: Vec<i32> = coder
        .split_whitespace()
        .chain(lead.split_whitespace())
        .map(|p| p.parse().unwrap())
        .collect();

    let kill = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if t0.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("ab up did not exit after SIGTERM");
        }
        thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut stderr).unwrap();
    assert!(status.success(), "ab up exit {status:?}: {stderr}");
    assert!(stderr.contains("supervisor ready"), "{stderr}");
    for pid in &pids {
        assert!(proc_dead(*pid), "runner pid {pid} survived the drain");
    }

    let b = Board::open_and_init(&db).unwrap();
    let st = b.get_specialist_job(&job.id).unwrap().unwrap();
    assert_eq!(st.status, "interrupted");
    let successors: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM specialist_jobs WHERE retry_of_job_id = ?1",
            [&job.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(successors, 1);
    let done: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(done, 0, "no specialist_done on operator interruption");
    let open: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE ended_at IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(open, 0, "every turn finalized by the drain");
    drop(b);
    assert_eq!(cursors(&db), before, "coordinator cursors unchanged");
}

/// CP4 §2: renewal failure with an active writer. Once the keeper sees its holder overwritten,
/// the writer's process group is killed (writer.log stops growing), the turn stays unfinalized
/// (`ended_at` NULL), the job keeps its write lease, and `run()` returns `Err(LeaseLost)`.
#[cfg(target_os = "linux")]
#[test]
fn renewal_failure_kills_active_writer_and_keeps_its_rows() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let dir = side.path();
    let script = dir.join("writer.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ \"$AB_ROLE\" != coder ]; then cat >/dev/null; exit 0; fi\n\
             cat >/dev/null\n\
             (while true; do echo w >> {d}/writer.log; sleep 0.05; done) &\n\
             echo \"$$ $!\" > {d}/coder.tmp && mv {d}/coder.tmp {d}/coder.ready\n\
             wait\n",
            d = dir.display()
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("W", "w", "ready", None).unwrap();
    director.build_start(&ticket.id, Some("wr"), None).unwrap();
    let job = director
        .spawn_specialist("coder", "write", None, Some("wr"), false)
        .unwrap();
    let db = board_db_path(&root);

    let (tx, rx) = mpsc::channel();
    let sup_root = root.clone();
    let handle = thread::spawn(move || {
        let mut sup = Supervisor::new(sup_root.clone(), Config::load(&sup_root).unwrap());
        tx.send(sup.shutdown_signal()).unwrap();
        sup.run()
    });
    let _signal = rx.recv().unwrap();
    let ready = wait_for(&dir.join("coder.ready"), Duration::from_secs(30));
    let pids: Vec<i32> = ready
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    let log = dir.join("writer.log");
    let t0 = Instant::now();
    while fs::metadata(&log).map(|m| m.len()).unwrap_or(0) == 0 {
        assert!(t0.elapsed() < Duration::from_secs(10), "writer never wrote");
        thread::sleep(Duration::from_millis(20));
    }

    // Another supervisor takes the lease: the keeper's next renewal changes 0 rows.
    Board::open_and_init(&db)
        .unwrap()
        .conn()
        .execute(
            "UPDATE leases SET holder = 'sup|elsewhere|-|1|-|n' WHERE resource = 'supervisor'",
            [],
        )
        .unwrap();
    let t0 = Instant::now();
    let res = handle.join().unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(25),
        "run() outlived renew interval + drain"
    );
    let err = res.expect_err("lease loss must surface as an error");
    assert!(
        err.downcast_ref::<autobuild::supervisor::LeaseLost>()
            .is_some(),
        "{err:#}"
    );
    for pid in &pids {
        assert!(proc_dead(*pid), "pid {pid} survived lease loss");
    }
    let len = fs::metadata(&log).unwrap().len();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        fs::metadata(&log).unwrap().len(),
        len,
        "writer.log still growing"
    );

    let b = Board::open_and_init(&db).unwrap();
    let (ended, status): (Option<String>, String) = b
        .conn()
        .query_row(
            "SELECT t.ended_at, j.status FROM specialist_jobs j JOIN turn_runs t ON t.id = j.turn_id
             WHERE j.id = ?1",
            [&job.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(ended.is_none(), "a fenced supervisor never finalizes");
    assert_eq!(status, "running");
    let holder: String = b
        .conn()
        .query_row(
            "SELECT holder FROM leases WHERE resource = 'worktree-write:wr'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(holder, job.id, "the write lease stays with the job");
}

/// CP4 §6 stale env: an `ab up` started with stale `AB_RESUME_*` variables never leaks them to
/// a fresh runner.
#[cfg(target_os = "linux")]
#[test]
fn ab_up_subprocess_never_leaks_stale_resume_env() {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let dir = side.path();
    let script = dir.join("env.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ncat >/dev/null\n\
             echo \"${{AB_RESUME_SESSION_ID-unset}} ${{AB_RESUME_FROM_TURN_ID-unset}}\" > {d}/$AB_ROLE.tmp && mv {d}/$AB_ROLE.tmp {d}/$AB_ROLE.env\n\
             exit 0\n",
            d = dir.display()
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd+resume:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("E", "e", "ready", None).unwrap();
    director.build_start(&ticket.id, Some("env"), None).unwrap();
    director
        .spawn_specialist("coder", "work", None, Some("env"), false)
        .unwrap();

    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root);
    let mut child = cmd
        .current_dir(&root)
        .env("AB_REPO_ROOT", &root)
        .env("AB_RESUME_SESSION_ID", "stale")
        .env("AB_RESUME_FROM_TURN_ID", "stale")
        .args(["up", "--no-ui"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let seen = wait_for(&dir.join("coder.env"), Duration::from_secs(30));
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let t0 = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if t0.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("ab up did not exit");
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(seen.trim(), "unset unset");
}

/// CP4 §6 stuck DB during drain: while another connection holds an IMMEDIATE tx, a SIGTERMed
/// `ab up` still kills its runners and exits within the drain bound. It cannot finalize, so the
/// turn stays unfinalized and the supervisor lease is kept for the next startup.
#[cfg(target_os = "linux")]
#[test]
fn ab_up_drain_with_stuck_db_returns_by_the_deadline_keeping_the_lease() {
    // The next-startup half classifies real /proc: isolate it (#1026).
    if !run_in_pid_namespace(
        module_path!(),
        "ab_up_drain_with_stuck_db_returns_by_the_deadline_keeping_the_lease",
    ) {
        return;
    }
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let dir = side.path();
    let script = dir.join("fake.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ \"$AB_ROLE\" != coder ]; then cat >/dev/null; exit 0; fi\n\
             cat >/dev/null\nsleep 1000 &\necho \"$$ $!\" > {d}/coder.tmp && mv {d}/coder.tmp {d}/coder.ready\nwait\n",
            d = dir.display()
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("S", "s", "ready", None).unwrap();
    director
        .build_start(&ticket.id, Some("stuck"), None)
        .unwrap();
    let job = director
        .spawn_specialist("coder", "work", None, Some("stuck"), false)
        .unwrap();
    let db = board_db_path(&root);

    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root);
    let mut child = cmd
        .current_dir(&root)
        .env("AB_REPO_ROOT", &root)
        .args(["up", "--no-ui"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready = wait_for(&dir.join("coder.ready"), Duration::from_secs(30));
    let pids: Vec<i32> = ready
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();

    // Hold the write lock across the whole drain.
    let lock = rusqlite::Connection::open(&db).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let t0 = Instant::now();
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    while child.try_wait().unwrap().is_none() {
        if t0.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("ab up did not return by the drain deadline");
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        t0.elapsed() < Duration::from_secs(25),
        "drain took {:?}",
        t0.elapsed()
    );
    lock.execute_batch("ROLLBACK").unwrap();
    for pid in &pids {
        assert!(proc_dead(*pid), "pid {pid} survived the stuck drain");
    }
    let b = Board::open_and_init(&db).unwrap();
    let ended: Option<String> = b
        .conn()
        .query_row(
            "SELECT t.ended_at FROM specialist_jobs j JOIN turn_runs t ON t.id = j.turn_id
             WHERE j.id = ?1",
            [&job.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        ended.is_none(),
        "nothing could be finalized while the DB was stuck"
    );
    let lease: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM leases WHERE resource = 'supervisor'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        lease, 1,
        "the supervisor lease is kept on an unfinished drain"
    );
    drop(b);

    // The next startup takes over from the dead holder and reconciles the unfinalized turn
    // before its first dispatch: interrupted (the runner's shutdown footer, or orphaned),
    // a resume successor, and the stale write lease released.
    let mut next = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    next.startup().unwrap();
    let b = Board::open_and_init(&db).unwrap();
    let (ended, outcome, cause, status): (Option<String>, Option<String>, Option<String>, String) =
        b.conn()
            .query_row(
                "SELECT t.ended_at, t.outcome, t.outcome_cause, j.status FROM specialist_jobs j
             JOIN turn_runs t ON t.id = j.turn_id WHERE j.id = ?1",
                [&job.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
    let hold: Option<String> = b
        .conn()
        .query_row(
            "SELECT t.reconcile_hold FROM specialist_jobs j JOIN turn_runs t ON t.id = j.turn_id WHERE j.id = ?1",
            [&job.id],
            |r| r.get(0),
        )
        .unwrap();
    // Inside the isolated namespace nothing unrelated is visible: the turn MUST be finalized
    // (hold behaviour is covered by the fixture tests).
    assert_eq!(hold, None, "the next startup must not hold the turn");
    assert!(ended.is_some(), "next startup finalized the turn");
    assert_eq!(outcome.as_deref(), Some("interrupted"));
    assert!(
        matches!(cause.as_deref(), Some("shutdown" | "orphaned")),
        "cause {cause:?}"
    );
    assert_eq!(status, "interrupted");
    let successors: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM specialist_jobs WHERE retry_of_job_id = ?1",
            [&job.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(successors, 1, "one automatic successor");
    let write: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM leases WHERE resource = 'worktree-write:stuck' AND holder = ?1",
            [&job.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(write, 0, "stale write lease released");
    next.shutdown_signal().trigger(CancelReason::Shutdown);
}

/// Process start time (`/proc/<pid>/stat` field 22), if the process exists.
#[cfg(target_os = "linux")]
fn starttime(pid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// Kills and reaps a direct child on every path.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// SIGKILLs every recorded orphan on drop (only while its start time still matches), so the
/// real SIGKILL test never leaks processes, whatever path it takes.
#[cfg(target_os = "linux")]
struct OrphanGuard(Vec<(i32, Option<u64>)>);

#[cfg(target_os = "linux")]
impl Drop for OrphanGuard {
    fn drop(&mut self) {
        for (pid, start) in &self.0 {
            if start.is_some() && starttime(*pid) == *start {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }
    }
}

/// #736 §B4 `crash_restart_no_overlapping_writer` (coder form): SIGKILL `ab up` while a coder
/// turn has a live grandchild and an active writer loop. PDEATHSIG kills the leader; the
/// descendants survive. The next startup kills them before any dispatch, finalizes the turn
/// `interrupted`/`orphaned`, and the successor observes no overlapping writer.
#[cfg(target_os = "linux")]
#[test]
fn crash_restart_no_overlapping_writer() {
    // Isolated PID namespace + namespace /proc (#1026). This test process is the namespace
    // init and outlives the SIGKILLed supervisor; it adopts the orphaned descendants.
    if !run_in_pid_namespace(module_path!(), "crash_restart_no_overlapping_writer") {
        return;
    }
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    let dir = side.path();
    let d = dir.display();
    let script = dir.join("fake.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$AB_ROLE\" != coder ]; then cat >/dev/null; exit 0; fi\n\
             cat >/dev/null\n\
             if [ -f {d}/coder.ready ]; then\n\
               o=0; for p in $(cat {d}/coder.ready); do [ -d /proc/$p ] && ! grep -q '^[0-9]* ([^)]*) [ZX]' /proc/$p/stat 2>/dev/null && o=1; done\n\
               echo \"overlap=$o\" > {d}/probe.tmp && mv {d}/probe.tmp {d}/probe\n\
               exit 0\n\
             fi\n\
             sleep 1000 &\nS=$!\n\
             (while :; do echo x >> {d}/writer.log; sleep 0.05; done) &\nW=$!\n\
             echo \"$$ $S $W\" > {d}/coder.tmp && mv {d}/coder.tmp {d}/coder.ready\n\
             wait\n"
        ),
    );
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("K", "k", "ready", None).unwrap();
    director
        .build_start(&ticket.id, Some("crash"), None)
        .unwrap();
    let job = director
        .spawn_specialist("coder", "work", None, Some("crash"), false)
        .unwrap();
    let db = board_db_path(&root);

    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root);
    let mut child = cmd
        .current_dir(&root)
        .env("AB_REPO_ROOT", &root)
        .args(["up", "--no-ui"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready = wait_for(&dir.join("coder.ready"), Duration::from_secs(60));
    let pids: Vec<i32> = ready
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    let _guard = OrphanGuard(pids.iter().map(|p| (*p, starttime(*p))).collect());
    let (leader, descendants) = (pids[0], &pids[1..]);

    // SIGKILL `ab up` and reap it.
    child.kill().unwrap();
    child.wait().unwrap();
    let t0 = Instant::now();
    while !proc_dead(leader) && t0.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        proc_dead(leader),
        "PDEATHSIG regression: the leader survived"
    );
    for pid in descendants {
        assert!(
            !proc_dead(*pid),
            "descendant {pid} should survive the crash"
        );
    }
    let log = dir.join("writer.log");
    let size = || fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
    let s0 = size();
    thread::sleep(Duration::from_millis(300));
    assert!(size() > s0, "an active orphan writer");

    // Restart: startup reconciles before any dispatch.
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    sup.startup().unwrap();
    let b = Board::open_and_init(&db).unwrap();
    let (turn_id, outcome, cause, hold): (String, Option<String>, Option<String>, Option<String>) =
        b.conn()
            .query_row(
                "SELECT t.id, t.outcome, t.outcome_cause, t.reconcile_hold FROM specialist_jobs j
                 JOIN turn_runs t ON t.id = j.turn_id WHERE j.id = ?1",
                [&job.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
    assert_eq!(hold, None, "the restart must not hold the turn");
    // Before any dispatch: every old PID is dead and the writer has stopped.
    for pid in &pids {
        assert!(proc_dead(*pid), "pid {pid} survived reconciliation");
    }
    let s1 = size();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(size(), s1, "the orphan writer is gone");
    assert_eq!(outcome.as_deref(), Some("interrupted"));
    assert_eq!(cause.as_deref(), Some("orphaned"));
    let transcript = fs::read_to_string(
        root.join(".autobuild/artifacts")
            .join(format!("runs/{turn_id}.log")),
    )
    .unwrap();
    assert!(transcript.contains("interrupted: orphaned"));
    let write: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM leases WHERE resource = 'worktree-write:crash' AND holder = ?1",
            [&job.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(write, 0);
    // Wake ownership: nothing is left running or owned by the dead turn, no completion wake
    // was sent (the lineage continues), and exactly one successor is queued (`cmd:` is not
    // resumable, so it is a fresh continuation).
    assert_eq!(
        b.conn()
            .query_row(
                "SELECT COUNT(*) FROM wakes WHERE status = 'running' OR (claimed_by_turn_id = ?1 AND status <> 'done')",
                [&turn_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
    assert_eq!(
        b.conn()
            .query_row(
                "SELECT COUNT(*) FROM wakes WHERE reason = 'specialist_done'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
    assert_eq!(
        b.conn()
            .query_row(
                "SELECT COUNT(*) FROM specialist_jobs WHERE retry_of_job_id = ?1 AND status = 'queued'",
                [&job.id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
        1
    );

    // The successor runs only now and sees no old PID alive.
    let t0 = Instant::now();
    while !dir.join("probe").exists() {
        sup.tick_once().unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "successor never ran"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(dir.join("probe")).unwrap().trim(),
        "overlap=0"
    );
    sup.shutdown_signal().trigger(CancelReason::Shutdown);
}

// --- `ab build reconcile --assume-dead` (#728, #736 §A, #749) ----------------------------------

fn reconcile_repo() -> (TempDir, std::path::PathBuf, String) {
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    init_repo(
        &root,
        "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:/bin/true\"\n",
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("R", "r", "ready", None).unwrap();
    let build = director
        .build_start(&ticket.id, Some("held"), None)
        .unwrap();
    (repo, root, build.id)
}

/// Seeds an open, held lead turn recorded by a supervisor on `host` with `pgid`/`starttime`.
fn seed_held_turn(
    root: &Path,
    build_id: &str,
    turn: &str,
    host: &str,
    pgid: i64,
    start: Option<i64>,
) {
    let holder = autobuild::supervisor::lifecycle::SupervisorHolder {
        hostname: host.into(),
        boot_id: None,
        pid: 1,
        starttime: None,
        nonce: "n".into(),
    }
    .encode();
    let mut b = Board::open_and_init(&board_db_path(root)).unwrap();
    b.conn()
        .execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, supervisor_holder, proc_pgid, proc_starttime)
             VALUES (?1, 'lead:held', ?2, 'cmd:/bin/true', '2026-01-01T00:00:00Z', ?3, ?4, ?5)",
            rusqlite::params![turn, build_id, holder, pgid, start],
        )
        .unwrap();
    assert!(b.place_hold(turn, "seeded unverifiable", None).unwrap());
}

fn table_counts(root: &Path) -> (i64, i64, i64) {
    let b = Board::open_and_init(&board_db_path(root)).unwrap();
    let q = |sql: &str| -> i64 { b.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    (
        q("SELECT COUNT(*) FROM reconcile_requests"),
        q("SELECT COUNT(*) FROM messages"),
        q("SELECT COUNT(*) FROM turn_runs WHERE ended_at IS NULL"),
    )
}

#[test]
fn assume_dead_cli_refuses_non_director_actors_and_is_a_noop_without_holds() {
    let (_repo, root, build_id) = reconcile_repo();
    // No hold: nothing to do, nothing written or posted.
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    let before = table_counts(&root);
    let res = director
        .build_reconcile_assume_dead(Some("held"), false, "why", Duration::from_secs(1))
        .unwrap();
    assert_eq!(res.status, autobuild::service::ReconcileStatus::NothingToDo);
    assert_eq!(table_counts(&root), before);
    seed_held_turn(&root, &build_id, "trn_h1", "other-host", 4242, Some(1));
    for actor in ["lead:held", "coder:held"] {
        let svc = support::service_for_repo(root.clone(), actor.into(), None).unwrap();
        let err = svc
            .build_reconcile_assume_dead(Some("held"), false, "why", Duration::from_secs(1))
            .unwrap_err();
        assert!(format!("{err:#}").contains("permission denied"), "{err:#}");
    }
    assert_eq!(table_counts(&root).0, 0, "no request row");
}

#[test]
fn assume_dead_cli_queues_without_supervisor_and_next_startup_applies_it() {
    let (_repo, root, build_id) = reconcile_repo();
    // Recorded on another host: Unverifiable (never proven dead), so overridable.
    seed_held_turn(&root, &build_id, "trn_h2", "other-host", 4242, Some(1));
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    let res = user
        .build_reconcile_assume_dead(
            Some("held"),
            false,
            "host decommissioned",
            Duration::from_secs(1),
        )
        .unwrap();
    assert_eq!(res.status, autobuild::service::ReconcileStatus::Queued);
    assert_eq!(res.turns.len(), 1);
    assert!(res.turns[0].classification.starts_with("unverifiable"));
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    sup.startup().unwrap();
    let b = Board::open_and_init(&board_db_path(&root)).unwrap();
    let (status, cause): (String, Option<String>) = b
        .conn()
        .query_row(
            "SELECT r.status, t.outcome_cause FROM reconcile_requests r JOIN turn_runs t ON t.id = r.turn_id",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "applied");
    assert_eq!(cause.as_deref(), Some("assumed-dead"));
    let audit: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE body LIKE '%host decommissioned%' AND channel_id IN ('held', 'escalations')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(audit, 2, "one audit post each in #held and #escalations");
    let holds: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM leases WHERE holder LIKE 'orphan-hold:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(holds, 0);
    sup.shutdown_signal().trigger(CancelReason::Shutdown);
}

/// #749 (a) CLI variant: a live tagged child makes the preflight exit 3 with no request row and
/// no post (real CLI parsing, `AB_ACTOR=director`).
#[cfg(target_os = "linux")]
#[test]
fn assume_dead_cli_preflight_refuses_live_child_with_exit_3() {
    let (_repo, root, build_id) = reconcile_repo();
    let mut sleeper = Command::new("sleep");
    sleeper.arg("600").env("AB_TURN_ID", "trn_live");
    let child = ChildGuard(sleeper.spawn().unwrap());
    let pid = child.0.id() as i32;
    let start = starttime(pid).map(|s| s as i64);
    let host = autobuild::supervisor::lifecycle::SupervisorHolder::current().hostname;
    seed_held_turn(&root, &build_id, "trn_live", &host, pid as i64, start);
    let before = table_counts(&root);
    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root);
    let out = cmd
        .current_dir(&root)
        .env("AB_REPO_ROOT", &root)
        .env("AB_ACTOR", "director")
        .args([
            "build",
            "reconcile",
            "held",
            "--assume-dead",
            "--reason",
            "sure",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {stdout} stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains(&format!("live pid {pid}")), "{stdout}");
    assert_eq!(table_counts(&root), before, "no request row, no post");
    // A bare form does not exist.
    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root);
    let out = cmd
        .current_dir(&root)
        .env("AB_REPO_ROOT", &root)
        .env("AB_ACTOR", "director")
        .args(["build", "reconcile", "held", "--reason", "sure"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "--assume-dead is required");
}

/// Runs the real `ab` binary as `director` in `root` with a clean `AB_*` environment.
fn ab_cli(root: &Path, args: &[&str]) -> String {
    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
    let out = cmd
        .current_dir(root)
        .env("AB_REPO_ROOT", root)
        .env("AB_ACTOR", "director")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ab {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// T-41 CP7: `ab status` and `ab build show` surface resume markers, lineage modes, outcomes
/// with causes, held turns with reasons and the repo-wide Director hold (human + JSON).
#[test]
fn status_and_build_show_render_resume_lineage_and_holds() {
    let (_repo, root, build_id) = reconcile_repo();
    seed_held_turn(&root, &build_id, "trn_held", "other-host", 4242, Some(1));
    {
        let b = Board::open_and_init(&board_db_path(&root)).unwrap();
        let c = b.conn();
        c.execute_batch(&format!(
            "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, ended_at, outcome, outcome_cause)
               VALUES ('trn_v1', 'lead:held', '{build_id}', 'cmd:/bin/true', '2026-01-01T00:00:01Z',
                       '2026-01-01T00:00:02Z', 'interrupted', 'shutdown');
             INSERT INTO turn_runs (id, actor, build_id, runner, started_at, resumed_from_turn_id, session_source)
               VALUES ('trn_v2', 'lead:held', '{build_id}', 'cmd:/bin/true', '2026-01-01T00:00:03Z', 'trn_v1', 'resumed');
             INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at)
               VALUES ('job_a', '{build_id}', 'coder', 'p', 1, 'interrupted', '2026-01-01T00:00:00Z');
             INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at, retry_of_job_id, retry_mode, resume_of_job_id)
               VALUES ('job_b', '{build_id}', 'coder', 'p', 1, 'failed', '2026-01-01T00:00:01Z', 'job_a', 'resume', 'job_a');
             INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at, retry_of_job_id, retry_mode)
               VALUES ('job_c', '{build_id}', 'coder', 'p', 1, 'completed', '2026-01-01T00:00:02Z', 'job_b', 'fresh_retry');
             INSERT INTO specialist_jobs (id, build_id, role, prompt, write_access, status, created_at, retry_of_job_id, retry_mode)
               VALUES ('job_d', '{build_id}', 'coder', 'p', 1, 'queued', '2026-01-01T00:00:03Z', 'job_c', 'fresh_continuation');
             INSERT INTO turn_runs (id, actor, runner, started_at)
               VALUES ('trn_dir', 'director', 'cmd:/bin/true', '2026-01-01T00:00:04Z');"
        ))
        .unwrap();
    }
    {
        let mut b = Board::open_and_init(&board_db_path(&root)).unwrap();
        assert!(
            b.place_hold("trn_dir", "pid 9: environ: Input/output error", None)
                .unwrap()
        );
    }

    let status = ab_cli(&root, &["status"]);
    assert!(
        status.contains("trn_v2 lead:held running ↻ resumed from trn_v1"),
        "{status}"
    );
    assert!(status.contains("Held turns (2):"), "{status}");
    assert!(
        status.contains("trn_held lead:held reason: seeded unverifiable"),
        "{status}"
    );
    assert!(
        status.contains("trn_dir director [Director hold: reactive Director dispatch blocked] reason: pid 9: environ: Input/output error"),
        "{status}"
    );
    assert!(
        !status.contains("  - trn_held lead:held held"),
        "held turns are listed once: {status}"
    );

    let show = ab_cli(&root, &["build", "show", "held"]);
    assert!(
        show.contains("HELD: trn_held lead:held reason: seeded unverifiable"),
        "{show}"
    );
    assert!(show.contains("job_a coder [interrupted]"), "{show}");
    assert!(
        show.contains("job_b coder [failed] exit=None ↻ resumes job_a"),
        "{show}"
    );
    assert!(
        show.contains("job_c coder [completed] exit=None ⟲ fresh retry of job_b (resume failed)"),
        "{show}"
    );
    assert!(
        show.contains("job_d coder [queued] exit=None → fresh continuation of job_c"),
        "{show}"
    );
    assert!(show.contains("recent turns:"), "{show}");
    assert!(
        show.contains("trn_v1 lead:held interrupted/shutdown"),
        "{show}"
    );
    assert!(show.contains("trn_held lead:held held"), "{show}");
    assert!(
        !show.contains("trn_dir"),
        "the Director turn is not a build turn: {show}"
    );

    let js: serde_json::Value =
        serde_json::from_str(&ab_cli(&root, &["--json", "build", "show", "held"])).unwrap();
    let turns = js["recent_turns"].as_array().unwrap();
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0]["id"], "trn_v2", "newest first");
    let v1 = turns.iter().find(|t| t["id"] == "trn_v1").unwrap();
    assert_eq!(v1["outcome_cause"], "shutdown");
    assert_eq!(js["held_turns"][0]["reconcile_hold"], "seeded unverifiable");
    let job_b = js["specialist_jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == "job_b")
        .unwrap();
    assert_eq!(job_b["resume_of_job_id"], "job_a");
    let st: serde_json::Value =
        serde_json::from_str(&ab_cli(&root, &["--json", "status"])).unwrap();
    assert_eq!(st["held_turns"].as_array().unwrap().len(), 2);
}

/// D2 (CP5 leftover): an interrupted job superseded by a `--fresh` job that then succeeds is
/// never revived. Afterwards `ab spawn coder` (with or without `--fresh`) needs `--prompt`, and
/// with one it starts an unlinked fresh job.
#[test]
fn d2_interrupted_job_superseded_by_fresh_that_succeeds_is_never_revived() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    init_repo(
        &root,
        "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n",
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let ticket = director.ticket_create("D2f", "d2f", "ready", None).unwrap();
    director.build_start(&ticket.id, Some("dfr"), None).unwrap();
    let db = board_db_path(&root);
    let set_status = |id: &str, status: &str| {
        Board::open_and_init(&db)
            .unwrap()
            .conn()
            .execute(
                "UPDATE specialist_jobs SET status = ?2 WHERE id = ?1",
                [id, status],
            )
            .unwrap();
    };
    let first = director
        .spawn_specialist("coder", "original assignment", Some(1), Some("dfr"), false)
        .unwrap();
    set_status(&first.id, "interrupted");

    // `ab spawn coder --fresh`: starts over with the same assignment and thread.
    let fresh = director
        .spawn_specialist_with("coder", None, None, Some("dfr"), false, true)
        .unwrap();
    assert_eq!(fresh.prompt, "original assignment");
    assert_eq!(fresh.thread_id, Some(1));
    assert_eq!(fresh.retry_of_job_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(fresh.retry_mode.as_deref(), Some("fresh_continuation"));
    assert!(fresh.resume_of_job_id.is_none());
    set_status(&fresh.id, "completed");

    for use_fresh in [false, true] {
        let err = director
            .spawn_specialist_with("coder", None, None, Some("dfr"), false, use_fresh)
            .unwrap_err();
        assert!(
            err.to_string().contains("--prompt is required"),
            "fresh={use_fresh}: {err}"
        );
    }
    let next = director
        .spawn_specialist_with("coder", Some("next task"), None, Some("dfr"), false, false)
        .unwrap();
    assert_eq!(
        next.retry_of_job_id, None,
        "the superseded job is never revived"
    );
    assert_eq!(next.retry_mode, None);
    let b = Board::open_and_init(&db).unwrap();
    let successors_of_first: i64 = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM specialist_jobs WHERE retry_of_job_id = ?1",
            [&first.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(successors_of_first, 1, "only the --fresh job continues it");
}

/// Code-review #1113 (P2): the manual `ab spawn` continuation pre-check compares the interrupted
/// turn against the *effective* runner/model (ADR 009 Board overrides included), not config
/// alone. A turn launched on a still-active override resumes; a genuinely changed override still
/// refuses with RunnerChanged/ModelChanged and falls back to `fresh_continuation`.
#[test]
fn ab_spawn_resume_precheck_honours_board_runner_overrides() {
    struct Case {
        name: &'static str,
        /// Override active at spawn time: (runner, model).
        override_now: (&'static str, Option<&'static str>),
        /// Runner/model the interrupted turn launched with.
        turn: (&'static str, Option<&'static str>),
        expect_mode: &'static str,
        expect_note: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "runner override unchanged",
            override_now: ("codex", None),
            turn: ("codex", None),
            expect_mode: "resume",
            expect_note: None,
        },
        Case {
            name: "model-only override unchanged",
            override_now: ("claude", Some("override-model")),
            turn: ("claude", Some("override-model")),
            expect_mode: "resume",
            expect_note: None,
        },
        Case {
            name: "runner override changed",
            override_now: ("codex", None),
            turn: ("claude", None),
            expect_mode: "fresh_continuation",
            expect_note: Some("the effective runner changed (`claude` -> `codex`)"),
        },
        Case {
            name: "model override changed",
            override_now: ("claude", Some("model-b")),
            turn: ("claude", Some("model-a")),
            expect_mode: "fresh_continuation",
            expect_note: Some("the effective model changed (`model-a` -> `model-b`)"),
        },
    ];
    for (i, case) in cases.iter().enumerate() {
        let repo = TempDir::new().unwrap();
        let root = repo.path().to_path_buf();
        init_repo(
            &root,
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n",
        );
        let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
        director.init(false).unwrap();
        let slug = format!("ovr{i}");
        let ticket = director.ticket_create("Ovr", &slug, "ready", None).unwrap();
        let build = director.build_start(&ticket.id, Some(&slug), None).unwrap();
        let first = director
            .spawn_specialist("coder", "assignment", Some(1), Some(&slug), false)
            .unwrap();
        director
            .runner_override(
                "coder",
                case.override_now.0,
                case.override_now.1,
                &[],
                "1h",
                Some("test"),
            )
            .unwrap();
        // The interrupted turn the job ran, launched on `case.turn` with a native session.
        let db = board_db_path(&root);
        {
            let b = Board::open_and_init(&db).unwrap();
            b.conn()
                .execute(
                    "INSERT INTO turn_runs (id, actor, build_id, runner, model, started_at,
                         ended_at, outcome, outcome_cause, runner_session_id)
                     VALUES ('trn_ovr', ?1, ?2, ?3, ?4, '2026-01-01T00:00:00Z',
                         '2026-01-01T00:01:00Z', 'interrupted', 'orphaned', 'sess-ovr')",
                    rusqlite::params![format!("coder:{slug}"), build.id, case.turn.0, case.turn.1],
                )
                .unwrap();
            b.conn()
                .execute(
                    "UPDATE specialist_jobs SET status = 'interrupted', turn_id = 'trn_ovr'
                      WHERE id = ?1",
                    [&first.id],
                )
                .unwrap();
        }
        let cont = director
            .spawn_specialist_with("coder", None, None, Some(&slug), false, false)
            .unwrap();
        assert_eq!(
            cont.retry_mode.as_deref(),
            Some(case.expect_mode),
            "{}",
            case.name
        );
        assert_eq!(cont.retry_of_job_id.as_deref(), Some(first.id.as_str()));
        let b = Board::open_and_init(&db).unwrap();
        let notice: String = b
            .conn()
            .query_row(
                "SELECT body FROM messages WHERE body LIKE 'Queued specialist%'
                  ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        match case.expect_note {
            Some(note) => assert!(notice.contains(note), "{}: {notice}", case.name),
            None => assert!(!notice.contains("not resumable"), "{}: {notice}", case.name),
        }
    }
}

/// One `ab up` start/stop cycle (startup, then an immediate shutdown that releases the lease
/// without dispatching), returning the supervisor log lines.
#[cfg(target_os = "linux")]
fn startup_cycle(root: &Path) -> Vec<String> {
    startup_cycle_with(root, Config::load(root).unwrap())
}

#[cfg(target_os = "linux")]
fn startup_cycle_with(root: &Path, config: Config) -> Vec<String> {
    use autobuild::supervisor::{SupervisorLogBuffer, SupervisorLogSink};
    use std::sync::Arc;
    let buffer = Arc::new(SupervisorLogBuffer::new(500));
    let sink = SupervisorLogSink::buffered(Arc::clone(&buffer), root.join("supervisor-test.log"));
    let mut sup = Supervisor::with_log_sink(root.to_path_buf(), config, sink);
    sup.set_skill_home(None);
    sup.startup().unwrap();
    sup.shutdown_signal().trigger(CancelReason::Shutdown);
    sup.run().unwrap();
    buffer.snapshot().into_iter().map(|e| e.message).collect()
}

#[cfg(target_os = "linux")]
fn skill_upgrade_notices(root: &Path) -> (Vec<String>, usize) {
    let b = Board::open_and_init(&board_db_path(root)).unwrap();
    let bodies = b
        .read_messages(Some("intake"), None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.body.starts_with("Autobuild skill upgrade available"))
        .map(|m| m.body)
        .collect();
    let wakes: usize = b
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE target = 'director' AND reason = 'skill_upgrade'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as usize;
    (bodies, wakes)
}

/// `#general` notices for personal skills, and every Director wake (any reason).
#[cfg(target_os = "linux")]
fn local_skill_upgrade_notices(root: &Path) -> (Vec<String>, usize) {
    let b = Board::open_and_init(&board_db_path(root)).unwrap();
    let bodies = b
        .read_messages(Some("general"), None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.body.starts_with("Local skill upgrade available"))
        .map(|m| m.body)
        .collect();
    let wakes = b.list_pending_wakes(Some("director")).unwrap().len();
    (bodies, wakes)
}

#[cfg(target_os = "linux")]
fn intake_posts(root: &Path) -> usize {
    let b = Board::open_and_init(&board_db_path(root)).unwrap();
    b.read_messages(Some("intake"), None, None, 100)
        .unwrap()
        .len()
}

/// A committed checkout switched to the personal layout (root primary removed, ignored
/// `.autobuild/autobuild.toml` written), with a drifted committed `.agents/skills` baseline that
/// would notify in a shared checkout, and freshly installed personal skills.
#[cfg(target_os = "linux")]
fn personal_checkout(root: &Path) {
    init_repo(root, "base_branch = \"main-v2\"\n");
    autobuild::skills::install_default_skills(&autobuild::skills::SkillTree::shared(root), false)
        .unwrap();
    fs::write(
        root.join(".agents/skills/.ab-pristine/ab-lead/SKILL.md"),
        "old lead\n",
    )
    .unwrap();
    run_git(root, &["add", "-A"]);
    fs::write(
        root.join(".agents/skills/ab-lead/SKILL.md"),
        "conflicting local edits\n",
    )
    .unwrap();
    run_git(root, &["rm", "-q", "autobuild.toml"]);
    run_git(root, &["commit", "-q", "-m", "personal"]);
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(
        root.join(".autobuild/autobuild.toml"),
        "base_branch = \"main-v2\"\n",
    )
    .unwrap();
    autobuild::skills::install_default_skills(&autobuild::skills::SkillTree::personal(root), false)
        .unwrap();
    assert_eq!(
        autobuild::config::resolve_layout(root).kind,
        Some(autobuild::config::LayoutKind::Personal)
    );
}

/// #1667: a personal layout gets one local `#general` notice (no `#intake` post, no Director
/// wake, no ticket), deduped across restarts and cleared once `ab skills upgrade` makes the
/// personal skills current. The committed `.agents/skills` baseline is never consulted.
#[cfg(target_os = "linux")]
#[test]
fn startup_posts_one_local_notice_for_a_personal_layout() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    personal_checkout(&root);

    // Current personal baseline (despite the drifted shared one): nothing.
    let logs = startup_cycle(&root);
    assert!(
        !logs.iter().any(|l| l.contains("skill upgrade")),
        "{logs:?}"
    );
    assert_eq!(local_skill_upgrade_notices(&root), (vec![], 0));

    // Stale personal baseline: exactly one local notice.
    fs::write(
        root.join(".autobuild/skills/ab-lead/SKILL.md"),
        "old lead\n",
    )
    .unwrap();
    fs::write(
        root.join(".autobuild/skills/.ab-pristine/ab-lead/SKILL.md"),
        "old lead\n",
    )
    .unwrap();
    let logs = startup_cycle(&root);
    assert!(
        logs.iter()
            .any(|l| l
                .starts_with("[ab up] personal skill upgrade (lead); posted #general notice #")),
        "{logs:?}"
    );
    let (bodies, wakes) = local_skill_upgrade_notices(&root);
    assert_eq!((bodies.len(), wakes), (1, 0), "{bodies:?}");
    for needle in [
        "`ab skills upgrade`",
        "`ab skills upgrade --check`",
        "no ticket, build, commit or PR",
        "`lead` (baseline differs)",
        ".autobuild/skills",
    ] {
        assert!(
            bodies[0].contains(needle),
            "lacks `{needle}`: {}",
            bodies[0]
        );
    }
    assert_eq!(intake_posts(&root), 0);
    assert_eq!(skill_upgrade_notices(&root), (vec![], 0));
    let b = Board::open_and_init(&board_db_path(&root)).unwrap();
    assert!(b.list_tickets(None).unwrap().is_empty());
    assert!(b.list_builds(true).unwrap().is_empty());
    drop(b);

    assert!(bodies[0].contains("Applied and checked"));
    // Startup has already applied Tier 1. The next pass clears its scoped row.
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    assert!(svc.skills_check(&root).unwrap().ok);
    let logs = startup_cycle(&root);
    assert!(
        logs.iter()
            .any(|l| l.contains("cleared 1 personal skill upgrade notice")),
        "{logs:?}"
    );
    let b = Board::open_and_init(&board_db_path(&root)).unwrap();
    assert!(
        b.skill_upgrade_notice_fingerprints(autobuild::board::skill_upgrade::NoticeScope::Personal)
            .unwrap()
            .is_empty()
    );
    drop(b);
    assert_eq!(local_skill_upgrade_notices(&root), (bodies, 0));
}

/// #1667: personal and shared dedupe rows are separate namespaces. A shared row for the same
/// embedded defaults does not suppress the personal notice, and each layout's clear keeps the
/// other's row.
#[cfg(target_os = "linux")]
#[test]
fn personal_and_shared_notice_dedupe_is_isolated() {
    use autobuild::board::skill_upgrade::NoticeScope;
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    personal_checkout(&root);
    fs::write(
        root.join(".autobuild/skills/.ab-pristine/ab-lead/SKILL.md"),
        "old lead\n",
    )
    .unwrap();
    let personal_primary = root.join(".autobuild/autobuild.toml");
    let parked = root.join(".autobuild/autobuild.toml.parked");
    let to_shared = || {
        fs::rename(&personal_primary, &parked).unwrap();
        fs::write(root.join("autobuild.toml"), "base_branch = \"main-v2\"\n").unwrap();
    };
    let to_personal = || {
        fs::remove_file(root.join("autobuild.toml")).unwrap();
        fs::rename(&parked, &personal_primary).unwrap();
    };

    // Shared first: its `#intake` notice and row.
    to_shared();
    startup_cycle(&root);
    assert_eq!(skill_upgrade_notices(&root).0.len(), 1);

    // Personal still posts for the same embedded defaults.
    to_personal();
    startup_cycle(&root);
    assert_eq!(local_skill_upgrade_notices(&root).0.len(), 1);
    let fp = autobuild::skills::SkillDistribution::embedded().fingerprint();
    let rows = |scope| {
        Board::open_and_init(&board_db_path(&root))
            .unwrap()
            .skill_upgrade_notice_fingerprints(scope)
            .unwrap()
    };
    assert_eq!(rows(NoticeScope::Shared), vec![fp.clone()]);
    assert_eq!(rows(NoticeScope::Personal), vec![format!("personal:{fp}")]);

    // Personal current: only the personal row clears.
    let svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    assert!(svc.skills_upgrade(&root).unwrap().ok);
    drop(svc);
    startup_cycle(&root);
    assert!(rows(NoticeScope::Personal).is_empty());
    assert_eq!(rows(NoticeScope::Shared), vec![fp.clone()]);

    // Shared current: only the shared row clears.
    fs::write(
        root.join(".autobuild/skills/.ab-pristine/ab-lead/SKILL.md"),
        "old lead\n",
    )
    .unwrap();
    startup_cycle(&root);
    assert_eq!(rows(NoticeScope::Personal).len(), 1);
    to_shared();
    autobuild::skills::install_default_skills(&autobuild::skills::SkillTree::shared(&root), true)
        .unwrap();
    startup_cycle(&root);
    assert!(rows(NoticeScope::Shared).is_empty());
    assert_eq!(rows(NoticeScope::Personal), vec![format!("personal:{fp}")]);
}

/// An unresolved dual-primary conflict pins no layout: startup skips detection for both trees
/// and still succeeds.
#[cfg(target_os = "linux")]
#[test]
fn startup_with_a_layout_conflict_posts_no_skill_upgrade_notice() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    personal_checkout(&root);
    fs::write(
        root.join(".autobuild/skills/.ab-pristine/ab-lead/SKILL.md"),
        "old lead\n",
    )
    .unwrap();
    let config = Config::load(&root).unwrap();
    fs::write(root.join("autobuild.toml"), "base_branch = \"main-v2\"\n").unwrap();
    assert_eq!(autobuild::config::resolve_layout(&root).kind, None);
    let logs = startup_cycle_with(&root, config);
    assert!(
        !logs.iter().any(|l| l.contains("skill upgrade")),
        "{logs:?}"
    );
    assert_eq!(skill_upgrade_notices(&root), (vec![], 0));
    assert_eq!(local_skill_upgrade_notices(&root), (vec![], 0));
}

/// ADR 017 §4.1: `ab up` startup posts one `#intake` notice per embedded distribution when the
/// baseline is stale, dedupes across restarts, clears when current, and never fails startup.
#[cfg(target_os = "linux")]
#[test]
fn startup_posts_one_skill_upgrade_notice_and_dedupes_across_restarts() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    init_repo(&root, "base_branch = \"main-v2\"\n");
    support::service_for_repo(root.clone(), "director".into(), None)
        .unwrap()
        .init(false)
        .unwrap();

    // Fresh `ab init`: baseline current, no notice.
    let logs = startup_cycle(&root);
    assert!(
        !logs.iter().any(|l| l.contains("skill upgrade")),
        "{logs:?}"
    );
    assert_eq!(skill_upgrade_notices(&root), (vec![], 0));

    // Stale lead baseline: exactly one notice and one `skill_upgrade` director wake.
    let lead_base = root.join(".agents/skills/.ab-pristine/ab-lead/SKILL.md");
    fs::write(
        root.join(".agents/skills/ab-lead/SKILL.md"),
        "conflicting local edits\n",
    )
    .unwrap();
    fs::write(&lead_base, "old lead\n").unwrap();
    let logs = startup_cycle(&root);
    assert!(
        logs.iter()
            .any(|l| l.starts_with("[ab up] skill upgrade pending (lead); posted #intake notice #")),
        "{logs:?}"
    );
    let (bodies, wakes) = skill_upgrade_notices(&root);
    assert_eq!((bodies.len(), wakes), (1, 1), "{bodies:?}");
    assert!(
        bodies[0].contains("`lead` (baseline differs)"),
        "{}",
        bodies[0]
    );
    assert!(bodies[0].contains(env!("CARGO_PKG_VERSION")));
    assert!(bodies[0].contains(&autobuild::skills::SkillDistribution::embedded().fingerprint()));

    // Restart: deduped.
    let logs = startup_cycle(&root);
    assert!(
        logs.iter().any(|l| l.contains("already notified")),
        "{logs:?}"
    );
    assert_eq!(skill_upgrade_notices(&root).0.len(), 1);
    assert_eq!(skill_upgrade_notices(&root).1, 1);

    // Symlinked skills tree: startup still succeeds, the fault is logged, nothing posted.
    let agents = root.join(".agents");
    let moved = repo.path().join("agents-real");
    fs::rename(&agents, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &agents).unwrap();
    let logs = startup_cycle(&root);
    assert!(
        logs.iter()
            .any(|l| l.starts_with("[ab up] skill upgrade detection fault:")),
        "{logs:?}"
    );
    fs::remove_file(&agents).unwrap();
    fs::rename(&moved, &agents).unwrap();
    assert_eq!(skill_upgrade_notices(&root).0.len(), 1);

    // Baseline restored: the dedupe row clears and nothing is posted.
    fs::write(
        &lead_base,
        autobuild::skills::default_skill_content("lead").unwrap(),
    )
    .unwrap();
    let logs = startup_cycle(&root);
    assert!(
        logs.iter()
            .any(|l| l.contains("cleared 1 skill upgrade notice")),
        "{logs:?}"
    );
    let b = Board::open_and_init(&board_db_path(&root)).unwrap();
    assert!(
        b.skill_upgrade_notice_fingerprints(autobuild::board::skill_upgrade::NoticeScope::Shared)
            .unwrap()
            .is_empty()
    );
    drop(b);

    // Stale again: a new notice.
    fs::write(
        root.join(".agents/skills/ab-lead/SKILL.md"),
        "conflicting local edits\n",
    )
    .unwrap();
    fs::write(&lead_base, "old lead\n").unwrap();
    startup_cycle(&root);
    assert_eq!(skill_upgrade_notices(&root).0.len(), 2);
}

/// A repository that never vendored skills gets no notice.
#[cfg(target_os = "linux")]
#[test]
fn startup_without_a_skills_tree_posts_no_skill_upgrade_notice() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    init_repo(&root, "base_branch = \"main-v2\"\n");
    let logs = startup_cycle(&root);
    assert!(
        !logs.iter().any(|l| l.contains("skill upgrade")),
        "{logs:?}"
    );
    assert_eq!(skill_upgrade_notices(&root), (vec![], 0));
}

/// #1592: a resumed coordinator's continuation prompt carries a fresh `## Pending Timers`
/// snapshot: listed while a timer is pending, gone after it is cancelled. Three supervisor
/// cycles: fresh turn (interrupted) → resumed turn #1 sees the timer (interrupted again) →
/// resumed turn #2, after the cancel, does not.
#[cfg(target_os = "linux")]
fn resumed_prompt_lists_then_drops_pending_timers(lead: bool) {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let d = side.path().display().to_string();
    let script = side.path().join("fake-resume.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\n\
             if [ -n \"$AB_RESUME_SESSION_ID\" ]; then\n\
               n=$(( $(cat {d}/count 2>/dev/null || echo 0) + 1 ))\n\
               echo $n > {d}/count.tmp && mv {d}/count.tmp {d}/count\n\
               cat > {d}/resumed-$n.prompt\n\
               echo \"$AB_RESUME_SESSION_ID $AB_RESUME_FROM_TURN_ID $AB_TURN_ID\" > {d}/resumed.tmp && mv {d}/resumed.tmp {d}/resumed-$n.env\n\
               if [ -f {d}/hang ]; then\n\
                 echo 'ab-session-id: S1'\n\
                 sleep 1000 &\n\
                 wait\n\
               fi\n\
               exit 0\n\
             fi\n\
             cat >/dev/null\n\
             echo 'ab-session-id: S1'\n\
             echo \"$$\" > {d}/fresh.tmp && mv {d}/fresh.tmp {d}/fresh.ready\n\
             sleep 1000 &\nwait\n"
        ),
    );
    let runner = format!("cmd+resume:{}", script.display());
    let config = if lead {
        format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"{runner}\"\n"
        )
    } else {
        format!(
            "base_branch = \"main-v2\"\n\n[director]\nrunner = \"{runner}\"\nhealth_check_interval_seconds = 0\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"sh:cat >/dev/null\"\n"
        )
    };
    init_repo(&root, &config);
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    let (actor, channel, note) = if lead {
        let ticket = director
            .ticket_create("Timers", "resume timers", "ready", None)
            .unwrap();
        director
            .build_start(&ticket.id, Some("tres"), None)
            .unwrap();
        ("lead:tres", "tres", "check CI")
    } else {
        user.msg_post("general", "hello director", None, &[])
            .unwrap();
        ("director", "escalations", "proceed unless vetoed")
    };
    let wake_channel = if lead { "tres" } else { "general" };
    let db = board_db_path(&root);

    let run_supervisor = |root: std::path::PathBuf| {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        (rx.recv().unwrap(), handle)
    };
    let wait_session = |turn_id: Option<&str>| -> String {
        let t0 = Instant::now();
        loop {
            let b = Board::open_and_init(&db).unwrap();
            let row: Option<(String, Option<String>)> = match turn_id {
                None => b
                    .conn()
                    .query_row(
                        "SELECT id, runner_session_id FROM turn_runs WHERE actor = ?1 ORDER BY rowid LIMIT 1",
                        [actor],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .ok(),
                Some(id) => b
                    .conn()
                    .query_row(
                        "SELECT id, runner_session_id FROM turn_runs WHERE id = ?1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .ok(),
            };
            if let Some((id, Some(s))) = row {
                assert_eq!(s, "S1");
                return id;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "session never captured for {turn_id:?}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    };
    let read_env = |n: u32| -> Vec<String> {
        wait_for(
            &side.path().join(format!("resumed-{n}.env")),
            Duration::from_secs(30),
        )
        .split_whitespace()
        .map(str::to_string)
        .collect()
    };

    // Cycle 1: fresh turn captures S1; shutdown interrupts it.
    let (signal, handle) = run_supervisor(root.clone());
    wait_for(&side.path().join("fresh.ready"), Duration::from_secs(30));
    let first_turn = wait_session(None);
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();

    // Offline: arm a timer; the next resumed turn hangs so it can be interrupted again.
    fs::write(side.path().join("hang"), "").unwrap();
    let me = support::service_for_repo(root.clone(), actor.into(), None).unwrap();
    let timer = me.timer_set(3600, note, Some(channel), None).unwrap();
    assert_eq!(timer.target, actor);
    // #1599: the Director's continuation also carries a fresh `## Display Timezone`.
    user.timezone_set("Asia/Kolkata").unwrap();

    // Cycle 2: the continuation lists the pending timer.
    let (signal, handle) = run_supervisor(root.clone());
    let env = read_env(1);
    assert_eq!(env[0], "S1");
    assert_eq!(
        env[1], first_turn,
        "AB_RESUME_FROM_TURN_ID = interrupted turn"
    );
    let second_turn = env[2].clone();
    let prompt = fs::read_to_string(side.path().join("resumed-1.prompt")).unwrap();
    assert!(prompt.contains("session resumed"), "{prompt}");
    assert!(prompt.contains("## Pending Timers"), "{prompt}");
    assert!(prompt.contains(&format!("`{}`", timer.id)), "{prompt}");
    assert!(prompt.contains(&timer.fire_at), "{prompt}");
    assert!(prompt.contains(&format!("`#{channel}`")), "{prompt}");
    assert!(prompt.contains(note), "{prompt}");
    assert_eq!(
        prompt.contains(
            "## Display Timezone\nThe user's display timezone is `Asia/Kolkata` (set). Current local time: "
        ),
        !lead,
        "{prompt}"
    );
    wait_session(Some(&second_turn));
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();

    // Offline: cancel the timer and stop hanging; post a fresh wake for good measure.
    fs::remove_file(side.path().join("hang")).unwrap();
    assert!(me.timer_cancel(&timer.id).unwrap());
    user.msg_post(wake_channel, "any update?", None, &[])
        .unwrap();

    // Cycle 3: the next continuation carries no Pending Timers section.
    let (signal, handle) = run_supervisor(root.clone());
    let env = read_env(2);
    assert_eq!(env[0], "S1");
    assert_eq!(env[1], second_turn, "AB_RESUME_FROM_TURN_ID = second turn");
    let prompt = fs::read_to_string(side.path().join("resumed-2.prompt")).unwrap();
    assert!(prompt.contains("session resumed"), "{prompt}");
    assert!(!prompt.contains("## Pending Timers"), "{prompt}");
    assert!(!prompt.contains(&timer.id), "{prompt}");
    let t0 = Instant::now();
    loop {
        let b = Board::open_and_init(&db).unwrap();
        let row: (Option<String>, Option<String>) = b
            .conn()
            .query_row(
                "SELECT resumed_from_turn_id, outcome FROM turn_runs WHERE id = ?1",
                [&env[2]],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        if row.1.is_some() {
            assert_eq!(row.0.as_deref(), Some(second_turn.as_str()));
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "third turn never completed"
        );
        thread::sleep(Duration::from_millis(25));
    }
    signal.trigger(CancelReason::Shutdown);
    handle.join().unwrap().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn resumed_lead_prompt_lists_then_drops_pending_timers() {
    resumed_prompt_lists_then_drops_pending_timers(true);
}

#[cfg(target_os = "linux")]
#[test]
fn resumed_director_prompt_lists_then_drops_pending_timers() {
    resumed_prompt_lists_then_drops_pending_timers(false);
}
