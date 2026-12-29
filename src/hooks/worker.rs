//! One delivery thread per enabled hook (runtime.md §1 "Command hooks").
//!
//! The worker owns its Board connection (opened with [`hook_open`]), delivers matching journal
//! rows in order, one command at a time, and advances its cursor only after a success, so
//! delivery is at-least-once and never skips an event. Failures retry the same event with a
//! doubling backoff whose timing persists as UTC and is rehydrated (clamped) after a restart, then
//! tracked monotonically.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::board::Board;
use crate::board::hooks::{BoardEvent, CursorWrite, HookCursor, HookFailureRecord};
use crate::config::HookConfig;

use super::db::{HookDbError, hook_db_call, hook_db_call_final, hook_open};
use super::events::{EventFilter, classify, envelope, envelope_line};
use super::exec::{HookCommandSpec, HookOutcome, run_hook_command};
use super::{Backoff, Clock, HookLog, HookTiming, StopToken, hook_log_path};

/// Longest rehydrated failure episode.
const MAX_REHYDRATED_EPISODE: Duration = Duration::from_secs(24 * 3600);

/// Why a worker returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    Stopped,
    Fenced,
    /// Its cursor row was retired or replaced under it.
    CursorGone,
}

/// What a finished worker reports to the manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerExit {
    /// The cursor incarnation the worker last observed (`None` if it never read its row).
    pub incarnation: Option<String>,
    pub reason: ExitReason,
}

/// Everything a worker thread needs.
#[derive(Clone)]
pub struct WorkerParams {
    pub child: Option<crate::context::Child>,
    pub name: String,
    pub cfg: HookConfig,
    pub repo_root: PathBuf,
    pub db_path: PathBuf,
    pub holder: String,
    pub fenced: Arc<AtomicBool>,
    pub stop: StopToken,
    pub timing: HookTiming,
    pub clock: Arc<dyn Clock>,
    pub log: HookLog,
}

/// Running failure-episode state (monotonic), rebuilt from the persisted UTC fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Episode {
    pub attempts: i64,
    pub failing_since: DateTime<Utc>,
    pub episode_start: Instant,
    pub retry_at: Instant,
    pub reported: bool,
    /// UTC time of the latest attempt (persisted as `last_attempt_at`).
    pub last_attempt_at: DateTime<Utc>,
}

fn parse_utc(raw: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw?)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn clamp_std(d: chrono::Duration, max: Duration) -> Duration {
    d.to_std().unwrap_or(Duration::ZERO).min(max)
}

/// Rebuilds the monotonic episode of a resumed cursor (`None` when it is not failing):
/// - `retry_at = now + clamp(next_attempt_at - now_utc, 0, retry_max)`; NULL/unparsable = now;
/// - `episode_start = now - clamp(now_utc - failing_since, 0, 24 h)`; a future `failing_since`
///   restarts the episode at 0; unparsable restarts it now.
pub fn rehydrate(cursor: &HookCursor, clock: &dyn Clock, timing: &HookTiming) -> Option<Episode> {
    cursor.failing_since.as_ref()?;
    let now_i = clock.now_instant();
    let now_u = clock.now_utc();
    let remaining = parse_utc(cursor.next_attempt_at.as_deref())
        .map_or(Duration::ZERO, |at| clamp_std(at - now_u, timing.retry_max));
    let (failing_since, failing_for) = match parse_utc(cursor.failing_since.as_deref()) {
        Some(since) => (since, clamp_std(now_u - since, MAX_REHYDRATED_EPISODE)),
        None => (now_u, Duration::ZERO),
    };
    let failing_since = failing_since.min(now_u);
    Some(Episode {
        attempts: cursor.attempts,
        failing_since,
        episode_start: now_i.checked_sub(failing_for).unwrap_or(now_i),
        retry_at: now_i + remaining,
        reported: cursor.failure_reported,
        last_attempt_at: parse_utc(cursor.last_attempt_at.as_deref()).unwrap_or(now_u),
    })
}

/// Delay before retry number `attempts + 1`.
pub fn retry_delay(attempts: i64, timing: &HookTiming) -> Duration {
    let exp = u32::try_from(attempts.saturating_sub(1).clamp(0, 30)).unwrap_or(30);
    timing
        .retry_base
        .saturating_mul(1u32 << exp.min(20))
        .min(timing.retry_max)
}

struct Worker {
    p: WorkerParams,
    filter: EventFilter,
    log_path: PathBuf,
    repo_root_text: String,
    db_backoff: Backoff,
    last_db_log: Option<Instant>,
    incarnation: Option<String>,
}

enum Flow {
    Continue,
    Exit(ExitReason),
}

impl Worker {
    fn stopped(&self) -> Option<ExitReason> {
        if self.p.stop.is_set() {
            Some(ExitReason::Stopped)
        } else if self.p.fenced.load(Ordering::SeqCst) {
            Some(ExitReason::Fenced)
        } else {
            None
        }
    }

    fn log(&self, msg: impl AsRef<str>) {
        (self.p.log)(format!("[ab up] hook {}: {}", self.p.name, msg.as_ref()));
    }

    fn log_db_error(&mut self, what: &str, err: &HookDbError) {
        let now = Instant::now();
        if self
            .last_db_log
            .is_some_and(|at| now.duration_since(at) < self.p.timing.log_every)
        {
            return;
        }
        self.last_db_log = Some(now);
        self.log(format!("{what}: {err} (retrying)"));
    }

    /// Sleeps one DB backoff step; `true` when the worker must exit.
    fn db_backoff_wait(&mut self) -> bool {
        let d = self.db_backoff.next_delay();
        self.wait_real(d)
    }

    /// Interruptible real-time wait in slices (fence checked between slices).
    fn wait_real(&self, d: Duration) -> bool {
        let end = Instant::now() + d;
        loop {
            if self.stopped().is_some() {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            if self.p.stop.wait(left.min(self.p.timing.wait_slice)) {
                return true;
            }
        }
    }

    /// Runs `op` until it succeeds, retrying DB errors with the sliced backoff.
    fn db_retry<T>(
        &mut self,
        board: &mut Board,
        what: &str,
        mut op: impl FnMut(&mut Board) -> anyhow::Result<T>,
    ) -> Result<T, ExitReason> {
        loop {
            match self.stopped() {
                // One last no-wait attempt: a delivery that finished just before the stop keeps
                // its cursor write, so a graceful restart does not redeliver it.
                Some(ExitReason::Stopped) => {
                    return hook_db_call_final(board, &self.p.stop, &mut op)
                        .map_err(|_| ExitReason::Stopped);
                }
                Some(r) => return Err(r),
                None => {}
            }
            match hook_db_call(board, &self.p.stop, &mut op) {
                Ok(v) => {
                    self.db_backoff.reset();
                    return Ok(v);
                }
                Err(HookDbError::Stopped) => {
                    return hook_db_call_final(board, &self.p.stop, &mut op)
                        .map_err(|_| ExitReason::Stopped);
                }
                Err(e) => {
                    self.log_db_error(what, &e);
                    if self.db_backoff_wait() {
                        return Err(self.stopped().unwrap_or(ExitReason::Stopped));
                    }
                }
            }
        }
    }

    fn open(&mut self) -> Result<Board, ExitReason> {
        loop {
            if let Some(r) = self.stopped() {
                return Err(r);
            }
            match hook_open(&self.p.db_path, &self.p.stop) {
                Ok(b) => {
                    self.db_backoff.reset();
                    return Ok(b);
                }
                Err(HookDbError::Stopped) => return Err(ExitReason::Stopped),
                Err(e) => {
                    self.log_db_error("opening the board", &e);
                    if self.db_backoff_wait() {
                        return Err(self.stopped().unwrap_or(ExitReason::Stopped));
                    }
                }
            }
        }
    }

    fn check_write(&self, w: CursorWrite) -> Flow {
        match w {
            CursorWrite::Written => Flow::Continue,
            CursorWrite::Gone => {
                self.log("cursor was retired or replaced; stopping delivery");
                Flow::Exit(ExitReason::CursorGone)
            }
            CursorWrite::Refused => {
                self.log("supervisor lease lost; stopping delivery");
                Flow::Exit(ExitReason::Fenced)
            }
        }
    }

    fn failure_record(&self, ep: &Episode, error: &str, report: bool) -> HookFailureRecord {
        let now_i = self.p.clock.now_instant();
        let now_u = self.p.clock.now_utc();
        let left = ep.retry_at.saturating_duration_since(now_i);
        let next =
            now_u + chrono::Duration::from_std(left).unwrap_or_else(|_| chrono::Duration::zero());
        HookFailureRecord {
            attempts: ep.attempts,
            failing_since: ep.failing_since.to_rfc3339(),
            last_attempt_at: ep.last_attempt_at.to_rfc3339(),
            next_attempt_at: next.to_rfc3339(),
            error: error.to_string(),
            report,
        }
    }

    fn notice_due(&self, ep: &Episode) -> bool {
        !ep.reported
            && ep.attempts >= self.p.timing.notice_min_attempts
            && self
                .p
                .clock
                .now_instant()
                .saturating_duration_since(ep.episode_start)
                >= self.p.timing.notice_after
    }

    fn run(mut self) -> WorkerExit {
        let reason = self.run_inner().err().unwrap_or(ExitReason::Stopped);
        WorkerExit {
            incarnation: self.incarnation.take(),
            reason,
        }
    }

    fn run_inner(&mut self) -> Result<(), ExitReason> {
        let mut board = self.open()?;
        let name = self.p.name.clone();
        let holder = self.p.holder.clone();
        let cursor = self.db_retry(&mut board, "reading its cursor", |b| {
            b.ensure_hook_cursor_guarded(&name, Some(&holder))
        })?;
        let Some(cursor) = cursor else {
            self.log("supervisor lease lost; not starting delivery");
            return Err(ExitReason::Fenced);
        };
        self.incarnation = Some(cursor.incarnation.clone());
        let inc = cursor.incarnation.clone();
        let mut position = cursor.last_event_id;
        let mut episode = rehydrate(&cursor, self.p.clock.as_ref(), &self.p.timing);
        let mut last_error = cursor.last_error.clone().unwrap_or_default();

        loop {
            if let Some(r) = self.stopped() {
                return Err(r);
            }
            // Backoff: wait (monotonic clock) for the retry of the head event.
            if let Some(ep) = episode.as_mut() {
                if self.notice_due(ep) {
                    let rec = self.failure_record(ep, &last_error, true);
                    let w = self.db_retry(&mut board, "recording a failure", |b| {
                        b.record_hook_failure_guarded(&name, &inc, &rec, Some(&holder))
                    })?;
                    if let Flow::Exit(r) = self.check_write(w) {
                        return Err(r);
                    }
                    ep.reported = true;
                }
                let now = self.p.clock.now_instant();
                if now < ep.retry_at {
                    let left = ep.retry_at - now;
                    if self.p.stop.wait(left.min(self.p.timing.wait_slice)) {
                        return Err(ExitReason::Stopped);
                    }
                    continue;
                }
            }
            let page_size = self.p.timing.page;
            let page: Vec<BoardEvent> = self.db_retry(&mut board, "reading events", |b| {
                b.list_events_after(position, page_size)
            })?;
            if page.is_empty() {
                if self.wait_real(self.p.timing.poll) {
                    return Err(self.stopped().unwrap_or(ExitReason::Stopped));
                }
                continue;
            }
            let full_page = page.len() >= page_size;
            let mut skip_to: Option<i64> = None;
            let mut failed = false;
            for ev in &page {
                let Some(event) = classify(&ev.source, ev.build_id.as_deref(), &ev.payload) else {
                    skip_to = Some(ev.id);
                    continue;
                };
                if !self.filter.matches(event) {
                    skip_to = Some(ev.id);
                    continue;
                }
                let env = envelope(ev, event, &self.repo_root_text);
                let line = match &self.p.child {
                    Some(child) if child.profile.is_some() => {
                        super::events::profile_line(&env, child)
                    }
                    _ => envelope_line(&env),
                };
                let command = self.p.cfg.command.clone().unwrap_or_default();
                let spec = HookCommandSpec {
                    child: self.p.child.as_ref(),
                    hook: &name,
                    command: &command,
                    repo_root: &self.p.repo_root,
                    log_path: &self.log_path,
                    event,
                    term_grace: self.p.timing.term_grace,
                };
                let deadline =
                    Instant::now() + Duration::from_secs(self.p.cfg.timeout_seconds.max(1));
                match run_hook_command(&spec, &line, deadline, &self.p.stop, &self.p.fenced) {
                    HookOutcome::Success => {
                        let id = ev.id;
                        let w = self.db_retry(&mut board, "recording a delivery", |b| {
                            b.record_hook_success_guarded(&name, &inc, id, Some(&holder))
                        })?;
                        if let Flow::Exit(r) = self.check_write(w) {
                            return Err(r);
                        }
                        if episode.take().is_some_and(|ep| ep.reported) {
                            self.log("recovered");
                        }
                        position = id;
                        skip_to = None;
                        last_error.clear();
                    }
                    HookOutcome::Failed { reason, tail } => {
                        if let Some(to) = skip_to.take().filter(|to| *to > position) {
                            let w = self.db_retry(&mut board, "advancing its cursor", |b| {
                                b.advance_hook_cursor_guarded(&name, &inc, to, Some(&holder))
                            })?;
                            if let Flow::Exit(r) = self.check_write(w) {
                                return Err(r);
                            }
                            position = to;
                        }
                        let now_i = self.p.clock.now_instant();
                        let now_u = self.p.clock.now_utc();
                        let ep = episode.get_or_insert(Episode {
                            attempts: 0,
                            failing_since: now_u,
                            episode_start: now_i,
                            retry_at: now_i,
                            reported: false,
                            last_attempt_at: now_u,
                        });
                        ep.attempts += 1;
                        ep.last_attempt_at = now_u;
                        ep.retry_at = now_i + retry_delay(ep.attempts, &self.p.timing);
                        last_error = if tail.is_empty() {
                            reason.clone()
                        } else {
                            format!("{reason}: {tail}")
                        };
                        let ep = ep.clone();
                        let report = self.notice_due(&ep);
                        let rec = self.failure_record(&ep, &last_error, report);
                        self.log(format!(
                            "delivery of event {} ({event}) failed (attempt {}): {reason}; retrying in {:?}",
                            ev.id,
                            ep.attempts,
                            ep.retry_at.saturating_duration_since(now_i)
                        ));
                        let w = self.db_retry(&mut board, "recording a failure", |b| {
                            b.record_hook_failure_guarded(&name, &inc, &rec, Some(&holder))
                        })?;
                        if let Flow::Exit(r) = self.check_write(w) {
                            return Err(r);
                        }
                        if report && let Some(cur) = episode.as_mut() {
                            cur.reported = true;
                        }
                        failed = true;
                        break;
                    }
                    HookOutcome::Cancelled => return Err(ExitReason::Stopped),
                    // Lease lost mid-run: the cursor stays put, so the successor redelivers.
                    HookOutcome::Fenced => {
                        self.log("supervisor lease lost; cancelled the in-flight delivery");
                        return Err(ExitReason::Fenced);
                    }
                }
                if let Some(r) = self.stopped() {
                    return Err(r);
                }
            }
            if !failed && let Some(to) = skip_to.filter(|to| *to > position) {
                let w = self.db_retry(&mut board, "advancing its cursor", |b| {
                    b.advance_hook_cursor_guarded(&name, &inc, to, Some(&holder))
                })?;
                if let Flow::Exit(r) = self.check_write(w) {
                    return Err(r);
                }
                position = to;
            }
            if !failed && !full_page && self.wait_real(self.p.timing.poll) {
                return Err(self.stopped().unwrap_or(ExitReason::Stopped));
            }
        }
    }
}

/// The worker thread body.
pub fn run_worker(p: WorkerParams) -> WorkerExit {
    let filter = EventFilter::new(p.cfg.events.as_deref());
    let log_path = p.child.as_ref().map_or_else(
        || hook_log_path(&p.repo_root, &p.name),
        |c| c.state.join("hooks").join(format!("{}.log", p.name)),
    );
    let repo_root_text = p.repo_root.display().to_string();
    let db_backoff = Backoff::new(p.timing.db_backoff_min, p.timing.db_backoff_max);
    Worker {
        p,
        filter,
        log_path,
        repo_root_text,
        db_backoff,
        last_db_log: None,
        incarnation: None,
    }
    .run()
}

#[cfg(test)]
mod tests;
