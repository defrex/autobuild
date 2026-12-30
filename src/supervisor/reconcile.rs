//! Startup and tick reconciliation of orphaned turns (T-41 CP6; runtime.md §1 "Startup
//! reconciliation", "Held turns" and `ab build reconcile`).
//!
//! - **R1** processes pending `ab build reconcile --assume-dead` batches with the read-only
//!   [`ProcClassifier`] only: it never signals. A batch with any verified live member is refused
//!   as a whole; `Unverifiable` turns are applied; `ProvenDead` turns stay pending for R2.
//! - **R2** scans open turns (startup) and held turns (every tick) with the signal-capable
//!   [`OrphanReaper`]: proven dead (or killed, then proven dead) turns are finalized through the
//!   worker completion transaction with a footer-derived outcome; anything else is held.
//! - Startup then repairs running jobs of ended turns, running wakes and stale leases.
//!
//! Every step is a separate guarded transaction and is safe to rerun.

use rusqlite::OptionalExtension;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::Utc;

use crate::board::failover::DirectorLaunchFacts;
use crate::board::lifecycle::{
    ApplyResult, Classified, CompletionInput, CompletionResult, HoldScope, OutcomeCause,
    RepairResult, ResumeContext, SessionSource, TurnOutcome,
};
use crate::board::{Board, TurnRun};
use crate::config::{Config, artifacts_dir};
use crate::duration_fmt::wall_clock_ms;
use crate::runner::adapter_supports_resume;
use crate::runner_overrides::RunnerTarget;
use crate::stream::{
    FAILURE_TAIL_MAX_BYTES, TurnFooter, read_authoritative_footer, read_transcript_sessions,
    transcript_failure_tail,
};

use super::orphan::{
    LiveMember, OrphanReaper, ProcClassifier, ProcFs, ScanOutcome, Signaller, TurnClass,
    TurnIdentity,
};

/// What one reconciliation pass did (for logs and tests).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Turns newly finalized after being proven dead (`turn_id`, outcome, cause).
    pub finalized: Vec<(String, String, Option<String>)>,
    /// Turns the reaper signalled (`turn_id`, members).
    pub killed: Vec<(String, Vec<LiveMember>)>,
    /// Turns held (or kept held) with their reason.
    pub held: Vec<(String, String)>,
    /// Refused request batches.
    pub refused_batches: Vec<String>,
    /// Applied assume-dead requests (request ID, turn ID).
    pub applied: Vec<(String, String)>,
    pub superseded: usize,
    pub jobs_repaired: usize,
    pub wakes_requeued: usize,
    pub wakes_completed: usize,
    pub leases_cleaned: usize,
}

/// Resume pre-check inputs for the next turn on `runner` in `workdir`.
pub fn resume_context_for(
    config: &Config,
    runner: &crate::config::ResolvedRoleRunner,
    workdir: &Path,
) -> ResumeContext {
    ResumeContext {
        runner: runner.runner.clone(),
        model: runner.model.clone(),
        adapter_supports_resume: adapter_supports_resume(runner),
        workdir_exists: workdir.is_dir(),
        resume_interrupted: config.runtime.resume_interrupted,
        max_resume_chain: config.runtime.max_resume_chain,
    }
}

/// The reconciler. `procfs` and `signaller` are injectable (fixtures in tests); R1 only ever
/// receives a [`ProcClassifier`] built from `procfs`.
pub struct Reconciler<'a> {
    pub profile: Option<&'a crate::config::profile::ResolvedProfile>,
    pub repo_root: &'a Path,
    pub config: &'a Config,
    pub guard: Option<&'a str>,
    pub procfs: &'a dyn ProcFs,
    pub signaller: &'a dyn Signaller,
    pub log: &'a dyn Fn(String),
    /// Open turns whose worker is live in *this* process (dispatched before startup ran):
    /// they are ours, not orphans, so startup R2 skips them and their workers complete them.
    pub own_live_turns: Vec<String>,
    /// Overrides the reaper's TERM grace, overall limit and poll (tests).
    pub reaper_timing: Option<(
        std::time::Duration,
        std::time::Duration,
        std::time::Duration,
    )>,
}

impl Reconciler<'_> {
    fn reaper(&self) -> OrphanReaper<'_> {
        let mut r = OrphanReaper::new(self.procfs, self.signaller);
        if let Some((grace, limit, poll)) = self.reaper_timing {
            r.term_grace = grace;
            r.limit = limit;
            r.poll = poll;
        }
        r
    }

    fn transcript_path(&self, turn: &TurnRun) -> Option<PathBuf> {
        turn.transcript_path.as_deref().map(|rel| {
            self.profile
                .map_or_else(
                    || artifacts_dir(self.repo_root),
                    |p| p.state_dir.join("artifacts"),
                )
                .join(rel)
        })
    }

    /// Resume inputs for the turn's role (used for a specialist successor's pre-check). Compares
    /// against the *effective* runner/model (ADR 009 Board overrides included), exactly as the
    /// dispatch-time recheck does; config alone would misjudge a turn launched on an override.
    fn resume_ctx(&self, board: &Board, turn: &TurnRun) -> Result<Option<ResumeContext>> {
        if let Some(profile) = self.profile {
            let job = board.job_for_turn(&turn.id)?;
            let Some(i) = board.instance(job.as_ref().map_or(&turn.actor, |j| &j.instance_id))?
            else {
                return Ok(None);
            };
            let Some(r) = profile.roster.get(&i.role) else {
                return Ok(None);
            };
            let runner = if let Some(j) = job {
                board
                    .preview_effective_runner(
                        &RunnerTarget::build(&j.role, &j.build_id, j.spawn_override.as_ref()),
                        &r.launch,
                    )?
                    .runner
            } else {
                r.launch.clone()
            };
            return Ok(Some(resume_context_for(
                self.config,
                &runner,
                Path::new(&i.home),
            )));
        }
        let role = turn.actor.split(':').next().unwrap_or(&turn.actor);
        // The successor inherits its predecessor's per-spawn request, and resolves the same
        // per-build layers, so the pre-check folds exactly what its dispatch will.
        let spawn = board.job_for_turn(&turn.id)?.and_then(|j| j.spawn_override);
        let target = RunnerTarget {
            role,
            build_id: turn.build_id.as_deref(),
            spawn: spawn.as_ref(),
        };
        let runner = board
            .preview_effective_runner(&target, &self.config.resolve_role(role))?
            .runner;
        let workdir = if turn.build_id.is_some() {
            let Some(home)=board.conn().query_row(
                "SELECT home FROM instances i JOIN turn_runs t ON i.id=t.instance_id WHERE t.id=?",
                [&turn.id],|r|r.get::<_,String>(0)
            ).optional()? else{return Ok(None)};
            PathBuf::from(home)
        } else {
            self.repo_root.to_path_buf()
        };
        Ok(Some(resume_context_for(self.config, &runner, &workdir)))
    }

    /// Full startup reconciliation (runtime.md §1 steps 1-5), before the first dispatch.
    pub fn startup(&self, board: &mut Board) -> Result<ReconcileReport> {
        let mut report = ReconcileReport::default();
        self.r1(board, &mut report)?;
        let mut turns = board.open_unheld_turns()?;
        turns.retain(|t| !self.own_live_turns.contains(&t.id));
        turns.extend(board.held_turns(HoldScope::All)?);
        for turn in turns {
            self.r2_turn(board, &turn, &mut report)?;
        }
        for job in board.running_jobs_needing_repair()? {
            let ctx = match job.turn_id.as_deref() {
                Some(tid) => match board.get_turn_run(tid)? {
                    Some(t) => self.resume_ctx(board, &t)?,
                    None => None,
                },
                None => None,
            };
            if let RepairResult::Repaired(_) =
                board.repair_job_for_ended_turn(&job.id, ctx, self.guard)?
            {
                report.jobs_repaired += 1;
                (self.log)(format!(
                    "[ab up] reconcile: repaired running job `{}` whose turn had ended",
                    job.id
                ));
            }
        }
        let (requeued, completed) = board.repair_running_wakes(self.guard)?;
        report.wakes_requeued += requeued;
        report.wakes_completed += completed;
        report.leases_cleaned += board.cleanup_stale_turn_leases(self.guard)?;
        board.retry_hold_leases(self.guard)?;
        report.superseded += board.supersede_resolved_requests(self.guard)?;
        Ok(report)
    }

    /// Per-tick pass: R1, then R2 over held turns only (open unheld turns belong to our own
    /// workers once startup has run), hold-lease retries, and the end-of-tick supersede sweep.
    pub fn tick(&self, board: &mut Board) -> Result<ReconcileReport> {
        let mut report = ReconcileReport::default();
        self.r1(board, &mut report)?;
        let held = board.held_turns(HoldScope::All)?;
        for turn in &held {
            self.r2_turn(board, turn, &mut report)?;
        }
        if !held.is_empty() {
            board.retry_hold_leases(self.guard)?;
        }
        report.superseded += board.supersede_resolved_requests(self.guard)?;
        Ok(report)
    }

    /// R1: pending `--assume-dead` batches. Classification is read-only; no signal is sent.
    pub fn r1(&self, board: &mut Board, report: &mut ReconcileReport) -> Result<()> {
        let batches = board.pending_reconcile_batches()?;
        if batches.is_empty() {
            return Ok(());
        }
        report.superseded += board.supersede_resolved_requests(self.guard)?;
        let classifier = ProcClassifier::new(self.procfs);
        for batch in batches {
            let pending: Vec<_> = board
                .list_reconcile_requests(Some(&batch))?
                .into_iter()
                .filter(|r| r.status == "pending")
                .collect();
            let mut classes = Vec::new();
            for req in &pending {
                let Some(turn) = board.get_turn_run(&req.turn_id)? else {
                    continue;
                };
                if turn.ended_at.is_some() || turn.reconcile_hold.is_none() {
                    continue;
                }
                classes.push((
                    req.clone(),
                    turn.clone(),
                    classifier.classify_turn(&TurnIdentity::from_turn(&turn)),
                ));
            }
            self.r1_batch(board, &batch, classes, report)?;
        }
        Ok(())
    }

    /// Decides one classified batch (split out so tests can resolve a turn between
    /// classification and the apply transaction).
    pub fn r1_batch(
        &self,
        board: &mut Board,
        batch: &str,
        classes: Vec<(
            crate::board::lifecycle::ReconcileRequest,
            TurnRun,
            TurnClass,
        )>,
        report: &mut ReconcileReport,
    ) -> Result<()> {
        let live: Vec<_> = classes
            .iter()
            .filter_map(|(req, _, c)| match c {
                TurnClass::AnyVerifiedAlive { members, unknowns } => {
                    Some((req.turn_id.clone(), members.clone(), unknowns.clone()))
                }
                _ => None,
            })
            .collect();
        if !live.is_empty() {
            let actor = classes
                .first()
                .map(|(r, _, _)| r.actor.clone())
                .unwrap_or_default();
            let reason = classes
                .first()
                .map(|(r, _, _)| r.reason.clone())
                .unwrap_or_default();
            let result = serde_json::json!({
                "refused": "verified live member(s)",
                "live": live.iter().map(|(t, members, unknowns)| serde_json::json!({
                    "turn_id": t,
                    "members": members.iter().map(|m| serde_json::json!({"pid": m.pid, "starttime": m.starttime})).collect::<Vec<_>>(),
                    "unknown_reasons": unknowns,
                })).collect::<Vec<_>>(),
            })
            .to_string();
            let pids = live
                .iter()
                .flat_map(|(_, m, _)| m.iter().map(|m| format!("{}@{}", m.pid, m.starttime)))
                .collect::<Vec<_>>()
                .join(", ");
            let notice = format!(
                "`ab build reconcile --assume-dead` by `{actor}` was refused: verified live process(es) {pids} still belong to the held turn(s). Reason given: {reason}. Nothing was changed; the normal reaper keeps re-scanning."
            );
            if board.refuse_reconcile_batch(batch, &result, &notice, self.guard)? > 0 {
                (self.log)(format!(
                    "[ab up] reconcile: refused assume-dead batch `{batch}` (live: {pids})"
                ));
                report.refused_batches.push(batch.to_string());
            }
            return Ok(());
        }
        for (req, turn, class) in classes {
            let TurnClass::Unverifiable(reasons) = class else {
                // ProvenDead: R2 resolves it through the normal path; the sweep supersedes.
                continue;
            };
            let ctx = self.resume_ctx(board, &turn)?;
            match board.apply_assume_dead(&req.id, &reasons, ctx, self.guard)? {
                ApplyResult::Applied(_) => {
                    (self.log)(format!(
                        "[ab up] reconcile: applied assume-dead `{}` to turn `{}` ({})",
                        req.id, turn.id, req.actor
                    ));
                    report.applied.push((req.id.clone(), turn.id.clone()));
                    // Informational, after commit; the DB columns are authoritative, so the
                    // footer copies the finalized row's duration and end time.
                    if let Some(path) = self.transcript_path(&turn)
                        && let Some(row) = board.get_turn_run(&turn.id)?
                    {
                        let _ = append_footer_if_missing(
                            &path,
                            &format!("assumed-dead (manual: {})", req.actor),
                            row.duration_ms.unwrap_or(0).max(0) as u64,
                            row.ended_at.as_deref().unwrap_or_default(),
                        );
                    }
                }
                ApplyResult::Superseded | ApplyResult::Fenced => {}
            }
        }
        Ok(())
    }

    /// R2 for one turn: reap, then finalize when proven dead or hold.
    pub fn r2_turn(
        &self,
        board: &mut Board,
        turn: &TurnRun,
        report: &mut ReconcileReport,
    ) -> Result<()> {
        let id = TurnIdentity::from_turn(turn);
        match self.reaper().scan_orphans(&id) {
            ScanOutcome::Held(reason) => {
                if turn.reconcile_hold.is_none() {
                    (self.log)(format!(
                        "[ab up] reconcile: holding orphaned turn `{}` ({}): {reason}",
                        turn.id, turn.actor
                    ));
                }
                board.place_hold(&turn.id, &reason, self.guard)?;
                report.held.push((turn.id.clone(), reason));
            }
            ScanOutcome::Killed(members) => {
                (self.log)(format!(
                    "[ab up] reconcile: orphan group of turn `{}` killed ({} process(es))",
                    turn.id,
                    members.len()
                ));
                report.killed.push((turn.id.clone(), members));
                self.finalize_proven_dead(board, turn, report)?;
            }
            ScanOutcome::ProvenDead => self.finalize_proven_dead(board, turn, report)?,
        }
        Ok(())
    }

    /// Proven dead: footer-derived outcome (or `interrupted: orphaned`, appended), session
    /// backfill, then the shared completion transaction.
    pub fn finalize_proven_dead(
        &self,
        board: &mut Board,
        turn: &TurnRun,
        report: &mut ReconcileReport,
    ) -> Result<()> {
        let path = self.transcript_path(turn);
        let footer = path
            .as_deref()
            .and_then(|p| read_authoritative_footer(p).ok().flatten());
        // One finalization timestamp shared by the footer and the `turn_runs` row. An existing
        // footer (the runner's, or ours from an attempt that crashed or was fenced before the
        // DB commit) carries its own validated `ended`, so a retry reuses it rather than
        // stamping a later time that would disagree with the footer's `duration_ms`.
        let (classified, duration_ms, note, ended) = match &footer {
            Some(f) => (f.classify(), f.duration_ms as i64, None, f.ended.clone()),
            None => {
                // Wall-clock from launch to now (includes any supervisor downtime).
                let ended_at = Utc::now();
                let ended = ended_at.to_rfc3339();
                let duration_ms = wall_clock_ms(&turn.started_at, ended_at);
                if let Some(p) = path.as_deref() {
                    let _ = append_footer_if_missing(p, "orphaned", duration_ms as u64, &ended);
                }
                (
                    Classified::new(
                        TurnOutcome::Interrupted,
                        Some(OutcomeCause::Orphaned),
                        Some(-1),
                    ),
                    duration_ms,
                    Some("interrupted: orphaned".to_string()),
                    ended,
                )
            }
        };
        let (observed, header) = match path.as_deref() {
            Some(p) if p.exists() => {
                read_transcript_sessions(p, &turn.runner).unwrap_or((None, None))
            }
            _ => (None, None),
        };
        if turn.proc_pgid.is_none() && observed.is_none() {
            // Crash before the identity write and no Init record: the CLI never started a
            // session, so a preassigned ID must not make the turn resumable.
            board.clear_turn_session_id(&turn.id, self.guard)?;
        } else if turn.runner_session_id.is_none()
            && let Some(session) = observed.or(header)
        {
            board.set_turn_session_id(&turn.id, &session, SessionSource::Observed, self.guard)?;
        }
        let (tail_excerpt, primary_tail_excerpt) =
            self.recovered_coordinator_tails(board, turn, path.as_deref(), &classified);
        let input = CompletionInput {
            coordinator_failure: None,
            turn_id: turn.id.clone(),
            classified,
            duration_ms,
            transcript_path: None,
            usage: None,
            tail_excerpt,
            primary_tail_excerpt,
            error: None,
            supervisor_holder: self.guard.map(str::to_string),
            resume_ctx: self.resume_ctx(board, turn)?,
            note,
        };
        if let CompletionResult::Completed(summary) = board.complete_turn_at(&input, &ended)? {
            let outcome = summary
                .outcome
                .map(|o| o.as_str().to_string())
                .unwrap_or_default();
            let cause = summary.cause.map(|c| c.as_str().to_string());
            (self.log)(format!(
                "[ab up] reconcile: finalized orphaned turn `{}` ({}) as {outcome}{}",
                turn.id,
                turn.actor,
                cause
                    .as_deref()
                    .map(|c| format!(": {c}"))
                    .unwrap_or_default()
            ));
            report.finalized.push((turn.id.clone(), outcome, cause));
        }
        Ok(())
    }
}

impl Reconciler<'_> {
    /// Transcript tails for a recovered failed/timed-out coordinator turn, which the completion
    /// transaction runs the ADR 009 transition for without the worker's facts:
    /// - `lead:*` (T-85): the turn's own tail, the same bounded tail the live worker quotes in
    ///   the `#escalations` notice. Empty for a resume failure, which is retried fresh rather
    ///   than escalated.
    /// - reactive `director` (T-58), from its persisted launch facts: the turn's own tail, plus
    ///   (for a fallback attempt) the primary turn's tail. Empty for legacy rows, which requeue
    ///   without a notice.
    ///
    /// Empty for every other turn and outcome.
    fn recovered_coordinator_tails(
        &self,
        board: &Board,
        turn: &TurnRun,
        path: Option<&Path>,
        classified: &Classified,
    ) -> (String, String) {
        if !matches!(
            classified.outcome,
            TurnOutcome::Failed | TurnOutcome::TimedOut
        ) {
            return (String::new(), String::new());
        }
        if turn.actor.starts_with("lead:")
            || (turn.build_id.is_none() && turn.director_launch.is_none())
        {
            // Mirrors the completion transaction's resume-failure gate (no escalation).
            if turn.resumed_from_turn_id.is_some() && classified.outcome == TurnOutcome::Failed {
                return (String::new(), String::new());
            }
            let tail = path
                .map(|p| transcript_failure_tail(p, FAILURE_TAIL_MAX_BYTES))
                .unwrap_or_default();
            return (tail, String::new());
        }
        if turn.director_launch.is_none() {
            return (String::new(), String::new());
        }
        let Some(facts) = turn
            .director_launch
            .as_deref()
            .and_then(DirectorLaunchFacts::parse)
        else {
            return (String::new(), String::new());
        };
        let tail = path
            .map(|p| transcript_failure_tail(p, FAILURE_TAIL_MAX_BYTES))
            .unwrap_or_default();
        let launch = facts.effective();
        let primary = match launch.selected_override.as_ref() {
            Some(sel) if launch.is_director_fallback() => {
                super::primary_failure_tail(board, self.repo_root, sel)
            }
            _ => String::new(),
        };
        (tail, primary)
    }
}

/// Appends a reconciliation footer block (`interrupted: <value>`, `exit_code: -1`, the given
/// `duration_ms` and `ended`) unless the transcript already ends with a complete one. A partial
/// last line is terminated first so the marker starts a line. Best effort: a missing transcript
/// is left alone.
pub fn append_footer_if_missing(
    path: &Path,
    interrupted: &str,
    duration_ms: u64,
    ended: &str,
) -> Result<bool> {
    if !path.exists() || read_authoritative_footer(path)?.is_some() {
        return Ok(false);
    }
    let mut file = OpenOptions::new().read(true).append(true).open(path)?;
    let len = file.metadata()?.len();
    let mut needs_newline = false;
    if len > 0 {
        file.seek(SeekFrom::Start(len - 1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        needs_newline = last[0] != b'\n';
    }
    let footer = TurnFooter {
        spawn_error: None,
        interrupted: Some(interrupted.to_string()),
        cancel: None,
        exit_code: -1,
        timed_out: false,
        duration_ms,
        ended: ended.to_string(),
        ..TurnFooter::default()
    };
    let mut block = String::new();
    if needs_newline {
        block.push('\n');
    }
    block.push_str(&footer.render());
    file.write_all(block.as_bytes())?;
    file.flush()?;
    Ok(true)
}

#[cfg(test)]
#[path = "reconcile/tests.rs"]
mod tests;
