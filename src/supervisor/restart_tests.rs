//! Durable restart state machine (ADR 021 §4, #1608), driven tick by tick: `when_idle` drains,
//! `now` supersedes, cancel resumes, foreign incarnations are ignored, the probe never blocks a
//! tick, and a failed drain or lease release never re-execs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::*;
use crate::board::TurnRun;
use crate::board::forge::Guarded;
use crate::board::restart::{RESTART_REQUEST_KEY, RestartMode};
use crate::config::Config;
use crate::service::Service;

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

fn script(path: &Path, body: &str) {
    crate::test_support::write_exec(path, format!("#!/bin/sh\n{body}\n"));
}

struct Env {
    _repo: TempDir,
    side: TempDir,
    root: PathBuf,
    build_id: String,
}

/// A repo with one active build `rst`. The Lead script records `lead.started` and blocks until
/// `lead.release` exists (`lead_prelude` runs first); the reactive Director appends to
/// `director.runs` and exits.
fn env(lead_prelude: &str, health_secs: u64) -> Env {
    let repo = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = fs::canonicalize(repo.path()).unwrap();
    let s = side.path();
    let lead = s.join("lead.sh");
    script(
        &lead,
        &format!(
            "{lead_prelude}\ncat >/dev/null\necho $$ >> {started}\nwhile [ ! -e {release} ]; do sleep 0.05; done",
            started = s.join("lead.started").display(),
            release = s.join("lead.release").display(),
        ),
    );
    let director = s.join("director.sh");
    script(
        &director,
        &format!(
            "cat >/dev/null\necho run >> {}",
            s.join("director.runs").display()
        ),
    );
    git(&root, &["init", "-q", "-b", "main-v2"]);
    git(&root, &["config", "user.email", "t@example.com"]);
    git(&root, &["config", "user.name", "T"]);
    fs::write(root.join("README.md"), "# t\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(
        root.join("autobuild.toml"),
        format!(
            "base_branch = \"main-v2\"\n\n[director]\nrunner = \"cmd:{}\"\nhealth_check_interval_seconds = {health_secs}\n\n[runtime]\nturn_timeout_seconds = 300\npoll_interval_ms = 50\n\n[roles.default]\nrunner = \"cmd:{}\"\n",
            director.display(),
            lead.display()
        ),
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    let svc = Service::for_repo(root.clone(), "director".into(), None)
        .unwrap()
        .with_state_home(root.join(".autobuild/test-state"));
    svc.init(false).unwrap();
    let ticket = svc
        .ticket_create("Restart", "restart test", "ready", None)
        .unwrap();
    let build = svc.build_start(&ticket.id, Some("rst"), None).unwrap();
    Env {
        _repo: repo,
        side,
        root,
        build_id: build.id.clone(),
    }
}

impl Env {
    fn board(&self) -> Board {
        Board::open_and_init(&board_db_path(&self.root)).unwrap()
    }

    fn supervisor(&self, flag: &Arc<AtomicBool>) -> Supervisor {
        let mut sup = Supervisor::new(self.root.clone(), Config::load(&self.root).unwrap())
            .with_restart(Arc::clone(flag), None);
        sup.startup().unwrap();
        sup
    }

    fn lines(&self, name: &str) -> usize {
        fs::read_to_string(self.side.path().join(name))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    fn release_lead(&self) {
        fs::write(self.side.path().join("lead.release"), "").unwrap();
    }

    fn request(&self, mode: RestartMode) {
        self.board()
            .request_restart(mode, "director", "upgraded to 9.9.9")
            .unwrap()
            .expect("supervisor lease is live");
    }

    fn lease_holder(&self) -> Option<String> {
        self.board()
            .observe_supervisor_lease()
            .unwrap()
            .map(|l| l.holder)
    }

    fn lead_turn(&self) -> TurnRun {
        self.board()
            .list_turn_runs(Some(&self.build_id), 50)
            .unwrap()
            .into_iter()
            .find(|t| t.actor == "lead:rst")
            .expect("lead turn row")
    }
}

/// Ticks every 50 ms until `cond` holds (bounded).
fn tick_until(sup: &mut Supervisor, what: &str, mut cond: impl FnMut(&Supervisor) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        sup.tick_once().unwrap();
        if cond(sup) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Ticks `n` times, 50 ms apart.
fn tick_n(sup: &mut Supervisor, n: usize) {
    for _ in 0..n {
        assert_eq!(sup.tick_once().unwrap(), 0, "nothing launches while held");
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_lead_running(e: &Env, sup: &mut Supervisor) {
    tick_until(sup, "lead turn", |s| {
        e.lines("lead.started") == 1 && s.active_count() == 1
    });
}

fn health_wakes(b: &Board) -> usize {
    b.conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes WHERE reason = 'health_check'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as usize
}

#[test]
fn when_idle_waits_for_turns_and_the_tui_draft() {
    let e = env("", 1);
    let flag = Arc::new(AtomicBool::new(false));
    let mut sup = e.supervisor(&flag);
    // The first health check runs a Director turn at once; wait until only the Lead runs.
    tick_until(&mut sup, "lead and director turns", |s| {
        e.lines("lead.started") == 1 && e.lines("director.runs") >= 1 && s.active_count() == 1
    });

    e.request(RestartMode::WhenIdle);
    assert_eq!(sup.tick_once().unwrap(), 0);
    assert!(sup.restart.draining);
    // New work arrives while draining.
    let mut b = e.board();
    let job = b
        .enqueue_specialist_job(&e.build_id, "coder", None, "do it", false, false)
        .unwrap();
    b.post_message("general", None, "user", "hello director", &[])
        .unwrap();
    let (runs, health) = (e.lines("director.runs"), health_wakes(&b));
    // 1.5 s > the 1 s health interval.
    tick_n(&mut sup, 30);
    assert_eq!(
        e.lines("director.runs"),
        runs,
        "no Director wake dispatched"
    );
    assert_eq!(health_wakes(&b), health, "no health wake enqueued");
    let jobs = b.list_specialist_jobs(None, Some("queued")).unwrap();
    assert!(jobs.iter().any(|j| j.id == job.id), "job stays queued");
    assert!(!b.list_pending_wakes(Some("director")).unwrap().is_empty());

    // The turn ends, but the TUI has an unsent draft: keep waiting.
    flag.store(true, Ordering::SeqCst);
    e.release_lead();
    tick_until(&mut sup, "lead turn end", |s| s.active_count() == 0);
    tick_n(&mut sup, 5);
    assert!(!sup.shutdown.is_set());
    assert!(e.board().restart_request().unwrap().is_some());

    // Draft cleared: restart.
    flag.store(false, Ordering::SeqCst);
    sup.tick_once().unwrap();
    assert!(sup.shutdown.is_set());
    assert!(e.board().restart_request().unwrap().is_none());
    sup.drain().unwrap();
    assert_eq!(sup.exit_action(), ExitAction::Restart);
    assert_eq!(e.lease_holder(), None);
}

#[test]
fn now_supersedes_when_idle_and_interrupts_running_turns() {
    let e = env("trap 'exit 143' TERM", 0);
    let flag = Arc::new(AtomicBool::new(false));
    let mut sup = e.supervisor(&flag);
    wait_lead_running(&e, &mut sup);
    e.request(RestartMode::WhenIdle);
    sup.tick_once().unwrap();
    assert!(sup.restart.draining && !sup.shutdown.is_set());
    e.request(RestartMode::Now);
    sup.tick_once().unwrap();
    assert!(sup.shutdown.is_set());
    assert!(e.board().restart_request().unwrap().is_none());
    sup.drain().unwrap();
    assert_eq!(sup.exit_action(), ExitAction::Restart);
    let turn = e.lead_turn();
    assert_eq!(turn.outcome.as_deref(), Some("interrupted"));
    assert_eq!(turn.outcome_cause.as_deref(), Some("shutdown"));
    assert_eq!(e.lease_holder(), None);
}

#[test]
fn cancel_while_draining_resumes_dispatch() {
    let e = env("", 0);
    let flag = Arc::new(AtomicBool::new(false));
    let mut sup = e.supervisor(&flag);
    wait_lead_running(&e, &mut sup);
    e.request(RestartMode::WhenIdle);
    sup.tick_once().unwrap();
    assert!(sup.restart.draining);
    e.board()
        .post_message("general", None, "user", "hello director", &[])
        .unwrap();
    tick_n(&mut sup, 5);
    assert_eq!(e.lines("director.runs"), 0);

    assert!(e.board().cancel_restart_request().unwrap().is_some());
    tick_until(&mut sup, "director dispatch", |_| {
        e.lines("director.runs") == 1
    });
    assert!(!sup.restart.draining);
    assert!(!sup.shutdown.is_set());
    e.release_lead();
    tick_until(&mut sup, "idle", |s| s.active_count() == 0);
    sup.shutdown.trigger(CancelReason::Shutdown);
    sup.drain().unwrap();
    assert_eq!(sup.exit_action(), ExitAction::Quit);
}

fn foreign_request(b: &mut Board, mode: &str) {
    b.set_setting(
        RESTART_REQUEST_KEY,
        &format!(
            r#"{{"v":1,"incarnation":"sup|other","mode":"{mode}","requested_by":"user","reason":"x","requested_at":"2026-12-09T00:00:00Z"}}"#
        ),
        "user",
    )
    .unwrap();
}

#[test]
fn foreign_incarnation_is_ignored_and_cleared_at_startup() {
    let e = env("", 0);
    let flag = Arc::new(AtomicBool::new(false));
    // A request left over from an earlier `ab up` is cleared by startup.
    foreign_request(&mut e.board(), "now");
    let mut sup = e.supervisor(&flag);
    assert!(e.board().restart_request().unwrap().is_none());
    let rt = e.board().supervisor_runtime().unwrap().unwrap();
    assert_eq!(rt.running_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(Some(rt.holder.as_str()), sup.lease_holder());
    assert_eq!(rt.on_disk_version, None);

    // One aimed at another incarnation while we run is ignored.
    foreign_request(&mut e.board(), "now");
    wait_lead_running(&e, &mut sup);
    tick_n(&mut sup, 3);
    assert!(!sup.shutdown.is_set());
    assert!(!sup.restart.draining);
    assert!(e.board().restart_request().unwrap().is_some());
    e.release_lead();
    tick_until(&mut sup, "idle", |s| s.active_count() == 0);
    sup.shutdown.trigger(CancelReason::Shutdown);
    sup.drain().unwrap();
    assert_eq!(sup.exit_action(), ExitAction::Quit);
}

#[test]
fn a_blocked_probe_never_blocks_the_tick() {
    let e = env("", 0);
    let s = e.side.path();
    let fifo = s.join("gate");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let probe = s.join("probe.sh");
    script(
        &probe,
        &format!(
            "echo started > {s}/started\ncat {fifo} >/dev/null\necho finished > {s}/finished\necho 'ab 99.0.0'",
            s = s.display(),
            fifo = fifo.display()
        ),
    );
    let mut sup = Supervisor::new(e.root.clone(), Config::load(&e.root).unwrap()).with_restart(
        Arc::new(AtomicBool::new(false)),
        Some(crate::restart::ProbeCommand::Native { exe: probe }),
    );
    sup.startup().unwrap();
    sup.start_probe();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !s.join("started").exists() {
        assert!(Instant::now() < deadline, "probe never started");
        thread::sleep(Duration::from_millis(10));
    }
    // The probe is parked on the FIFO; ticks still complete.
    for _ in 0..3 {
        sup.tick_once().unwrap();
        assert!(!s.join("finished").exists());
    }
    fs::write(&fifo, "go").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let rt = e.board().supervisor_runtime().unwrap().unwrap();
        if rt.on_disk_version.as_deref() == Some("99.0.0") {
            assert_eq!(rt.restart_ready(), Some("99.0.0"));
            break;
        }
        assert!(Instant::now() < deadline, "probe result never recorded");
        thread::sleep(Duration::from_millis(20));
    }
    e.release_lead();
    sup.shutdown.trigger(CancelReason::Shutdown);
    sup.drain().unwrap();
}

/// The escaped descendant's PID once it has published one (`None` for a missing, partial or
/// unsafe value: never 0, 1 or negative, so a `kill` on it cannot hit a group or init).
fn read_escaped_pid(path: &Path) -> Option<i32> {
    let pid: i32 = fs::read_to_string(path).ok()?.trim().parse().ok()?;
    (pid > 1).then_some(pid)
}

/// SIGKILLs the escaped descendant named in the PID file when dropped, so it never outlives
/// the test on either the pass or the panic path. Reads the file at drop time, so a panic
/// before the PID is published kills nothing.
struct KillEscapedOnDrop(PathBuf);

impl Drop for KillEscapedOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = read_escaped_pid(&self.0) {
            #[cfg(unix)]
            // SAFETY: plain kill(2) on the test's own escaped `sleep`; `read_escaped_pid`
            // rules out 0, 1 and negative values.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            #[cfg(not(unix))]
            let _ = pid;
        }
    }
}

#[test]
fn failed_drain_keeps_the_lease_and_aborts_the_restart() {
    // The Lead ignores TERM and leaves an escaped descendant (own session) holding its stdout,
    // so the worker cannot finish within the 300 ms drain and the lease release then finds the
    // deadline spent. The descendant publishes its PID (atomically, after `setsid`), and we wait
    // for it before requesting the restart: otherwise the drain can kill the Lead's process
    // group before the child has left it, and the drain would succeed.
    let e = env("", 0);
    let s = e.side.path();
    let escaped = s.join("escaped.pid");
    script(
        &s.join("lead.sh"),
        &format!(
            "trap '' TERM\ncat >/dev/null\nsetsid sh -c 'echo $$ > \"{escaped}.tmp\" && mv \"{escaped}.tmp\" \"{escaped}\"; exec sleep 30' &\necho $$ >> {started}\nwhile [ ! -e {release} ]; do sleep 0.05; done",
            escaped = escaped.display(),
            started = s.join("lead.started").display(),
            release = s.join("lead.release").display(),
        ),
    );
    let _escaped_guard = KillEscapedOnDrop(escaped.clone());
    let flag = Arc::new(AtomicBool::new(false));
    let mut sup = e.supervisor(&flag);
    sup.set_drain_timeout_for_tests(Duration::from_millis(300));
    wait_lead_running(&e, &mut sup);
    tick_until(&mut sup, "escaped descendant pid", |_| {
        read_escaped_pid(&escaped).is_some()
    });
    let holder = sup.lease_holder().unwrap().to_string();
    e.request(RestartMode::Now);
    sup.tick_once().unwrap();
    assert!(sup.shutdown.is_set());
    sup.drain().unwrap();
    assert!(
        matches!(sup.exit_action(), ExitAction::RestartAborted(m) if m.contains("did not drain"))
    );
    assert_eq!(e.lease_holder(), Some(holder.clone()));
    // The kept lease keeps our runtime row too (#1613): readers hide it once we are gone.
    assert_eq!(
        e.board().supervisor_runtime().unwrap().map(|rt| rt.holder),
        Some(holder)
    );
}

#[test]
fn failed_lease_release_aborts_the_restart() {
    let e = env("", 0);
    let flag = Arc::new(AtomicBool::new(false));
    let mut sup = e.supervisor(&flag);
    e.request(RestartMode::Now);
    sup.tick_once().unwrap();
    assert!(sup.shutdown.is_set());
    // The lease row disappears after the decision (e.g. deleted by hand).
    e.board()
        .conn()
        .execute("DELETE FROM leases WHERE resource = 'supervisor'", [])
        .unwrap();
    let _ = sup.drain();
    assert!(matches!(sup.exit_action(), ExitAction::RestartAborted(_)));
    assert!(!sup.lease_released);
}

#[test]
fn restart_decision_is_fenced_by_lease_loss() {
    let e = env("", 0);
    let flag = Arc::new(AtomicBool::new(false));
    let mut sup = e.supervisor(&flag);
    let holder = sup.lease_holder().unwrap().to_string();
    e.request(RestartMode::Now);
    // Another supervisor takes the lease before our tick decides.
    e.board()
        .conn()
        .execute(
            "UPDATE leases SET holder = 'sup|thief' WHERE resource = 'supervisor'",
            [],
        )
        .unwrap();
    assert!(matches!(
        e.board().clear_restart_request_for(&holder).unwrap(),
        Guarded::Fenced
    ));
    sup.tick_once().unwrap();
    assert!(!sup.restart.intent);
    assert!(e.board().restart_request().unwrap().is_some());
    // The thief records its own runtime row; our exit must leave every row alone (#1613).
    let thief_rt = crate::board::restart::SupervisorRuntime::new("sup|thief", "9.9.9", None);
    e.board()
        .put_supervisor_runtime("sup|thief", &thief_rt)
        .unwrap();
    sup.shutdown.trigger(CancelReason::Shutdown);
    let _ = sup.drain();
    assert_eq!(sup.exit_action(), ExitAction::Quit);
    assert_eq!(e.board().supervisor_runtime().unwrap(), Some(thief_rt));
    assert!(e.board().restart_request().unwrap().is_some());
    assert_eq!(e.lease_holder().as_deref(), Some("sup|thief"));
}

#[test]
fn clean_quit_clears_restart_rows() {
    let e = env("", 0);
    let flag = Arc::new(AtomicBool::new(false));
    let mut sup = e.supervisor(&flag);
    let holder = sup.lease_holder().unwrap().to_string();
    assert_eq!(
        e.board().supervisor_runtime().unwrap().map(|rt| rt.holder),
        Some(holder.clone())
    );
    // A pending `when_idle` request holds the drain open while the Lead runs.
    wait_lead_running(&e, &mut sup);
    e.request(RestartMode::WhenIdle);
    sup.tick_once().unwrap();
    assert!(sup.restart.draining);
    assert_eq!(
        e.board().restart_request().unwrap().map(|r| r.incarnation),
        Some(holder)
    );

    // The user quits instead: both rows go with the lease.
    sup.shutdown.trigger(CancelReason::Shutdown);
    sup.drain().unwrap();
    assert_eq!(sup.exit_action(), ExitAction::Quit);
    assert_eq!(e.lease_holder(), None);
    let b = e.board();
    assert_eq!(b.supervisor_runtime().unwrap(), None);
    assert_eq!(b.restart_request().unwrap(), None);
}

#[test]
fn restart_handoff_leaves_only_the_successors_rows() {
    let e = env("", 0);
    let flag = Arc::new(AtomicBool::new(false));
    let mut sup = e.supervisor(&flag);
    e.request(RestartMode::Now);
    sup.tick_once().unwrap();
    assert!(sup.shutdown.is_set());
    sup.drain().unwrap();
    assert_eq!(sup.exit_action(), ExitAction::Restart);
    assert_eq!(e.lease_holder(), None);
    assert_eq!(e.board().supervisor_runtime().unwrap(), None);
    assert_eq!(e.board().restart_request().unwrap(), None);
    drop(sup);

    // The successor (exit-75 wrapper or exec) records its own row; nothing of ours lingers.
    let mut next = e.supervisor(&flag);
    let successor = next.lease_holder().unwrap().to_string();
    let live = e.board().live_restart_rows().unwrap();
    assert_eq!(
        live.supervisor_runtime.map(|rt| rt.holder),
        Some(successor.clone())
    );
    assert_eq!(live.restart_request, None);
    next.shutdown.trigger(CancelReason::Shutdown);
    next.drain().unwrap();
    assert_eq!(next.exit_action(), ExitAction::Quit);
    assert_eq!(e.board().supervisor_runtime().unwrap(), None);
}

// --- Foreground `ab up` orchestration (TUI + supervisor thread, ADR 021 §4) ----------------------

mod foreground {
    use super::*;
    use crate::restart::foreground::{ForegroundFlags, run_foreground};
    use crate::tui::TuiExit;

    /// `env` whose Lead's TERM trap blocks until `drain.release` exists: a restart's drain stays
    /// open, after the bridge has already ended the TUI, until the test opens the gate.
    fn gated_drain_env() -> Env {
        let e = env("", 0);
        let s = e.side.path();
        script(
            &s.join("lead.sh"),
            &format!(
                "trap 'while [ ! -e {gate} ]; do sleep 0.02; done; exit 0' TERM\ncat >/dev/null\necho $$ >> {started}\nwhile [ ! -e {release} ]; do sleep 0.05; done",
                gate = s.join("drain.release").display(),
                started = s.join("lead.started").display(),
                release = s.join("lead.release").display(),
            ),
        );
        e
    }

    fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The real `ab up` supervisor body.
    fn supervisor_body(
        root: PathBuf,
    ) -> impl FnOnce(Arc<AtomicBool>) -> anyhow::Result<ExitAction> + Send + 'static {
        move |shutdown| {
            let mut sup = Supervisor::new(root.clone(), Config::load(&root)?)
                .with_restart(Arc::new(AtomicBool::new(false)), None);
            sup.run_until_shutdown(shutdown)?;
            Ok(sup.exit_action())
        }
    }

    /// A stand-in for `run_live`: waits for the Lead, requests `restart --now`, then waits until
    /// the bridged shutdown reaches the TUI flag (as `run_live`'s loop does). The drain is still
    /// gated at that point. Returns `exit` (a `q` read in that same input pump gives `Quit`).
    fn tui_until_restart(e: &Env, flags: &ForegroundFlags, exit: TuiExit) -> TuiExit {
        wait_for("lead turn", || e.lines("lead.started") == 1);
        e.request(RestartMode::Now);
        wait_for("bridged shutdown", || flags.shutdown.load(Ordering::SeqCst));
        assert!(
            !flags.supervisor_finished.load(Ordering::SeqCst),
            "the drain is gated: the TUI ends before the supervisor"
        );
        exit
    }

    fn open_gate(e: &Env) {
        fs::write(e.side.path().join("drain.release"), "").unwrap();
    }

    #[test]
    fn restart_without_user_input_re_execs_after_a_slow_drain() {
        let e = gated_drain_env();
        let flags = ForegroundFlags::default();
        let action = run_foreground(
            &flags,
            supervisor_body(e.root.clone()),
            || Ok(tui_until_restart(&e, &flags, TuiExit::Shutdown)),
            || open_gate(&e),
        )
        .unwrap();
        assert_eq!(action, ExitAction::Restart);
        assert_eq!(e.lease_holder(), None, "the drain released the lease");
    }

    #[test]
    fn a_quit_key_during_the_restart_drain_quits() {
        let e = gated_drain_env();
        let flags = ForegroundFlags::default();
        let action = run_foreground(
            &flags,
            supervisor_body(e.root.clone()),
            || Ok(tui_until_restart(&e, &flags, TuiExit::Quit)),
            || open_gate(&e),
        )
        .unwrap();
        assert_eq!(action, ExitAction::Quit);
        assert_eq!(e.lease_holder(), None);
    }

    #[test]
    fn a_signal_during_the_restart_drain_quits() {
        let e = gated_drain_env();
        let flags = ForegroundFlags::default();
        let action = run_foreground(
            &flags,
            supervisor_body(e.root.clone()),
            || Ok(tui_until_restart(&e, &flags, TuiExit::Shutdown)),
            || {
                // Ctrl-C after the terminal was restored: the TUI-mode signal handler.
                flags.user_signal.store(true, Ordering::SeqCst);
                flags.shutdown.store(true, Ordering::SeqCst);
                open_gate(&e);
            },
        )
        .unwrap();
        assert_eq!(action, ExitAction::Quit);
    }

    #[test]
    fn a_quit_key_without_a_restart_quits() {
        let e = gated_drain_env();
        let flags = ForegroundFlags::default();
        let action = run_foreground(
            &flags,
            supervisor_body(e.root.clone()),
            || {
                wait_for("lead turn", || e.lines("lead.started") == 1);
                open_gate(&e);
                Ok(TuiExit::Quit)
            },
            || {},
        )
        .unwrap();
        assert_eq!(action, ExitAction::Quit);
        assert_eq!(e.lease_holder(), None);
    }
}
