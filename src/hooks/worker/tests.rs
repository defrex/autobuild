use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::Utc;
use rusqlite::{Connection, params};
use serde_json::Value;
use tempfile::TempDir;

use super::*;
use crate::board::Board;
use crate::hooks::{MockClock, SystemClock};

const HOLDER: &str = "test-holder";

struct Harness {
    dir: TempDir,
    db: PathBuf,
    fenced: Arc<AtomicBool>,
    logs: Arc<Mutex<Vec<String>>>,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let db = crate::config::board_db_path(dir.path());
        let board = Board::open_and_init(&db).unwrap();
        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES ('supervisor', ?1, '9999-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
                params![HOLDER],
            )
            .unwrap();
        Self {
            dir,
            db,
            fenced: Arc::new(AtomicBool::new(false)),
            logs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn board(&self) -> Board {
        Board::open(&self.db).unwrap()
    }

    /// Posts a message and returns the id of *its* journal row (not the journal head, which a
    /// worker may already have moved past with a notice of its own).
    fn post(&self, channel: &str, body: &str) -> i64 {
        let mut board = self.board();
        let msg = board
            .post_message(channel, None, "user", body, &[])
            .unwrap();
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

    fn spawn(
        &self,
        name: &str,
        cfg: HookConfig,
        timing: HookTiming,
        clock: Arc<dyn Clock>,
    ) -> (StopToken, JoinHandle<WorkerExit>) {
        let stop = StopToken::new();
        let logs = Arc::clone(&self.logs);
        let p = WorkerParams {
            child: None,
            name: name.to_string(),
            cfg,
            repo_root: self.root().to_path_buf(),
            db_path: self.db.clone(),
            holder: HOLDER.to_string(),
            fenced: Arc::clone(&self.fenced),
            stop: stop.clone(),
            timing,
            clock,
            log: Arc::new(move |l| logs.lock().unwrap().push(l)),
        };
        let h = thread::spawn(move || run_worker(p));
        (stop, h)
    }

    fn cursor(&self, name: &str) -> Option<HookCursor> {
        self.board().get_hook_cursor(name).unwrap()
    }

    fn escalation_notices(&self, hook: &str) -> Vec<String> {
        let conn = Connection::open(&self.db).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT body FROM messages WHERE channel_id = 'escalations' AND author = 'system'
                 AND body LIKE ?1 ORDER BY id",
            )
            .unwrap();
        stmt.query_map(params![format!("Hook `{hook}` %")], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

fn hook(cmd: &str, events: Option<&[&str]>) -> HookConfig {
    HookConfig {
        command: Some(cmd.to_string()),
        events: events.map(|e| e.iter().map(|s| s.to_string()).collect()),
        timeout_seconds: 10,
        enabled: true,
    }
}

fn wait_until(what: &str, max: Duration, cond: impl Fn() -> bool) {
    let end = Instant::now() + max;
    while !cond() {
        assert!(Instant::now() < end, "timed out waiting for: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn line_count(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .count()
}

fn stop_and_join(stop: &StopToken, h: JoinHandle<WorkerExit>) -> WorkerExit {
    stop.request_stop(Some(Instant::now() + Duration::from_secs(2)));
    let start = Instant::now();
    while !h.is_finished() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "worker did not stop"
        );
        thread::sleep(Duration::from_millis(5));
    }
    h.join().unwrap()
}

fn system() -> Arc<dyn Clock> {
    Arc::new(SystemClock)
}

#[test]
fn delivers_in_order_and_filtered_rows_advance_without_a_spawn() {
    let hx = Harness::new();
    let cfg = hook(
        "cat >> got.jsonl; echo x >> spawns",
        Some(&["message.escalations"]),
    );
    let (stop, h) = hx.spawn("h", cfg, HookTiming::fast(), system());
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    hx.post("general", "skip 1");
    let a = hx.post("escalations", "a");
    hx.post("general", "skip 2");
    let b = hx.post("escalations", "b");
    let tail = hx.post("intake", "skip 3");
    wait_until("both delivered", Duration::from_secs(10), || {
        line_count(&hx.path("got.jsonl")) == 2
    });
    wait_until("filtered tail advanced", Duration::from_secs(5), || {
        hx.cursor("h").unwrap().last_event_id == tail
    });
    let got = lines(&hx.path("got.jsonl"));
    assert_eq!(got[0]["seq"], a);
    assert_eq!(got[1]["seq"], b);
    assert_eq!(got[0]["event"], "message.escalations");
    assert_eq!(got[0]["data"]["body"], "a");
    assert_eq!(got[0]["repo_root"], hx.root().display().to_string());
    assert_eq!(
        line_count(&hx.path("spawns")),
        2,
        "filtered rows never spawn"
    );
    let c = hx.cursor("h").unwrap();
    assert_eq!(c.delivered, 2);
    let exit = stop_and_join(&stop, h);
    assert_eq!(exit.reason, ExitReason::Stopped);
    assert_eq!(exit.incarnation, Some(c.incarnation));
}

#[test]
fn starts_from_now() {
    let hx = Harness::new();
    hx.post("escalations", "before the hook existed");
    let (stop, h) = hx.spawn(
        "h",
        hook("cat >> got.jsonl", Some(&["*"])),
        HookTiming::fast(),
        system(),
    );
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    let after = hx.post("escalations", "after");
    wait_until("delivered", Duration::from_secs(5), || {
        line_count(&hx.path("got.jsonl")) == 1
    });
    assert_eq!(lines(&hx.path("got.jsonl"))[0]["seq"], after);
    stop_and_join(&stop, h);
}

#[test]
fn failures_retry_the_same_event_with_growing_delays_then_recover() {
    let hx = Harness::new();
    std::fs::write(hx.path("fail"), "").unwrap();
    let cfg = hook(
        "date +%s%N >> attempts; if [ -f fail ]; then echo nope >&2; exit 1; fi; cat >> got.jsonl",
        Some(&["message.general"]),
    );
    let timing = HookTiming {
        retry_base: Duration::from_millis(40),
        ..HookTiming::fast()
    };
    let (stop, h) = hx.spawn("h", cfg, timing, system());
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    let start_cursor = hx.cursor("h").unwrap().last_event_id;
    let a = hx.post("general", "a");
    let b = hx.post("general", "b");
    wait_until("4 attempts", Duration::from_secs(10), || {
        line_count(&hx.path("attempts")) >= 4
    });
    let c = hx.cursor("h").unwrap();
    assert_eq!(
        c.last_event_id, start_cursor,
        "never skips the failing event"
    );
    assert!(c.attempts >= 3);
    assert!(c.failing_since.is_some() && c.next_attempt_at.is_some());
    assert!(c.last_error.as_deref().unwrap().contains("nope"), "{c:?}");
    let ts: Vec<i64> = std::fs::read_to_string(hx.path("attempts"))
        .unwrap()
        .lines()
        .take(4)
        .map(|l| l.parse().unwrap())
        .collect();
    let gaps: Vec<i64> = ts.windows(2).map(|w| (w[1] - w[0]) / 1_000_000).collect();
    for (i, min) in [40, 80, 160].iter().enumerate() {
        assert!(
            gaps[i] >= *min,
            "gap {i} = {}ms < {min}ms ({gaps:?})",
            gaps[i]
        );
    }
    assert_eq!(line_count(&hx.path("got.jsonl")), 0);
    std::fs::remove_file(hx.path("fail")).unwrap();
    wait_until("recovered", Duration::from_secs(10), || {
        line_count(&hx.path("got.jsonl")) == 2
    });
    let got = lines(&hx.path("got.jsonl"));
    assert_eq!(
        (got[0]["seq"].clone(), got[1]["seq"].clone()),
        (a.into(), b.into())
    );
    wait_until("cursor at b", Duration::from_secs(5), || {
        hx.cursor("h").unwrap().last_event_id == b
    });
    let c = hx.cursor("h").unwrap();
    assert_eq!(c.attempts, 0);
    assert!(c.failing_since.is_none());
    assert!(hx.escalation_notices("h").is_empty(), "never reported");
    stop_and_join(&stop, h);
}

#[test]
fn one_failure_and_one_recovery_notice_per_episode_across_a_restart() {
    let hx = Harness::new();
    std::fs::write(hx.path("fail"), "").unwrap();
    let cfg = hook(
        "if [ -f fail ]; then exit 1; fi; cat >> got.jsonl",
        Some(&["message.general"]),
    );
    let timing = HookTiming {
        notice_after: Duration::from_millis(150),
        notice_min_attempts: 3,
        retry_base: Duration::from_millis(10),
        retry_max: Duration::from_millis(40),
        ..HookTiming::fast()
    };
    let (stop, h) = hx.spawn("h", cfg.clone(), timing.clone(), system());
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    hx.post("general", "a");
    wait_until("failure notice", Duration::from_secs(10), || {
        hx.escalation_notices("h").len() == 1
    });
    let wake_reason: String = hx
        .board()
        .conn()
        .query_row(
            "SELECT reason FROM wakes WHERE target = 'director' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(wake_reason, "hook_failing");
    // Simulated restart mid-episode.
    stop_and_join(&stop, h);
    let attempts_before = hx.cursor("h").unwrap().attempts;
    let (stop, h) = hx.spawn("h", cfg, timing, system());
    wait_until("more attempts", Duration::from_secs(10), || {
        hx.cursor("h").unwrap().attempts > attempts_before + 3
    });
    assert_eq!(
        hx.escalation_notices("h").len(),
        1,
        "not re-reported after restart"
    );
    let wakes_before: i64 = hx
        .board()
        .conn()
        .query_row("SELECT COUNT(*) FROM wakes", [], |r| r.get(0))
        .unwrap();
    std::fs::remove_file(hx.path("fail")).unwrap();
    wait_until("recovery notice", Duration::from_secs(10), || {
        hx.escalation_notices("h").len() == 2
    });
    let notices = hx.escalation_notices("h");
    assert!(notices[0].contains("has been failing"), "{notices:?}");
    assert!(notices[1].contains("recovered"), "{notices:?}");
    let wakes_after: i64 = hx
        .board()
        .conn()
        .query_row("SELECT COUNT(*) FROM wakes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        wakes_after, wakes_before,
        "the recovery notice wakes no one"
    );
    thread::sleep(Duration::from_millis(100));
    assert_eq!(hx.escalation_notices("h").len(), 2);
    stop_and_join(&stop, h);
}

/// A persisted failing row: `attempts`, `failing_since = now - since_ago`,
/// `next_attempt_at = now + next_in`.
fn persist_failing(hx: &Harness, name: &str, attempts: i64, failing_since: &str, next: &str) {
    let mut board = hx.board();
    board.ensure_hook_cursor_guarded(name, None).unwrap();
    board
        .conn()
        .execute(
            "UPDATE hook_cursors SET attempts = ?2, failing_since = ?3, next_attempt_at = ?4,
                 last_error = 'exit 1', last_attempt_at = ?3
             WHERE hook = ?1",
            params![name, attempts, failing_since, next],
        )
        .unwrap();
}

fn cursor_with(failing_since: Option<&str>, next: Option<&str>, attempts: i64) -> HookCursor {
    HookCursor {
        hook: "h".into(),
        incarnation: "i".into(),
        last_event_id: 0,
        delivered: 0,
        last_success_at: None,
        last_attempt_at: None,
        next_attempt_at: next.map(str::to_string),
        failing_since: failing_since.map(str::to_string),
        attempts,
        last_error: None,
        failure_reported: false,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

#[test]
fn rehydration_clamps_persisted_utc_timing() {
    let clock = MockClock::new();
    let timing = HookTiming::default();
    let now_u = clock.now_utc();
    let now_i = clock.now_instant();
    let at = |d: chrono::Duration| (now_u + d).to_rfc3339();
    // Not failing: nothing to rehydrate.
    assert!(rehydrate(&cursor_with(None, None, 0), &clock, &timing).is_none());
    // The normal case.
    let ep = rehydrate(
        &cursor_with(
            Some(&at(-chrono::Duration::minutes(2))),
            Some(&at(chrono::Duration::seconds(40))),
            4,
        ),
        &clock,
        &timing,
    )
    .unwrap();
    assert_eq!(ep.retry_at, now_i + Duration::from_secs(40));
    assert_eq!(
        now_i.saturating_duration_since(ep.episode_start),
        Duration::from_secs(120)
    );
    assert_eq!(ep.attempts, 4);
    // next_attempt_at in the past: retry now.
    let ep = rehydrate(
        &cursor_with(
            Some(&at(-chrono::Duration::minutes(2))),
            Some(&at(-chrono::Duration::seconds(5))),
            4,
        ),
        &clock,
        &timing,
    )
    .unwrap();
    assert_eq!(ep.retry_at, now_i);
    // Skew: 2 h ahead is clamped to the 300 s maximum backoff.
    let ep = rehydrate(
        &cursor_with(
            Some(&at(-chrono::Duration::minutes(2))),
            Some(&at(chrono::Duration::hours(2))),
            4,
        ),
        &clock,
        &timing,
    )
    .unwrap();
    assert_eq!(ep.retry_at, now_i + Duration::from_secs(300));
    // failing_since in the future: the episode restarts at 0.
    let ep = rehydrate(
        &cursor_with(Some(&at(chrono::Duration::hours(1))), None, 4),
        &clock,
        &timing,
    )
    .unwrap();
    assert_eq!(ep.episode_start, now_i);
    assert_eq!(ep.retry_at, now_i);
    // Unparsable: retry now, episode restarts.
    let ep = rehydrate(
        &cursor_with(Some("garbage"), Some("junk"), 4),
        &clock,
        &timing,
    )
    .unwrap();
    assert_eq!((ep.episode_start, ep.retry_at), (now_i, now_i));
}

#[test]
fn retry_delays_double_and_cap() {
    let t = HookTiming::default();
    let d: Vec<u64> = (1..=11).map(|a| retry_delay(a, &t).as_secs()).collect();
    assert_eq!(d, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
    assert_eq!(retry_delay(1_000, &t).as_secs(), 300);
}

fn mock_timing() -> HookTiming {
    HookTiming {
        retry_base: Duration::from_secs(1),
        retry_max: Duration::from_secs(300),
        notice_after: Duration::from_secs(300),
        notice_min_attempts: 3,
        wait_slice: Duration::from_millis(1),
        ..HookTiming::fast()
    }
}

/// Waits until a worker that is failing on its head event has caught up with the mock clock.
///
/// Precondition: the worker is in its backoff loop (it parks in `StopToken::wait` between
/// retries) and nothing else holds the board's writer lock. Elsewhere one park can be many
/// `wait` calls (`wait_real`, DB backoff), so the count proves nothing.
///
/// Call it after changing the clock. The first park counted after the snapshot may belong to an
/// iteration that read the old time; the second follows a whole iteration that read the new time
/// and finished everything then due (notice write, retry spawn, failure record) before parking.
fn settle(stop: &StopToken) {
    let c0 = stop.wait_calls();
    let end = Instant::now() + Duration::from_secs(5);
    while stop.wait_calls() < c0 + 2 {
        assert!(Instant::now() < end, "timed out waiting for: worker parked");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Waits until a resumed worker has rehydrated its persisted failing cursor: `rehydrate` is the
/// worker's first `now_utc` read, so a read beyond `seen` (sampled before the spawn) means it ran.
/// Only for a cursor with `failing_since` set; otherwise `rehydrate` returns before reading.
fn rehydrated(clock: &MockClock, seen: usize) {
    wait_until("worker rehydrated", Duration::from_secs(5), || {
        clock.utc_reads() > seen
    });
}

/// Advances the mock clock and waits for the worker to act on it (see [`settle`]).
fn advance(clock: &MockClock, stop: &StopToken, d: Duration) {
    clock.advance(d);
    settle(stop);
}

#[test]
fn restart_during_backoff_resumes_the_persisted_timing() {
    let hx = Harness::new();
    let clock = Arc::new(MockClock::new());
    let now = clock.now_utc();
    persist_failing(
        &hx,
        "h",
        4,
        &(now - chrono::Duration::minutes(2)).to_rfc3339(),
        &(now + chrono::Duration::seconds(40)).to_rfc3339(),
    );
    hx.post("general", "head");
    let cfg = hook("echo x >> spawns; exit 1", Some(&["message.general"]));
    let seen = clock.utc_reads();
    let (stop, h) = hx.spawn("h", cfg, mock_timing(), clock.clone());
    // Every clock change below must come after rehydration, or it would be read as persisted
    // history (a jump before it makes the episode 1 h old and due now).
    rehydrated(&clock, seen);
    settle(&stop);
    advance(&clock, &stop, Duration::from_secs(39));
    // A wall-clock jump after rehydration does not move the retry (monotonic only).
    clock.jump_utc(chrono::Duration::hours(1));
    settle(&stop);
    assert_eq!(line_count(&hx.path("spawns")), 0, "no spawn before 40 s");
    clock.advance(Duration::from_secs(1));
    wait_until("spawn at 40 s", Duration::from_secs(5), || {
        line_count(&hx.path("spawns")) == 1
    });
    wait_until("attempt recorded", Duration::from_secs(5), || {
        hx.cursor("h").unwrap().attempts == 5
    });
    // Episode is now 2:40. Walk to 4:59: retries happen at 56, 88 and 152 s (the next is at
    // 280 s), no notice yet.
    for _ in 0..139 {
        advance(&clock, &stop, Duration::from_secs(1));
    }
    assert_eq!(hx.cursor("h").unwrap().attempts, 8);
    assert!(
        hx.escalation_notices("h").is_empty(),
        "no notice before 5 min"
    );
    clock.advance(Duration::from_secs(1));
    wait_until("notice at 5 min", Duration::from_secs(5), || {
        hx.escalation_notices("h").len() == 1
    });
    advance(&clock, &stop, Duration::from_secs(600));
    assert_eq!(hx.escalation_notices("h").len(), 1, "only once");
    stop_and_join(&stop, h);
}

#[test]
fn restart_with_a_future_failing_since_restarts_the_episode() {
    let hx = Harness::new();
    let clock = Arc::new(MockClock::new());
    let now = clock.now_utc();
    persist_failing(
        &hx,
        "h",
        4,
        &(now + chrono::Duration::hours(1)).to_rfc3339(),
        &(now - chrono::Duration::seconds(1)).to_rfc3339(),
    );
    hx.post("general", "head");
    let cfg = hook("echo x >> spawns; exit 1", Some(&["message.general"]));
    let (stop, h) = hx.spawn("h", cfg, mock_timing(), clock.clone());
    wait_until("immediate retry", Duration::from_secs(5), || {
        line_count(&hx.path("spawns")) == 1
    });
    settle(&stop);
    for _ in 0..299 {
        advance(&clock, &stop, Duration::from_secs(1));
    }
    assert!(hx.escalation_notices("h").is_empty(), "no early notice");
    clock.advance(Duration::from_secs(1));
    wait_until("notice", Duration::from_secs(5), || {
        hx.escalation_notices("h").len() == 1
    });
    stop_and_join(&stop, h);
}

#[test]
fn self_generated_notices_reach_other_hooks_and_queue_behind_the_head_event() {
    let hx = Harness::new();
    std::fs::write(hx.path("fail-a"), "").unwrap();
    let timing = HookTiming {
        notice_after: Duration::from_millis(100),
        notice_min_attempts: 3,
        retry_base: Duration::from_millis(10),
        retry_max: Duration::from_millis(40),
        ..HookTiming::fast()
    };
    let a = hook(
        "if [ -f fail-a ]; then exit 1; fi; cat >> a.jsonl",
        Some(&["message.general", "message.escalations"]),
    );
    let b = hook("cat >> b.jsonl", None); // default filter
    let (sa, ha) = hx.spawn("a", a, timing.clone(), system());
    let (sb, hb) = hx.spawn("b", b, timing, system());
    wait_until("cursors", Duration::from_secs(5), || {
        hx.cursor("a").is_some() && hx.cursor("b").is_some()
    });
    let head = hx.post("general", "head");
    wait_until("failure notice", Duration::from_secs(10), || {
        hx.escalation_notices("a").len() == 1
    });
    std::fs::remove_file(hx.path("fail-a")).unwrap();
    wait_until("recovery notice", Duration::from_secs(10), || {
        hx.escalation_notices("a").len() == 2
    });
    wait_until("b got both notices", Duration::from_secs(10), || {
        line_count(&hx.path("b.jsonl")) == 2
    });
    let got_b = lines(&hx.path("b.jsonl"));
    for env in &got_b {
        assert_eq!(env["event"], "message.escalations");
        assert_eq!(env["data"]["author"], "system");
    }
    // `a` delivers its head event first, then its own two notices; nothing more is reported.
    wait_until("a delivered 3", Duration::from_secs(10), || {
        line_count(&hx.path("a.jsonl")) == 3
    });
    let got_a = lines(&hx.path("a.jsonl"));
    assert_eq!(got_a[0]["seq"], head);
    assert_eq!(got_a[1]["event"], "message.escalations");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(hx.escalation_notices("a").len(), 2);
    stop_and_join(&sa, ha);
    stop_and_join(&sb, hb);
}

/// Holds `BEGIN IMMEDIATE` (blocks writers under WAL, never readers).
fn hold_writer(db: &Path) -> Connection {
    let c = Connection::open(db).unwrap();
    c.execute_batch("BEGIN IMMEDIATE;").unwrap();
    c
}

#[test]
fn contention_retries_the_cursor_write_without_loss_or_duplicates() {
    let hx = Harness::new();
    let cfg = hook(
        "cat >> got.jsonl; echo x >> spawns; while [ ! -f go ]; do sleep 0.01; done",
        Some(&["message.general"]),
    );
    let (stop, h) = hx.spawn("h", cfg, HookTiming::fast(), system());
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    let ev = hx.post("general", "x");
    wait_until("running", Duration::from_secs(5), || {
        line_count(&hx.path("spawns")) == 1
    });
    let lock = hold_writer(&hx.db);
    std::fs::write(hx.path("go"), "").unwrap();
    // The success write is busy for a while; reads still work (WAL).
    thread::sleep(Duration::from_millis(600));
    assert!(!hx.board().list_events_after(0, 10).unwrap().is_empty());
    assert!(hx.cursor("h").unwrap().last_event_id < ev);
    lock.execute_batch("ROLLBACK;").unwrap();
    wait_until("advanced", Duration::from_secs(5), || {
        hx.cursor("h").unwrap().last_event_id == ev
    });
    thread::sleep(Duration::from_millis(100));
    assert_eq!(line_count(&hx.path("spawns")), 1, "no duplicate spawn");
    assert_eq!(hx.cursor("h").unwrap().delivered, 1);
    stop_and_join(&stop, h);
}

#[test]
fn shutdown_during_a_db_wait_finishes_before_the_deadline_and_redelivers() {
    let hx = Harness::new();
    let cfg = hook(
        "cat >> got.jsonl; while [ ! -f go ]; do sleep 0.01; done",
        Some(&["message.general"]),
    );
    let (stop, h) = hx.spawn("h", cfg.clone(), HookTiming::fast(), system());
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    let ev = hx.post("general", "x");
    wait_until("running", Duration::from_secs(5), || {
        line_count(&hx.path("got.jsonl")) == 1
    });
    let lock = hold_writer(&hx.db);
    std::fs::write(hx.path("go"), "").unwrap();
    thread::sleep(Duration::from_millis(300)); // now waiting on the cursor write
    let deadline = Instant::now() + Duration::from_secs(1);
    stop.request_stop(Some(deadline));
    while !h.is_finished() {
        assert!(Instant::now() < deadline, "worker missed the hard deadline");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(h.join().unwrap().reason, ExitReason::Stopped);
    lock.execute_batch("ROLLBACK;").unwrap();
    assert!(hx.cursor("h").unwrap().last_event_id < ev);
    // Restart: the event is redelivered.
    let (stop, h) = hx.spawn("h", cfg, HookTiming::fast(), system());
    wait_until("redelivered", Duration::from_secs(5), || {
        hx.cursor("h").unwrap().last_event_id == ev
    });
    let got = lines(&hx.path("got.jsonl"));
    assert_eq!(got.len(), 2);
    assert_eq!(got[0]["seq"], got[1]["seq"]);
    stop_and_join(&stop, h);
}

#[test]
fn shutdown_during_open_finishes_promptly_without_delivering() {
    let hx = Harness::new();
    // A rollback-journal DB held EXCLUSIVE: the worker's open cannot complete.
    let scratch = hx.path("locked.db");
    let holder = Connection::open(&scratch).unwrap();
    holder
        .execute_batch("CREATE TABLE t (x); BEGIN EXCLUSIVE; INSERT INTO t VALUES (1);")
        .unwrap();
    let stop = StopToken::new();
    let p = WorkerParams {
        child: None,
        name: "h".into(),
        cfg: hook("echo x >> spawns", Some(&["*"])),
        repo_root: hx.root().to_path_buf(),
        db_path: scratch,
        holder: HOLDER.into(),
        fenced: Arc::clone(&hx.fenced),
        stop: stop.clone(),
        timing: HookTiming::fast(),
        clock: system(),
        log: Arc::new(|_| {}),
    };
    let h = thread::spawn(move || run_worker(p));
    wait_until("busy", Duration::from_secs(5), || stop.busy_calls() >= 1);
    let start = Instant::now();
    stop.request_stop(None);
    while !h.is_finished() {
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "open ignored the stop"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let exit = h.join().unwrap();
    assert_eq!(
        exit,
        WorkerExit {
            incarnation: None,
            reason: ExitReason::Stopped
        }
    );
    assert!(!hx.path("spawns").exists());
    assert!(!holder.is_autocommit());
}

#[test]
fn a_cursor_retired_under_the_worker_stops_delivery() {
    let hx = Harness::new();
    let cfg = hook(
        "cat >> got.jsonl; while [ ! -f go ]; do sleep 0.01; done",
        Some(&["message.general"]),
    );
    let (_stop, h) = hx.spawn("h", cfg, HookTiming::fast(), system());
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    hx.post("general", "x");
    wait_until("running", Duration::from_secs(5), || {
        line_count(&hx.path("got.jsonl")) == 1
    });
    hx.board()
        .conn()
        .execute("DELETE FROM hook_cursors WHERE hook = 'h'", [])
        .unwrap();
    std::fs::write(hx.path("go"), "").unwrap();
    wait_until("exited", Duration::from_secs(5), || h.is_finished());
    assert_eq!(h.join().unwrap().reason, ExitReason::CursorGone);
    hx.post("general", "y");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(line_count(&hx.path("got.jsonl")), 1, "no further delivery");
    assert!(hx.cursor("h").is_none());
}

#[test]
fn fencing_stops_the_worker() {
    let hx = Harness::new();
    let (_stop, h) = hx.spawn(
        "h",
        hook("cat >> got.jsonl", Some(&["*"])),
        HookTiming::fast(),
        system(),
    );
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    hx.fenced.store(true, std::sync::atomic::Ordering::SeqCst);
    wait_until("exited", Duration::from_secs(2), || h.is_finished());
    assert_eq!(h.join().unwrap().reason, ExitReason::Fenced);
    let _ = Utc::now();
}

/// Alive = exists and is not a zombie.
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks existence.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rfind(')')
            .and_then(|i| stat[i + 1..].split_whitespace().next())
            != Some("Z")
    })
}

/// SIGKILLs the recorded process groups when dropped, so a failed assertion leaks nothing.
struct KillGroupOnDrop(i32);

impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        // SAFETY: plain kill(2) on a recorded test process group.
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}

fn read_pid(path: &Path) -> i32 {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn fencing_mid_run_kills_the_command_and_a_restart_redelivers() {
    let hx = Harness::new();
    std::fs::write(hx.path("slow"), "").unwrap();
    // The first run (while `slow` exists) blocks with a grandchild in its group; a redelivery
    // succeeds at once.
    let cfg = hook(
        "cat >> got.jsonl; if [ -f slow ]; then rm slow; echo $$ > leader; \
         sleep 1000 & echo $! > gc; touch running; sleep 1000; fi",
        Some(&["message.general"]),
    );
    let (stop, h) = hx.spawn("h", cfg.clone(), HookTiming::fast(), system());
    wait_until("cursor", Duration::from_secs(5), || {
        hx.cursor("h").is_some()
    });
    let before = hx.cursor("h").unwrap();
    let ev = hx.post("general", "x");
    wait_until("command in flight", Duration::from_secs(5), || {
        hx.path("running").exists()
    });
    let leader = read_pid(&hx.path("leader"));
    let gc = read_pid(&hx.path("gc"));
    // The hook runs in its own group led by `leader`; the grandchild stays in it.
    let _guard = KillGroupOnDrop(leader);
    assert!(alive(leader) && alive(gc));

    // Fence only: nobody requests the stop token.
    let start = Instant::now();
    hx.fenced.store(true, std::sync::atomic::Ordering::SeqCst);
    let bound = HookTiming::fast().term_grace + Duration::from_millis(1500);
    while !h.is_finished() {
        assert!(
            start.elapsed() < bound,
            "fenced worker kept running its command"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(h.join().unwrap().reason, ExitReason::Fenced);
    assert!(!stop.is_set(), "the fence alone ended the run");
    assert!(!alive(leader), "leader {leader} survived the fence");
    wait_until("grandchild killed", Duration::from_secs(1), || !alive(gc));

    // Neither success nor failure was recorded: the cursor did not move.
    let c = hx.cursor("h").unwrap();
    assert_eq!(c.last_event_id, before.last_event_id);
    assert!(c.last_event_id < ev);
    assert_eq!(c.delivered, 0);
    assert_eq!(c.attempts, 0);
    assert!(c.failing_since.is_none());

    // The successor supervisor's worker redelivers the same event.
    hx.fenced.store(false, std::sync::atomic::Ordering::SeqCst);
    let (stop, h) = hx.spawn("h", cfg, HookTiming::fast(), system());
    wait_until("redelivered", Duration::from_secs(10), || {
        hx.cursor("h").unwrap().last_event_id == ev
    });
    let got = lines(&hx.path("got.jsonl"));
    assert_eq!(got.len(), 2);
    assert_eq!(got[0]["seq"], ev);
    assert_eq!(got[1]["seq"], ev);
    assert_eq!(stop_and_join(&stop, h).reason, ExitReason::Stopped);
}
