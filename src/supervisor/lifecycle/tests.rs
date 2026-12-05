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
    assert!(err.to_string().contains("already running"), "{err}");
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
    let g1 = reg.register("t1", c1.clone());
    let g2 = reg.register("t2", TurnCancel::new());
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
fn deadline_remaining_errors_once_passed() {
    let d = Deadline::after(Duration::from_secs(60));
    assert!(d.remaining().unwrap() > Duration::from_secs(59));
    let past = Deadline { at: Instant::now() };
    assert_eq!(past.remaining(), Err(DeadlineExceeded));
}
