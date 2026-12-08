//! Hook-owned Board connections (runtime.md §1 "Command hooks", bounded hook connections).
//!
//! Every SQLite call made by hook code, including the PRAGMAs that open the connection, runs
//! under a stop- and deadline-aware busy handler: a wait never exceeds [`HOOK_DB_SLICE`] (or the
//! stop's hard deadline) and ends within ~5 ms of a stop request.

use std::cell::RefCell;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::board::{Board, BusyPolicy, OpenOptions, OpenStopped, RetryBudget};

use super::StopToken;

/// Upper bound of one hook SQLite call's busy wait.
pub const HOOK_DB_SLICE: Duration = Duration::from_millis(250);
/// Longest single sleep inside the busy handler.
const HANDLER_SLEEP: Duration = Duration::from_millis(5);
/// `journal_mode = WAL` attempts per [`hook_open`] call.
pub const HOOK_OPEN_WAL_ATTEMPTS: u32 = 4;

/// Why a hook DB call did not complete.
#[derive(Debug)]
pub enum HookDbError {
    /// Another connection held the lock past this call's slice.
    Busy,
    /// A stop was requested.
    Stopped,
    Other(anyhow::Error),
}

impl std::fmt::Display for HookDbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("database busy"),
            Self::Stopped => f.write_str("stopped"),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

#[derive(Clone)]
struct CallCtx {
    stop: StopToken,
    call_deadline: Instant,
}

thread_local! {
    static HOOK_DB_CTX: RefCell<Option<CallCtx>> = const { RefCell::new(None) };
}

/// Busy handler of every hook connection. Returns `false` (SQLite reports `SQLITE_BUSY`) when no
/// call context is installed on this thread, the stop flag is set, or the call deadline passed;
/// otherwise sleeps at most 5 ms and asks SQLite to retry.
pub fn hook_busy_handler(_count: i32) -> bool {
    let ctx = HOOK_DB_CTX.with(|c| c.borrow().clone());
    let Some(ctx) = ctx else {
        return false;
    };
    ctx.stop.note_busy_call();
    if ctx.stop.is_set() {
        return false;
    }
    let now = Instant::now();
    if now >= ctx.call_deadline {
        return false;
    }
    thread::sleep(HANDLER_SLEEP.min(ctx.call_deadline - now));
    !ctx.stop.is_set()
}

/// Restores the previous call context on drop.
struct CtxGuard {
    prev: Option<CallCtx>,
}

impl Drop for CtxGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        HOOK_DB_CTX.with(|c| *c.borrow_mut() = prev);
    }
}

fn call_deadline(stop: &StopToken, slice: Duration) -> Instant {
    let at = Instant::now() + slice;
    stop.hard_deadline().map_or(at, |d| d.min(at))
}

/// Installs a fresh call context for `stop` (one `slice`) until the guard drops.
fn enter(stop: &StopToken, slice: Duration) -> CtxGuard {
    let ctx = CallCtx {
        stop: stop.clone(),
        call_deadline: call_deadline(stop, slice),
    };
    let prev = HOOK_DB_CTX.with(|c| c.borrow_mut().replace(ctx));
    CtxGuard { prev }
}

/// Starts a new slice for the context already installed on this thread.
fn refresh(stop: &StopToken, slice: Duration) {
    HOOK_DB_CTX.with(|c| {
        if let Some(ctx) = c.borrow_mut().as_mut() {
            ctx.call_deadline = call_deadline(stop, slice);
        }
    });
}

fn chain_is_busy(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        matches!(
            e.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(f, _))
                if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        )
    })
}

fn classify(err: anyhow::Error, stop: &StopToken) -> HookDbError {
    if stop.is_set() {
        return HookDbError::Stopped;
    }
    if err.downcast_ref::<OpenStopped>().is_some() || chain_is_busy(&err) {
        return HookDbError::Busy;
    }
    HookDbError::Other(err)
}

/// Test observer of [`hook_open_with`]'s open sequence.
pub type OpenObserver<'a> = Option<&'a dyn Fn(crate::board::OpenStep)>;

/// Opens a hook connection: the stop-aware busy handler is installed before the first PRAGMA,
/// `journal_mode = WAL` gets at most [`HOOK_OPEN_WAL_ATTEMPTS`] attempts separated by 25 ms
/// stop-aware sleeps (each attempt a fresh [`HOOK_DB_SLICE`]), and closing never checkpoints.
/// The caller retries a `Busy` open after its own interruptible backoff.
pub fn hook_open(path: &Path, stop: &StopToken) -> Result<Board, HookDbError> {
    hook_open_with(path, stop, HOOK_DB_SLICE, None)
}

/// [`hook_open`] with an explicit slice and open observer (tests).
pub fn hook_open_with(
    path: &Path,
    stop: &StopToken,
    slice: Duration,
    observer: OpenObserver<'_>,
) -> Result<Board, HookDbError> {
    if stop.is_set() {
        return Err(HookDbError::Stopped);
    }
    let _ctx = enter(stop, slice);
    let should_continue = || !stop.is_set() && !stop.past_hard_deadline();
    let sleep = |d: Duration| {
        let stopped = stop.wait(d);
        refresh(stop, slice);
        !stopped
    };
    let opts = OpenOptions {
        busy: BusyPolicy::Handler(hook_busy_handler),
        wal_retry: RetryBudget {
            max_attempts: HOOK_OPEN_WAL_ATTEMPTS,
            backoff: Duration::from_millis(25),
            should_continue: &should_continue,
            sleep: &sleep,
        },
        no_checkpoint_on_close: true,
        observer,
    };
    Board::open_with(path, &opts).map_err(|e| classify(e, stop))
}

/// Runs one hook DB operation under a fresh call context (one [`HOOK_DB_SLICE`]), mapping busy
/// and stop outcomes.
pub fn hook_db_call<T>(
    board: &mut Board,
    stop: &StopToken,
    op: impl FnOnce(&mut Board) -> anyhow::Result<T>,
) -> Result<T, HookDbError> {
    hook_db_call_with(board, stop, HOOK_DB_SLICE, op)
}

/// [`hook_db_call`] with an explicit slice.
pub fn hook_db_call_with<T>(
    board: &mut Board,
    stop: &StopToken,
    slice: Duration,
    op: impl FnOnce(&mut Board) -> anyhow::Result<T>,
) -> Result<T, HookDbError> {
    if stop.is_set() {
        return Err(HookDbError::Stopped);
    }
    let _ctx = enter(stop, slice);
    op(board).map_err(|e| classify(e, stop))
}

/// One attempt at `op` even when `stop` is already set, so a stop does not drop a write that
/// would succeed at once (a completed delivery's cursor). Bounded: while stopped the busy handler
/// gives up on the first busy callback.
pub fn hook_db_call_final<T>(
    board: &mut Board,
    stop: &StopToken,
    op: impl FnOnce(&mut Board) -> anyhow::Result<T>,
) -> Result<T, HookDbError> {
    let _ctx = enter(stop, HOOK_DB_SLICE);
    op(board).map_err(|e| classify(e, stop))
}

#[cfg(test)]
mod tests;
