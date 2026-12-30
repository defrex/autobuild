//! Supervisor finalizer (T-63, `docs/design/forge.md` §5.1.3): resumes every incomplete
//! `build_finalizations` journal row at startup and continuously afterwards, with the
//! Supervisor's cleanup gate (cancel/tombstone our own turns, never touch held or foreign ones).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::Result;

use super::SupervisorLogSink;
use super::lifecycle::{PreemptOutcome, WorkerRegistry};
use crate::board::{Board, Build};
use crate::config::{Config, board_db_path};
use crate::finalize::terminal::{self, Profile};
use crate::finalize::{
    Claimant, CleanupGate, FinalizeCtx, FinalizeEnv, Gate, RunStatus, deferred_reason,
    run_finalization,
};
use crate::runner::CancelReason;

/// Finalizer idle poll.
pub const FINALIZER_POLL: Duration = Duration::from_secs(1);

/// The Supervisor's cleanup gate (B2): any open turn row defers cleanup; turns owned by our
/// holder are cancelled (registered) or tombstoned (launch committed, worker not registered
/// yet). Held and foreign/unowned rows are left to reconciliation.
pub struct SupervisorGate<'a> {
    pub workers: &'a WorkerRegistry,
    pub holder: &'a str,
    pub log: &'a dyn Fn(String),
}

impl CleanupGate for SupervisorGate<'_> {
    fn check(&self, board: &mut Board, build: &Build, _guard: Option<&str>) -> Result<Gate> {
        let open = board.open_turns_for_build(&build.id)?;
        if open.is_empty() {
            return Ok(Gate::Clear);
        }
        let reason = if build.status == "aborted" {
            CancelReason::BuildAborted
        } else {
            CancelReason::BuildFinalized
        };
        let registered = self.workers.turn_ids();
        for t in &open {
            if t.reconcile_hold.is_some() || t.supervisor_holder.as_deref() != Some(self.holder) {
                continue;
            }
            if registered.iter().any(|id| id == &t.id) {
                self.workers.cancel(
                    &t.id,
                    reason,
                    Some(
                        std::time::Instant::now()
                            + crate::runner::TERM_GRACE_MAX
                            + Duration::from_secs(2),
                    ),
                );
            } else if self.workers.preempt(&t.id, reason) == PreemptOutcome::Full {
                (self.log)(format!(
                    "[ab up] finalizer: preemption tombstone map full; turn `{}` retried next pass",
                    t.id
                ));
            }
        }
        Ok(Gate::Deferred {
            reason: deferred_reason(&open),
            turns: open,
        })
    }
}

/// Drops tombstones whose turn row has ended (a tombstone is never pruned while open).
fn prune_tombstones(board: &Board, workers: &WorkerRegistry) {
    for id in workers.tombstones() {
        if let Ok(Some(t)) = board.get_turn_run(&id)
            && t.ended_at.is_some()
        {
            workers.drop_tombstone(&id);
        }
    }
}

/// One finalizer pass over every due incomplete journal row. Returns the rows it completed.
pub fn finalizer_pass(
    repo_root: &Path,
    config: &Config,
    holder: &str,
    workers: &WorkerRegistry,
    stop: &Arc<AtomicBool>,
    log: &dyn Fn(String),
) -> Result<usize> {
    pass(repo_root, config, None, holder, workers, stop, log)
}

pub(super) fn pass(
    repo_root: &Path,
    config: &Config,
    profile: Option<&Profile>,
    holder: &str,
    workers: &WorkerRegistry,
    stop: &Arc<AtomicBool>,
    log: &dyn Fn(String),
) -> Result<usize> {
    let mut board = if let Some(p) = profile {
        Board::open_bound(&p.identity)?
    } else {
        Board::open_for_root(
            &board_db_path(repo_root),
            config.roster.is_some(),
            repo_root,
        )?
    };
    prune_tombstones(&board, workers);

    let gate = SupervisorGate {
        workers,
        holder,
        log,
    };
    let mut completed = 0;
    let ctx = FinalizeCtx {
        guard: Some(holder.to_string()),
        claimant: Claimant::Supervisor {
            holder: holder.to_string(),
        },
        cleaner: &gate,
        stop: Some(Arc::clone(stop)),
        hooks: None,
        respect_backoff: true,
        ticket_inline_retries: false,
    };
    let env = FinalizeEnv { repo_root, config };
    let due = board
        .conn()
        .prepare(
            "SELECT build_id FROM build_terminals WHERE completed_at IS NULL
         AND (next_attempt_at IS NULL OR next_attempt_at<=?) ORDER BY rowid",
        )?
        .query_map([crate::board::now_rfc3339()], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in due {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Some(build) = board.get_build_by_slug(&id)? else {
            continue;
        };
        match terminal::execute(&mut board, env, profile, build, &ctx, None) {
            Ok(true) => completed += 1,
            Ok(false) => {}
            Err(e) => log(format!("[ab up] terminal recovery for {id} pending: {e:#}")),
        }
    }
    for row in board.list_incomplete_finalizations(true)? {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Some(build) = board.get_build_by_slug(&row.build_id)? else {
            continue;
        };
        if !board
            .single_change(&row.build_id)
            .is_ok_and(|c| c.id == row.change_id && c.check_root(repo_root).is_ok())
        {
            continue;
        }
        match run_finalization(&mut board, env, &build.slug, &ctx) {
            Ok(out) => match out.status {
                RunStatus::Completed => {
                    if out.finalization_complete {
                        completed += 1;
                    }
                }
                RunStatus::Fenced => {
                    log(format!(
                        "[ab up] fenced: skipped (finalize `{}`)",
                        build.slug
                    ));
                    break;
                }
                RunStatus::Interrupted => break,
                _ => {}
            },
            Err(err) => log(format!(
                "[ab up] finalization of `{}` failed (retried next pass): {err:#}",
                build.slug
            )),
        }
    }
    Ok(completed)
}

/// Background finalizer thread: waits on a nudge (or [`FINALIZER_POLL`]) and runs a pass.
pub struct FinalizerWorker {
    stop: Arc<AtomicBool>,
    nudge: mpsc::Sender<()>,
    handle: Option<JoinHandle<()>>,
}

impl FinalizerWorker {
    pub(super) fn spawn(
        repo_root: PathBuf,
        config: Config,
        profile: Option<Profile>,
        holder: String,
        workers: WorkerRegistry,
        log_sink: SupervisorLogSink,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<()>();
        let thread_stop = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("ab-finalizer".into())
            .spawn(move || {
                let log = |line: String| log_sink.log(line);
                while !thread_stop.load(Ordering::SeqCst) {
                    if let Err(err) = pass(
                        &repo_root,
                        &config,
                        profile.as_ref(),
                        &holder,
                        &workers,
                        &thread_stop,
                        &log,
                    ) {
                        log(format!("[ab up] finalizer pass error: {err:#}"));
                    }
                    match rx.recv_timeout(FINALIZER_POLL) {
                        Ok(()) => while rx.try_recv().is_ok() {},
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .expect("spawn finalizer thread");
        Self {
            stop,
            nudge: tx,
            handle: Some(handle),
        }
    }

    /// A handle that wakes the finalizer for an immediate pass.
    pub fn nudger(&self) -> mpsc::Sender<()> {
        self.nudge.clone()
    }

    /// Sets `stop` (every blocking executor call observes it) and wakes the thread, without
    /// joining it.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.nudge.send(());
    }

    /// [`Self::request_stop`], then joins the thread.
    pub fn stop_and_join(mut self) {
        self.request_stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for FinalizerWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.nudge.send(());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
