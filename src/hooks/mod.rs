//! Observe-only command hooks (`[hooks.<name>]`, runtime.md §1 "Command hooks", ADR 020).
//!
//! - [`events`]: catalog, classification, filter and envelope.
//! - [`exec`]: one bounded, cancellable command run.
//! - [`db`]: hook-owned Board connections, bounded by a stop-aware busy handler.
//! - [`worker`]: one delivery thread per enabled hook.
//! - [`housekeeper`]: cursor inventory/retirement and journal pruning.
//! - [`manager`]: the supervisor-owned, non-blocking slot state machine.
//! - [`status`]: the `ab status` hooks section.

pub mod db;
pub mod events;
pub mod exec;
pub mod housekeeper;
pub mod manager;
pub mod status;
pub mod worker;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

/// Log sink shared by hook threads (the supervisor log).
pub type HookLog = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Debug, Default)]
struct StopState {
    stopped: bool,
    hard_deadline: Option<Instant>,
}

#[derive(Debug, Default)]
struct StopInner {
    flag: AtomicBool,
    state: Mutex<StopState>,
    cv: Condvar,
    busy_calls: AtomicUsize,
    wait_calls: AtomicUsize,
}

/// Cooperative stop for one hook thread: a flag (checked lock-free by the busy handler), a
/// Condvar for interruptible waits, and an optional hard deadline that bounds every SQLite wait
/// and the TERM grace of an in-flight command.
#[derive(Debug, Clone, Default)]
pub struct StopToken(Arc<StopInner>);

impl StopToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests a stop; `hard_deadline` (if any) only ever moves earlier.
    pub fn request_stop(&self, hard_deadline: Option<Instant>) {
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        st.stopped = true;
        if let Some(d) = hard_deadline {
            st.hard_deadline = Some(st.hard_deadline.map_or(d, |cur| cur.min(d)));
        }
        self.0.flag.store(true, Ordering::SeqCst);
        self.0.cv.notify_all();
    }

    /// Sets a hard deadline without stopping (tests).
    pub fn set_hard_deadline(&self, deadline: Instant) {
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        st.hard_deadline = Some(st.hard_deadline.map_or(deadline, |cur| cur.min(deadline)));
    }

    pub fn is_set(&self) -> bool {
        self.0.flag.load(Ordering::SeqCst)
    }

    pub fn hard_deadline(&self) -> Option<Instant> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .hard_deadline
    }

    /// Whether the hard deadline has passed.
    pub fn past_hard_deadline(&self) -> bool {
        self.hard_deadline().is_some_and(|d| Instant::now() >= d)
    }

    /// Waits up to `d`; returns `true` when a stop is (or becomes) requested.
    pub fn wait(&self, d: Duration) -> bool {
        self.0.wait_calls.fetch_add(1, Ordering::SeqCst);
        let st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.stopped {
            return true;
        }
        let (st, _) = self
            .0
            .cv
            .wait_timeout_while(st, d, |s| !s.stopped)
            .unwrap_or_else(|p| p.into_inner());
        st.stopped
    }

    /// Number of busy-handler invocations on connections using this token (tests).
    pub fn busy_calls(&self) -> usize {
        self.0.busy_calls.load(Ordering::SeqCst)
    }

    /// Number of `wait` entries on this token (tests).
    pub fn wait_calls(&self) -> usize {
        self.0.wait_calls.load(Ordering::SeqCst)
    }

    fn note_busy_call(&self) {
        self.0.busy_calls.fetch_add(1, Ordering::SeqCst);
    }
}

/// Time source for backoff and failure-episode math (injectable in tests).
pub trait Clock: Send + Sync {
    fn now_instant(&self) -> Instant;
    fn now_utc(&self) -> DateTime<Utc>;
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_instant(&self) -> Instant {
        Instant::now()
    }

    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// A manually advanced clock (tests). `advance` moves both representations; `jump_utc` moves only
/// wall-clock time.
#[derive(Debug)]
pub struct MockClock {
    base_instant: Instant,
    base_utc: DateTime<Utc>,
    state: Mutex<(Duration, chrono::Duration)>,
    utc_reads: AtomicUsize,
}

impl MockClock {
    pub fn new() -> Self {
        Self::at(Utc::now())
    }

    pub fn at(utc: DateTime<Utc>) -> Self {
        Self {
            base_instant: Instant::now(),
            base_utc: utc,
            state: Mutex::new((Duration::ZERO, chrono::Duration::zero())),
            utc_reads: AtomicUsize::new(0),
        }
    }

    pub fn advance(&self, d: Duration) {
        let mut st = self.state.lock().unwrap();
        st.0 += d;
        st.1 += chrono::Duration::from_std(d).expect("mock advance in range");
    }

    pub fn jump_utc(&self, d: chrono::Duration) {
        self.state.lock().unwrap().1 += d;
    }

    /// Number of `now_utc` reads (tests). Counted after the read, so observing a new count
    /// happens-after the sampled value.
    pub fn utc_reads(&self) -> usize {
        self.utc_reads.load(Ordering::SeqCst)
    }
}

impl Default for MockClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MockClock {
    fn now_instant(&self) -> Instant {
        self.base_instant + self.state.lock().unwrap().0
    }

    fn now_utc(&self) -> DateTime<Utc> {
        let utc = self.base_utc + self.state.lock().unwrap().1;
        self.utc_reads.fetch_add(1, Ordering::SeqCst);
        utc
    }
}

/// Every interval and threshold of the hook subsystem (tests shrink them).
#[derive(Debug, Clone)]
pub struct HookTiming {
    /// Journal poll interval while idle.
    pub poll: Duration,
    /// Longest single real wait (so a mock clock is re-read often).
    pub wait_slice: Duration,
    /// Journal rows read per poll.
    pub page: usize,
    /// First delivery retry delay; doubles per attempt up to `retry_max`.
    pub retry_base: Duration,
    pub retry_max: Duration,
    /// DB error backoff (open / read / write), doubling.
    pub db_backoff_min: Duration,
    pub db_backoff_max: Duration,
    /// Continuous failure before the one `#escalations` notice.
    pub notice_after: Duration,
    pub notice_min_attempts: i64,
    /// Minimum interval between repeated DB-error log lines of one hook.
    pub log_every: Duration,
    /// Housekeeper prune cadence, minimum row age and batch size.
    pub prune_every: Duration,
    pub prune_age: Duration,
    pub prune_batch: usize,
    /// Slot restart backoff after a spawn failure or panic, doubling.
    pub slot_backoff_min: Duration,
    pub slot_backoff_max: Duration,
    /// Retire / inventory reissue backoff, doubling.
    pub request_backoff_min: Duration,
    pub request_backoff_max: Duration,
    /// Upper bound of one SQLite call's busy wait.
    pub db_slice: Duration,
    /// Longest TERM grace for an in-flight command on stop / timeout.
    pub term_grace: Duration,
}

impl Default for HookTiming {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(1),
            wait_slice: Duration::from_secs(1),
            page: 256,
            retry_base: Duration::from_secs(1),
            retry_max: Duration::from_secs(300),
            db_backoff_min: Duration::from_secs(1),
            db_backoff_max: Duration::from_secs(30),
            notice_after: Duration::from_secs(300),
            notice_min_attempts: 3,
            log_every: Duration::from_secs(60),
            prune_every: Duration::from_secs(600),
            prune_age: Duration::from_secs(3600),
            prune_batch: 500,
            slot_backoff_min: Duration::from_secs(5),
            slot_backoff_max: Duration::from_secs(60),
            request_backoff_min: Duration::from_secs(1),
            request_backoff_max: Duration::from_secs(30),
            db_slice: db::HOOK_DB_SLICE,
            term_grace: Duration::from_secs(2),
        }
    }
}

impl HookTiming {
    /// Fast timings for tests (notice thresholds unchanged unless overridden).
    pub fn fast() -> Self {
        Self {
            poll: Duration::from_millis(10),
            wait_slice: Duration::from_millis(5),
            retry_base: Duration::from_millis(20),
            retry_max: Duration::from_millis(200),
            db_backoff_min: Duration::from_millis(20),
            db_backoff_max: Duration::from_millis(100),
            log_every: Duration::from_millis(0),
            slot_backoff_min: Duration::from_millis(20),
            slot_backoff_max: Duration::from_millis(100),
            request_backoff_min: Duration::from_millis(20),
            request_backoff_max: Duration::from_millis(100),
            term_grace: Duration::from_millis(500),
            ..Self::default()
        }
    }
}

/// A doubling delay.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Backoff {
    min: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub(crate) fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max,
            next: min,
        }
    }

    /// The delay to wait now; doubles the following one.
    pub(crate) fn next_delay(&mut self) -> Duration {
        let d = self.next;
        self.next = (self.next * 2).min(self.max);
        d
    }

    pub(crate) fn reset(&mut self) {
        self.next = self.min;
    }
}

/// `.autobuild/hooks/<name>.log`.
pub fn hook_log_path(repo_root: &std::path::Path, name: &str) -> std::path::PathBuf {
    crate::config::state_dir(repo_root)
        .join("hooks")
        .join(format!("{name}.log"))
}
