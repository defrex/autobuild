//! #1569: `[hooks.<name>]` command hooks driven by a real supervisor in a scratch repo.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::{Config, board_db_path};
use autobuild::hooks::status::HookStatus;
use autobuild::runner::CancelReason;
use autobuild::service::Service;
use autobuild::supervisor::lifecycle::ShutdownSignal;
use autobuild::supervisor::{Supervisor, SupervisorLogBuffer, SupervisorLogSink};

mod support;

const BASE: &str = "base_branch = \"main\"\n\n[director]\nmode = \"interactive\"\n\n[runtime]\npoll_interval_ms = 50\n";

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

/// Uses rename so ordinary lifecycle tests do not depend on partial-write timing or the
/// empty-file confirmation window. The temp file sits in
/// the git-ignored `<root>/.autobuild/`, on the same filesystem as every config file.
fn write_atomic(root: &Path, path: &Path, contents: &str) {
    let tmp = root.join(".autobuild").join(format!(
        "{}.tmp",
        path.file_name().unwrap().to_str().unwrap()
    ));
    fs::write(&tmp, contents).unwrap();
    fs::rename(&tmp, path).unwrap();
}

struct Repo {
    _dir: TempDir,
    side: TempDir,
    root: PathBuf,
}

impl Repo {
    fn new(hooks: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let side = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        run_git(&root, &["init", "-q", "-b", "main"]);
        run_git(&root, &["config", "user.email", "t@example.com"]);
        run_git(&root, &["config", "user.name", "T"]);
        fs::write(root.join("README.md"), "# t\n").unwrap();
        fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
        fs::write(root.join("autobuild.toml"), format!("{BASE}{hooks}")).unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-q", "-m", "init"]);
        let repo = Self {
            _dir: dir,
            side,
            root,
        };
        repo.svc().init(false).unwrap();
        repo
    }

    fn svc(&self) -> Service {
        support::service_for_repo(self.root.clone(), "director".into(), None).unwrap()
    }

    fn side(&self, name: &str) -> PathBuf {
        self.side.path().join(name)
    }

    /// Rewrites `autobuild.toml` (hot reload picks it up).
    fn set_hooks(&self, hooks: &str) {
        self.set_raw_config(&format!("{BASE}{hooks}"));
    }

    fn set_raw_config(&self, contents: &str) {
        write_atomic(&self.root, &self.root.join("autobuild.toml"), contents);
    }

    fn set_local(&self, local: &str) {
        write_atomic(&self.root, &self.root.join(".autobuild/local.toml"), local);
    }

    fn post(&self, body: &str) -> i64 {
        // Straight to the Board: `Service` would refuse while `autobuild.toml` is broken.
        let mut board = Board::open(&board_db_path(&self.root)).unwrap();
        board
            .post_message("general", None, "user", body, &[])
            .unwrap();
        board.latest_event_id().unwrap()
    }

    fn status(&self, name: &str) -> Option<HookStatus> {
        self.svc()
            .status(false)
            .unwrap()
            .hooks
            .into_iter()
            .find(|h| h.name == name)
    }

    fn cursor(&self, name: &str) -> Option<(String, i64)> {
        Board::open(&board_db_path(&self.root))
            .unwrap()
            .get_hook_cursor(name)
            .unwrap()
            .map(|c| (c.incarnation, c.last_event_id))
    }

    /// Envelopes appended to a side file by a `cat >> file` hook.
    fn lines(&self, name: &str) -> Vec<serde_json::Value> {
        fs::read_to_string(self.side(name))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn bodies(&self, name: &str) -> Vec<String> {
        self.lines(name)
            .iter()
            .map(|v| v["data"]["body"].as_str().unwrap().to_string())
            .collect()
    }

    fn sink_hook(&self, name: &str, file: &str) -> String {
        format!(
            "\n[hooks.{name}]\ncommand = \"cat >> {}\"\nevents = [\"message.general\"]\n",
            self.side(file).display()
        )
    }
}

struct Running {
    signal: ShutdownSignal,
    handle: JoinHandle<anyhow::Result<()>>,
    buffer: Arc<SupervisorLogBuffer>,
}

impl Running {
    fn start(repo: &Repo) -> Self {
        let root = repo.root.clone();
        let buffer = Arc::new(SupervisorLogBuffer::new(500));
        let sink = SupervisorLogSink::buffered(
            Arc::clone(&buffer),
            autobuild::config::supervisor_log_path(&root),
        );
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut sup =
                Supervisor::with_log_sink(root.clone(), Config::load(&root).unwrap(), sink);
            tx.send(sup.shutdown_signal()).unwrap();
            sup.run()
        });
        Self {
            signal: rx.recv().unwrap(),
            handle,
            buffer,
        }
    }

    /// Triggers shutdown and returns how long the drain took plus the supervisor log.
    fn stop(self) -> (Duration, Vec<String>) {
        let t0 = Instant::now();
        self.signal.trigger(CancelReason::Shutdown);
        let res = self.handle.join().unwrap();
        assert!(res.is_ok(), "{res:?}");
        let elapsed = t0.elapsed();
        let log = self
            .buffer
            .snapshot()
            .into_iter()
            .map(|e| e.message)
            .collect();
        (elapsed, log)
    }

    /// Supervisor log lines containing `needle` so far.
    fn log_count(&self, needle: &str) -> usize {
        self.buffer
            .snapshot()
            .iter()
            .filter(|e| e.message.contains(needle))
            .count()
    }

    /// Runs `edit` and waits until the supervisor logs one more line containing `needle`.
    fn await_log(&self, what: &str, needle: &str, edit: impl FnOnce()) {
        let before = self.log_count(needle);
        edit();
        wait_until(what, LIMIT, || self.log_count(needle) > before);
    }

    /// Runs a config `edit` and waits until the supervisor has applied it.
    fn reload(&self, what: &str, edit: impl FnOnce()) {
        self.await_log(what, "reloaded autobuild.toml", edit);
    }
}

/// Alive and not a zombie.
fn alive(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, rest)| !rest.trim_start().starts_with(['Z', 'X']))
    })
}

fn wait_until(what: &str, limit: Duration, mut cond: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !cond() {
        assert!(t0.elapsed() < limit, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(25));
    }
}

const LIMIT: Duration = Duration::from_secs(20);

fn started(repo: &Repo, name: &str) -> impl FnMut() -> bool {
    let name = name.to_string();
    move || repo.cursor(&name).is_some()
}

#[test]
fn delivers_in_order_and_resumes_after_restart_without_duplicates() {
    let repo = Repo::new("");
    repo.set_hooks(&repo.sink_hook("sink", "out.jsonl"));
    assert_eq!(repo.status("sink").unwrap().state, "pending");
    let sup = Running::start(&repo);
    wait_until("cursor", LIMIT, started(&repo, "sink"));
    for b in ["one", "two", "three"] {
        repo.post(b);
    }
    wait_until("three deliveries", LIMIT, || {
        repo.lines("out.jsonl").len() == 3
    });
    let (_, log) = sup.stop();
    assert!(!log.iter().any(|l| l.contains("detaching")), "{log:?}");

    // Posted while no supervisor runs: delivered after the restart, nothing twice.
    repo.post("four");
    repo.post("five");
    let sup = Running::start(&repo);
    wait_until("five deliveries", LIMIT, || {
        repo.lines("out.jsonl").len() == 5
    });
    thread::sleep(Duration::from_millis(300));
    sup.stop();
    assert_eq!(
        repo.bodies("out.jsonl"),
        ["one", "two", "three", "four", "five"]
    );
    let lines = repo.lines("out.jsonl");
    let seqs: Vec<i64> = lines.iter().map(|v| v["seq"].as_i64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    let first = &lines[0];
    assert_eq!(first["v"], 1);
    assert_eq!(first["event"], "message.general");
    assert_eq!(
        first["repo_root"].as_str().unwrap(),
        repo.root.to_str().unwrap()
    );
    let status = repo.status("sink").unwrap();
    assert_eq!(status.state, "ok");
    assert_eq!(status.backlog_estimate, Some(0));
}

#[test]
fn hot_reload_adds_changes_and_removes_hooks_independently() {
    let repo = Repo::new("");
    let a = repo.sink_hook("a", "a.jsonl");
    let b = repo.sink_hook("b", "b.jsonl");
    repo.set_hooks(&a);
    let sup = Running::start(&repo);
    wait_until("a", LIMIT, started(&repo, "a"));
    repo.post("m1");
    wait_until("a gets m1", LIMIT, || repo.lines("a.jsonl").len() == 1);

    // Add b.
    repo.set_hooks(&format!("{a}{b}"));
    wait_until("b", LIMIT, started(&repo, "b"));
    let m2 = repo.post("m2");
    // Wait for the persisted cursors too: stopping a worker before it records `m2` would make
    // the new `a` command redeliver it.
    wait_until("both get m2", LIMIT, || {
        repo.lines("a.jsonl").len() == 2
            && repo.lines("b.jsonl").len() == 1
            && repo.cursor("a").is_some_and(|c| c.1 == m2)
            && repo.cursor("b").is_some_and(|c| c.1 == m2)
    });

    // Change a's command: the cursor is kept and the next event goes to the new command.
    let a_inc = repo.cursor("a").unwrap().0;
    let a2 = repo.sink_hook("a", "a2.jsonl");
    sup.reload("a2 config applied", || repo.set_hooks(&format!("{a2}{b}")));
    // The reload is logged before that tick's `hooks.sync` stops the old `a` worker. A second,
    // byte-different but identical config can only be logged on a later tick, so once it is
    // the old worker has been told to stop and can no longer deliver `m3`.
    sup.reload("barrier", || {
        repo.set_hooks(&format!("{a2}{b}\n# barrier\n"));
    });
    let m3 = repo.post("m3");
    wait_until("a2 gets m3", LIMIT, || {
        repo.cursor("a").is_some_and(|c| c.1 == m3) && repo.cursor("b").is_some_and(|c| c.1 == m3)
    });
    assert_eq!(repo.lines("a2.jsonl").len(), 1);
    assert_eq!(repo.cursor("a").unwrap().0, a_inc);
    assert_eq!(repo.bodies("a.jsonl"), ["m1", "m2"]);

    // Remove b: its cursor is retired, a is untouched.
    let a_before = repo.cursor("a").unwrap();
    repo.set_hooks(&a2);
    wait_until("b retired", LIMIT, || repo.cursor("b").is_none());
    assert_eq!(repo.cursor("a").unwrap(), a_before);
    repo.post("m4");
    wait_until("a2 gets m4", LIMIT, || repo.lines("a2.jsonl").len() == 2);
    assert_eq!(repo.bodies("b.jsonl"), ["m2", "m3"]);

    // A failed reload keeps the last good hooks running.
    sup.await_log("broken config seen", "failed to reload config", || {
        repo.set_raw_config("base_branch = [broken\n");
    });
    repo.post("m4b");
    wait_until("a2 gets m4b", LIMIT, || repo.lines("a2.jsonl").len() == 3);
    repo.set_hooks(&a2);

    // A personal hook from `.autobuild/local.toml`.
    repo.set_local(&repo.sink_hook("mine", "mine.jsonl"));
    wait_until("local hook", LIMIT, started(&repo, "mine"));
    repo.post("m5");
    wait_until("m5 delivered", LIMIT, || {
        repo.lines("mine.jsonl").len() == 1 && repo.lines("a2.jsonl").len() == 4
    });

    // Local `enabled = false` turns a committed hook off for this checkout only.
    repo.set_local(&format!(
        "{}\n[hooks.a]\nenabled = false\n",
        repo.sink_hook("mine", "mine.jsonl")
    ));
    wait_until("a retired", LIMIT, || repo.cursor("a").is_none());
    assert_eq!(repo.status("a").unwrap().state, "disabled");
    repo.post("m6");
    wait_until("mine gets m6", LIMIT, || {
        repo.lines("mine.jsonl").len() == 2
    });
    let (_, log) = sup.stop();
    assert_eq!(repo.bodies("a2.jsonl"), ["m3", "m4", "m4b", "m5"]);
    assert!(!log.iter().any(|l| l.contains("detaching")), "{log:?}");
}

#[test]
fn a_hung_hook_and_a_locked_board_never_stall_the_tick() {
    let repo = Repo::new("");
    repo.set_hooks(
        "\n[hooks.slow]\ncommand = \"cat >/dev/null; sleep 100\"\nevents = [\"message.general\"]\ntimeout_seconds = 1\n",
    );
    let mut sup = Supervisor::new(repo.root.clone(), Config::load(&repo.root).unwrap());
    sup.startup().unwrap();
    let t0 = Instant::now();
    while repo.cursor("slow").is_none() {
        sup.tick_once().unwrap();
        assert!(t0.elapsed() < LIMIT);
        thread::sleep(Duration::from_millis(20));
    }
    let hang = repo.post("hang");
    let mut worst = Duration::ZERO;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(2500) {
        let t = Instant::now();
        sup.tick_once().unwrap();
        worst = worst.max(t.elapsed());
        thread::sleep(Duration::from_millis(20));
    }
    assert!(worst < Duration::from_millis(750), "slowest tick {worst:?}");

    // Hold the writer lock while the next attempt times out and tries to record it.
    let lock = Connection::open(board_db_path(&repo.root)).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE;").unwrap();
    thread::sleep(Duration::from_millis(1500));
    lock.execute_batch("ROLLBACK;").unwrap();
    let mut worst = Duration::ZERO;
    let t0 = Instant::now();
    loop {
        let t = Instant::now();
        sup.tick_once().unwrap();
        worst = worst.max(t.elapsed());
        let s = repo.status("slow").unwrap();
        if s.state == "failing" && s.attempts >= 2 {
            assert!(s.last_error.unwrap().contains("timed out"));
            break;
        }
        assert!(t0.elapsed() < LIMIT, "never reported failing: {s:?}");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(worst < Duration::from_millis(750), "slowest tick {worst:?}");
    assert_eq!(repo.cursor("slow").unwrap().1, hang - 1, "never skipped");
}

#[test]
fn shutdown_kills_in_flight_hooks_and_ignores_escaped_descendants() {
    let repo = Repo::new("");
    let pid = repo.side("desc.pid");
    let leader = repo.side("leader.pid");
    let began = repo.side("began");
    repo.set_hooks(&format!(
        "\n[hooks.busy]\ncommand = \"echo $$ > {}; setsid sh -c 'echo $$ > {}; exec sleep 1000' 0<&0 & touch {}; trap '' TERM; sleep 1000\"\nevents = [\"message.general\"]\ntimeout_seconds = 600\n",
        leader.display(),
        pid.display(),
        began.display()
    ));
    let sup = Running::start(&repo);
    wait_until("cursor", LIMIT, started(&repo, "busy"));
    let ev = repo.post("work");
    wait_until("hook began", LIMIT, || began.exists() && pid.exists());
    thread::sleep(Duration::from_millis(100));
    let desc: i32 = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
    let leader: i32 = fs::read_to_string(&leader).unwrap().trim().parse().unwrap();
    let (elapsed, log) = sup.stop();
    let desc_alive = alive(desc);
    let _ = Command::new("kill")
        .args(["-9", &desc.to_string()])
        .status();
    assert!(
        !alive(leader),
        "the hook's process group survived the drain"
    );
    assert!(desc_alive, "a setsid descendant is not supervised");
    assert!(elapsed < Duration::from_secs(12), "drain took {elapsed:?}");
    assert!(!log.iter().any(|l| l.contains("detaching")), "{log:?}");
    // Not delivered: the next supervisor redelivers it.
    assert_eq!(repo.cursor("busy").unwrap().1, ev - 1);
}

/// A started supervisor (not running its loop) whose `busy` hook has a command in flight.
fn supervisor_with_a_busy_hook(repo: &Repo) -> (Supervisor, i64, i32) {
    let leader = repo.side("leader.pid");
    let began = repo.side("began");
    repo.set_hooks(&format!(
        "\n[hooks.busy]\ncommand = \"echo $$ > {}; touch {}; sleep 1000\"\nevents = [\"message.general\"]\ntimeout_seconds = 600\n",
        leader.display(),
        began.display()
    ));
    let mut sup = Supervisor::new(repo.root.clone(), Config::load(&repo.root).unwrap());
    sup.startup().unwrap();
    wait_until("cursor", LIMIT, || {
        sup.tick_once().unwrap();
        repo.cursor("busy").is_some()
    });
    let ev = repo.post("work");
    // No further ticks: the worker delivers on its own.
    wait_until("hook began", LIMIT, || began.exists());
    let pid: i32 = fs::read_to_string(&leader).unwrap().trim().parse().unwrap();
    assert!(alive(pid));
    (sup, ev, pid)
}

#[test]
fn dropping_the_supervisor_without_a_drain_stops_in_flight_hooks() {
    let repo = Repo::new("");
    let (sup, ev, leader) = supervisor_with_a_busy_hook(&repo);
    let t0 = Instant::now();
    drop(sup);
    assert!(t0.elapsed() < Duration::from_secs(5), "drop blocked");
    wait_until("hook killed", Duration::from_secs(5), || !alive(leader));
    assert_eq!(repo.cursor("busy").unwrap().1, ev - 1, "not delivered");
}

#[test]
fn lease_loss_kills_an_in_flight_hook_without_a_tick_or_drain() {
    let repo = Repo::new("");
    let (sup, ev, leader) = supervisor_with_a_busy_hook(&repo);
    // The lease keeper's flag alone (no tick, no drain, no stop request) ends the run.
    sup.fenced_flag_for_tests()
        .store(true, std::sync::atomic::Ordering::SeqCst);
    wait_until("hook killed", Duration::from_secs(5), || !alive(leader));
    assert_eq!(repo.cursor("busy").unwrap().1, ev - 1, "not delivered");
    drop(sup);
}

#[test]
fn persistent_empty_config_retires_hooks_and_readding_starts_from_now() {
    for local in [false, true] {
        let repo = Repo::new("");
        let hook = repo.sink_hook("sink", "out.jsonl");
        if local {
            repo.set_local(&hook);
        } else {
            // Keep the supervisor interactive when the primary becomes an empty layer.
            repo.set_local("[director]\nmode = 'interactive'\n[runtime]\npoll_interval_ms = 50\n");
            repo.set_hooks(&hook);
        }
        let sup = Running::start(&repo);
        wait_until("cursor", LIMIT, started(&repo, "sink"));
        let incarnation = repo.cursor("sink").unwrap().0;
        let before = repo.post("before");
        wait_until("before delivered", LIMIT, || {
            repo.cursor("sink").is_some_and(|c| c.1 == before)
        });
        let path = repo.root.join(if local {
            ".autobuild/local.toml"
        } else {
            "autobuild.toml"
        });
        sup.reload("persistent empty applied", || fs::write(&path, "").unwrap());
        wait_until("cursor retired", LIMIT, || repo.cursor("sink").is_none());
        repo.post("while removed");
        if local {
            repo.set_local(&hook);
        } else {
            repo.set_hooks(&hook);
        }
        wait_until("new cursor", LIMIT, started(&repo, "sink"));
        assert_ne!(repo.cursor("sink").unwrap().0, incarnation);
        let after = repo.post("after");
        wait_until("after delivered", LIMIT, || {
            repo.cursor("sink").is_some_and(|c| c.1 == after)
        });
        let (_, log) = sup.stop();
        assert_eq!(repo.bodies("out.jsonl"), ["before", "after"]);
        assert!(!log.iter().any(|l| l.contains("detaching")), "{log:?}");
    }
}
