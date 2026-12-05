//! T-41 CP4: fenced supervisor startup, bounded shutdown drain and lease release.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::{Config, board_db_path};
use autobuild::runner::CancelReason;
use autobuild::service::Service;
use autobuild::supervisor::Supervisor;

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
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\ncat >/dev/null\nsleep 1000 &\necho \"$$ $!\" > {}.tmp && mv {}.tmp {}\nwait\n",
            ready.display(),
            ready.display(),
            ready.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    );
    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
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
    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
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
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ntrap 'exit 143' TERM\ncat >/dev/null\nsleep 1000 &\necho \"$$ $!\" > {d}/$AB_ROLE.tmp && mv {d}/$AB_ROLE.tmp {d}/$AB_ROLE.ready\nwait\n",
            d = dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    init_repo(
        &root,
        &format!(
            "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            script.display()
        ),
    );
    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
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
