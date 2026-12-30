#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::{Arc, Barrier};

use tempfile::TempDir;

use super::*;
use crate::board::lifecycle::SUPERVISOR_LEASE;

fn board(tmp: &TempDir) -> (Board, PathBuf) {
    let path = tmp.path().join("board.db");
    (Board::open_and_init(&path).unwrap(), path)
}

fn holder_with(pid: u32, starttime: Option<i64>) -> SupervisorHolder {
    let me = SupervisorHolder::current();
    SupervisorHolder {
        pid,
        starttime,
        nonce: "n0".into(),
        ..me
    }
}

fn set_holder(b: &Board, holder: &str, expires_at: &str) {
    b.conn()
        .execute(
            "INSERT OR REPLACE INTO leases (resource, holder, expires_at, acquired_at)
             VALUES (?1, ?2, ?3, ?3)",
            rusqlite::params![SUPERVISOR_LEASE, holder, expires_at],
        )
        .unwrap();
}

const PAST: &str = "2000-01-01T00:00:00+00:00";
const FUTURE: &str = "9000-01-01T00:00:00+00:00";

#[test]
fn holder_round_trips_and_rejects_garbage() {
    let h = SupervisorHolder::current();
    let enc = h.encode();
    assert!(enc.starts_with("sup|"));
    assert_eq!(SupervisorHolder::parse(&enc), Some(h));
    let bare = "sup|h|-|42|-|abc";
    let p = SupervisorHolder::parse(bare).unwrap();
    assert_eq!((p.boot_id, p.starttime, p.pid), (None, None, 42));
    assert_eq!(SupervisorHolder::parse("lead:x"), None);
    assert_eq!(SupervisorHolder::parse("sup|h|-|nan|-|abc"), None);
}

#[test]
fn decide_lease_precedence_table() {
    let ours = SupervisorHolder::current();
    let alive = |_: &SupervisorHolder| HolderLiveness::Alive;
    let dead = |_: &SupervisorHolder| HolderLiveness::Dead;
    let same = holder_with(1, Some(1)).encode();

    // Live owner beats expiry.
    assert!(matches!(
        decide_lease(&ours, &same, PAST, alive),
        LeaseDecision::Refuse { .. }
    ));
    assert_eq!(
        decide_lease(&ours, &same, FUTURE, dead),
        LeaseDecision::TakeOver
    );

    // Same host, different boot: dead regardless of probe.
    if ours.boot_id.is_some() {
        let rebooted = SupervisorHolder {
            boot_id: Some("other-boot".into()),
            ..holder_with(1, Some(1))
        };
        assert_eq!(
            decide_lease(&ours, &rebooted.encode(), FUTURE, alive),
            LeaseDecision::TakeOver
        );
    }

    // Cross-host: refuse while unexpired, take over loudly after.
    let remote = SupervisorHolder {
        hostname: "elsewhere".into(),
        ..holder_with(1, Some(1))
    }
    .encode();
    assert!(matches!(
        decide_lease(&ours, &remote, FUTURE, dead),
        LeaseDecision::Refuse { .. }
    ));
    assert_eq!(
        decide_lease(&ours, &remote, PAST, alive),
        LeaseDecision::TakeOverCrossHost
    );

    // Unrecognised holders only yield after expiry.
    assert!(matches!(
        decide_lease(&ours, "legacy", FUTURE, dead),
        LeaseDecision::Refuse { .. }
    ));
    assert_eq!(
        decide_lease(&ours, "legacy", PAST, alive),
        LeaseDecision::TakeOver
    );
}

#[cfg(target_os = "linux")]
#[test]
fn supervisor_lease_live_owner_with_expired_lease_refuses() {
    let tmp = TempDir::new().unwrap();
    let (mut b, _) = board(&tmp);
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    let owner = holder_with(pid, proc_group::proc_starttime(pid));
    set_holder(&b, &owner.encode(), PAST);

    let err = acquire_supervisor_lease(&mut b, &SupervisorHolder::current()).unwrap_err();
    assert!(err.to_string().contains(&format!("pid {pid}")), "{err}");
    assert_eq!(
        b.observe_supervisor_lease().unwrap().unwrap().holder,
        owner.encode()
    );

    // A recorded starttime that no longer matches (PID reuse) is a dead owner.
    let stale = holder_with(pid, Some(1));
    set_holder(&b, &stale.encode(), FUTURE);
    let ours = SupervisorHolder::current();
    assert_eq!(
        acquire_supervisor_lease(&mut b, &ours).unwrap(),
        Acquired::TookOver {
            previous: stale.encode(),
            cross_host: false
        }
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn supervisor_lease_simultaneous_startup_has_one_winner() {
    let tmp = TempDir::new().unwrap();
    let (_, path) = board(&tmp);
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|i| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut b = Board::open_and_init(&path).unwrap();
                let _ = b.conn().busy_timeout(Duration::from_secs(5));
                // Same process: distinguish contenders by nonce. Each sees the others as live.
                let ours = SupervisorHolder {
                    nonce: format!("c{i}"),
                    ..SupervisorHolder::current()
                };
                barrier.wait();
                acquire_supervisor_lease(&mut b, &ours).map(|_| ours.encode())
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(winners.len(), 1, "{results:?}");
    let pid = std::process::id();
    for r in &results {
        if let Err(e) = r {
            assert!(e.to_string().contains(&format!("pid {pid}")), "{e}");
        }
    }
    let b = Board::open_and_init(&path).unwrap();
    assert_eq!(
        &b.observe_supervisor_lease().unwrap().unwrap().holder,
        winners[0]
    );
}

#[test]
fn supervisor_lease_stale_owner_race_one_wins_other_raced() {
    let tmp = TempDir::new().unwrap();
    let (mut b, _) = board(&tmp);
    let dead = "sup|nohost|-|1|-|dead";
    set_holder(&b, dead, PAST);
    let a = SupervisorHolder::current().encode();
    let c = SupervisorHolder::current().encode();
    let observed = b.observe_supervisor_lease().unwrap().unwrap().holder;
    assert_eq!(
        b.take_over_supervisor_lease(Some(&observed), &a, 30)
            .unwrap(),
        TakeOver::Acquired
    );
    assert!(matches!(
        b.take_over_supervisor_lease(Some(&observed), &c, 30).unwrap(),
        TakeOver::Raced { current: Some(ref h) } if *h == a
    ));
    // Re-observing finds a live winner (this process) and refuses.
    let err = acquire_supervisor_lease(&mut b, &SupervisorHolder::current()).unwrap_err();
    assert!(
        err.to_string().contains("holds the supervisor lease"),
        "{err}"
    );
}

#[test]
fn supervisor_lease_cross_host_expired_takes_over_unexpired_refuses() {
    let tmp = TempDir::new().unwrap();
    let (mut b, _) = board(&tmp);
    let remote = "sup|elsewhere|-|7|-|r";
    set_holder(&b, remote, FUTURE);
    assert!(acquire_supervisor_lease(&mut b, &SupervisorHolder::current()).is_err());
    set_holder(&b, remote, PAST);
    assert_eq!(
        acquire_supervisor_lease(&mut b, &SupervisorHolder::current()).unwrap(),
        Acquired::TookOver {
            previous: remote.into(),
            cross_host: true
        }
    );
}

#[test]
fn lease_keeper_renews_and_fences_on_loss() {
    let tmp = TempDir::new().unwrap();
    let (mut b, path) = board(&tmp);
    let ours = SupervisorHolder::current();
    acquire_supervisor_lease(&mut b, &ours).unwrap();
    let before = b.observe_supervisor_lease().unwrap().unwrap().expires_at;

    let shutdown = ShutdownSignal::new();
    let fenced = Arc::new(AtomicBool::new(false));
    let keeper = LeaseKeeper::spawn(
        path,
        ours.encode(),
        shutdown.clone(),
        Arc::clone(&fenced),
        Duration::from_millis(50),
        |_| {},
    );
    let t0 = Instant::now();
    while b.observe_supervisor_lease().unwrap().unwrap().expires_at == before {
        assert!(t0.elapsed() < Duration::from_secs(5), "lease never renewed");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!shutdown.is_set());

    // Someone else overwrites the holder: the keeper fences and triggers LeaseLost.
    set_holder(&b, "sup|other|-|9|-|x", FUTURE);
    assert!(shutdown.wait_timeout(Duration::from_secs(5)));
    assert_eq!(shutdown.reason(), Some(CancelReason::LeaseLost));
    assert!(fenced.load(Ordering::SeqCst));
    keeper.stop(Deadline::after(Duration::from_secs(1)));
}

#[test]
fn shutdown_signal_first_reason_wins_and_wakes_waiters() {
    let s = ShutdownSignal::new();
    assert!(!s.wait_timeout(Duration::from_millis(10)));
    let s2 = s.clone();
    let h = thread::spawn(move || s2.wait_timeout(Duration::from_secs(10)));
    thread::sleep(Duration::from_millis(20));
    assert!(s.trigger(CancelReason::LeaseLost));
    assert!(!s.trigger(CancelReason::Shutdown));
    assert!(h.join().unwrap());
    assert_eq!(s.reason(), Some(CancelReason::LeaseLost));

    let flag = Arc::new(AtomicBool::new(false));
    let bridged = ShutdownSignal::new();
    bridged.bridge_flag(Arc::clone(&flag));
    flag.store(true, Ordering::SeqCst);
    assert!(bridged.wait_timeout(Duration::from_secs(2)));
}

#[test]
fn worker_registry_cancels_and_drains() {
    let reg = WorkerRegistry::new();
    let c1 = TurnCancel::new();
    let g1 = reg.register("t1", c1.clone(), WorkerKind::Specialist);
    let g2 = reg.register("t2", TurnCancel::new(), WorkerKind::Coordinator);
    assert_eq!(reg.active_count(), 2);
    assert!(reg.cancel("t1", CancelReason::Timeout, None));
    assert!(!reg.cancel("nope", CancelReason::Timeout, None));
    assert_eq!(c1.requested().unwrap().reason, CancelReason::Timeout);

    let deadline = Instant::now() + SHUTDOWN_DRAIN;
    assert_eq!(reg.cancel_all(CancelReason::Shutdown, Some(deadline)), 2);
    // First reason wins; the deadline tightens.
    let req = c1.requested().unwrap();
    assert_eq!(
        (req.reason, req.deadline),
        (CancelReason::Timeout, Some(deadline))
    );

    assert!(!reg.wait_empty(Deadline::after(Duration::from_millis(30))));
    drop(g1);
    let h = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        drop(g2);
    });
    assert!(reg.wait_empty(Deadline::after(Duration::from_secs(5))));
    h.join().unwrap();
    assert_eq!(reg.active_count(), 0);
}

#[test]
fn registry_counts_specialists_separately() {
    let reg = WorkerRegistry::new();
    let s1 = reg.register("s1", TurnCancel::new(), WorkerKind::Specialist);
    let lead = reg.register("lead", TurnCancel::new(), WorkerKind::Coordinator);
    let dir = reg.register("dir", TurnCancel::new(), WorkerKind::Coordinator);
    assert_eq!(reg.active_count(), 3);
    assert_eq!(reg.specialist_count(), 1);
    let s2 = reg.register("s2", TurnCancel::new(), WorkerKind::Specialist);
    assert_eq!(reg.specialist_count(), 2);
    drop(lead);
    drop(dir);
    assert_eq!((reg.active_count(), reg.specialist_count()), (2, 2));
    drop(s1);
    assert_eq!((reg.active_count(), reg.specialist_count()), (1, 1));
    // Cancel still reaches every kind.
    assert_eq!(reg.cancel_all(CancelReason::Shutdown, None), 1);
    drop(s2);
    assert_eq!((reg.active_count(), reg.specialist_count()), (0, 0));
}

#[test]
fn deadline_remaining_errors_once_passed() {
    let d = Deadline::after(Duration::from_secs(60));
    assert!(d.remaining().unwrap() > Duration::from_secs(59));
    let past = Deadline { at: Instant::now() };
    assert_eq!(past.remaining(), Err(DeadlineExceeded));
}

// --- Fail-closed holder probe (code-review #1114) ----------------------------------------------

/// Injected `/proc/<pid>/stat` reader.
type StatReader = Box<dyn Fn(u32) -> std::io::Result<String>>;

fn os_err(errno: i32) -> std::io::Result<String> {
    Err(std::io::Error::from_raw_os_error(errno))
}

/// A well-formed `/proc/<pid>/stat` line whose field 22 (`starttime`) is `start`.
fn stat_line(start: i64) -> String {
    let mut fields = vec!["S".to_string()];
    fields.extend((4..=21).map(|n| n.to_string()));
    fields.push(start.to_string());
    fields.extend((23..=30).map(|n| n.to_string()));
    format!("42 (a) (b c) {}\n", fields.join(" "))
}

#[test]
fn holder_stat_read_is_errno_exact() {
    use proc_group::{StarttimeProbe as P, classify_stat_read};
    assert_eq!(classify_stat_read(42, Ok(stat_line(777))), P::Started(777));
    assert_eq!(classify_stat_read(42, os_err(libc::ENOENT)), P::Absent);
    assert_eq!(classify_stat_read(42, os_err(libc::ESRCH)), P::Absent);
    for errno in [libc::EACCES, libc::EPERM, libc::EIO, libc::ENOMEM] {
        assert!(
            matches!(classify_stat_read(42, os_err(errno)), P::Unknown(_)),
            "errno {errno} must be uncertain"
        );
    }
    let invalid = Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "utf8"));
    assert!(matches!(classify_stat_read(42, invalid), P::Unknown(_)));
    for bad in [
        "",
        "42 (a) S 1 2",
        "no paren",
        "42 (a) S x x x x x x x x x x x x x x x x x x x NaN",
    ] {
        assert!(
            matches!(classify_stat_read(42, Ok(bad.to_string())), P::Unknown(_)),
            "malformed `{bad}`"
        );
    }
}

#[test]
fn holder_liveness_only_proven_absence_or_mismatch_is_dead() {
    use proc_group::StarttimeProbe as P;
    let with = holder_with(42, Some(500));
    let without = holder_with(42, None);
    let unknown = || P::Unknown("EACCES".into());
    assert_eq!(
        liveness_from_starttime(&with, P::Started(500)),
        HolderLiveness::Alive
    );
    assert_eq!(
        liveness_from_starttime(&with, P::Started(501)),
        HolderLiveness::Dead
    );
    assert_eq!(
        liveness_from_starttime(&with, P::Absent),
        HolderLiveness::Dead
    );
    assert_eq!(
        liveness_from_starttime(&without, P::Started(1)),
        HolderLiveness::Alive
    );
    assert_eq!(
        liveness_from_starttime(&without, P::Absent),
        HolderLiveness::Dead
    );
    for h in [&with, &without] {
        assert!(matches!(
            liveness_from_starttime(h, unknown()),
            HolderLiveness::Unknown(_)
        ));
    }
    // Unknown refuses even when the lease has expired (fail closed, like a live owner).
    let ours = SupervisorHolder::current();
    let enc = with.encode();
    for exp in [PAST, FUTURE] {
        assert!(matches!(
            decide_lease(&ours, &enc, exp, |h| liveness_from_starttime(h, unknown())),
            LeaseDecision::Refuse { .. }
        ));
    }
}

/// Code-review #1114: a failed or malformed holder `/proc` read must not authorize takeover.
/// Startup refuses, leaving the supervisor lease and all turn/job/wake/lease state untouched;
/// `ENOENT`/`ESRCH` and a mismatched starttime still take over.
#[test]
fn supervisor_lease_unverifiable_holder_refuses_and_changes_nothing() {
    let snapshot = |b: &Board| -> String {
        let mut out = String::new();
        for table in [
            "leases",
            "turn_runs",
            "specialist_jobs",
            "wakes",
            "builds",
            "messages",
        ] {
            let mut stmt = b
                .conn()
                .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
                .unwrap();
            let cols = stmt.column_count();
            let rows: Vec<String> = stmt
                .query_map([], |r| {
                    Ok((0..cols)
                        .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                        .collect::<Vec<_>>()
                        .join("|"))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            out.push_str(&format!("{table}:{rows:?}\n"));
        }
        out
    };
    let uncertain: Vec<(&str, StatReader)> = vec![
        ("EACCES", Box::new(|_| os_err(libc::EACCES))),
        ("EPERM", Box::new(|_| os_err(libc::EPERM))),
        ("EIO", Box::new(|_| os_err(libc::EIO))),
        ("malformed stat", Box::new(|_| Ok("42 (x) S 1".to_string()))),
    ];
    for (name, read) in &uncertain {
        let tmp = TempDir::new().unwrap();
        let (mut b, _) = board(&tmp);
        let owner = holder_with(4242, Some(1234));
        // Expired: a possibly-live owner still beats expiry.
        set_holder(&b, &owner.encode(), PAST);
        let build = b
            .create_build("alpha", None, "main", "ab/alpha", "/nonexistent", None, 10)
            .unwrap();
        b.enqueue_specialist_job(&build.id, "coder", None, "work", true, false)
            .unwrap();
        b.enqueue_wake("lead:alpha", "timer", Some("alpha"), None)
            .unwrap();
        b.conn()
            .execute(
                "INSERT INTO turn_runs (id, actor, build_id, runner, started_at)
                 VALUES ('trn_open', 'coder:alpha', ?1, 'claude', '2026-01-01T00:00:00Z')",
                [&build.id],
            )
            .unwrap();
        b.conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES ('worktree-write:alpha', 'coder:alpha', ?1, ?1)",
                [FUTURE],
            )
            .unwrap();
        let before = snapshot(&b);
        let probe = |h: &SupervisorHolder| {
            liveness_from_starttime(h, proc_group::classify_stat_read(h.pid, read(h.pid)))
        };
        let err = acquire_supervisor_lease_with(&mut b, &SupervisorHolder::current(), probe)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pid 4242") && err.contains("could not be verified"),
            "{name}: {err}"
        );
        assert_eq!(snapshot(&b), before, "{name}: nothing changed");
        assert_eq!(
            b.observe_supervisor_lease().unwrap().unwrap().holder,
            owner.encode(),
            "{name}"
        );
    }

    // Proven death still takes over.
    let proven: Vec<(&str, StatReader)> = vec![
        ("ENOENT", Box::new(|_| os_err(libc::ENOENT))),
        ("ESRCH", Box::new(|_| os_err(libc::ESRCH))),
        ("starttime mismatch", Box::new(|_| Ok(stat_line(9999)))),
    ];
    for (name, read) in &proven {
        let tmp = TempDir::new().unwrap();
        let (mut b, _) = board(&tmp);
        let owner = holder_with(4242, Some(1234));
        set_holder(&b, &owner.encode(), FUTURE);
        let probe = |h: &SupervisorHolder| {
            liveness_from_starttime(h, proc_group::classify_stat_read(h.pid, read(h.pid)))
        };
        assert_eq!(
            acquire_supervisor_lease_with(&mut b, &SupervisorHolder::current(), probe).unwrap(),
            Acquired::TookOver {
                previous: owner.encode(),
                cross_host: false
            },
            "{name}"
        );
    }
    // And a matching starttime is a live owner.
    let tmp = TempDir::new().unwrap();
    let (mut b, _) = board(&tmp);
    let owner = holder_with(4242, Some(1234));
    set_holder(&b, &owner.encode(), PAST);
    let probe = |h: &SupervisorHolder| {
        liveness_from_starttime(
            h,
            proc_group::classify_stat_read(h.pid, Ok(stat_line(1234))),
        )
    };
    assert!(acquire_supervisor_lease_with(&mut b, &SupervisorHolder::current(), probe).is_err());
}

fn lease(holder: &str, expires_at: &str) -> crate::board::Lease {
    crate::board::Lease {
        resource: SUPERVISOR_LEASE.into(),
        holder: holder.into(),
        expires_at: expires_at.into(),
        acquired_at: PAST.into(),
    }
}

/// Kills and reaps a spawned child on drop, so a failed assertion never leaks it.
#[cfg(target_os = "linux")]
struct ReapOnDrop(std::process::Child);

#[cfg(target_os = "linux")]
impl ReapOnDrop {
    fn reap(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        self.reap();
    }
}

#[test]
fn supervisor_lease_live_matches_takeover() {
    let ours = SupervisorHolder::current();
    let probe = |l: HolderLiveness| move |_: &SupervisorHolder| l.clone();
    let live = |holder: &str, exp: &str, l: HolderLiveness| {
        supervisor_lease_live_with(&lease(holder, exp), &ours, probe(l))
    };
    let same = holder_with(1, Some(1)).encode();
    let remote = SupervisorHolder {
        hostname: "elsewhere".into(),
        ..holder_with(1, Some(1))
    }
    .encode();

    // Live: startup would refuse to take these over.
    assert!(live(&same, PAST, HolderLiveness::Alive));
    assert!(live(
        &same,
        FUTURE,
        HolderLiveness::Unknown("EACCES".into())
    ));
    assert!(live(&remote, FUTURE, HolderLiveness::Dead));
    assert!(live("legacy", FUTURE, HolderLiveness::Dead));

    // Stale: startup would take these over.
    assert!(!live(&same, FUTURE, HolderLiveness::Dead));
    assert!(!live(&remote, PAST, HolderLiveness::Alive));
    assert!(!live("legacy", PAST, HolderLiveness::Alive));
    if ours.boot_id.is_some() {
        let rebooted = SupervisorHolder {
            boot_id: Some("other-boot".into()),
            ..holder_with(1, Some(1))
        };
        assert!(!live(&rebooted.encode(), FUTURE, HolderLiveness::Alive));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn supervisor_lease_live_probes_the_real_process() {
    // Our own process with its real starttime is live; a wrong starttime is PID reuse.
    let me = std::process::id();
    let current = holder_with(me, proc_group::proc_starttime(me)).encode();
    assert!(supervisor_lease_live(&lease(&current, FUTURE)));
    let reused = holder_with(me, Some(1)).encode();
    assert!(!supervisor_lease_live(&lease(&reused, FUTURE)));

    // A spawned child is live until it is killed and reaped.
    let mut child = ReapOnDrop(Command::new("sleep").arg("30").spawn().unwrap());
    let pid = child.0.id();
    let holder = holder_with(pid, proc_group::proc_starttime(pid)).encode();
    assert!(supervisor_lease_live(&lease(&holder, FUTURE)));
    child.reap();
    assert!(!supervisor_lease_live(&lease(&holder, FUTURE)));
}

#[test]
fn lease_refusals_name_process_and_preserve_liveness_context() {
    let ours = SupervisorHolder::current();
    let same = holder_with(42, Some(1));
    for liveness in [
        HolderLiveness::Alive,
        HolderLiveness::Unknown("EACCES".into()),
    ] {
        let LeaseDecision::Refuse { reason } =
            decide_lease(&ours, &same.encode(), FUTURE, |_| liveness.clone())
        else {
            panic!("must refuse live or unverifiable holder");
        };
        assert!(reason.contains("another process (pid 42)"));
        assert!(reason.contains("supervisor lease"));
        assert!(!reason.contains("ab up"));
        if matches!(liveness, HolderLiveness::Unknown(_)) {
            assert!(reason.contains("could not be verified (EACCES)"));
        }
    }
    let remote = SupervisorHolder {
        hostname: "elsewhere".into(),
        ..same
    };
    let LeaseDecision::Refuse { reason } =
        decide_lease(&ours, &remote.encode(), FUTURE, |_| panic!("remote probe"))
    else {
        panic!("must refuse unexpired remote holder");
    };
    assert!(reason.contains("another process (pid 42) on host `elsewhere`"));
}
