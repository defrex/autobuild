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
