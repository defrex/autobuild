//! The resumable finalization executor (T-63, `docs/design/forge.md` §5).
//!
//! [`finalize_merged_build`] = [`Board::commit_build_finalization`] (one atomic commit that marks
//! the build merged and inserts the `build_finalizations` journal) followed by
//! [`run_finalization`], which runs every owed post-commit effect (cleanup, external ticket,
//! target refresh, parent integration, `#intake`, notices) exactly once. Each step is idempotent
//! and its Board side is a compare-and-set in the same guarded, claim-checked transaction as any
//! message it posts, so a crash at any point leaves either nothing or a resumable journal row.
//! Recovery = run the executor on every incomplete row (Supervisor startup, the finalizer
//! thread, and any CLI or event retry).

pub(crate) mod terminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::board::finalize::{
    ApprovalContext, BuildFinalization, ClaimOutcome, CommitOutcome, FinalizeClaim, FinalizeCommit,
    FinalizeSource, FinalizeStep, NOTICES_DEFERRED_POSTED, STEP_DONE, STEP_NOT_APPLICABLE,
    STEP_PENDING, ShaKind, StepPost, StepTx, TicketFailure, TicketFailureOutcome,
    append_last_error_tx, cas_step_tx, complete_if_settled_tx, get_finalization_tx, post_all_tx,
    record_cleanup_done_tx, record_ticket_failure_tx, run_intake_step_tx,
};
use crate::board::forge::Guarded;
use crate::board::queries::channel_for_build_conn;
use crate::board::{Attachment, Board, Build, PostOptions, TurnRun};
use crate::config::Config;
use crate::forge::ForgeText;
use crate::git;
use crate::tickets::adapter::{SessionStopped, TicketAdapterClient};
use crate::tickets::wire_ticket_to_board;
use ab_ticket_protocol::TicketUpdateParams;

/// External ticket transition attempts before the step is marked `failed`.
pub const TICKET_MAX_ATTEMPTS: i64 = 3;
/// Base backoff of the ticket step (`30s·2^(n-1)`).
pub const TICKET_BACKOFF_BASE_SECS: i64 = 30;
/// Backoff of the parent step while an earlier executor's Git child holds the parent lock.
pub const PARENT_LOCK_BACKOFF_SECS: i64 = 5;
/// Bound for each cleanup Git child (`worktree remove`, `branch -D` incl. its hooks).
pub const CLEANUP_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

// --- Hooks -------------------------------------------------------------------------------------

/// Points at which [`FinalizeHooks`] (and the debug-only `AB_TEST_FINALIZE_*` env hooks) fire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizePoint {
    BeforeCommit,
    AfterCommit,
    BeforeStep(FinalizeStep),
    AfterStep(FinalizeStep),
    BeforeDestructiveGit(FinalizeStep),
    /// After the parent `--ff-only` and HEAD read, before the fenced Board tx (Phase 8).
    ParentAfterGit,
    /// Immediately before either parent publish tx (`p_held` / `p_free`).
    BeforeParentPublish(&'static str),
    /// After a successful external `ticket.update`, before the fenced ticket publish tx.
    BeforeTicketPublish,
}

impl FinalizePoint {
    /// Stable snake_case name used by `AB_TEST_FINALIZE_ABORT_AT` / `_PAUSE_AT`.
    pub fn name(&self) -> String {
        match self {
            Self::BeforeCommit => "before_commit".into(),
            Self::AfterCommit => "after_commit".into(),
            Self::BeforeStep(s) => format!("before_{}", s.as_str()),
            Self::AfterStep(s) => format!("after_{}", s.as_str()),
            Self::BeforeDestructiveGit(s) => format!("before_destructive_git_{}", s.as_str()),
            Self::ParentAfterGit => "parent_after_git".into(),
            Self::BeforeParentPublish(v) => format!("before_parent_publish_{v}"),
            Self::BeforeTicketPublish => "before_ticket_publish".into(),
        }
    }
}

/// Test-only fault injection: an `Err` simulates a crash at that point.
#[doc(hidden)]
pub type FinalizeHooks = Arc<dyn Fn(&FinalizePoint) -> Result<()> + Send + Sync>;

fn fire(hooks: Option<&FinalizeHooks>, point: FinalizePoint) -> Result<()> {
    #[cfg(debug_assertions)]
    debug_env_hooks(&point);
    match hooks {
        Some(h) => h(&point),
        None => Ok(()),
    }
}

/// Debug-build environment hooks for subprocess crash tests:
/// - `AB_TEST_FINALIZE_ABORT_AT=<point>` kills this process with **SIGKILL** at `<point>` (Unix;
///   `abort()` elsewhere): no unwinding, destructors, atexit handlers or clean SQLite close, the
///   same as the OOM killer or `kill -9`.
/// - `AB_TEST_FINALIZE_PAUSE_AT=<point>:<dir>` writes `<dir>/<pid>.paused` and waits for
///   `<dir>/release`.
///
/// Rule: test-induced crashes must use SIGKILL, never abort/SIGABRT/SIGSEGV (those dump core and
/// trigger desktop crash reporters).
/// Fires only the debug env hooks at `point` (commit paths that take no [`FinalizeHooks`]).
pub(crate) fn fire_env_point(point: &FinalizePoint) {
    #[cfg(debug_assertions)]
    debug_env_hooks(point);
    #[cfg(not(debug_assertions))]
    let _ = point;
}

#[cfg(debug_assertions)]
fn debug_env_hooks(point: &FinalizePoint) {
    let name = point.name();
    if std::env::var("AB_TEST_FINALIZE_ABORT_AT").ok().as_deref() == Some(name.as_str()) {
        eprintln!("[ab test] AB_TEST_FINALIZE_ABORT_AT={name}: SIGKILL");
        #[cfg(unix)]
        // SAFETY: `kill`/`getpid` take plain integers; SIGKILL never returns control here.
        unsafe {
            libc::kill(libc::getpid(), libc::SIGKILL);
        }
        // Unreachable on Unix; the only crash primitive elsewhere.
        std::process::abort();
    }
    if let Ok(spec) = std::env::var("AB_TEST_FINALIZE_PAUSE_AT")
        && let Some((at, dir)) = spec.split_once(':')
        && at == name
    {
        let dir = PathBuf::from(dir);
        let _ = std::fs::write(dir.join(format!("{}.paused", std::process::id())), &name);
        while !dir.join("release").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

// --- Cleanup gate ------------------------------------------------------------------------------

/// Cleanup gate verdict (B2, fail closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Clear,
    Deferred { turns: Vec<TurnRun>, reason: String },
}

/// Decides whether the merged build's worktree may be removed now.
pub trait CleanupGate {
    fn check(&self, board: &mut Board, build: &Build, guard: Option<&str>) -> Result<Gate>;
}

/// CLI processes have no workers: any open turn row for the build defers cleanup.
pub struct CliGate;

impl CleanupGate for CliGate {
    fn check(&self, board: &mut Board, build: &Build, _guard: Option<&str>) -> Result<Gate> {
        let open = board.open_turns_for_build(&build.id)?;
        Ok(if open.is_empty() {
            Gate::Clear
        } else {
            Gate::Deferred {
                reason: deferred_reason(&open),
                turns: open,
            }
        })
    }
}

/// `turn `<id>` (`<actor>`) is still running` (joined), shared by gates and notices.
pub fn deferred_reason(turns: &[TurnRun]) -> String {
    let parts: Vec<String> = turns
        .iter()
        .map(|t| {
            let held = if t.reconcile_hold.is_some() {
                " (held for reconciliation)"
            } else {
                ""
            };
            format!("turn `{}` (`{}`){held}", t.id, t.actor)
        })
        .collect();
    let verb = if turns.len() == 1 { "is" } else { "are" };
    format!("{} {verb} still running", parts.join(", "))
}

// --- Context / outcome -------------------------------------------------------------------------

/// Who runs the executor (decides the per-run claim token).
#[derive(Debug, Clone)]
pub enum Claimant {
    /// The Supervisor finalizer (`finalize|<holder>|<nonce>`).
    Supervisor { holder: String },
    /// A CLI process (`finalize-cli|<pid>|<nonce>`).
    Cli,
}

impl Claimant {
    fn token(&self) -> String {
        let nonce = Uuid::new_v4().simple().to_string();
        match self {
            Self::Supervisor { holder } => format!("finalize|{holder}|{}", &nonce[..12]),
            Self::Cli => format!("finalize-cli|{}|{}", std::process::id(), &nonce[..12]),
        }
    }
}

pub struct FinalizeCtx<'a> {
    /// Supervisor ownership guard (`None` for CLI paths, authorized by actor checks).
    pub guard: Option<String>,
    pub claimant: Claimant,
    pub cleaner: &'a dyn CleanupGate,
    pub stop: Option<Arc<AtomicBool>>,
    #[doc(hidden)]
    pub hooks: Option<FinalizeHooks>,
    /// Skip a row whose `next_attempt_at` is in the future (Supervisor passes). CLI retries are
    /// explicit and run immediately.
    pub respect_backoff: bool,
    /// Exhaust the ticket step's remaining attempts inline (CLI: report a failed upstream
    /// transition in the same invocation instead of deferring it to a backoff).
    pub ticket_inline_retries: bool,
}

impl<'a> FinalizeCtx<'a> {
    /// The CLI context: unguarded, `CliGate`, inline ticket retries, no backoff.
    pub fn cli(cleaner: &'a dyn CleanupGate) -> Self {
        Self {
            guard: None,
            claimant: Claimant::Cli,
            cleaner,
            stop: None,
            hooks: None,
            respect_backoff: false,
            ticket_inline_retries: true,
        }
    }

    fn stopped(&self) -> bool {
        self.stop.as_ref().is_some_and(|s| s.load(Ordering::SeqCst))
    }

    fn guard(&self) -> Option<&str> {
        self.guard.as_deref()
    }
}

/// Where the repository lives and how it is configured.
#[derive(Clone, Copy)]
pub struct FinalizeEnv<'a> {
    pub repo_root: &'a Path,
    pub config: &'a Config,
}

/// How an executor run ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RunStatus {
    /// Every step is terminal (`completed_at` set).
    Completed,
    /// Some step is deferred or backing off; a later pass resumes it.
    Pending,
    /// `stop` was set: interrupted steps stay pending with no attempt counted.
    Interrupted,
    /// The supervisor lease no longer belongs to this executor's guard.
    Fenced,
    /// The per-run claim expired or was taken over mid-run.
    OwnershipLost,
    /// Another executor holds `finalize:<slug>`.
    InProgressElsewhere { claimant: String },
}

/// The durable cleanup result as reported to callers (never claims removal on a warning).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum CleanupReport {
    Done,
    Deferred { turns: Vec<String>, reason: String },
    Failed { warning: String },
}

/// Parent integration result recorded in `build_finalizations.parent_result`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParentResult {
    pub slug: String,
    pub verify_invalidated: bool,
    pub error: Option<String>,
    /// Phase 8 `parent_sync` result (`synced`, `busy`, `dirty`, ...), when it ran.
    pub sync: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FinalizeOutcome {
    /// The build was already merged with a complete (or absent) journal: zero writes.
    pub already_finalized: bool,
    /// This call resumed an incomplete journal instead of committing.
    pub resumed: bool,
    /// This call's commit won the `merged` CAS.
    pub committed: bool,
    pub finalization_complete: bool,
    pub status: RunStatus,
    pub build: Build,
    pub journal: Option<BuildFinalization>,
    pub cleanup: Option<CleanupReport>,
    pub ticket: Option<String>,
    pub parent_build_slug: Option<String>,
    pub parent_verify_invalidated: bool,
    pub parent_update_error: Option<String>,
    pub parent_sync: Option<String>,
    pub target_ref_refresh: Option<String>,
    pub warnings: Vec<String>,
}

// --- Commit inputs -----------------------------------------------------------------------------

/// SHAs recorded for a landing (A5).
#[derive(Debug, Clone)]
pub struct FinalizeShas {
    pub merged_sha: Option<String>,
    pub sha_kind: ShaKind,
    pub approved_sha: Option<String>,
}

impl FinalizeShas {
    /// `pr.merge` result: the forge's merge commit, else the verified PR head (A5).
    pub fn from_pr_merge(merge_commit_sha: Option<String>, head_sha: &str) -> Self {
        match merge_commit_sha.filter(|s| !s.is_empty()) {
            Some(sha) => Self {
                merged_sha: Some(sha),
                sha_kind: ShaKind::ForgeMergeCommit,
                approved_sha: Some(head_sha.to_string()),
            },
            None => Self {
                merged_sha: Some(head_sha.to_string()),
                sha_kind: ShaKind::PrHeadFallback,
                approved_sha: Some(head_sha.to_string()),
            },
        }
    }

    /// An observed merged PR (`event.pr_merged` / `pr.get`): merge commit, else PR head, else
    /// unknown. Never infer authorization from a cached Build head.
    pub fn from_pr_fields(
        merge_commit_sha: Option<&str>,
        pr_head_sha: Option<&str>,
        _build_head: Option<&str>,
    ) -> Self {
        let nonempty = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(str::to_string);
        if let Some(sha) = nonempty(merge_commit_sha) {
            return Self {
                merged_sha: Some(sha),
                sha_kind: ShaKind::ForgeMergeCommit,
                approved_sha: nonempty(pr_head_sha),
            };
        }
        if let Some(sha) = nonempty(pr_head_sha) {
            return Self {
                merged_sha: Some(sha.clone()),
                sha_kind: ShaKind::PrHeadFallback,
                approved_sha: Some(sha),
            };
        }
        Self {
            merged_sha: None,
            sha_kind: ShaKind::BuildHeadFallback,
            approved_sha: None,
        }
    }

    pub fn from_pr(pr: &ab_forge_protocol::WirePullRequest, _build_head: Option<&str>) -> Self {
        Self::from_pr_fields(
            pr.merge_commit_sha.as_deref(),
            Some(pr.head_sha.as_str()),
            None,
        )
    }
}

/// Everything a finalization commit needs from its caller.
#[derive(Debug, Clone)]
pub struct FinalizeRequest {
    pub source: FinalizeSource,
    pub actor: String,
    pub summary: String,
    pub shas: FinalizeShas,
    pub pr_backed: bool,
    pub pr_number: Option<i64>,
    pub merged_by: Option<String>,
    pub approval: ApprovalContext,
}

/// Commit (or detect an earlier commit) and run the executor (forge.md §5.2).
///
/// `AlreadyMerged` with an incomplete journal **resumes** it (A4: a retry never suppresses
/// pending recovery); with a complete or absent journal it returns `already_finalized = true`
/// with zero writes.
pub fn finalize_merged_build(
    board: &mut Board,
    env: FinalizeEnv<'_>,
    slug: &str,
    req: &FinalizeRequest,
    ctx: &FinalizeCtx<'_>,
) -> Result<Guarded<FinalizeOutcome>> {
    let build = board
        .get_build_by_slug(slug)?
        .with_context(|| format!("build not found: {slug}"))?;
    finalize_change(
        board,
        env,
        slug,
        &board.single_change(&build.id)?,
        req,
        ctx,
        None,
    )
}
pub(crate) fn finalize_change(
    board: &mut Board,
    env: FinalizeEnv<'_>,
    slug: &str,
    change: &crate::board::Change,
    req: &FinalizeRequest,
    ctx: &FinalizeCtx<'_>,
    target_lease: Option<crate::board::changes::LandingLease>,
) -> Result<Guarded<FinalizeOutcome>> {
    change.check_root(env.repo_root)?;
    fire(ctx.hooks.as_ref(), FinalizePoint::BeforeCommit)?;
    let commit = finalize_commit_for(env, &change.build_id, req);
    let outcome = match board.commit_change(ctx.guard(), &commit, Some(change))? {
        Guarded::Fenced => return Ok(Guarded::Fenced),
        Guarded::Done(o) => o,
    };
    // Remote refresh and parent sync acquire their own target lease.
    drop(target_lease);
    finish_after_commit(board, env, slug, ctx, outcome)
}

/// The journal commit inputs for `req` under `env`'s configuration.
pub fn finalize_commit_for(
    env: FinalizeEnv<'_>,
    build_id: &str,
    req: &FinalizeRequest,
) -> FinalizeCommit {
    FinalizeCommit {
        build_id: build_id.to_string(),
        source: req.source,
        actor: req.actor.clone(),
        summary: req.summary.clone(),
        merged_sha: req.shas.merged_sha.clone(),
        sha_kind: req.shas.sha_kind,
        approved_sha: req.shas.approved_sha.clone(),
        pr_backed: req.pr_backed,
        pr_number: req.pr_number,
        merged_by: req.merged_by.clone(),
        ticket_external: env.config.tickets.source != "local",
        refresh_eligible: env.config.forge.is_enabled(),
        approval: req.approval.clone(),
    }
}

fn finish_after_commit(
    board: &mut Board,
    env: FinalizeEnv<'_>,
    slug: &str,
    ctx: &FinalizeCtx<'_>,
    outcome: CommitOutcome,
) -> Result<Guarded<FinalizeOutcome>> {
    match outcome {
        CommitOutcome::Committed { build, journal, .. } if journal.is_complete() => {
            let mut out = base_outcome(build, Some(journal));
            out.committed = true;
            Ok(Guarded::Done(out))
        }
        CommitOutcome::Committed { .. } => {
            fire(ctx.hooks.as_ref(), FinalizePoint::AfterCommit)?;
            let mut out = run_finalization(board, env, slug, ctx)?;
            out.committed = true;
            Ok(Guarded::Done(out))
        }
        CommitOutcome::AlreadyMerged { build, journal } => match journal {
            Some(j) if !j.is_complete() => {
                let mut out = run_finalization(board, env, slug, ctx)?;
                out.resumed = true;
                Ok(Guarded::Done(out))
            }
            journal => Ok(Guarded::Done(already_finalized_outcome(build, journal))),
        },
    }
}

pub(crate) fn already_finalized_outcome(
    build: Build,
    journal: Option<BuildFinalization>,
) -> FinalizeOutcome {
    let mut out = base_outcome(build, journal);
    out.already_finalized = true;
    out
}

fn base_outcome(build: Build, journal: Option<BuildFinalization>) -> FinalizeOutcome {
    let complete = journal.as_ref().is_none_or(BuildFinalization::is_complete);
    let parent = journal
        .as_ref()
        .and_then(|j| j.parent_result.as_deref())
        .and_then(|r| serde_json::from_str::<ParentResult>(r).ok());
    FinalizeOutcome {
        already_finalized: false,
        resumed: false,
        committed: false,
        finalization_complete: complete,
        status: if complete {
            RunStatus::Completed
        } else {
            RunStatus::Pending
        },
        cleanup: journal
            .as_ref()
            .filter(|j| j.cleanup_state != STEP_NOT_APPLICABLE)
            .map(cleanup_report_from_journal),
        ticket: journal.as_ref().map(|j| j.ticket_state.clone()),
        parent_build_slug: parent.as_ref().map(|p| p.slug.clone()),
        parent_verify_invalidated: parent.as_ref().is_some_and(|p| p.verify_invalidated),
        parent_update_error: parent.as_ref().and_then(|p| p.error.clone()),
        parent_sync: parent.and_then(|p| p.sync),
        target_ref_refresh: journal.as_ref().map(|j| j.refresh_state.clone()),
        build,
        journal,
        warnings: Vec::new(),
    }
}

fn cleanup_report_from_journal(j: &BuildFinalization) -> CleanupReport {
    match (j.cleanup_state.as_str(), j.cleanup_result.as_deref()) {
        (STEP_DONE, Some(r)) if r.starts_with("warn:") => CleanupReport::Failed {
            warning: r.trim_start_matches("warn:").trim().to_string(),
        },
        (STEP_DONE, _) => CleanupReport::Done,
        _ => CleanupReport::Deferred {
            turns: Vec::new(),
            reason: j
                .last_error
                .clone()
                .unwrap_or_else(|| "cleanup pending".to_string()),
        },
    }
}

// --- Executor ----------------------------------------------------------------------------------

enum StepResult {
    /// The step reached a terminal state (or was already terminal).
    Advanced,
    /// Left pending (deferred or backing off).
    Pending,
    Stop(RunStatus),
}

fn step_tx_status<T>(r: StepTx<T>) -> std::result::Result<T, RunStatus> {
    match r {
        StepTx::Done(v) => Ok(v),
        StepTx::Fenced => Err(RunStatus::Fenced),
        StepTx::ClaimLost => Err(RunStatus::OwnershipLost),
    }
}

struct Run<'a, 'b> {
    board: &'a mut Board,
    env: FinalizeEnv<'a>,
    ctx: &'a FinalizeCtx<'b>,
    claim: FinalizeClaim,
    build: Build,
    warnings: Vec<String>,
    deferred: Option<(Vec<String>, String)>,
}

/// Runs every pending step of `slug`'s journal once (forge.md §5.2). Never returns `Err` for an
/// effect failure: effects retry or fail durably. `Err` means a Board/SQL error or an injected
/// test crash; the claim is released best-effort in that case.
pub fn run_finalization(
    board: &mut Board,
    env: FinalizeEnv<'_>,
    slug: &str,
    ctx: &FinalizeCtx<'_>,
) -> Result<FinalizeOutcome> {
    let build = board
        .get_build_by_slug(slug)?
        .with_context(|| format!("build not found: {slug}"))?;
    board.single_change(&build.id)?.check_root(env.repo_root)?;
    let journal = board.get_build_finalization(&build.id)?;
    let Some(journal) = journal else {
        return Ok(already_finalized_outcome(build, None));
    };
    if journal.is_complete() {
        return Ok(already_finalized_outcome(build, Some(journal)));
    }
    if ctx.respect_backoff
        && journal
            .next_attempt_at
            .as_deref()
            .is_some_and(|t| t > crate::board::now_rfc3339().as_str())
    {
        return Ok(base_outcome(build, Some(journal)));
    }

    let claim = FinalizeClaim {
        slug: build.slug.clone(),
        token: ctx.claimant.token(),
    };
    match board.acquire_finalize_claim(ctx.guard(), &claim)? {
        Guarded::Fenced => {
            let mut out = base_outcome(build, Some(journal));
            out.status = RunStatus::Fenced;
            return Ok(out);
        }
        Guarded::Done(ClaimOutcome::HeldBy(claimant)) => {
            let mut out = base_outcome(build, Some(journal));
            out.status = RunStatus::InProgressElsewhere { claimant };
            return Ok(out);
        }
        Guarded::Done(ClaimOutcome::Acquired) => {}
    }

    let mut run = Run {
        board,
        env,
        ctx,
        claim,
        build,
        warnings: Vec::new(),
        deferred: None,
    };
    let result = run.run_steps();
    let _ = run.board.release_finalize_claim(&run.claim);
    let status = result?;

    let build = run
        .board
        .get_build_by_slug(&run.build.id)?
        .context("build missing after finalization")?;
    let journal = run.board.get_build_finalization(&build.id)?;
    let mut out = base_outcome(build, journal);
    if let (Some((turns, reason)), Some(CleanupReport::Deferred { .. })) =
        (run.deferred.take(), out.cleanup.as_ref())
    {
        out.cleanup = Some(CleanupReport::Deferred { turns, reason });
    }
    out.warnings = run.warnings;
    out.status = match status {
        RunStatus::Completed | RunStatus::Pending if out.finalization_complete => {
            RunStatus::Completed
        }
        RunStatus::Completed => RunStatus::Pending,
        other => other,
    };
    Ok(out)
}

impl Run<'_, '_> {
    fn journal(&self) -> Result<BuildFinalization> {
        self.board
            .get_build_finalization(&self.build.id)?
            .context("finalization journal missing")
    }

    fn run_steps(&mut self) -> Result<RunStatus> {
        let mut status = RunStatus::Completed;
        for step in FinalizeStep::ALL {
            if self.ctx.stopped() {
                return Ok(RunStatus::Interrupted);
            }
            let j = self.journal()?;
            if j.is_complete() {
                break;
            }
            let runnable = match step {
                FinalizeStep::Notices => j.notices_state != STEP_DONE && j.effects_settled(),
                _ => !j.step_terminal(step),
            };
            if !runnable {
                if !j.step_terminal(step) {
                    status = RunStatus::Pending;
                }
                continue;
            }
            fire(self.ctx.hooks.as_ref(), FinalizePoint::BeforeStep(step))?;
            let r = match step {
                FinalizeStep::Cleanup => self.step_cleanup()?,
                FinalizeStep::Ticket => self.step_ticket(&j)?,
                FinalizeStep::Refresh => self.step_refresh()?,
                FinalizeStep::Parent => self.step_parent(&j)?,
                FinalizeStep::Intake => self.step_intake(&j)?,
                FinalizeStep::Notices => self.step_notices()?,
            };
            match r {
                StepResult::Advanced => {}
                StepResult::Pending => status = RunStatus::Pending,
                StepResult::Stop(s) => return Ok(s),
            }
            fire(self.ctx.hooks.as_ref(), FinalizePoint::AfterStep(step))?;
        }
        Ok(status)
    }

    fn guarded<T>(
        &mut self,
        f: impl FnOnce(&rusqlite::Transaction<'_>, &str) -> Result<T>,
    ) -> Result<std::result::Result<T, RunStatus>> {
        let guard = self.ctx.guard.clone();
        Ok(step_tx_status(self.board.finalize_step_tx(
            guard.as_deref(),
            &self.claim,
            f,
        )?))
    }

    // 1. cleanup ---------------------------------------------------------------------------------

    fn step_cleanup(&mut self) -> Result<StepResult> {
        let build_id = self.build.id.clone();
        let change = self.board.single_change(&build_id)?;
        let gate = self
            .ctx
            .cleaner
            .check(self.board, &self.build, self.ctx.guard())?;
        if let Gate::Deferred { turns, reason } = gate {
            return self.defer_cleanup(&turns, reason);
        }
        if !change.owns_worktree {
            let r = self.guarded(|tx, now| {
                record_cleanup_done_tx(tx, &build_id, "external")?;
                complete_if_settled_tx(tx, &build_id, now)
            })?;
            return Ok(match r {
                Ok(_) => StepResult::Advanced,
                Err(s) => StepResult::Stop(s),
            });
        }
        let Some(_lock) = terminal::cleanup_lock(
            self.board,
            &change,
            Some((self.env.repo_root, &self.build.slug)),
        )?
        else {
            return self.defer_cleanup(&[], "worktree writer lock held".into());
        };
        fire(
            self.ctx.hooks.as_ref(),
            FinalizePoint::BeforeDestructiveGit(FinalizeStep::Cleanup),
        )?;
        let guard = self.ctx.guard.clone();
        let open = match step_tx_status(self.board.authorize_destructive_step(
            guard.as_deref(),
            &self.claim,
            &build_id,
        )?) {
            Ok(open) => open,
            Err(s) => return Ok(StepResult::Stop(s)),
        };
        if !open.is_empty() {
            let reason = deferred_reason(&open);
            return self.defer_cleanup(&open, reason);
        }
        let wt = PathBuf::from(&change.worktree_path);
        let stop = self.ctx.stop.clone();
        let opts = git::BoundedGit::new(CLEANUP_GIT_TIMEOUT).with_stop(stop.as_deref());
        let mut errors = Vec::new();
        // Both operations are idempotent (missing targets are tolerated), so a stop leaves the
        // step pending and the next executor simply re-runs them.
        let repo_root = self.env.repo_root;
        let branch = change.branch.clone();
        let check = terminal::check_removal(self.board, &change, repo_root, opts);
        if self.ctx.stopped() || check.as_ref().is_err_and(git::is_git_stopped) {
            return Ok(StepResult::Stop(RunStatus::Interrupted));
        }
        let ops: [&dyn Fn() -> Result<()>; 2] = [
            &|| git::remove_worktree_bounded(repo_root, &wt, opts),
            &|| git::delete_branch_bounded(repo_root, &branch, opts),
        ];
        if let Err(err) = &check {
            errors.push(format!("{err:#}, cleanup skipped"));
        }
        for op in ops.into_iter().filter(|_| check.is_ok()) {
            if self.ctx.stopped() {
                return Ok(StepResult::Stop(RunStatus::Interrupted));
            }
            let res = op();
            if self.ctx.stopped() || res.as_ref().is_err_and(git::is_git_stopped) {
                return Ok(StepResult::Stop(RunStatus::Interrupted));
            }
            if let Err(e) = res {
                errors.push(format!("{e:#}"));
            }
        }
        let result = if errors.is_empty() {
            "removed".to_string()
        } else {
            format!("warn: {}", errors.join("; "))
        };
        let r = self.guarded(|tx, now| {
            record_cleanup_done_tx(tx, &build_id, &result)?;
            complete_if_settled_tx(tx, &build_id, now)
        })?;
        Ok(match r {
            Ok(_) => StepResult::Advanced,
            Err(s) => StepResult::Stop(s),
        })
    }

    fn defer_cleanup(&mut self, turns: &[TurnRun], reason: String) -> Result<StepResult> {
        let build_id = self.build.id.clone();
        let msg = format!("cleanup deferred: {reason}");
        let r = self.guarded(|tx, _| {
            tx.execute(
                "UPDATE build_finalizations SET last_error = ?2
                 WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1) AND last_error IS NOT ?2",
                rusqlite::params![build_id, msg],
            )?;
            Ok(())
        })?;
        if let Err(s) = r {
            return Ok(StepResult::Stop(s));
        }
        self.deferred = Some((turns.iter().map(|t| t.id.clone()).collect(), reason));
        Ok(StepResult::Pending)
    }

    // 2. ticket ----------------------------------------------------------------------------------

    fn step_ticket(&mut self, j: &BuildFinalization) -> Result<StepResult> {
        let Some(tid) = self.build.ticket_id.clone() else {
            let id = self.build.id.clone();
            let r = self.guarded(|tx, now| {
                cas_step_tx(tx, &id, FinalizeStep::Ticket, STEP_PENDING, STEP_DONE)?;
                complete_if_settled_tx(tx, &id, now)
            })?;
            return Ok(match r {
                Ok(_) => StepResult::Advanced,
                Err(s) => StepResult::Stop(s),
            });
        };
        if self.ctx.respect_backoff
            && j.next_attempt_at
                .as_deref()
                .is_some_and(|t| t > crate::board::now_rfc3339().as_str())
        {
            return Ok(StepResult::Pending);
        }
        loop {
            if self.ctx.stopped() {
                return Ok(StepResult::Stop(RunStatus::Interrupted));
            }
            let res = (|| -> Result<_> {
                self.board.bind_tracker(&self.env.config.tickets, false)?;
                let canonical = self.board.wire_id(&self.env.config.tickets, &tid)?;
                let params = TicketUpdateParams {
                    id: canonical.clone(),
                    status: Some("done".to_string()),
                    ..TicketUpdateParams::default()
                };
                let stop = self.ctx.stop.clone();
                let client = TicketAdapterClient::for_config(self.env.repo_root, self.env.config)
                    .map(|c| match stop {
                        Some(s) => c.with_stop(s),
                        None => c,
                    });
                let client = client?;
                let response = client.update_guarded(&params, || {
                    self.board.check_current_attempt(&tid, &self.build.id)
                })?;
                anyhow::ensure!(
                    response.value.ticket.id == canonical,
                    "adapter returned another ticket"
                );
                Ok(response)
            })();
            let build_id = self.build.id.clone();
            match res {
                Ok(res) => {
                    // Convert first, then publish the projection in the SAME fenced
                    // (supervisor + claim) transaction as the ticket CAS, freshness-checked so
                    // a delayed response never overwrites a newer ticket-watch projection.
                    let done = wire_ticket_to_board(
                        res.value.ticket,
                        &self.env.config.tickets.source,
                        &self.env.config.base_branch,
                    )
                    .ok();
                    fire(self.ctx.hooks.as_ref(), FinalizePoint::BeforeTicketPublish)?;
                    let r = self.guarded(|tx, now| {
                        if !cas_step_tx(
                            tx,
                            &build_id,
                            FinalizeStep::Ticket,
                            STEP_PENDING,
                            STEP_DONE,
                        )? {
                            // Another executor already published this step.
                            return Ok(false);
                        }
                        if let Some(done) = &done {
                            // Validation errors are raised before any write; a malformed
                            // projection only skips the mirror refresh.
                            let _ = Board::upsert_mirrored_ticket_fresh_in_tx(tx, done, now);
                        }
                        complete_if_settled_tx(tx, &build_id, now)
                    })?;
                    if let Err(s) = r {
                        return Ok(StepResult::Stop(s));
                    }
                    return Ok(StepResult::Advanced);
                }
                Err(err)
                    if err.downcast_ref::<SessionStopped>().is_some() || self.ctx.stopped() =>
                {
                    return Ok(StepResult::Stop(RunStatus::Interrupted));
                }
                Err(err) => {
                    let sha = j.merged_sha.as_deref().map(short).unwrap_or("unknown");
                    let warning = format!(
                        "build `{}` merged into `{}` at `{sha}`, but transitioning external ticket `{tid}` to `done` failed: {err:#}",
                        self.build.slug,
                        self.build.target_branch.as_deref().unwrap_or("—")
                    );
                    let error = format!("ticket: {err:#}");
                    let final_warning = format!("Warning: {warning}");
                    let failure = TicketFailure {
                        error: &error,
                        max_attempts: TICKET_MAX_ATTEMPTS,
                        backoff_base_secs: TICKET_BACKOFF_BASE_SECS,
                        final_warning: &final_warning,
                    };
                    let r = self.guarded(|tx, now| {
                        let o = record_ticket_failure_tx(tx, &build_id, &failure, now)?;
                        complete_if_settled_tx(tx, &build_id, now)?;
                        Ok(o)
                    })?;
                    match r {
                        Err(s) => return Ok(StepResult::Stop(s)),
                        Ok(TicketFailureOutcome::Failed { .. }) => {
                            self.warnings.push(warning);
                            return Ok(StepResult::Advanced);
                        }
                        Ok(TicketFailureOutcome::WillRetry { .. }) => {
                            if !self.ctx.ticket_inline_retries {
                                return Ok(StepResult::Pending);
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. refresh ---------------------------------------------------------------------------------

    fn step_refresh(&mut self) -> Result<StepResult> {
        let build_id = self.build.id.clone();
        let outcome = crate::finalize::refresh::refresh_target(self)?;
        let (state_done, warning) = match outcome {
            refresh::RefreshStep::Interrupted(s) => {
                return Ok(StepResult::Stop(s));
            }
            refresh::RefreshStep::Done { warning } => (true, warning),
        };
        debug_assert!(state_done);
        // Last check before the terminal publish: a stop raised after `refresh_target`
        // returned must not settle the step either.
        if self.ctx.stopped() {
            return Ok(StepResult::Stop(RunStatus::Interrupted));
        }
        let r = self.guarded(|tx, now| {
            cas_step_tx(
                tx,
                &build_id,
                FinalizeStep::Refresh,
                STEP_PENDING,
                STEP_DONE,
            )?;
            if let Some(w) = &warning {
                append_last_error_tx(tx, &build_id, w)?;
            }
            complete_if_settled_tx(tx, &build_id, now)
        })?;
        if let Some(w) = warning {
            self.warnings.push(w);
        }
        Ok(match r {
            Ok(_) => StepResult::Advanced,
            Err(s) => StepResult::Stop(s),
        })
    }

    // 4. parent ----------------------------------------------------------------------------------

    fn step_parent(&mut self, j: &BuildFinalization) -> Result<StepResult> {
        let build_id = self.build.id.clone();
        let Some(parent_id) = j.parent_build_id.clone() else {
            let r = self.guarded(|tx, now| {
                cas_step_tx(tx, &build_id, FinalizeStep::Parent, STEP_PENDING, STEP_DONE)?;
                complete_if_settled_tx(tx, &build_id, now)
            })?;
            return Ok(match r {
                Ok(_) => StepResult::Advanced,
                Err(s) => StepResult::Stop(s),
            });
        };
        let parent = self
            .board
            .get_build_by_slug(&parent_id)?
            .with_context(|| format!("parent build not found: {parent_id}"))?;
        let bound = crate::board::changes::by_id(
            self.board.conn(),
            j.parent_change_id
                .as_deref()
                .context("missing parent change")?,
        )?;
        anyhow::ensure!(bound.build_id == parent_id, "foreign parent");
        let parent = bound.project(parent);
        anyhow::ensure!(
            Some(&bound.id) == j.parent_change_id.as_ref()
                && bound.branch == j.target_branch
                && Some(&bound.repository_id) == self.build.repository_id.as_ref(),
            "parent change mismatch"
        );
        let source = j.source_kind().unwrap_or(FinalizeSource::LocalMerge);
        let mut fences = Vec::new();
        if source.is_remote() && matches!(bound.landing_state.as_str(), "active" | "queued") {
            let child = self.board.single_change(&build_id)?;
            let holder = parent::parent_lease_holder(&self.claim.token);
            let key = child.target_lease(self.board.conn())?;
            let Some(lease) =
                crate::board::changes::LandingLease::take(self.board, key, &holder, 300)?
            else {
                return Ok(StepResult::Pending);
            };
            fences.push(lease);
        }
        let plan = if source.is_remote()
            && matches!(bound.landing_state.as_str(), "active" | "queued")
        {
            match crate::finalize::parent::sync_parent(self, &parent, j)? {
                parent::ParentSyncStep::Stop(s) => return Ok(StepResult::Stop(s)),
                parent::ParentSyncStep::Retry { backoff_secs, note } => {
                    let at =
                        (chrono::Utc::now() + chrono::Duration::seconds(backoff_secs)).to_rfc3339();
                    let r = self.guarded(|tx, _| {
                        crate::board::finalize::schedule_retry_tx(tx, &build_id, &at)?;
                        tx.execute(
                            "UPDATE build_finalizations SET last_error = ?2
                             WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1) AND last_error IS NOT ?2",
                            rusqlite::params![build_id, note],
                        )?;
                        Ok(())
                    })?;
                    return Ok(match r {
                        Ok(()) => StepResult::Pending,
                        Err(s) => StepResult::Stop(s),
                    });
                }
                parent::ParentSyncStep::Publish(plan) => plan,
            }
        } else {
            parent::ParentPublish::local(j.merged_sha.clone())
        };
        fire(
            self.ctx.hooks.as_ref(),
            FinalizePoint::BeforeParentPublish(plan.variant()),
        )?;
        let child_slug = self.build.slug.clone();
        let author = j.actor.clone();
        let merged_sha = j.merged_sha.clone();
        let parent_slug = parent.slug.clone();
        let r = match self.guarded(|tx, now| {
            parent::publish_parent_tx(
                tx,
                &build_id,
                &parent,
                &child_slug,
                &author,
                merged_sha.as_deref(),
                &plan,
                now,
            )
        }) {
            Ok(r) => r,
            // Parent bookkeeping failed (rolled back): the child landing stays committed; record
            // the failure durably, warn once in `#merges`, and never retry into a loop.
            Err(err) => {
                let err_text = format!("{err:#}");
                self.guarded(|tx, now| {
                    parent::record_parent_failure_tx(
                        tx,
                        &build_id,
                        &parent,
                        &child_slug,
                        merged_sha.as_deref(),
                        plan.sync.clone(),
                        &err_text,
                        now,
                    )
                })?
            }
        };
        match r {
            Ok(Some(res)) => {
                if let Some(err) = &res.error {
                    self.warnings.push(format!(
                        "updating/notifying parent integration build `{parent_slug}` failed: {err}"
                    ));
                }
                Ok(StepResult::Advanced)
            }
            Ok(None) => Ok(StepResult::Stop(RunStatus::OwnershipLost)),
            Err(s) => Ok(StepResult::Stop(s)),
        }
    }

    // 5. intake ----------------------------------------------------------------------------------

    fn step_intake(&mut self, j: &BuildFinalization) -> Result<StepResult> {
        let build_id = self.build.id.clone();
        let owed = j.owed_intake.clone();
        // Raw config is correct here: `owed_intake` only comes from
        // `recompute_local_dependents_tx` (source = 'local' dependents), where `ready_assignee`
        // is a literal local handle. External tickets are announced by the watch with the
        // session's effective config (tickets.md §3.1).
        let cfg = self.env.config.tickets.clone();
        let r = self.guarded(|tx, now| {
            run_intake_step_tx(tx, &build_id, &owed, &cfg, now)?;
            complete_if_settled_tx(tx, &build_id, now)
        })?;
        Ok(match r {
            Ok(_) => StepResult::Advanced,
            Err(s) => StepResult::Stop(s),
        })
    }

    // 6. notices ---------------------------------------------------------------------------------

    fn step_notices(&mut self) -> Result<StepResult> {
        let build_id = self.build.id.clone();
        let build = self.build.clone();
        let repo_root = self.env.repo_root.to_path_buf();
        let open_turns = self.board.open_turns_for_build(&build_id)?;
        let r = self.guarded(|tx, now| {
            let j = get_finalization_tx(tx, &build_id)?.context("journal missing")?;
            if !j.effects_settled() {
                return Ok(false);
            }
            let cleanup_done = j.cleanup_state == STEP_DONE;
            // ADR 028: the build's channel comes from the stored link. A missing row drops the
            // build-channel post but never wedges finalization; `#merges` still gets its notice.
            let build_ch = channel_for_build_conn(tx, &build_id)?;
            let (posts, next) = match (j.notices_state.as_str(), cleanup_done) {
                (STEP_PENDING, true) => (
                    main_notices(
                        &build,
                        build_ch.as_deref(),
                        &j,
                        &cleanup_line(&build, &j, &repo_root, &[]),
                    ),
                    STEP_DONE,
                ),
                (STEP_PENDING, false) => (
                    main_notices(
                        &build,
                        build_ch.as_deref(),
                        &j,
                        &cleanup_line(&build, &j, &repo_root, &open_turns),
                    ),
                    NOTICES_DEFERRED_POSTED,
                ),
                (NOTICES_DEFERRED_POSTED, true) => (
                    build_ch
                        .iter()
                        .map(|ch| StepPost {
                            channel: ch.clone(),
                            author: notice_author(&j),
                            body: format!(
                                "Cleanup for `{}`: {}",
                                build.slug,
                                cleanup_line(&build, &j, &repo_root, &[])
                            ),
                            attachments: Vec::new(),
                            options: notice_options(),
                        })
                        .collect(),
                    STEP_DONE,
                ),
                _ => return Ok(false),
            };
            if !cas_step_tx(tx, &build_id, FinalizeStep::Notices, &j.notices_state, next)? {
                return Ok(false);
            }
            post_all_tx(tx, &build_id, &posts, now)?;
            complete_if_settled_tx(tx, &build_id, now)?;
            Ok(true)
        })?;
        Ok(match r {
            Ok(_) => {
                let j = self.journal()?;
                if j.notices_state == STEP_DONE {
                    StepResult::Advanced
                } else {
                    StepResult::Pending
                }
            }
            Err(s) => StepResult::Stop(s),
        })
    }
}

pub(crate) fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

fn notice_options() -> PostOptions<'static> {
    PostOptions {
        suppress_lead_wake: true,
        suppress_director_wake: true,
        ..PostOptions::default()
    }
}

/// Notices for Supervisor-observed landings are posted by `system`; CLI landings by the actor.
fn notice_author(j: &BuildFinalization) -> String {
    match j.source_kind() {
        Some(FinalizeSource::ForgeEvent) => "system".to_string(),
        _ => j.actor.clone(),
    }
}

/// The approval suffixes (`(verify waived by ...)`, `(merged with --allow-active-children ...)`),
/// rendered only from the journal.
pub fn approval_notes(approval: &ApprovalContext) -> String {
    let mut notes = String::new();
    if let Some(reason) = &approval.waived_reason {
        let by = approval.waived_by.as_deref().unwrap_or("unknown");
        notes.push_str(&format!(" (verify waived by `{by}`: {reason})"));
    }
    if let Some(a) = &approval.allow_active_children {
        notes.push_str(&format!(
            " (merged with `--allow-active-children` by `{}`; remaining active children: {})",
            a.actor,
            a.remaining.join(", ")
        ));
    }
    notes
}

/// The landing sentence (A5: never invents certainty about a squash/rebase landing SHA).
pub fn landing_sentence(build: &Build, j: &BuildFinalization) -> String {
    let pr = j
        .pr_number
        .map(|n| format!(" (PR #{n})"))
        .unwrap_or_default();
    let kind = j.sha_kind_parsed().unwrap_or(ShaKind::LocalMergeCommit);
    let mut s = match (kind, j.merged_sha.as_deref()) {
        (ShaKind::LocalMergeCommit | ShaKind::ForgeMergeCommit, Some(sha)) => format!(
            "Merged `{}`{pr} into `{}` at `{}`.",
            build.slug,
            build.target_branch.as_deref().unwrap_or("—"),
            short(sha)
        ),
        (ShaKind::PrHeadFallback | ShaKind::BuildHeadFallback, Some(sha)) => format!(
            "Merged `{}`{pr} into `{}`; landed (head `{}`; the forge did not report a merge commit, so a squash/rebase landing SHA may differ).",
            build.slug,
            build.target_branch.as_deref().unwrap_or("—"),
            short(sha)
        ),
        (_, Some(sha)) => format!(
            "Marked `{}`{pr} merged into `{}` (head `{}`; `ab merge complete --force`).",
            build.slug,
            build.target_branch.as_deref().unwrap_or("—"),
            short(sha)
        ),
        (_, None) => format!(
            "Marked `{}`{pr} merged into `{}` (landing SHA unknown; `ab merge complete --force`).",
            build.slug,
            build.target_branch.as_deref().unwrap_or("—")
        ),
    };
    if let Some(by) = &j.merged_by {
        s.push_str(&format!(" Merged upstream by `{}`.", ForgeText(by)));
    }
    s
}

fn rel_path(repo_root: &Path, p: &str) -> String {
    Path::new(p)
        .strip_prefix(repo_root)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| p.to_string())
}

/// The cleanup sentence rendered from the durable `cleanup_result` (or the open turns while
/// cleanup is deferred). Never claims removal when the result was a warning.
pub fn cleanup_line(
    build: &Build,
    j: &BuildFinalization,
    repo_root: &Path,
    open_turns: &[TurnRun],
) -> String {
    let path = rel_path(repo_root, build.worktree_path.as_deref().unwrap_or("—"));
    match (j.cleanup_state.as_str(), j.cleanup_result.as_deref()) {
        (STEP_DONE, Some(r)) if r.starts_with("warn:") => format!(
            "worktree cleanup finished with warnings: {}; remove `{path}` / branch `{}` manually.",
            r.trim_start_matches("warn:").trim(),
            build.branch.as_deref().unwrap_or("—")
        ),
        (STEP_DONE, Some("external")) => "external worktree and branch retained.".into(),
        (STEP_DONE, _) => "worktree and branch removed.".to_string(),
        _ => {
            let reason = if open_turns.is_empty() {
                j.last_error
                    .as_deref()
                    .and_then(|e| e.strip_prefix("cleanup deferred: "))
                    .unwrap_or("a turn is still running")
                    .to_string()
            } else {
                deferred_reason(open_turns)
            };
            format!(
                "worktree cleanup deferred: {reason}; Autobuild removes `{path}` when it exits."
            )
        }
    }
}

fn main_notices(
    build: &Build,
    build_channel: Option<&str>,
    j: &BuildFinalization,
    cleanup: &str,
) -> Vec<StepPost> {
    let body = format!(
        "{}{} {}{}",
        landing_sentence(build, j),
        approval_notes(&j.approval),
        capitalize(cleanup),
        if j.ticket_state == crate::board::finalize::STEP_FAILED {
            " External ticket transition failed (see warning above)."
        } else {
            ""
        }
    );
    let attachments: Vec<Attachment> = j
        .merged_sha
        .iter()
        .map(|sha| Attachment {
            kind: "commit".to_string(),
            reference: sha.clone(),
        })
        .collect();
    let mut posts = vec![StepPost {
        channel: "merges".to_string(),
        author: notice_author(j),
        body: body.clone(),
        attachments: attachments.clone(),
        options: notice_options(),
    }];
    if let Some(ch) = build_channel {
        posts.push(StepPost {
            channel: ch.to_string(),
            author: notice_author(j),
            body,
            attachments,
            options: notice_options(),
        });
    }
    posts
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

pub mod parent;
pub mod refresh;

#[cfg(test)]
mod notice_tests {
    use super::*;
    use crate::board::finalize::ApprovalContext;

    fn journal(build_id: &str) -> BuildFinalization {
        BuildFinalization {
            build_id: build_id.to_string(),
            source: "local_merge".to_string(),
            actor: "director".to_string(),
            merged_sha: Some("0123456789abcdef".to_string()),
            sha_kind: "local_merge_commit".to_string(),
            pr_number: None,
            merged_by: None,
            target_branch: "main".to_string(),
            change_id: "test".into(),
            parent_change_id: None,
            parent_build_id: None,
            created_at: "2026-12-23T00:00:00Z".to_string(),
            approval: ApprovalContext::default(),
            owed_intake: Vec::new(),
            cleanup_state: STEP_DONE.to_string(),
            cleanup_result: None,
            ticket_state: STEP_DONE.to_string(),
            ticket_attempts: 0,
            refresh_state: STEP_DONE.to_string(),
            parent_state: STEP_DONE.to_string(),
            parent_result: None,
            intake_state: STEP_DONE.to_string(),
            notices_state: STEP_PENDING.to_string(),
            next_attempt_at: None,
            last_error: None,
            completed_at: None,
        }
    }

    /// ADR 028: merge notices go to the build's channel by its stored id, and a missing
    /// channel row only drops that post; `#merges` always gets its notice.
    #[test]
    fn main_notices_target_the_build_channel_and_survive_a_missing_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
        let build = board
            .create_build("land", None, "main", "ab/land", "/tmp/wt", None, 10)
            .unwrap();
        let j = journal(&build.id);
        let channels = |posts: &[StepPost]| -> Vec<String> {
            posts.iter().map(|p| p.channel.clone()).collect()
        };
        let with = main_notices(&build, Some("build-land"), &j, "worktree removed");
        assert_eq!(channels(&with), vec!["merges", "build-land"]);
        let without = main_notices(&build, None, &j, "worktree removed");
        assert_eq!(channels(&without), vec!["merges"]);
    }
}
