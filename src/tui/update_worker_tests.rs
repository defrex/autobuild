use std::sync::mpsc;

use rusqlite::params;
use tempfile::TempDir;

use super::*;
use crate::board::Board;
use crate::board::lifecycle::SUPERVISOR_LEASE;
use crate::board::restart::RestartMode;
use crate::tui::update::upgrade_ticket_version;

fn repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    svc(&dir).open_board().unwrap();
    dir
}

fn svc(dir: &TempDir) -> Service {
    Service::for_repo(dir.path().to_path_buf(), "user".into(), None).unwrap()
}

fn board(dir: &TempDir) -> Board {
    svc(dir).open_board().unwrap()
}

fn release(version: &str) -> AvailableUpdate {
    AvailableUpdate {
        version: version.to_string(),
        tag: format!("v{version}"),
        html_url: format!("https://github.com/defrex/autobuild/releases/tag/v{version}"),
        name: None,
        body: "notes".to_string(),
        published_at: None,
    }
}

/// The `(id, version)` of an `AlreadyOpen` outcome, after checking it carries the whole ticket.
fn already_open(outcome: &FileOutcome) -> Option<(String, String)> {
    match outcome {
        FileOutcome::AlreadyOpen { ticket, version } => {
            assert_eq!(
                upgrade_ticket_version(&ticket.title).as_deref(),
                Some(version.as_str())
            );
            Some((ticket.id.clone(), version.clone()))
        }
        FileOutcome::Filed(_) => None,
    }
}

fn upgrade_tickets(dir: &TempDir) -> Vec<Ticket> {
    board(dir)
        .list_tickets(None)
        .unwrap()
        .into_iter()
        .filter(|t| t.title.starts_with("Upgrade Autobuild to "))
        .collect()
}

fn intake_count(dir: &TempDir) -> usize {
    svc(dir).msg_read("intake", None, None, 50).unwrap().len()
}

// ---- 4. local filing --------------------------------------------------------------------------

#[test]
fn files_one_ready_ticket_announces_intake_and_dedupes() {
    let dir = repo();
    let up = release("2.0.1");
    let FileOutcome::Filed(t) = file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &up).unwrap()
    else {
        panic!("expected Filed");
    };
    assert_eq!(t.status, "ready");
    assert_eq!(t.title, "Upgrade Autobuild to 2.0.1");
    assert_eq!(t.body, upgrade_ticket_body("2.0.0", &up));
    assert_eq!(upgrade_tickets(&dir).len(), 1);
    assert_eq!(intake_count(&dir), 1);
    assert!(
        !board(&dir)
            .list_pending_wakes(Some("director"))
            .unwrap()
            .is_empty(),
        "#intake wakes the Director"
    );

    // A second call finds it.
    assert_eq!(
        already_open(&file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &up).unwrap()),
        Some((t.id.clone(), "2.0.1".to_string()))
    );
    // An open ticket for another version blocks too (the badge would read Upgrading).
    assert_eq!(
        already_open(
            &file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &release("2.0.2")).unwrap()
        ),
        Some((t.id.clone(), "2.0.1".to_string()))
    );
    assert_eq!(upgrade_tickets(&dir).len(), 1);

    // A done upgrade ticket does not block a new one.
    board(&dir)
        .update_ticket(&t.id, None, None, Some("done"), None)
        .unwrap();
    let FileOutcome::Filed(t2) = file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &up).unwrap()
    else {
        panic!("expected Filed after the old ticket closed");
    };
    assert_ne!(t2.id, t.id);
    assert_eq!(upgrade_tickets(&dir).len(), 2);
}

// ---- 8. restart requests ----------------------------------------------------------------------

#[test]
fn request_restart_now_maps_missing_supervisor_and_writes_now() {
    let dir = repo();
    assert_eq!(
        request_restart_now(&svc(&dir), Some("2.0.1")),
        UpdateJobResult::NoSupervisor
    );
    assert_eq!(board(&dir).restart_request().unwrap(), None);

    board(&dir)
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES (?1, 'h1', '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![SUPERVISOR_LEASE],
        )
        .unwrap();
    assert_eq!(
        request_restart_now(&svc(&dir), Some("2.0.1")),
        UpdateJobResult::RestartRequested
    );
    let req = board(&dir).restart_request().unwrap().unwrap();
    assert_eq!(req.mode, RestartMode::Now);
    assert_eq!(req.incarnation, "h1");
    assert_eq!(req.requested_by, "user");
    assert!(req.reason.contains("2.0.1"), "{}", req.reason);

    assert_eq!(
        request_restart_now(&svc(&dir), None),
        UpdateJobResult::RestartRequested
    );
    let req = board(&dir).restart_request().unwrap().unwrap();
    assert_eq!(req.reason, "restart from Mission Control");
}

// ---- worker -----------------------------------------------------------------------------------

fn poll_until_done(worker: &mut UpdateWorker) -> Vec<UpdateJobDone> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = worker.poll();
        if !out.is_empty() {
            return out;
        }
        assert!(Instant::now() < deadline, "worker never reported");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn worker_runs_jobs_off_thread_and_reports_by_id() {
    let dir = repo();
    let mut worker = UpdateWorker::new(dir.path().to_path_buf());
    assert!(!worker.busy());
    worker.submit(UpdateJob::FileUpgradeTicket {
        id: 7,
        current: "2.0.0".into(),
        update: Arc::new(release("2.0.1")),
    });
    let done = poll_until_done(&mut worker);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].id, 7);
    assert!(matches!(done[0].result, UpdateJobResult::Filed(ref t) if t.status == "ready"));

    worker.submit(UpdateJob::RequestRestartNow {
        id: 8,
        version: None,
    });
    let done = poll_until_done(&mut worker);
    assert_eq!(
        done,
        vec![UpdateJobDone {
            id: 8,
            result: UpdateJobResult::NoSupervisor
        }]
    );
    // Threads are reaped once finished.
    let deadline = Instant::now() + Duration::from_secs(5);
    while worker.busy() {
        assert!(worker.poll().is_empty());
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn panicked_job_thread_reports_a_failure() {
    let mut worker = UpdateWorker::new(PathBuf::from("/nonexistent"));
    worker.threads.push(JobThread {
        handle: thread::spawn(|| panic!("job blew up")),
        job_id: 3,
        failure: UpdateJobResult::FileFailed("the update job ended unexpectedly".into()),
    });
    let done = poll_until_done(&mut worker);
    assert_eq!(
        done,
        vec![UpdateJobDone {
            id: 3,
            result: UpdateJobResult::FileFailed("the update job ended unexpectedly".into())
        }]
    );
    assert!(!worker.busy());
}

// ---- drain ------------------------------------------------------------------------------------

#[test]
fn drain_joins_finished_jobs_and_detaches_stuck_ones_within_the_limit() {
    let mut worker = UpdateWorker::new(PathBuf::from("/nonexistent"));
    assert_eq!(worker.drain(Duration::from_millis(100)), DrainOutcome::Idle);

    worker.spawn_for_tests(|| {});
    assert_eq!(worker.drain(Duration::from_secs(5)), DrainOutcome::Finished);
    assert!(!worker.busy());

    let (release_tx, release_rx) = mpsc::channel::<()>();
    worker.spawn_for_tests(move || {
        let _ = release_rx.recv_timeout(Duration::from_secs(20));
    });
    let start = Instant::now();
    assert_eq!(
        worker.drain(Duration::from_millis(100)),
        DrainOutcome::TimedOut { detached: 1 }
    );
    assert!(start.elapsed() < Duration::from_secs(5), "drain is bounded");
    assert!(!worker.busy());
    let _ = release_tx.send(());
}

// ---- 5 / 7. the cross-process filing lock -----------------------------------------------------

#[cfg(unix)]
mod lock_tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// Bounds every wait; never used to order events.
    const WATCHDOG: Duration = Duration::from_secs(20);

    /// Two workers on separate `Service`s (separate lock open file descriptions): B is refused
    /// while A holds the lock *before its re-check*, then sees A's ticket.
    #[test]
    fn concurrent_filers_serialize_on_the_lock_and_file_exactly_once() {
        let dir = repo();
        let root = dir.path().to_path_buf();
        let (locked_tx, locked_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (b_refused_tx, b_refused_rx) = mpsc::channel::<u32>();
        let (a_tx, a_rx) = mpsc::channel();
        let (b_tx, b_rx) = mpsc::channel();

        let a_root = root.clone();
        let a = thread::spawn(move || {
            let svc = Service::for_repo(a_root.clone(), "user".into(), None).unwrap();
            let refused = |_: u32| panic!("A must not be refused");
            let after = || {
                locked_tx.send(()).unwrap();
                release_rx.recv_timeout(WATCHDOG).expect("release");
            };
            let hooks = FilingHooks {
                on_lock_refused: &refused,
                after_lock: &after,
            };
            let out = file_upgrade_ticket_for_tests(
                &svc,
                &a_root,
                "2.0.0",
                &release("2.0.1"),
                WATCHDOG,
                &hooks,
            );
            a_tx.send(out.map_err(|e| format!("{e:#}"))).unwrap();
        });
        locked_rx
            .recv_timeout(WATCHDOG)
            .expect("A acquired the lock");

        let b_root = root.clone();
        let b = thread::spawn(move || {
            let svc = Service::for_repo(b_root.clone(), "user".into(), None).unwrap();
            let refused = |n: u32| {
                let _ = b_refused_tx.send(n);
            };
            let hooks = FilingHooks {
                on_lock_refused: &refused,
                after_lock: &|| {},
            };
            let out = file_upgrade_ticket_for_tests(
                &svc,
                &b_root,
                "2.0.0",
                &release("2.0.1"),
                WATCHDOG,
                &hooks,
            );
            b_tx.send(out.map_err(|e| format!("{e:#}"))).unwrap();
        });

        assert_eq!(
            b_refused_rx
                .recv_timeout(WATCHDOG)
                .expect("B must be refused while A holds the lock"),
            0
        );
        assert!(!b.is_finished());
        // A is parked before its re-check: the exclusion covers the re-check, not only create.
        assert!(upgrade_tickets(&dir).is_empty());

        release_tx.send(()).unwrap();
        let a_out = a_rx.recv_timeout(WATCHDOG).expect("A finished").unwrap();
        let b_out = b_rx.recv_timeout(WATCHDOG).expect("B finished").unwrap();
        a.join().unwrap();
        b.join().unwrap();
        let FileOutcome::Filed(t) = a_out else {
            panic!("A must file, got {a_out:?}");
        };
        assert_eq!(
            already_open(&b_out),
            Some((t.id.clone(), "2.0.1".to_string()))
        );
        assert_eq!(upgrade_tickets(&dir).len(), 1);
        assert_eq!(intake_count(&dir), 1);
    }

    /// A held lock times the filer out with no ticket (counting real refusals); once the holder
    /// goes away (fd closed, as on process death) the next filing succeeds.
    #[test]
    fn held_lock_times_out_then_releases_on_close() {
        let dir = repo();
        let held = WorktreeLock::try_acquire_path(&upgrade_ticket_lock_path(dir.path()))
            .unwrap()
            .expect("test holds the lock");
        held.mark_in_process("test-holder");

        let refusals = AtomicU32::new(0);
        let count = |_: u32| {
            refusals.fetch_add(1, Ordering::SeqCst);
        };
        let hooks = FilingHooks {
            on_lock_refused: &count,
            after_lock: &|| panic!("the lock is held"),
        };
        let err = file_upgrade_ticket_for_tests(
            &svc(&dir),
            dir.path(),
            "2.0.0",
            &release("2.0.1"),
            Duration::from_millis(100),
            &hooks,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("another Autobuild session is filing the upgrade ticket"),
            "{msg}"
        );
        assert!(msg.contains("test-holder"), "{msg}");
        assert!(refusals.load(Ordering::SeqCst) >= 1);
        assert!(upgrade_tickets(&dir).is_empty());

        drop(held);
        assert!(matches!(
            file_upgrade_ticket(&svc(&dir), dir.path(), "2.0.0", &release("2.0.1")).unwrap(),
            FileOutcome::Filed(_)
        ));
    }
}
