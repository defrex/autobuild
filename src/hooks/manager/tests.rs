use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use tempfile::TempDir;

use super::*;
use crate::board::Board;
use crate::board::hooks::HookCursor;

const HOLDER: &str = "test-holder";

/// A gate the housekeeper blocks on for selected requests until opened.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
    blocked: AtomicUsize,
}

impl Gate {
    fn wait(&self) {
        self.blocked.fetch_add(1, Ordering::SeqCst);
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.cv.wait(open).unwrap();
        }
    }

    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

/// Spawner seam: counts spawns, can fail or panic selected names.
struct TestSpawner {
    inner: ThreadSpawner,
    spawns: Arc<Mutex<Vec<String>>>,
    fail_next: Arc<Mutex<BTreeMap<String, usize>>>,
    panic_names: Arc<Mutex<BTreeSet<String>>>,
}

impl WorkerSpawner for TestSpawner {
    fn spawn(&self, req: SpawnRequest) -> std::io::Result<JoinHandle<WorkerExit>> {
        {
            let mut fail = self.fail_next.lock().unwrap();
            if let Some(n) = fail.get_mut(&req.name)
                && *n > 0
            {
                *n -= 1;
                return Err(std::io::Error::other("injected spawn failure"));
            }
        }
        self.spawns.lock().unwrap().push(req.name.clone());
        if self.panic_names.lock().unwrap().contains(&req.name) {
            return std::thread::Builder::new().spawn(|| panic!("injected worker panic"));
        }
        self.inner.spawn(req)
    }
}

struct Harness {
    dir: TempDir,
    db: PathBuf,
    spawns: Arc<Mutex<Vec<String>>>,
    fail_next: Arc<Mutex<BTreeMap<String, usize>>>,
    panic_names: Arc<Mutex<BTreeSet<String>>>,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let db = crate::config::board_db_path(dir.path());
        let board = Board::open_and_init(&db).unwrap();
        set_lease(&board, HOLDER);
        Self {
            dir,
            db,
            spawns: Arc::default(),
            fail_next: Arc::default(),
            panic_names: Arc::default(),
        }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn manager(&self) -> HookManager {
        let timing = HookTiming::fast();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let log: HookLog = Arc::new(|_| {});
        let spawner = TestSpawner {
            inner: ThreadSpawner {
                repo_root: self.root().to_path_buf(),
                db_path: self.db.clone(),
                fenced: Arc::new(AtomicBool::new(false)),
                timing: timing.clone(),
                clock: Arc::clone(&clock),
                log: Arc::clone(&log),
            },
            spawns: Arc::clone(&self.spawns),
            fail_next: Arc::clone(&self.fail_next),
            panic_names: Arc::clone(&self.panic_names),
        };
        HookManager::with_parts(self.db.clone(), log, timing, clock, Box::new(spawner))
    }

    fn board(&self) -> Board {
        Board::open(&self.db).unwrap()
    }

    /// Posts a message and returns the id of *its* journal row (not the journal head, which a
    /// worker may already have moved past with a notice of its own).
    fn post(&self, channel: &str) -> i64 {
        let mut board = self.board();
        let msg = board.post_message(channel, None, "user", "x", &[]).unwrap();
        board
            .conn()
            .query_row(
                "SELECT id FROM board_events WHERE source = 'message'
                 AND json_extract(payload_json, '$.message_id') = ?1",
                params![msg.id],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn cursor(&self, name: &str) -> Option<HookCursor> {
        self.board().get_hook_cursor(name).unwrap()
    }

    fn spawn_count(&self, name: &str) -> usize {
        self.spawns
            .lock()
            .unwrap()
            .iter()
            .filter(|n| *n == name)
            .count()
    }

    fn lines(&self, rel: &str) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.path(rel))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn set_lease(board: &Board, holder: &str) {
    board
        .conn()
        .execute(
            "INSERT OR REPLACE INTO leases (resource, holder, expires_at, acquired_at)
             VALUES ('supervisor', ?1, '9999-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
            params![holder],
        )
        .unwrap();
}

/// A hook appending its input to `<file>`; with `gate`, it then waits for `<gate>` to exist while
/// ignoring TERM (so only the KILL after the grace ends it on a stop).
fn hook(file: &str, gate: Option<&str>) -> HookConfig {
    let cmd = match gate {
        Some(g) => {
            format!("trap '' TERM; cat >> {file}; while [ ! -f {g} ]; do sleep 0.01; done")
        }
        None => format!("cat >> {file}"),
    };
    HookConfig {
        command: Some(cmd),
        events: Some(vec!["message.general".to_string()]),
        timeout_seconds: 30,
        enabled: true,
    }
}

fn set(pairs: &[(&str, &HookConfig)]) -> BTreeMap<String, HookConfig> {
    pairs
        .iter()
        .map(|(n, c)| (n.to_string(), (*c).clone()))
        .collect()
}

/// Syncs until `done` holds, checking the retirement invariant after every pass.
fn drive(
    m: &mut HookManager,
    desired: &BTreeMap<String, HookConfig>,
    what: &str,
    done: impl Fn(&HookManager) -> bool,
) {
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        m.sync_desired(desired.clone(), Some(HOLDER), false);
        assert!(
            m.invariant_holds(),
            "retirement invariant broken while {what}"
        );
        if done(m) {
            return;
        }
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn state(m: &HookManager, name: &str) -> Option<SlotState> {
    m.slot_states().get(name).cloned()
}

fn running(name: &'static str) -> impl Fn(&HookManager) -> bool {
    move |m| state(m, name) == Some(SlotState::Running)
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while !cond() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn shutdown(mut m: HookManager) {
    m.request_stop_all(Some(Instant::now() + Duration::from_secs(3)));
    assert!(m.join_all(Instant::now() + Duration::from_secs(5)));
}

#[test]
fn changed_command_waits_for_the_old_worker_and_redelivers() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let v1 = hook("v1.jsonl", Some("never"));
    let v2 = hook("v2.jsonl", None);
    drive(&mut m, &set(&[("a", &v1)]), "start", |_| {
        hx.cursor("a").is_some()
    });
    let inc = hx.cursor("a").unwrap().incarnation;
    let ev = hx.post("general");
    wait_until("v1 running", || hx.lines("v1.jsonl").len() == 1);
    // The old worker is mid-run (TERM ignored): the replacement must not start yet.
    let desired = set(&[("a", &v2)]);
    m.sync_desired(desired.clone(), Some(HOLDER), false);
    assert_eq!(state(&m, "a"), Some(SlotState::Retiring));
    for _ in 0..20 {
        m.sync_desired(desired.clone(), Some(HOLDER), false);
        if state(&m, "a") == Some(SlotState::Running) {
            break;
        }
        assert_eq!(hx.spawn_count("a"), 1, "never two in flight");
        std::thread::sleep(Duration::from_millis(5));
    }
    drive(&mut m, &desired, "replacement", |_| {
        hx.lines("v2.jsonl").len() == 1
    });
    assert_eq!(hx.spawn_count("a"), 2);
    assert_eq!(
        hx.lines("v2.jsonl")[0]["seq"],
        ev,
        "redelivered under the new command"
    );
    assert_eq!(hx.cursor("a").unwrap().incarnation, inc, "cursor kept");
    assert!(m.sent_retires().is_empty());
    shutdown(m);
}

#[test]
fn remove_then_readd_before_quiescence_resumes_the_cursor() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let cfg = hook("a.jsonl", Some("never"));
    let with = set(&[("a", &cfg)]);
    drive(&mut m, &with, "start", |_| hx.cursor("a").is_some());
    let before = hx.cursor("a").unwrap();
    hx.post("general");
    wait_until("running", || hx.lines("a.jsonl").len() == 1);
    m.sync_desired(BTreeMap::new(), Some(HOLDER), false);
    assert_eq!(state(&m, "a"), Some(SlotState::Retiring));
    // Re-added while the old thread is still finishing.
    drive(&mut m, &with, "resume", |m| {
        state(m, "a") == Some(SlotState::Running) && hx.spawn_count("a") == 2
    });
    assert!(m.sent_retires().is_empty(), "no retire was issued");
    assert_eq!(hx.cursor("a").unwrap().incarnation, before.incarnation);
    shutdown(m);
}

fn gated_retires(m: &mut HookManager) -> Arc<Gate> {
    let gate = Arc::new(Gate::default());
    let g = Arc::clone(&gate);
    m.set_housekeeper_gate(Arc::new(move |req| {
        if matches!(req, HkRequest::Retire { .. }) {
            g.wait();
        }
    }));
    gate
}

#[test]
fn remove_quiesce_readd_before_the_ack_starts_from_now() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let gate = gated_retires(&mut m);
    let cfg = hook("a.jsonl", None);
    let with = set(&[("a", &cfg)]);
    drive(&mut m, &with, "start", |_| hx.cursor("a").is_some());
    let old = hx.cursor("a").unwrap();
    drive(&mut m, &BTreeMap::new(), "retire sent", |m| {
        m.outstanding_retire().is_some()
    });
    assert_eq!(
        m.outstanding_retire().unwrap(),
        vec![("a".to_string(), Some(old.incarnation.clone()))]
    );
    wait_until("housekeeper blocked", || {
        gate.blocked.load(Ordering::SeqCst) == 1
    });
    let later = hx.post("general");
    for _ in 0..20 {
        m.sync_desired(with.clone(), Some(HOLDER), false);
        assert!(m.invariant_holds());
        assert!(matches!(
            state(&m, "a"),
            Some(SlotState::AwaitingSweep { .. })
        ));
        assert_eq!(hx.spawn_count("a"), 1, "no start before the ack");
        std::thread::sleep(Duration::from_millis(5));
    }
    gate.release();
    drive(&mut m, &with, "restart", running("a"));
    wait_until("new cursor", || {
        hx.cursor("a")
            .is_some_and(|c| c.incarnation != old.incarnation)
    });
    assert_eq!(
        hx.cursor("a").unwrap().last_event_id,
        later,
        "starts from now"
    );
    shutdown(m);
}

#[test]
fn disable_and_enable_follow_the_same_rules() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let on = hook("a.jsonl", None);
    let mut cfg = Config::default();
    cfg.hooks.insert("a".into(), on.clone());
    let sync = |m: &mut HookManager, c: &Config| m.sync(c, Some(HOLDER), false);
    let end = Instant::now() + Duration::from_secs(10);
    while hx.cursor("a").is_none() {
        sync(&mut m, &cfg);
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    let old = hx.cursor("a").unwrap();
    let mut off = cfg.clone();
    off.hooks.get_mut("a").unwrap().enabled = false;
    while hx.cursor("a").is_some() {
        sync(&mut m, &off);
        assert!(m.invariant_holds());
        assert!(
            Instant::now() < end,
            "disabled hook's cursor was never retired"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // Re-enabled after quiescence: starts from now with a new incarnation.
    let now = hx.post("general");
    while !hx
        .cursor("a")
        .is_some_and(|c| c.incarnation != old.incarnation)
    {
        sync(&mut m, &cfg);
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(hx.cursor("a").unwrap().last_event_id, now);
    shutdown(m);
}

#[test]
fn adding_another_hook_while_a_retire_is_outstanding_never_touches_it() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let gate = gated_retires(&mut m);
    let (a, b, c) = (
        hook("a.jsonl", None),
        hook("b.jsonl", None),
        hook("c.jsonl", None),
    );
    drive(&mut m, &set(&[("a", &a), ("b", &b)]), "start a, b", |_| {
        hx.cursor("a").is_some() && hx.cursor("b").is_some()
    });
    hx.post("general");
    drive(&mut m, &set(&[("a", &a), ("b", &b)]), "advance", |_| {
        hx.lines("a.jsonl").len() == 1 && hx.lines("b.jsonl").len() == 1
    });
    // Remove A: its retire goes out and blocks in the housekeeper.
    let only_b = set(&[("b", &b)]);
    drive(&mut m, &only_b, "retire a", |m| {
        m.outstanding_retire().is_some()
    });
    wait_until("housekeeper blocked", || {
        gate.blocked.load(Ordering::SeqCst) == 1
    });
    // Meanwhile B keeps delivering and a new hook C starts and advances.
    let b_and_c = set(&[("b", &b), ("c", &c)]);
    drive(&mut m, &b_and_c, "c starts", |_| hx.cursor("c").is_some());
    let ev = hx.post("general");
    drive(&mut m, &b_and_c, "b and c advance", |_| {
        hx.cursor("b").unwrap().last_event_id == ev && hx.cursor("c").unwrap().last_event_id == ev
    });
    let (b_row, c_row) = (hx.cursor("b").unwrap(), hx.cursor("c").unwrap());
    gate.release();
    drive(&mut m, &b_and_c, "ack", |m| state(m, "a").is_none());
    assert!(hx.cursor("a").is_none());
    for (name, row) in [("b", &b_row), ("c", &c_row)] {
        let now = hx.cursor(name).unwrap();
        assert_eq!(now.incarnation, row.incarnation, "{name}");
        assert_eq!(now.last_event_id, ev, "{name}");
    }
    for sent in m.sent_retires() {
        assert!(sent.iter().all(|(n, _)| n == "a"), "{sent:?}");
    }
    shutdown(m);
    // A restarted supervisor resumes B and C from their cursors.
    let mut m = hx.manager();
    let next = hx.post("general");
    drive(&mut m, &b_and_c, "resume", |m| {
        m.inventory_done()
            && hx.cursor("b").unwrap().last_event_id == next
            && hx.cursor("c").unwrap().last_event_id == next
    });
    assert_eq!(hx.lines("b.jsonl").len(), 3);
    assert_eq!(hx.lines("c.jsonl").len(), 2);
    assert_eq!(hx.cursor("b").unwrap().incarnation, b_row.incarnation);
    assert!(m.sent_retires().is_empty());
    shutdown(m);
}

#[test]
fn a_failed_retire_is_reissued_and_only_ever_names_its_hook() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let (a, b, c) = (
        hook("a.jsonl", None),
        hook("b.jsonl", None),
        hook("c.jsonl", None),
    );
    let ab = set(&[("a", &a), ("b", &b)]);
    drive(&mut m, &ab, "start", |_| {
        hx.cursor("a").is_some() && hx.cursor("b").is_some()
    });
    let b_row = hx.cursor("b").unwrap();
    // A writer lock makes the retire fail (busy) until released.
    let lock = Connection::open(&hx.db).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let only_b = set(&[("b", &b)]);
    drive(&mut m, &only_b, "retire reissued", |m| {
        m.sent_retires().len() >= 2
    });
    // During the failed window: add C and re-add A.
    let abc = set(&[("a", &a), ("b", &b), ("c", &c)]);
    for _ in 0..20 {
        m.sync_desired(abc.clone(), Some(HOLDER), false);
        assert!(m.invariant_holds());
        assert!(matches!(
            state(&m, "a"),
            Some(SlotState::AwaitingSweep { .. })
        ));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(hx.spawn_count("a"), 1, "a waits for its own ack");
    lock.execute_batch("ROLLBACK;").unwrap();
    let ev = hx.post("general");
    drive(&mut m, &abc, "settled", |_| {
        hx.cursor("c").is_some_and(|r| r.last_event_id == ev)
            && hx.cursor("a").is_some_and(|r| r.last_event_id == ev)
            && hx.cursor("b").unwrap().last_event_id == ev
    });
    assert_eq!(hx.spawn_count("a"), 2);
    assert_eq!(hx.cursor("b").unwrap().incarnation, b_row.incarnation);
    for sent in m.sent_retires() {
        assert_eq!(
            sent.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["a"]
        );
    }
    shutdown(m);
}

#[test]
fn targets_coalesce_into_the_next_retire() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let gate = gated_retires(&mut m);
    let (a, d, b) = (
        hook("a.jsonl", None),
        hook("d.jsonl", None),
        hook("b.jsonl", None),
    );
    drive(
        &mut m,
        &set(&[("a", &a), ("d", &d), ("b", &b)]),
        "start",
        |_| ["a", "d", "b"].iter().all(|n| hx.cursor(n).is_some()),
    );
    drive(&mut m, &set(&[("d", &d), ("b", &b)]), "retire a", |m| {
        m.outstanding_retire().is_some()
    });
    let only_b = set(&[("b", &b)]);
    drive(&mut m, &only_b, "d pending", |m| {
        m.pending_targets().contains_key("d")
    });
    gate.release();
    drive(&mut m, &only_b, "both retired", |m| {
        state(m, "a").is_none() && state(m, "d").is_none()
    });
    let names: Vec<Vec<String>> = m
        .sent_retires()
        .iter()
        .map(|t| t.iter().map(|(n, _)| n.clone()).collect())
        .collect();
    assert_eq!(names, vec![vec!["a".to_string()], vec!["d".to_string()]]);
    assert!(hx.cursor("a").is_none() && hx.cursor("d").is_none());
    assert!(hx.cursor("b").is_some());
    shutdown(m);
}

#[test]
fn an_incarnation_mismatch_deletes_nothing_and_acks() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let gate = gated_retires(&mut m);
    let a = hook("a.jsonl", None);
    drive(&mut m, &set(&[("a", &a)]), "start", |_| {
        hx.cursor("a").is_some()
    });
    drive(&mut m, &BTreeMap::new(), "retire", |m| {
        m.outstanding_retire().is_some()
    });
    wait_until("blocked", || gate.blocked.load(Ordering::SeqCst) == 1);
    // Someone else recreates A's row with a new incarnation.
    hx.board()
        .conn()
        .execute(
            "UPDATE hook_cursors SET incarnation = 'recreated' WHERE hook = 'a'",
            [],
        )
        .unwrap();
    gate.release();
    drive(&mut m, &BTreeMap::new(), "acked", |m| {
        state(m, "a").is_none()
    });
    assert_eq!(hx.cursor("a").unwrap().incarnation, "recreated");
    shutdown(m);
}

#[test]
fn startup_inventory_retires_only_unconfigured_rows() {
    let hx = Harness::new();
    {
        let mut board = hx.board();
        for n in ["x", "b", "late"] {
            board.ensure_hook_cursor_guarded(n, None).unwrap();
        }
    }
    let late_row = hx.cursor("late").unwrap();
    let b = hook("b.jsonl", None);
    let late = hook("late.jsonl", None);
    let mut m = hx.manager();
    // First pass sends the inventory; the reply is processed on a later pass.
    m.sync_desired(set(&[("b", &b)]), Some(HOLDER), false);
    std::thread::sleep(Duration::from_millis(300));
    // `late` is added after the inventory read but before its reply is processed.
    let desired = set(&[("b", &b), ("late", &late)]);
    drive(&mut m, &desired, "inventory", |m| m.inventory_done());
    drive(&mut m, &desired, "x retired", |m| state(m, "x").is_none());
    assert!(hx.cursor("x").is_none());
    assert_eq!(hx.cursor("late").unwrap().incarnation, late_row.incarnation);
    let names: Vec<&str> = m
        .sent_retires()
        .iter()
        .flatten()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(names, ["x"]);
    shutdown(m);
}

#[test]
fn adding_a_hook_whose_stale_row_is_being_retired_waits_then_starts_from_now() {
    let hx = Harness::new();
    hx.board().ensure_hook_cursor_guarded("x", None).unwrap();
    let stale = hx.cursor("x").unwrap();
    let mut m = hx.manager();
    let gate = gated_retires(&mut m);
    drive(&mut m, &BTreeMap::new(), "x targeted", |m| {
        m.outstanding_retire().is_some()
    });
    let x = hook("x.jsonl", None);
    let with_x = set(&[("x", &x)]);
    for _ in 0..10 {
        m.sync_desired(with_x.clone(), Some(HOLDER), false);
        assert_eq!(hx.spawn_count("x"), 0);
        std::thread::sleep(Duration::from_millis(5));
    }
    let now = hx.post("general");
    gate.release();
    drive(&mut m, &with_x, "x starts", |_| {
        hx.cursor("x")
            .is_some_and(|c| c.incarnation != stale.incarnation)
    });
    assert_eq!(hx.cursor("x").unwrap().last_event_id, now);
    shutdown(m);
}

#[test]
fn lease_loss_refuses_cursor_writes_and_retires_then_a_new_supervisor_redelivers() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let a = hook("a.jsonl", Some("go"));
    let with = set(&[("a", &a)]);
    drive(&mut m, &with, "start", |_| hx.cursor("a").is_some());
    let row = hx.cursor("a").unwrap();
    let ev = hx.post("general");
    wait_until("running", || hx.lines("a.jsonl").len() == 1);
    set_lease(&hx.board(), "someone-else");
    std::fs::write(hx.path("go"), "").unwrap();
    // The success write is refused, so the worker exits; then the hook is removed.
    drive(&mut m, &with, "worker exited", |m| {
        state(m, "a") == Some(SlotState::Backoff)
    });
    drive(&mut m, &BTreeMap::new(), "retire refused", |m| {
        m.sent_retires().len() >= 2
    });
    assert_eq!(
        hx.cursor("a").unwrap(),
        row,
        "nothing written, nothing deleted"
    );
    shutdown(m);
    // The next supervisor (new holder) resumes and redelivers.
    set_lease(&hx.board(), HOLDER);
    let mut m = hx.manager();
    drive(&mut m, &with, "redelivered", |_| {
        hx.cursor("a").unwrap().last_event_id == ev
    });
    let got = hx.lines("a.jsonl");
    assert_eq!(got.len(), 2);
    assert_eq!(got[0]["seq"], got[1]["seq"]);
    shutdown(m);
}

#[test]
fn spawn_failures_and_panics_back_off_and_restart() {
    let hx = Harness::new();
    let mut m = hx.manager();
    hx.fail_next.lock().unwrap().insert("f".into(), 2);
    let f = hook("f.jsonl", None);
    drive(
        &mut m,
        &set(&[("f", &f)]),
        "f starts after failures",
        |_| hx.cursor("f").is_some(),
    );
    assert_eq!(hx.fail_next.lock().unwrap()["f"], 0);
    // A panicking worker backs off and is retried; once removed it is retired by name.
    hx.panic_names.lock().unwrap().insert("p".into());
    let p = hook("p.jsonl", None);
    let fp = set(&[("f", &f), ("p", &p)]);
    drive(&mut m, &fp, "p retried", |_| hx.spawn_count("p") >= 2);
    drive(&mut m, &set(&[("f", &f)]), "p retired", |m| {
        state(m, "p").is_none()
    });
    assert!(
        m.sent_retires()
            .iter()
            .flatten()
            .any(|t| t == &("p".to_string(), None))
    );
    assert_eq!(state(&m, "f"), Some(SlotState::Running));
    shutdown(m);
}

#[test]
fn nothing_happens_without_a_lease_or_while_fenced() {
    let hx = Harness::new();
    let mut m = hx.manager();
    let a = hook("a.jsonl", None);
    m.sync_desired(set(&[("a", &a)]), None, false);
    m.sync_desired(set(&[("a", &a)]), Some(HOLDER), true);
    assert!(m.slot_states().is_empty());
    assert_eq!(hx.spawn_count("a"), 0);
    shutdown(m);
}

#[test]
fn shutdown_while_workers_are_opening_joins_every_thread() {
    let hx = Harness::new();
    // A rollback-journal DB held EXCLUSIVE: no hook connection can open.
    let locked = hx.path("locked.db");
    let holder = Connection::open(&locked).unwrap();
    holder
        .execute_batch("CREATE TABLE t (x); BEGIN EXCLUSIVE; INSERT INTO t VALUES (1);")
        .unwrap();
    let timing = HookTiming::fast();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let log: HookLog = Arc::new(|_| {});
    let spawner = ThreadSpawner {
        repo_root: hx.root().to_path_buf(),
        db_path: locked.clone(),
        fenced: Arc::new(AtomicBool::new(false)),
        timing: timing.clone(),
        clock: Arc::clone(&clock),
        log: Arc::clone(&log),
    };
    let mut m = HookManager::with_parts(locked, log, timing, clock, Box::new(spawner));
    let a = hook("a.jsonl", None);
    m.sync_desired(set(&[("a", &a), ("b", &a)]), Some(HOLDER), false);
    std::thread::sleep(Duration::from_millis(200));
    let start = Instant::now();
    m.request_stop_all(Some(Instant::now() + Duration::from_secs(15)));
    assert!(m.join_all(Instant::now() + Duration::from_secs(15)));
    // Far below the 15 s hard deadline the broken path would wait out.
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    assert!(!holder.is_autocommit());
}
