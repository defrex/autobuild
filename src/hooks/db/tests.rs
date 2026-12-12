use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use rusqlite::config::DbConfig;
use tempfile::TempDir;

use super::*;
use crate::board::{OpenStep, enable_wal_with_retry};

/// Far below the 30 s slice these tests use: a wait that ends within it was ended by the stop or
/// deadline, not the slice.
const PROMPT: Duration = Duration::from_secs(5);

/// A fresh rollback-journal (non-WAL) DB with one table.
fn scratch_db(dir: &Path) -> PathBuf {
    let path = dir.join("scratch.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE t (x INTEGER);").unwrap();
    path
}

/// Holds `BEGIN EXCLUSIVE` + a write on a rollback-journal DB: other connections cannot even
/// take a shared lock, so `hook_open`'s `journal_mode` query is busy.
fn hold_exclusive(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("BEGIN EXCLUSIVE; INSERT INTO t VALUES (1);")
        .unwrap();
    conn
}

fn wait_for(cond: impl Fn() -> bool, max: Duration) {
    let end = Instant::now() + max;
    while !cond() {
        assert!(Instant::now() < end, "condition not reached in {max:?}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Joins `handle`, asserting it finishes within `max` of now.
fn join_within<T>(handle: thread::JoinHandle<T>, max: Duration) -> T {
    let start = Instant::now();
    while !handle.is_finished() {
        assert!(
            start.elapsed() < max,
            "thread did not finish within {max:?}"
        );
        thread::sleep(Duration::from_millis(1));
    }
    handle.join().unwrap()
}

#[test]
fn cancel_while_opening_returns_promptly_with_the_lock_still_held() {
    let dir = TempDir::new().unwrap();
    let path = scratch_db(dir.path());
    let holder = hold_exclusive(&path);
    let stop = StopToken::new();
    let handle = {
        let (path, stop) = (path.clone(), stop.clone());
        // A long slice: only the stop can end the wait.
        thread::spawn(move || {
            hook_open_with(&path, &stop, Duration::from_secs(30), None).map(|_| ())
        })
    };
    wait_for(|| stop.busy_calls() >= 1, Duration::from_secs(5));
    stop.request_stop(None);
    let res = join_within(handle, PROMPT);
    assert!(matches!(res, Err(HookDbError::Stopped)), "{res:?}");
    assert!(
        !holder.is_autocommit(),
        "the lock was still held when the open returned"
    );
    let calls = stop.busy_calls();
    assert!(calls >= 1, "busy handler calls: {calls}");
}

#[test]
fn deadline_while_opening_without_a_stop() {
    let dir = TempDir::new().unwrap();
    let path = scratch_db(dir.path());
    let _holder = hold_exclusive(&path);
    let stop = StopToken::new();
    let deadline = Instant::now() + Duration::from_millis(300);
    stop.set_hard_deadline(deadline);
    let res = hook_open_with(&path, &stop, Duration::from_secs(30), None).map(|_| ());
    assert!(
        Instant::now() <= deadline + PROMPT,
        "returned {:?} after the deadline",
        Instant::now() - deadline
    );
    assert!(matches!(res, Err(HookDbError::Busy)), "{res:?}");
}

#[test]
fn retry_budget_bounds_attempts_and_honours_should_continue() {
    let dir = TempDir::new().unwrap();
    let path = scratch_db(dir.path());
    let _holder = hold_exclusive(&path);
    let conn = Connection::open(&path).unwrap();
    conn.busy_timeout(Duration::ZERO).unwrap(); // rusqlite defaults to 5 s: busy at once instead
    let sleeps = Cell::new(0u32);
    let sleep = |_d: Duration| {
        sleeps.set(sleeps.get() + 1);
        true
    };
    let always = || true;
    let budget = RetryBudget {
        max_attempts: 3,
        backoff: Duration::from_millis(1),
        should_continue: &always,
        sleep: &sleep,
    };
    let err = enable_wal_with_retry(&conn, &budget).unwrap_err();
    assert!(chain_is_busy(&err), "{err:#}");
    assert_eq!(sleeps.get(), 2, "3 attempts = 2 pauses + the final attempt");

    // `should_continue` going false stops at once.
    sleeps.set(0);
    let never = || false;
    let budget = RetryBudget {
        max_attempts: 40,
        backoff: Duration::from_millis(1),
        should_continue: &never,
        sleep: &sleep,
    };
    let err = enable_wal_with_retry(&conn, &budget).unwrap_err();
    assert!(err.downcast_ref::<OpenStopped>().is_some(), "{err:#}");
    assert_eq!(sleeps.get(), 0);

    // The default budget keeps today's 40 x 25 ms shape.
    let default = RetryBudget::default();
    assert_eq!(default.max_attempts, 40);
    assert_eq!(default.backoff, Duration::from_millis(25));
    sleeps.set(0);
    let budget = RetryBudget {
        sleep: &sleep,
        ..RetryBudget::default()
    };
    enable_wal_with_retry(&conn, &budget).unwrap_err();
    assert_eq!(sleeps.get(), 39, "40 attempts");
}

#[test]
fn handler_without_context_fails_fast() {
    // A fresh thread, so no context installed by another test can leak in.
    const CALLS: u32 = 1000;
    let (all_false, elapsed) = thread::spawn(|| {
        let start = Instant::now();
        let all_false = (0..CALLS as i32).all(|i| !hook_busy_handler(i));
        (all_false, start.elapsed())
    })
    .join()
    .unwrap();
    assert!(
        all_false,
        "the handler asked SQLite to retry without a context"
    );
    // A handler that slept would take at least CALLS x HANDLER_SLEEP (5 s); without a context
    // it returns in microseconds, so half that cleanly separates the two under any load.
    assert!(
        elapsed < HANDLER_SLEEP * CALLS / 2,
        "{CALLS} calls took {elapsed:?}"
    );
}

#[test]
fn busy_policy_is_installed_before_the_first_pragma() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("board.db");
    let steps = RefCell::new(Vec::new());
    let observe = |s: OpenStep| steps.borrow_mut().push(s);
    let stop = StopToken::new();
    let board = hook_open_with(&path, &stop, HOOK_DB_SLICE, Some(&observe)).unwrap();
    assert_eq!(
        steps.into_inner(),
        vec![
            OpenStep::Opened,
            OpenStep::BusyPolicyInstalled,
            OpenStep::Pragma("journal_mode"),
            OpenStep::Pragma("foreign_keys"),
            OpenStep::Pragma("synchronous"),
        ]
    );
    let conn = board.conn();
    assert!(
        conn.db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE)
            .unwrap()
    );
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
    // The busy handler replaced the default timeout.
    let timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap();
    assert_eq!(timeout, 0);
}

#[test]
fn hook_db_call_cancel_during_a_write() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("board.db");
    Board::open_and_init(&path).unwrap();
    let holder = Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let stop = StopToken::new();
    let handle = {
        let (path, stop) = (path.clone(), stop.clone());
        thread::spawn(move || {
            let mut board = hook_open(&path, &stop).unwrap();
            hook_db_call_with(&mut board, &stop, Duration::from_secs(30), |b| {
                b.ensure_hook_cursor_guarded("h", None)
            })
            .map(|_| ())
        })
    };
    wait_for(|| stop.busy_calls() >= 1, Duration::from_secs(5));
    stop.request_stop(None);
    let res = join_within(handle, PROMPT);
    assert!(matches!(res, Err(HookDbError::Stopped)), "{res:?}");
    assert!(!holder.is_autocommit());
}

#[test]
fn hook_db_call_slice_bounds_a_busy_write() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("board.db");
    Board::open_and_init(&path).unwrap();
    let holder = Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let stop = StopToken::new();
    let mut board = hook_open(&path, &stop).unwrap();
    let start = Instant::now();
    let res = hook_db_call_with(&mut board, &stop, Duration::from_millis(100), |b| {
        b.ensure_hook_cursor_guarded("h", None)
    });
    assert!(matches!(res, Err(HookDbError::Busy)), "{res:?}");
    // Well above the 100 ms slice and below rusqlite's 5 s default busy_timeout, so it also
    // fails if the hook busy policy were not installed (or the wait were unbounded).
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    // Reads still succeed under WAL while the writer holds its lock.
    hook_db_call(&mut board, &stop, |b| b.latest_event_id()).unwrap();
    holder.execute_batch("ROLLBACK;").unwrap();
    hook_db_call(&mut board, &stop, |b| {
        b.ensure_hook_cursor_guarded("h", None)
    })
    .unwrap()
    .unwrap();
}
