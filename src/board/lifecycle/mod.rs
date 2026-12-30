//! Turn lifecycle on the Board (T-41, ADR 010).
//!
//! Holds the Board primitives behind native session resume and crash reconciliation:
//! - turn outcomes and causes, and the per-turn delivery record;
//! - pure resume eligibility;
//! - the fenced `supervisor` lease;
//! - the atomic launch transaction (turn row, wake ownership, job linkage, write lease) and the
//!   idempotent completion transaction (outcome tables for specialists and coordinators);
//! - orphan holds, startup repair helpers and `reconcile_requests`.
//!
//! Every write that a live supervisor performs on behalf of a turn is *guarded*: it first checks
//! that the `supervisor` lease row still carries the caller's holder, and rolls back otherwise.
//! Semantics: `docs/design/runtime.md` §1–§2 and `docs/design/board.md`.

use std::collections::BTreeSet;
use std::fmt;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::failover::{
    DirectorFailure, DirectorFailureOutcome, DirectorLaunchFacts, TurnCompletion, lead_failure_body,
};
use super::queries::{channel_for_build_conn, row_to_specialist_job, row_to_turn_run};
use super::{Board, Lease, PostOptions, SpecialistJob, TurnRun, TurnUsage, now_rfc3339};
use crate::config::{DirectorFallbackConfig, ResolvedRoleRunner};
use crate::runner_overrides::{EffectiveRunner, PartialRunnerOverride, RunnerTarget};

#[cfg(test)]
mod director_recovery_tests;
#[cfg(test)]
mod tests;

/// Board lease resource owned by the running `ab up` supervisor.
pub const SUPERVISOR_LEASE: &str = "supervisor";
/// Holder prefix of the non-expiring leases that pin a held orphaned turn's slots.
pub const ORPHAN_HOLD_PREFIX: &str = "orphan-hold:";
/// Supervisor lease time-to-live.
pub const SUPERVISOR_LEASE_TTL_SECONDS: i64 = 30;
/// Prefix of the build `blocked_reason` written for a held turn ("ours" for unblocking).
pub const HOLD_BLOCK_REASON_PREFIX: &str = "orphaned turn ";

/// Final outcome of a turn (`turn_runs.outcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Succeeded,
    Failed,
    TimedOut,
    Interrupted,
}

impl TurnOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "timed_out" => Some(Self::TimedOut),
            "interrupted" => Some(Self::Interrupted),
            _ => None,
        }
    }
}

impl fmt::Display for TurnOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a turn was interrupted or timed out (`turn_runs.outcome_cause`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutcomeCause {
    HomeUnavailable,
    Terminated,
    Shutdown,
    LeaseLost,
    Orphaned,
    AssumedDead,
    Timeout,
    Liveness,
    /// The build was merged while the turn ran (the finalizer cancelled it).
    BuildMerged,
    BuildAborted,
    /// The user archived the chat agent's DM while the turn ran (ADR 027 §4).
    ChatArchived,
}

impl OutcomeCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HomeUnavailable => "home-unavailable",
            Self::Terminated => "terminated",
            Self::Shutdown => "shutdown",
            Self::LeaseLost => "lease-lost",
            Self::Orphaned => "orphaned",
            Self::AssumedDead => "assumed-dead",
            Self::Timeout => "timeout",
            Self::Liveness => "liveness",
            Self::BuildAborted => "build-aborted",
            Self::BuildMerged => "build-merged",
            Self::ChatArchived => "chat-archived",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "home-unavailable" => Some(Self::HomeUnavailable),
            "terminated" => Some(Self::Terminated),
            "shutdown" => Some(Self::Shutdown),
            "lease-lost" => Some(Self::LeaseLost),
            "orphaned" => Some(Self::Orphaned),
            "assumed-dead" => Some(Self::AssumedDead),
            "timeout" => Some(Self::Timeout),
            "liveness" => Some(Self::Liveness),
            "build-aborted" => Some(Self::BuildAborted),
            "build-merged" => Some(Self::BuildMerged),
            "chat-archived" => Some(Self::ChatArchived),
            _ => None,
        }
    }

    /// Operator-caused interruptions get an automatic successor (no Lead decision needed).
    pub fn is_operator_interruption(self) -> bool {
        matches!(self, Self::Shutdown | Self::LeaseLost | Self::Orphaned)
    }
}

impl fmt::Display for OutcomeCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome classification shared by live workers and reconciliation (see
/// `crate::stream::parse_footer_outcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classified {
    pub outcome: TurnOutcome,
    pub cause: Option<OutcomeCause>,
    pub exit_code: Option<i32>,
}

impl Classified {
    pub fn new(outcome: TurnOutcome, cause: Option<OutcomeCause>, exit_code: Option<i32>) -> Self {
        Self {
            outcome,
            cause,
            exit_code,
        }
    }
}

/// Session ID provenance (`turn_runs.session_source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSource {
    Preassigned,
    Observed,
    Resumed,
}

impl SessionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preassigned => "preassigned",
            Self::Observed => "observed",
            Self::Resumed => "resumed",
        }
    }
}

/// Successor job modes (`specialist_jobs.retry_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryMode {
    Resume,
    FreshRetry,
    FreshContinuation,
}

impl RetryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::FreshRetry => "fresh_retry",
            Self::FreshContinuation => "fresh_continuation",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "resume" => Some(Self::Resume),
            "fresh_retry" => Some(Self::FreshRetry),
            "fresh_continuation" => Some(Self::FreshContinuation),
            _ => None,
        }
    }
}

// --- Delivery record -------------------------------------------------------------------------

/// Per-channel delivery: the last message row actually shown (never a high-water mark).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelDelivery {
    pub channel: String,
    pub through: i64,
}

/// Exactly what a turn's prompt delivered (`turn_runs.prompt_delivery`, JSON).
///
/// Cumulative across a resume chain: a continuation record carries forward every channel's
/// `through` and every rendered cross-channel message ID of its predecessor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDelivery {
    pub v: u32,
    #[serde(default)]
    pub channels: Vec<ChannelDelivery>,
    #[serde(default)]
    pub cross: Vec<i64>,
    /// Specialists: latest `#build-<slug>` message ID at launch (fallback-summary detection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_hwm: Option<i64>,
}

impl PromptDelivery {
    pub const VERSION: u32 = 1;

    pub fn new() -> Self {
        Self {
            v: Self::VERSION,
            ..Self::default()
        }
    }

    /// Parses a stored record; unknown versions or malformed JSON yield `None` (never eligible).
    pub fn parse(raw: &str) -> Option<Self> {
        let parsed: Self = serde_json::from_str(raw).ok()?;
        (parsed.v == Self::VERSION).then_some(parsed)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("PromptDelivery serializes")
    }

    pub fn through(&self, channel: &str) -> Option<i64> {
        self.channels
            .iter()
            .find(|c| c.channel == channel)
            .map(|c| c.through)
    }

    /// Records `through` for `channel`, keeping the maximum of any existing value.
    pub fn set_through(&mut self, channel: &str, through: i64) {
        if let Some(existing) = self.channels.iter_mut().find(|c| c.channel == channel) {
            existing.through = existing.through.max(through);
        } else {
            self.channels.push(ChannelDelivery {
                channel: channel.to_string(),
                through,
            });
        }
    }

    pub fn add_cross(&mut self, ids: impl IntoIterator<Item = i64>) {
        let mut set: BTreeSet<i64> = self.cross.iter().copied().collect();
        set.extend(ids);
        self.cross = set.into_iter().collect();
    }
}

// --- Resume eligibility ------------------------------------------------------------------------

/// Inputs to eligibility points 3–7 resolved for the *next* turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeContext {
    /// Effective runner resolved for the next turn (after overrides).
    pub runner: String,
    /// Effective model resolved for the next turn (after overrides).
    pub model: Option<String>,
    /// Whether the effective adapter declares resume support (including D3 arg exclusions).
    pub adapter_supports_resume: bool,
    /// Whether the working directory (worktree or repo root) still exists.
    pub workdir_exists: bool,
    pub resume_interrupted: bool,
    pub max_resume_chain: u32,
}

/// Why a candidate turn cannot be resumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ineligible {
    Outcome(Option<String>),
    AssumedDead,
    Terminated,
    NoSession,
    AdapterUnsupported,
    RunnerChanged {
        from: String,
        to: String,
    },
    ModelChanged {
        from: Option<String>,
        to: Option<String>,
    },
    WorkdirMissing,
    ChainCap {
        cap: u32,
    },
    BrokenChain,
    Disabled,
    /// Legacy or unparsable `prompt_delivery` (coordinators only).
    NoDelivery,
}

impl fmt::Display for Ineligible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Outcome(o) => write!(
                f,
                "outcome `{}` is not resumable",
                o.as_deref().unwrap_or("unknown")
            ),
            Self::AssumedDead => f.write_str("the turn was reconciled as assumed-dead"),
            Self::Terminated => f.write_str("the assignment was terminated"),
            Self::NoSession => f.write_str("no native session ID was captured"),
            Self::AdapterUnsupported => f.write_str("the runner adapter does not support resume"),
            Self::RunnerChanged { from, to } => {
                write!(f, "the effective runner changed (`{from}` -> `{to}`)")
            }
            Self::ModelChanged { from, to } => write!(
                f,
                "the effective model changed (`{}` -> `{}`)",
                from.as_deref().unwrap_or("default"),
                to.as_deref().unwrap_or("default")
            ),
            Self::WorkdirMissing => f.write_str("the working directory no longer exists"),
            Self::ChainCap { cap } => write!(f, "the resume chain reached max_resume_chain={cap}"),
            Self::BrokenChain => f.write_str("the resume chain has a missing link"),
            Self::Disabled => f.write_str("runtime.resume_interrupted is false"),
            Self::NoDelivery => f.write_str("the turn has no prompt delivery record"),
        }
    }
}

/// Pure resume eligibility (runtime.md §2 points 1–7). `depth` is the candidate's resume-chain
/// depth as returned by [`Board::resume_chain_depth`] (`None` = broken link).
pub fn eligible(
    candidate: &TurnRun,
    depth: Option<u32>,
    ctx: &ResumeContext,
) -> std::result::Result<(), Ineligible> {
    if !ctx.resume_interrupted {
        return Err(Ineligible::Disabled);
    }
    match candidate.outcome.as_deref().and_then(TurnOutcome::parse) {
        Some(TurnOutcome::TimedOut | TurnOutcome::Interrupted) => {}
        _ => return Err(Ineligible::Outcome(candidate.outcome.clone())),
    }
    if matches!(
        candidate.outcome_cause.as_deref(),
        Some("terminated" | "build-aborted" | "build-merged")
    ) {
        return Err(Ineligible::Terminated);
    }
    if candidate.outcome_cause.as_deref() == Some(OutcomeCause::AssumedDead.as_str()) {
        return Err(Ineligible::AssumedDead);
    }
    if candidate
        .runner_session_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        return Err(Ineligible::NoSession);
    }
    if !ctx.adapter_supports_resume {
        return Err(Ineligible::AdapterUnsupported);
    }
    if ctx.runner != candidate.runner {
        return Err(Ineligible::RunnerChanged {
            from: candidate.runner.clone(),
            to: ctx.runner.clone(),
        });
    }
    if ctx.model != candidate.model {
        return Err(Ineligible::ModelChanged {
            from: candidate.model.clone(),
            to: ctx.model.clone(),
        });
    }
    if !ctx.workdir_exists {
        return Err(Ineligible::WorkdirMissing);
    }
    match depth {
        None => return Err(Ineligible::BrokenChain),
        Some(d) if d >= ctx.max_resume_chain => {
            return Err(Ineligible::ChainCap {
                cap: ctx.max_resume_chain,
            });
        }
        Some(_) => {}
    }
    Ok(())
}

// --- Supervisor lease --------------------------------------------------------------------------

/// Result of an exact-holder supervisor lease takeover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakeOver {
    Acquired,
    /// The lease row no longer matched the observed holder; re-observe.
    Raced {
        current: Option<String>,
    },
}

/// Checks the caller still owns the supervisor lease (`None` = unguarded, Board-level callers).
pub fn supervisor_guard_tx(tx: &Transaction<'_>, holder: Option<&str>) -> Result<bool> {
    let Some(holder) = holder else {
        return Ok(true);
    };
    let owned: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM leases WHERE resource = ?1 AND holder = ?2)",
        params![SUPERVISOR_LEASE, holder],
        |r| r.get(0),
    )?;
    Ok(owned)
}

fn checked_expiry(ttl_seconds: i64) -> Result<(String, String)> {
    if ttl_seconds <= 0 {
        bail!("lease ttl_seconds must be >= 1, got {ttl_seconds}");
    }
    let now = Utc::now();
    let delta = ChronoDuration::try_seconds(ttl_seconds)
        .with_context(|| format!("lease ttl_seconds out of range: {ttl_seconds}"))?;
    let expires = now
        .checked_add_signed(delta)
        .filter(|dt| dt.year() <= 9999)
        .with_context(|| {
            format!("lease expiration timestamp out of range for ttl_seconds={ttl_seconds}")
        })?;
    Ok((now.to_rfc3339(), expires.to_rfc3339()))
}

/// Whether an RFC 3339 `expires_at` is in the past (unparsable values count as expired).
pub fn lease_expired(expires_at: &str) -> bool {
    DateTime::parse_from_rfc3339(expires_at)
        .map(|dt| dt.with_timezone(&Utc) <= Utc::now())
        .unwrap_or(true)
}

pub(super) fn read_supervisor_lease(conn: &rusqlite::Connection) -> Result<Option<Lease>> {
    conn.query_row(
        "SELECT resource, holder, expires_at, acquired_at FROM leases WHERE resource = ?1",
        params![SUPERVISOR_LEASE],
        |row| {
            Ok(Lease {
                resource: row.get(0)?,
                holder: row.get(1)?,
                expires_at: row.get(2)?,
                acquired_at: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

impl Board {
    /// Reads the raw `supervisor` lease row regardless of expiry.
    pub fn observe_supervisor_lease(&self) -> Result<Option<Lease>> {
        read_supervisor_lease(self.conn())
    }

    /// Atomically replaces exactly the `observed` holder (or an empty slot) with `ours`.
    pub fn take_over_supervisor_lease(
        &mut self,
        observed: Option<&str>,
        ours: &str,
        ttl_seconds: i64,
    ) -> Result<TakeOver> {
        let (now, expires) = checked_expiry(ttl_seconds)?;
        let tx = self.write_tx()?;
        let current: Option<String> = tx
            .query_row(
                "SELECT holder FROM leases WHERE resource = ?1",
                params![SUPERVISOR_LEASE],
                |r| r.get(0),
            )
            .optional()?;
        if current.as_deref() != observed {
            return Ok(TakeOver::Raced { current });
        }
        if let Some(old) = observed {
            let deleted = tx.execute(
                "DELETE FROM leases WHERE resource = ?1 AND holder = ?2",
                params![SUPERVISOR_LEASE, old],
            )?;
            if deleted != 1 {
                return Ok(TakeOver::Raced { current });
            }
        }
        tx.execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at) VALUES (?1, ?2, ?3, ?4)",
            params![SUPERVISOR_LEASE, ours, expires, now],
        )?;
        tx.commit()?;
        Ok(TakeOver::Acquired)
    }

    /// Extends our supervisor lease. `false` means the lease is lost (holder no longer ours).
    pub fn renew_supervisor_lease(&mut self, ours: &str, ttl_seconds: i64) -> Result<bool> {
        let (_, expires) = checked_expiry(ttl_seconds)?;
        let tx = self.write_tx()?;
        let changed = tx.execute(
            "UPDATE leases SET expires_at = ?3 WHERE resource = ?1 AND holder = ?2",
            params![SUPERVISOR_LEASE, ours, expires],
        )?;
        if changed == 1 {
            tx.execute("UPDATE leases SET expires_at=? WHERE resource LIKE 'worktree-write:%' AND expires_at<? AND holder IN (SELECT j.id FROM specialist_jobs j JOIN turn_runs t ON j.turn_id=t.id WHERE j.status='running' AND t.ended_at IS NULL AND t.reconcile_hold IS NULL)",params![expires,expires])?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Deletes our supervisor lease (holder-checked).
    pub fn release_supervisor_lease(&mut self, ours: &str) -> Result<bool> {
        let tx = self.write_tx()?;
        let changed = tx.execute(
            "DELETE FROM leases WHERE resource = ?1 AND holder = ?2",
            params![SUPERVISOR_LEASE, ours],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Whether `holder` currently owns the supervisor lease.
    pub fn owns_supervisor_lease(&self, holder: &str) -> Result<bool> {
        let owned: bool = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM leases WHERE resource = ?1 AND holder = ?2)",
            params![SUPERVISOR_LEASE, holder],
            |r| r.get(0),
        )?;
        Ok(owned)
    }
}

// --- Process identity & session capture --------------------------------------------------------

/// Process identity recorded right after spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pgid: i64,
    pub starttime: Option<i64>,
    pub boot_id: Option<String>,
}

impl Board {
    /// Guarded write of the turn's recorded process identity (`ended_at IS NULL` required).
    pub fn record_turn_process(
        &mut self,
        turn_id: &str,
        identity: &ProcessIdentity,
        guard: Option<&str>,
    ) -> Result<bool> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE turn_runs SET proc_pgid = ?2, proc_starttime = ?3, proc_boot_id = ?4
             WHERE id = ?1 AND ended_at IS NULL",
            params![turn_id, identity.pgid, identity.starttime, identity.boot_id],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Guarded mid-turn session capture. Ignores empty IDs and repeats of the stored ID.
    pub fn set_turn_session_id(
        &mut self,
        turn_id: &str,
        session_id: &str,
        source: SessionSource,
        guard: Option<&str>,
    ) -> Result<bool> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Ok(false);
        }
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE turn_runs SET runner_session_id = ?2, session_source = ?3
             WHERE id = ?1 AND ended_at IS NULL AND runner_session_id IS NOT ?2",
            params![turn_id, session_id, source.as_str()],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Guarded clear of an open turn's session (reconciliation: a turn whose process identity
    /// was never recorded and whose transcript has no `Init` record never started a session).
    pub fn clear_turn_session_id(&mut self, turn_id: &str, guard: Option<&str>) -> Result<bool> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE turn_runs SET runner_session_id = NULL, session_source = NULL
             WHERE id = ?1 AND ended_at IS NULL AND runner_session_id IS NOT NULL",
            params![turn_id],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Resume-chain depth of `turn_id`: the number of consecutive `resumed_from_turn_id` links
    /// behind it, capped at `cap` (a value of `cap` means "at least `cap`"). `None` means a link
    /// points at a missing turn (never eligible). The recursive query is bounded by `cap`, so it
    /// never truncates below the cap.
    pub fn resume_chain_depth(&self, turn_id: &str, cap: u32) -> Result<Option<u32>> {
        let row: Option<(i64, Option<String>)> = self
            .conn()
            .query_row(
                "WITH RECURSIVE chain(id, prev, depth) AS (
                     SELECT id, resumed_from_turn_id, 0 FROM turn_runs WHERE id = ?1
                     UNION ALL
                     SELECT t.id, t.resumed_from_turn_id, chain.depth + 1
                     FROM turn_runs t JOIN chain ON t.id = chain.prev
                     WHERE chain.depth < ?2
                 )
                 SELECT depth, prev FROM chain ORDER BY depth DESC LIMIT 1",
                params![turn_id, cap],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((depth, prev)) = row else {
            return Ok(None);
        };
        let depth = u32::try_from(depth).unwrap_or(u32::MAX);
        if depth >= cap {
            return Ok(Some(cap));
        }
        if prev.is_some() {
            // The deepest reachable row still points somewhere, but the join found no row.
            return Ok(None);
        }
        Ok(Some(depth))
    }

    /// The actor's latest finished turn (the coordinator resume candidate).
    pub fn latest_finished_turn_for_actor(&self, actor: &str) -> Result<Option<TurnRun>> {
        self.conn()
            .query_row(
                "SELECT * FROM turn_runs WHERE coalesce(instance_id,actor) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) AND ended_at IS NOT NULL
                 ORDER BY started_at DESC, rowid DESC LIMIT 1",
                params![actor],
                row_to_turn_run,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Latest job of `(build, role)` by creation order (D2: the only resume candidate).
    pub fn latest_job_for_role(&self, build_id: &str, role: &str) -> Result<Option<SpecialistJob>> {
        self.conn()
            .query_row(
                "SELECT * FROM specialist_jobs WHERE build_id = ?1 AND role = ?2
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![build_id, role],
                row_to_specialist_job,
            )
            .optional()
            .map_err(Into::into)
    }

    /// The job linked to `turn_id`, if any.
    pub fn job_for_turn(&self, turn_id: &str) -> Result<Option<SpecialistJob>> {
        self.conn()
            .query_row(
                "SELECT * FROM specialist_jobs WHERE turn_id = ?1",
                params![turn_id],
                row_to_specialist_job,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Queues a specialist job, optionally as the successor of `retry_of` in `mode`.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_specialist_job_with_lineage(
        &mut self,
        build_id: &str,
        role: &str,
        thread_id: Option<i64>,
        prompt: &str,
        write_access: bool,
        force: bool,
        lineage: Option<(&str, RetryMode)>,
        assignment_updated: bool,
        spawn_override: Option<&PartialRunnerOverride>,
    ) -> Result<SpecialistJob> {
        self.enqueue_selected(
            build_id,
            role,
            thread_id,
            prompt,
            write_access,
            force,
            lineage,
            assignment_updated,
            spawn_override,
            Default::default(),
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_selected(
        &mut self,
        build_id: &str,
        role: &str,
        thread_id: Option<i64>,
        prompt: &str,
        write_access: bool,
        force: bool,
        lineage: Option<(&str, RetryMode)>,
        assignment_updated: bool,
        spawn_override: Option<&PartialRunnerOverride>,
        selection: super::specialists::Selection<'_>,
    ) -> Result<SpecialistJob> {
        let id = new_job_id();
        let spawn_override = spawn_override_json(spawn_override);
        let tx = self.write_tx()?;
        let now = now_rfc3339();
        use super::assignments::Pin;
        use std::path::Path;
        let change = super::specialists::select(&tx, build_id, selection.name)?;
        let cid = change.as_ref().map(|c| c.id.as_str());
        anyhow::ensure!(
            selection.expected.is_none_or(|e| e == cid),
            "change selection changed"
        );
        let lead: String = tx
            .query_row(
                "SELECT i.home FROM builds b JOIN instances i ON b.lead_instance_id=i.id
             WHERE b.id=? AND b.status NOT IN ('merged','aborted')",
                [build_id],
                |r| r.get(0),
            )
            .optional()?
            .context("unknown or finished Build")?;
        let mut home = selection
            .dir
            .unwrap_or_else(|| Path::new(change.as_ref().map_or(&lead, |c| &c.worktree_path)))
            .to_path_buf();
        let mut pin = None;
        if let Some((prev, _)) = lineage {
            let latest = tx.query_row(
                "SELECT id,instance_id,status FROM specialist_jobs
                 WHERE build_id=? AND role=? AND change_id IS ?
                 ORDER BY created_at DESC,rowid DESC LIMIT 1",
                params![build_id, role, cid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )?;
            anyhow::ensure!(
                latest.2 == "interrupted" && latest.0 == prev,
                "stale specialist predecessor"
            );
            if let Some(original) = Pin::read(&tx, &latest.1)? {
                original.check()?;
                if let Some(dir) = selection.dir {
                    anyhow::ensure!(original == Pin::resolve(dir)?, "cannot change retry home");
                }
                home = original.home.into();
            } else {
                anyhow::ensure!(selection.dir.is_none(), "missing retry home pin");
            }
        } else if selection.dir.is_some() || home.exists() || super::read_identity(&tx)?.is_some() {
            let p = Pin::resolve(&home)?;
            home = (&p.home).into();
            pin = Some(p);
        }
        if selection.expected.is_some() && lineage.is_none() {
            let interrupted=tx.query_row(
                "SELECT status='interrupted' FROM specialist_jobs WHERE build_id=? AND role=? AND change_id IS ?
                 ORDER BY created_at DESC,rowid DESC LIMIT 1",
                params![build_id,role,cid],|r|r.get::<_,bool>(0)
            ).optional()?;
            anyhow::ensure!(
                interrupted != Some(true),
                "specialist interrupted during spawn, retry selection"
            );
        }
        if write_access {
            anyhow::ensure!(
                cid.is_some(),
                "writer requires exactly one matching change, select --change NAME"
            );
            super::coordination::no_pending(&tx, build_id)?;
        }
        if !force {
            let existing: Option<(String, String)> = tx
                .query_row(
                    "SELECT id, status FROM specialist_jobs
                     WHERE build_id = ?1 AND role = ?2 AND change_id IS ?3 AND status IN ('queued', 'running')
                     ORDER BY created_at ASC LIMIT 1",
                    params![build_id, role,cid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((existing_id, existing_status)) = existing {
                bail!(
                    "refusing to queue duplicate specialist `{role}`: active job `{existing_id}` is already `{existing_status}` (pass `--force` to override)"
                );
            }
        }
        let (retry_of, mode) = match lineage {
            Some((job, mode)) => (Some(job), Some(mode)),
            None => (None, None),
        };
        let resume_of = match mode {
            Some(RetryMode::Resume) => retry_of,
            _ => None,
        };
        tx.execute(
            "INSERT INTO specialist_jobs
                 (id, build_id, role, thread_id, prompt, write_access, status, created_at,
                  retry_of_job_id, retry_mode, resume_of_job_id, assignment_updated, spawn_override,change_id,launch_home)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8, ?9, ?10, ?11, ?12,?13,?14)",
            params![
                id,
                build_id,
                role,
                thread_id,
                prompt,
                write_access as i64,
                now,
                retry_of,
                mode.map(RetryMode::as_str),
                resume_of,
                assignment_updated as i64,
                spawn_override,cid,home.to_str()
            ],
        )
        .map_err(|e| {
            if is_unique_violation(&e) {
                anyhow::anyhow!(
                    "job `{}` already has a successor (concurrent resume or spawn); refusing a second one",
                    retry_of.unwrap_or("?")
                )
            } else {
                e.into()
            }
        })?;
        if let Some(pin) = pin {
            let instance = format!("{role}:{id}");
            pin.insert(&tx, &instance)?;
            if let Some(g) = selection.grants {
                tx.execute(
                    "UPDATE instance_home_pins SET grants=? WHERE instance_id=?",
                    params![serde_json::to_string(g)?, instance],
                )?;
            }
            if let Some(c) = change {
                super::specialists::pin_target(
                    &tx,
                    &instance,
                    &c.id,
                    &Pin::resolve(Path::new(&c.worktree_path))?,
                )?;
            }
        }
        tx.commit()?;
        self.get_specialist_job(&id)?
            .context("specialist job missing after insert")
    }
}

/// `specialist_jobs.spawn_override` value (JSON, `None` for no or an empty request).
fn spawn_override_json(o: Option<&PartialRunnerOverride>) -> Option<String> {
    o.filter(|o| !o.is_empty())
        .map(|o| serde_json::to_string(o).expect("spawn override serializes"))
}

pub(crate) fn new_job_id() -> String {
    format!("job_{}", &Uuid::new_v4().simple().to_string()[..12])
}

fn is_unique_violation(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(err, _)
            if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
    )
}

// --- Holds ----------------------------------------------------------------------------------

/// A held (unverifiable) orphaned turn that blocks launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldRef {
    pub turn_id: String,
    pub actor: String,
    pub reason: String,
}

/// Durable, TTL-independent launch exclusion (runtime.md §1 "Held turns"). Build-scoped holds
/// block every launch for the build (lead, write and read-only specialists); repo-scoped
/// coordinator holds block only launches for the same actor, independent of configuration.
pub fn hold_blocks_launch_tx(
    conn: &rusqlite::Connection,
    actor: &str,
    build_id: Option<&str>,
) -> Result<Option<HoldRef>> {
    let row = if let Some(bid) = build_id {
        conn.query_row(
            "SELECT id, actor, reconcile_hold FROM turn_runs
             WHERE build_id = ?1 AND ended_at IS NULL AND reconcile_hold IS NOT NULL
             ORDER BY started_at ASC LIMIT 1",
            params![bid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    } else {
        conn.query_row(
            "SELECT id, actor, reconcile_hold FROM turn_runs
             WHERE coalesce(instance_id,actor) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) AND build_id IS NULL AND ended_at IS NULL AND reconcile_hold IS NOT NULL
             ORDER BY started_at ASC LIMIT 1",
            params![actor],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    };
    Ok(row.map(|(turn_id, actor, reason)| HoldRef {
        turn_id,
        actor,
        reason,
    }))
}

impl Board {
    /// Non-transactional pre-check of [`hold_blocks_launch_tx`] (used before claiming wakes).
    pub fn launch_hold(&self, actor: &str, build_id: Option<&str>) -> Result<Option<HoldRef>> {
        hold_blocks_launch_tx(self.conn(), actor, build_id)
    }

    /// All held turns, optionally scoped to a build ID or to the Director.
    pub fn held_turns(&self, scope: HoldScope<'_>) -> Result<Vec<TurnRun>> {
        let (sql, arg): (&str, Option<&str>) = match scope {
            HoldScope::All => (
                "SELECT * FROM turn_runs WHERE ended_at IS NULL AND reconcile_hold IS NOT NULL
                 ORDER BY started_at ASC, rowid ASC",
                None,
            ),
            HoldScope::Build(bid) => (
                "SELECT * FROM turn_runs WHERE ended_at IS NULL AND reconcile_hold IS NOT NULL
                 AND build_id = ?1 ORDER BY started_at ASC, rowid ASC",
                Some(bid),
            ),
            HoldScope::Actor(actor) => (
                "SELECT * FROM turn_runs WHERE ended_at IS NULL AND reconcile_hold IS NOT NULL
                 AND build_id IS NULL AND coalesce(instance_id,actor) = coalesce((SELECT instance_id FROM instance_names WHERE name=?1),?1) ORDER BY started_at ASC, rowid ASC",
                Some(actor),
            ),
        };
        let mut stmt = self.conn().prepare(sql)?;
        let rows = match arg {
            Some(a) => stmt
                .query_map(params![a], row_to_turn_run)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt
                .query_map([], row_to_turn_run)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows)
    }

    /// Open turns (`ended_at IS NULL`) that are not held.
    pub fn open_unheld_turns(&self) -> Result<Vec<TurnRun>> {
        let mut stmt = self.conn().prepare(
            "SELECT * FROM turn_runs WHERE ended_at IS NULL AND reconcile_hold IS NULL
             ORDER BY started_at ASC, rowid ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_turn_run)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Marks an unverifiable orphaned turn held, converts its slots to `orphan-hold:` leases,
    /// blocks its build and posts one deduplicated escalation. Idempotent (re-running only
    /// retries pending lease conversions). Returns `false` when fenced or the turn already ended.
    pub fn place_hold(&mut self, turn_id: &str, reason: &str, guard: Option<&str>) -> Result<bool> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(false);
        }
        let Some(turn) = tx
            .query_row(
                "SELECT * FROM turn_runs WHERE id = ?1",
                params![turn_id],
                row_to_turn_run,
            )
            .optional()?
        else {
            return Ok(false);
        };
        if turn.ended_at.is_some() {
            return Ok(false);
        }
        let newly_held = turn.reconcile_hold.is_none();
        if newly_held {
            tx.execute(
                "UPDATE turn_runs SET reconcile_hold = ?2 WHERE id = ?1 AND ended_at IS NULL",
                params![turn_id, reason],
            )?;
        }
        ensure_hold_leases_tx(&tx, &turn, &now)?;
        if newly_held {
            let hold_reason = turn.reconcile_hold.as_deref().unwrap_or(reason);
            if let Some(build_id) = turn.build_id.as_deref() {
                let slug: Option<String> = tx
                    .query_row(
                        "SELECT slug FROM builds WHERE id = ?1",
                        params![build_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let block =
                    format!("{HOLD_BLOCK_REASON_PREFIX}{turn_id} unverifiable: {hold_reason}");
                tx.execute(
                    "UPDATE builds SET status = 'blocked', blocked_reason = ?2, updated_at = ?3
                     WHERE id = ?1 AND status NOT IN ('merged', 'aborted')",
                    params![build_id, block, now],
                )?;
                let slug = slug.unwrap_or_else(|| build_id.to_string());
                Board::post_message_with_options_tx(
                    &tx,
                    "escalations",
                    None,
                    "system",
                    &format!(
                        "@director Orphaned turn `{turn_id}` (`{}`) of build `{slug}` could not be proven dead after a supervisor restart: {hold_reason}. Its leases are held and the build is blocked. Kill the leftover processes (the next tick re-scans), or run `ab build reconcile {slug} --assume-dead --reason \"...\"` once you are sure they are gone.",
                        turn.actor
                    ),
                    &[],
                    PostOptions {
                        build_id: Some(build_id),
                        suppress_mentions: true,
                        ..Default::default()
                    },
                    &now,
                )?;
            } else {
                let body = if super::read_identity(&tx)?.is_some_and(|id| id.profile.is_some()) {
                    format!(
                        "Turn {turn_id} for {} held after restart: {hold_reason}. Verify the process identity before stopping leftover processes. Check ab status after the next scan.",
                        turn.actor
                    )
                } else if super::instances::canonical(&tx, &turn.actor)?
                    != super::instances::canonical(&tx, "director")?
                {
                    format!(
                        "Reactive role `{}` turn `{turn_id}` could not be proven dead after a supervisor restart: {hold_reason}. Only this actor's dispatch is held. Kill the leftover processes (the next tick re-scans), or run `ab build reconcile --role {} --assume-dead --reason \"...\"` (a removed role must be restored in configuration first; `enabled = false` is enough).",
                        turn.actor, turn.actor
                    )
                } else {
                    format!(
                        "Reactive Director turn `{turn_id}` could not be proven dead after a supervisor restart: {hold_reason}. Reactive Director dispatch is held until it is resolved: kill the leftover processes (the next tick re-scans), or run `ab build reconcile --director --assume-dead --reason \"...\"`."
                    )
                };
                for ch in ["escalations", "general"] {
                    Board::post_message_with_options_tx(
                        &tx,
                        ch,
                        None,
                        "system",
                        &body,
                        &[],
                        PostOptions {
                            suppress_director_wake: true,
                            suppress_mentions: true,
                            ..PostOptions::default()
                        },
                        &now,
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// Re-attempts `orphan-hold:` conversions for every held turn (slots that had a foreign live
    /// holder at hold time). Guarded.
    pub fn retry_hold_leases(&mut self, guard: Option<&str>) -> Result<()> {
        let held = self.held_turns(HoldScope::All)?;
        if held.is_empty() {
            return Ok(());
        }
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(());
        }
        for turn in &held {
            ensure_hold_leases_tx(&tx, turn, &now)?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Scope for [`Board::held_turns`].
#[derive(Debug, Clone, Copy)]
pub enum HoldScope<'a> {
    All,
    Build(&'a str),
    Actor(&'a str),
}

/// The lease slots a turn may own: its coordinator `turn:` lease and/or the build write lease.
fn turn_lease_slots(tx: &Transaction<'_>, turn: &TurnRun) -> Result<Vec<(String, Option<String>)>> {
    let mut slots = Vec::new();
    let coordinator: Option<String> = tx.query_row(
        "SELECT coalesce(t.instance_id,t.actor) FROM turn_runs t LEFT JOIN builds b ON t.build_id=b.id
         WHERE t.id=? AND (t.build_id IS NULL OR t.instance_id=b.lead_instance_id)",
        [&turn.id], |r| r.get(0)).optional()?;
    if let Some(id) = coordinator {
        slots.push((format!("turn:{id}"), turn.lease_holder.clone()));
    }
    let job: Option<(String, bool, String)> = tx
        .query_row(
            "SELECT j.id, j.write_access, b.slug FROM specialist_jobs j JOIN builds b ON b.id = j.build_id
             WHERE j.turn_id = ?1",
            params![turn.id],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)),
        )
        .optional()?;
    if let Some((job_id, true, slug)) = job {
        for key in super::specialists::writer_keys(tx, &job_id, &slug)? {
            slots.push((key, Some(job_id.clone())));
        }
    }
    Ok(slots)
}

fn ensure_hold_leases_tx(tx: &Transaction<'_>, turn: &TurnRun, now: &str) -> Result<()> {
    let hold_holder = format!("{ORPHAN_HOLD_PREFIX}{}", turn.id);
    for (resource, recorded) in turn_lease_slots(tx, turn)? {
        let current: Option<(String, String)> = tx
            .query_row(
                "SELECT holder, expires_at FROM leases WHERE resource = ?1",
                params![resource],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match current {
            Some((holder, _)) if holder == hold_holder => {}
            Some((holder, _)) if Some(holder.as_str()) == recorded.as_deref() => {
                tx.execute(
                    "UPDATE leases SET holder = ?2 WHERE resource = ?1 AND holder = ?3",
                    params![resource, hold_holder, holder],
                )?;
            }
            Some((holder, expires_at)) => {
                // A foreign holder: take the slot only once its lease has expired and it is not
                // another hold; otherwise retry next tick (the durable hold still blocks dispatch).
                if lease_expired(&expires_at) && !holder.starts_with(ORPHAN_HOLD_PREFIX) {
                    tx.execute(
                        "UPDATE leases SET holder = ?2, acquired_at = ?3 WHERE resource = ?1 AND holder = ?4",
                        params![resource, hold_holder, now, holder],
                    )?;
                }
            }
            None => {
                tx.execute(
                    "INSERT INTO leases (resource, holder, expires_at, acquired_at) VALUES (?1, ?2, ?3, ?3)",
                    params![resource, hold_holder, now],
                )?;
            }
        }
    }
    Ok(())
}

/// Deletes exactly the `orphan-hold:<turn_id>` leases (the only path that may remove them).
pub fn release_orphan_holds_tx(tx: &Transaction<'_>, turn_id: &str) -> Result<usize> {
    Ok(tx.execute(
        "DELETE FROM leases WHERE holder = ?1",
        params![format!("{ORPHAN_HOLD_PREFIX}{turn_id}")],
    )?)
}

/// Unblocks a build whose `blocked_reason` is ours, once no held turn remains for it.
fn unblock_build_if_ours_tx(tx: &Transaction<'_>, build_id: &str, now: &str) -> Result<bool> {
    let still_held: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM turn_runs WHERE build_id = ?1 AND ended_at IS NULL AND reconcile_hold IS NOT NULL)",
        params![build_id],
        |r| r.get(0),
    )?;
    if still_held {
        return Ok(false);
    }
    let changed = tx.execute(
        "UPDATE builds SET status = 'active', blocked_reason = NULL, updated_at = ?2
         WHERE id = ?1 AND status = 'blocked' AND blocked_reason LIKE ?3",
        params![build_id, now, format!("{HOLD_BLOCK_REASON_PREFIX}%")],
    )?;
    Ok(changed > 0)
}

// --- Launch transaction ------------------------------------------------------------------------

/// Specialist-only launch linkage.
#[derive(Debug, Clone)]
pub struct SpecialistLaunch<'a> {
    pub job_id: &'a str,
    /// `(worktree-write:<slug>, ttl_seconds)` for write-access jobs.
    pub write_lease: Option<(&'a str, i64)>,
}

/// Everything the launch transaction writes.
#[derive(Debug, Clone)]
pub struct LaunchSpec<'a> {
    pub turn_id: &'a str,
    pub actor: &'a str,
    pub build_id: Option<&'a str>,
    pub runner: &'a str,
    pub model: Option<&'a str>,
    pub transcript_path: &'a str,
    pub supervisor_holder: Option<&'a str>,
    pub lease_holder: Option<&'a str>,
    pub resumed_from_turn_id: Option<&'a str>,
    pub runner_session_id: Option<&'a str>,
    pub session_source: Option<SessionSource>,
    pub prompt_delivery: Option<&'a PromptDelivery>,
    pub claimed_wake_ids: &'a [i64],
    pub specialist: Option<SpecialistLaunch<'a>>,
    /// The resumed variant of this launch. Both prompts are composed before the tx; the tx
    /// re-validates the candidate and picks this variant (overriding `resumed_from_turn_id`,
    /// `runner_session_id`, `session_source` and `prompt_delivery`) or keeps the fresh fields.
    /// The caller reads the choice back from the returned turn's `resumed_from_turn_id`.
    pub resume: Option<ResumeChoice<'a>>,
    /// ADR 009 launch capture. Every supervisor dispatch sets it; `None` inserts `runner` /
    /// `model` as given (Board-level tests and tools that launch no process).
    pub capture: Option<RunnerCapture<'a>>,
    /// ADR 013 soft review mark (`[runtime].review_turns_interval`, read per launch so it
    /// hot-reloads); `<= 0` disables. Only consulted when `build_id` is set.
    pub review_turns_interval: i64,
}

/// ADR 013: whether a launch that brought a Build to `used` turns reaches a soft review mark — a
/// positive multiple of `interval` strictly below the hard `budget`.
pub fn is_review_mark(used: i64, budget: i64, interval: i64) -> bool {
    interval > 0 && used > 0 && used < budget && used % interval == 0
}

/// ADR 013 soft review notice posted to `#escalations` at a review mark. It mentions only
/// `@director` (never the Lead) and does not pause the Build.
/// `channel` is the build's channel id (ADR 028).
pub fn review_notice_body(slug: &str, channel: &str, used: i64, budget: i64) -> String {
    format!(
        "@director Build `{slug}` has used {used}/{budget} turns. Review whether it is making progress; it keeps running. Check `#{channel}`."
    )
}

/// ADR 009 runner capture inside the launch transaction: resolve the effective runner (override
/// precedence, activating a pending Director failover row), record `override_scope`, and refuse
/// with [`LaunchRefusal::RunnerChanged`] if the selection no longer matches the runner the caller
/// previewed (and composed the prompt, launch mode and resume eligibility for).
#[derive(Debug, Clone)]
pub struct RunnerCapture<'a> {
    /// The same target the caller previewed with (role plus build / spawn layers), so the
    /// capture cannot resolve different layers than the preview did.
    pub target: RunnerTarget<'a>,
    pub config_runner: &'a ResolvedRoleRunner,
    /// The effective runner from [`Board::preview_effective_runner`].
    pub expected: &'a ResolvedRoleRunner,
    /// Reactive Director only: the `[director.fallback]` / cooldown snapshot (D6) to persist with
    /// the capture as `turn_runs.director_launch` (T-58). `None` for every other role.
    pub director_fallback: Option<DirectorFallbackSnapshot<'a>>,
}

/// The `[director.fallback]` / `fallback_cooldown_seconds` snapshot a reactive Director turn
/// launches with (runtime.md "Director Fallback", D6).
#[derive(Debug, Clone, Copy)]
pub struct DirectorFallbackSnapshot<'a> {
    pub fallback: Option<&'a DirectorFallbackConfig>,
    pub cooldown_seconds: u64,
}

/// A committed launch: the started turn plus (when captured) its launch-time runner provenance.
#[derive(Debug, Clone)]
pub struct Launched {
    pub turn: TurnRun,
    pub effective: Option<EffectiveRunner>,
}

/// The resumed variant of a [`LaunchSpec`].
#[derive(Debug, Clone)]
pub struct ResumeChoice<'a> {
    pub from_turn_id: &'a str,
    pub session_id: &'a str,
    pub delivery: &'a PromptDelivery,
    /// Coordinators: the candidate must still be the actor's latest turn.
    pub require_latest: bool,
}

/// In-tx re-check of a resume candidate: it has ended, no other turn already resumed its
/// session, and (for coordinators) no newer turn of the actor has started since.
fn resume_choice_valid_tx(
    tx: &Transaction<'_>,
    spec: &LaunchSpec<'_>,
    r: &ResumeChoice<'_>,
) -> Result<bool> {
    // Parallel specialists share a display actor, but only retries share a session.
    let owner = match &spec.specialist {
        Some(job) => tx
            .query_row(
                "SELECT instance_id FROM specialist_jobs WHERE id=?1 AND build_id=?2",
                params![job.job_id, spec.build_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?,
        None => Some(super::instances::canonical(tx, spec.actor)?),
    };
    let ok: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM turn_runs WHERE id = ?1 AND ended_at IS NOT NULL AND runner_session_id=?4 AND coalesce(instance_id,actor)=?2)
            AND NOT EXISTS (SELECT 1 FROM turn_runs WHERE resumed_from_turn_id = ?1)
            AND (?3 = 0 OR NOT EXISTS (
                SELECT 1 FROM turn_runs t WHERE coalesce(t.instance_id,t.actor) = ?2 AND t.id <> ?1
                  AND t.started_at > (SELECT started_at FROM turn_runs WHERE id = ?1)))",
        params![r.from_turn_id, owner, r.require_latest,r.session_id],
        |row| row.get(0),
    )?;
    Ok(ok)
}

/// Why a launch transaction rolled back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchRefusal {
    Fenced,
    Held(HoldRef),
    JobNotQueued,
    WriteLeaseBusy,
    BudgetExhausted,
    TargetUnavailable,
    StampMismatch {
        expected: usize,
        stamped: usize,
    },
    /// A runner override changed between the dispatch preview and the launch transaction.
    RunnerChanged,
    /// The build is `merged` or `aborted` (launch serialization against finalization).
    BuildFinished,
    RolePaused,
    /// The actor is a chat agent whose DM was archived (ADR 027 §4); its wakes were retired.
    ChatArchived,
}

impl fmt::Display for LaunchRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fenced => f.write_str("fenced: supervisor lease lost"),
            Self::Held(h) => write!(f, "held orphaned turn {} ({})", h.turn_id, h.reason),
            Self::JobNotQueued => f.write_str("job is no longer queued"),
            Self::BudgetExhausted => f.write_str("Build budget exhausted"),
            Self::TargetUnavailable => f.write_str("specialist target unavailable"),
            Self::WriteLeaseBusy => f.write_str("worktree write lease is busy"),
            Self::StampMismatch { expected, stamped } => write!(
                f,
                "claimed wakes changed before launch (stamped {stamped} of {expected})"
            ),
            Self::RunnerChanged => f.write_str("runner override changed before launch"),
            Self::RolePaused => f.write_str("custom role circuit breaker is paused"),
            Self::BuildFinished => f.write_str("build is merged or aborted"),
            Self::ChatArchived => f.write_str("chat is archived"),
        }
    }
}

/// Acquires a TTL lease inside a transaction, honouring `orphan-hold:` and `supervisor` rules.
pub(crate) fn acquire_lease_tx(
    tx: &Transaction<'_>,
    resource: &str,
    holder: &str,
    ttl_seconds: i64,
) -> Result<bool> {
    if resource == SUPERVISOR_LEASE {
        bail!("the `supervisor` lease is only acquired through the supervisor takeover API");
    }
    if resource.starts_with("worktree-write:") && super::specialists::busy(tx, resource)? {
        return Ok(false);
    }
    let resource = super::instances::lease_key(tx, resource)?;
    let (now, expires) = checked_expiry(ttl_seconds)?;
    tx.execute(
        "DELETE FROM leases WHERE resource = ?1 AND expires_at <= ?2 AND holder NOT LIKE 'orphan-hold:%'",
        params![resource, now],
    )?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT holder FROM leases WHERE resource = ?1",
            params![resource],
            |r| r.get(0),
        )
        .optional()?;
    match existing {
        None => {
            tx.execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at) VALUES (?1, ?2, ?3, ?4)",
                params![resource, holder, expires, now],
            )?;
            Ok(true)
        }
        Some(current) if current == holder => {
            tx.execute(
                "UPDATE leases SET expires_at = ?2 WHERE resource = ?1",
                params![resource, expires],
            )?;
            Ok(true)
        }
        Some(_) => Ok(false),
    }
}

/// ADR 013: posts the soft `@director` review notice when the launch just counted brought the
/// Build to a review mark. Runs inside the launch transaction after every refusal check, so the
/// notice commits exactly when the counted turn does: `turns_used` only grows by one per committed
/// launch, so each mark is reached (and noticed) once across restarts, requeued or resumed turns,
/// and budget top-ups. Insert errors propagate and roll the launch back; a missing
/// `#escalations` channel (never the case on an initialized Board) skips the notice.
fn post_review_notice_tx(tx: &Transaction<'_>, build_id: &str, interval: i64) -> Result<()> {
    let Some((slug, used, budget)) = tx
        .query_row(
            "SELECT slug, turns_used, turns_budget FROM builds WHERE id = ?1",
            params![build_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(());
    };
    if !is_review_mark(used, budget, interval)
        || Board::get_channel_tx(tx, "escalations")?.is_none()
    {
        return Ok(());
    }
    let channel = channel_for_build_conn(tx, build_id)?.unwrap_or_else(|| slug.clone());
    Board::insert_message_tx(
        tx,
        "escalations",
        None,
        "system",
        &review_notice_body(&slug, &channel, used, budget),
        &[],
        PostOptions {
            build_id: Some(build_id),
            suppress_mentions: true,
            ..Default::default()
        },
    )?;
    Ok(())
}

impl Board {
    /// The atomic launch transaction (runtime.md §2): guard, hold check, turn insert with resume,
    /// session, delivery and holder fields, build turn accounting, exact wake stamping, (for
    /// specialists) job linkage plus the write lease, and the soft review notice (ADR 013) when
    /// the counted turn reaches a review mark. Any refusal rolls everything back.
    pub fn launch_turn(
        &mut self,
        spec: &LaunchSpec<'_>,
    ) -> Result<std::result::Result<TurnRun, LaunchRefusal>> {
        Ok(self.launch_turn_captured(spec)?.map(|l| l.turn))
    }

    /// [`Board::launch_turn`] that also returns the launch-time [`EffectiveRunner`] (ADR 009
    /// provenance a failed Director turn's fallback decision needs). An `Err` (e.g. a failed
    /// capture) rolls back like a refusal: nothing is written.
    pub fn launch_turn_captured(
        &mut self,
        spec: &LaunchSpec<'_>,
    ) -> Result<std::result::Result<Launched, LaunchRefusal>> {
        self.launch_turn_captured_with_role_limit(spec, None)
    }

    /// Custom reactive admission shares the fenced launch transaction with turn insertion.
    pub fn launch_turn_captured_with_role_limit(
        &mut self,
        spec: &LaunchSpec<'_>,
        role_limit: Option<u16>,
    ) -> Result<std::result::Result<Launched, LaunchRefusal>> {
        let tx = self.write_tx()?;
        // Sample time only once the write lock is held so launch timestamps follow commit order
        // (the role breaker's strict resume floor partitions on it; ADR 024).
        let launch = Utc::now();
        let now = launch.to_rfc3339();
        if !supervisor_guard_tx(&tx, spec.supervisor_holder)? {
            return Ok(Err(LaunchRefusal::Fenced));
        }
        // 1c. Launch serialization (forge.md §5.3): both this tx and the finalization commit are
        // `BEGIN IMMEDIATE`, so either this launch's open row is visible to the cleanup gate or
        // the build is already finished here and the launch is refused.
        if let Some(bid) = spec.build_id {
            let state = tx
                .query_row(
                    "SELECT status,turns_used>=turns_budget FROM builds WHERE id=?",
                    [bid],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
                )
                .optional()?;
            let Some((status, exhausted)) = state else {
                return Ok(Err(LaunchRefusal::BuildFinished));
            };
            if matches!(status.as_str(), "merged" | "aborted") {
                return Ok(Err(LaunchRefusal::BuildFinished));
            }
            if exhausted {
                return Ok(Err(LaunchRefusal::BudgetExhausted));
            }
        }
        if let Some(hold) = hold_blocks_launch_tx(&tx, spec.actor, spec.build_id)? {
            return Ok(Err(LaunchRefusal::Held(hold)));
        }
        if let Some(link) = &spec.specialist {
            if tx.prepare("SELECT 1 FROM specialist_jobs j JOIN change_intents i ON i.build_id=j.build_id WHERE j.id=? AND j.write_access")?.exists([link.job_id])?{
                return Ok(Err(LaunchRefusal::WriteLeaseBusy));
            }
            let Some(job) = tx
                .query_row(
                    "SELECT * FROM specialist_jobs WHERE id=? AND build_id=? AND status='queued'",
                    params![link.job_id, spec.build_id],
                    row_to_specialist_job,
                )
                .optional()?
            else {
                return Ok(Err(LaunchRefusal::JobNotQueued));
            };
            if let Some(capture) = &spec.capture
                && (capture.target.build_id != spec.build_id
                    || capture.target.role != job.role
                    || capture.target.spawn != job.spawn_override.as_ref())
            {
                return Ok(Err(LaunchRefusal::RunnerChanged));
            }
            if super::specialists::check_pins(
                &tx,
                &job.instance_id,
                super::specialists::Phase::Launch,
            )
            .is_err()
            {
                return Ok(Err(LaunchRefusal::TargetUnavailable));
            }
            if job.write_access {
                let slug: String =
                    tx.query_row("SELECT slug FROM builds WHERE id=?", [&job.build_id], |r| {
                        r.get(0)
                    })?;
                let ttl = link.write_lease.map_or(120, |(_, ttl)| ttl);
                for key in super::specialists::writer_keys(&tx, &job.id, &slug)? {
                    if !acquire_lease_tx(&tx, &key, &job.id, ttl)? {
                        return Ok(Err(LaunchRefusal::WriteLeaseBusy));
                    }
                }
            }
        }
        // ADR 027 §4: serialized against `archive_dm` (both `BEGIN IMMEDIATE`): either the
        // archive sees this turn's open row and the supervisor cancels it, or this launch sees
        // `archived_at` and refuses, retiring the actor's unowned wakes.
        if super::chat_agents::chat_is_archived_on(&tx, spec.actor)? {
            tx.execute(
                "UPDATE wakes SET status = 'done', processed_at = ?2
                 WHERE target_instance_id = ?1 AND status IN ('pending', 'running')
                   AND claimed_by_turn_id IS NULL",
                params![super::instances::canonical(&tx, spec.actor)?, now],
            )?;
            tx.commit()?;
            return Ok(Err(LaunchRefusal::ChatArchived));
        }
        if role_limit.is_some() {
            super::assignments::check_home(&tx, spec.actor)?;
        }
        if let Some(cap) = role_limit
            && !super::role_circuit_breakers::admit_role_tx(&tx, spec.actor, cap, launch)?
        {
            tx.commit()?;
            return Ok(Err(LaunchRefusal::RolePaused));
        }
        if let Some(i) = super::instances::lookup(&tx, spec.actor)?
            && (i.lifecycle != "active" || i.build_id.as_deref() != spec.build_id)
        {
            return Ok(Err(LaunchRefusal::Fenced));
        }
        let effective = match &spec.capture {
            Some(c) => {
                if cfg!(debug_assertions) {
                    debug_assert!(
                        c.target.role == "director" || c.target.build_id == spec.build_id,
                        "runner capture target build must match the launch build"
                    );
                }
                let (effective, _activated) =
                    Board::capture_effective_runner_tx(&tx, &c.target, c.config_runner, launch)?;
                // Full equality (runner, model and args): any changed launch input refuses.
                if effective.runner != *c.expected {
                    return Ok(Err(LaunchRefusal::RunnerChanged));
                }
                Some(effective)
            }
            None => None,
        };
        let (runner, model) = match &effective {
            Some(e) => (e.runner.runner.as_str(), e.runner.model.as_deref()),
            None => (spec.runner, spec.model),
        };
        let override_scope = effective.as_ref().and_then(EffectiveRunner::override_scope);
        // Provenance always comes from the in-tx capture (never the preview).
        let runner_args = effective
            .as_ref()
            .and_then(|e| crate::board::overrides::runner_args_json(&e.runner.args));
        let override_layers = effective
            .as_ref()
            .and_then(EffectiveRunner::layers)
            .map(|l| l.to_json());
        // T-58: the Director launch facts commit with the capture, so a row never exists without
        // the facts its recovery needs.
        let director_launch = match (&effective, spec.capture.as_ref()) {
            (
                Some(e),
                Some(RunnerCapture {
                    director_fallback: Some(snap),
                    ..
                }),
            ) => Some(DirectorLaunchFacts::new(e, snap.fallback, snap.cooldown_seconds).to_json()),
            _ => None,
        };
        let chosen = match &spec.resume {
            Some(r) if resume_choice_valid_tx(&tx, spec, r)? => Some(r),
            _ => None,
        };
        let (resumed_from, session_id, session_source, delivery) = match chosen {
            Some(r) => (
                Some(r.from_turn_id),
                Some(r.session_id),
                Some(SessionSource::Resumed),
                Some(r.delivery),
            ),
            None => (
                spec.resumed_from_turn_id,
                spec.runner_session_id,
                spec.session_source,
                spec.prompt_delivery,
            ),
        };
        tx.execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, model, started_at, transcript_path,
                                   runner_session_id, session_source, resumed_from_turn_id,
                                   prompt_delivery, supervisor_holder, lease_holder, override_scope,
                                   director_launch, runner_args, override_layers)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                spec.turn_id,
                spec.actor,
                spec.build_id,
                runner,
                model,
                now,
                spec.transcript_path,
                session_id,
                session_source.map(SessionSource::as_str),
                resumed_from,
                delivery.map(PromptDelivery::to_json),
                spec.supervisor_holder,
                spec.lease_holder,
                override_scope,
                director_launch,
                runner_args,
                override_layers
            ],
        )?;
        if let Some(bid) = spec.build_id {
            tx.execute(
                "UPDATE builds SET turns_used = turns_used + 1, updated_at = ?2 WHERE id = ?1",
                params![bid, now],
            )?;
        }
        if !spec.claimed_wake_ids.is_empty() {
            let mut stamped = 0usize;
            for id in spec.claimed_wake_ids {
                stamped += tx.execute(
                    "UPDATE wakes SET claimed_by_turn_id = ?2
                     WHERE id = ?1 AND status = 'running' AND claimed_by_turn_id IS NULL AND coalesce(target_instance_id,target)=(SELECT coalesce(instance_id,actor) FROM turn_runs WHERE id=?2)",
                    params![id, spec.turn_id],
                )?;
            }
            if stamped != spec.claimed_wake_ids.len() {
                return Ok(Err(LaunchRefusal::StampMismatch {
                    expected: spec.claimed_wake_ids.len(),
                    stamped,
                }));
            }
        }
        if let Some(sp) = &spec.specialist {
            let changed = tx.execute(
                "UPDATE specialist_jobs SET status = 'running', started_at = ?2, turn_id = ?3
                 WHERE id = ?1 AND status = 'queued' AND build_id=?4
 AND EXISTS(SELECT 1 FROM instances i JOIN builds b ON b.id=i.build_id WHERE i.id=specialist_jobs.instance_id
 AND i.role=specialist_jobs.role AND i.build_id=?4 AND i.lifecycle='active' AND i.role||':'||b.slug=?5)",
                params![sp.job_id, now, spec.turn_id,spec.build_id,spec.actor],
            )?;
            if changed != 1 {
                return Ok(Err(LaunchRefusal::JobNotQueued));
            }
        }
        if let Some(prev) = resumed_from
            && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM turn_runs t JOIN turn_runs p ON p.id=?2
             WHERE t.id=?1 AND coalesce(t.instance_id,t.actor)=coalesce(p.instance_id,p.actor)
             AND t.build_id IS p.build_id AND t.runner=p.runner)",
                params![spec.turn_id, prev],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(Err(LaunchRefusal::RunnerChanged));
        }
        if let Some(bid) = spec.build_id
            && spec.review_turns_interval > 0
        {
            post_review_notice_tx(&tx, bid, spec.review_turns_interval)?;
        }
        let turn = tx.query_row(
            "SELECT * FROM turn_runs WHERE id = ?1",
            params![spec.turn_id],
            row_to_turn_run,
        )?;
        tx.execute(
            "INSERT INTO turn_bindings(turn_id,home,requested,dev,ino,initial,grants)
             SELECT ?1,p.home,p.requested,p.dev,p.ino,
                    EXISTS(SELECT 1 FROM wakes w WHERE w.id=a.initial_wake AND w.claimed_by_turn_id=?1),
                    coalesce(a.grants,p.grants)
             FROM instance_home_pins p LEFT JOIN assignments a USING(instance_id)
             WHERE p.instance_id=(SELECT instance_id FROM turn_runs WHERE id=?1)",
            params![spec.turn_id],
        )?;
        tx.commit()?;
        Ok(Ok(Launched { turn, effective }))
    }

    /// Cancels a still-`queued` job (a successor whose build merged or aborted before dispatch):
    /// no turn, no successor and no `specialist_done` wake. Returns whether the row changed.
    pub fn cancel_queued_job(&mut self, job_id: &str, reason: &str) -> Result<bool> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let n = tx.execute(
            "UPDATE specialist_jobs SET status = 'cancelled', result_summary = ?2, ended_at = ?3
             WHERE id = ?1 AND status = 'queued'",
            params![job_id, reason, now],
        )?;
        tx.commit()?;
        Ok(n == 1)
    }

    /// Returns claimed-but-unlaunched wakes to `pending` (back-out after a refused launch).
    pub fn requeue_unstamped_wakes(&mut self, ids: &[i64]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let tx = self.write_tx()?;
        let mut n = 0;
        for id in ids {
            n += tx.execute(
                "UPDATE wakes SET status = 'pending', claimed_by_turn_id = NULL
                 WHERE id = ?1 AND status = 'running' AND claimed_by_turn_id IS NULL",
                params![id],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }
}

// --- Completion transaction --------------------------------------------------------------------

/// Everything completion needs beyond what is on the Board.
#[derive(Debug, Clone)]
pub struct CompletionInput {
    pub turn_id: String,
    pub classified: Classified,
    pub duration_ms: i64,
    pub transcript_path: Option<String>,
    pub usage: Option<TurnUsage>,
    /// Bounded transcript tail used in fallback notices. On the recovery paths it is the turn's
    /// own transcript tail, set only for a failed/timed-out `lead:*` turn that escalates (T-85)
    /// and a reactive `director` turn with persisted launch facts (T-58); empty otherwise.
    pub tail_excerpt: String,
    /// Launch/runner error text (spawn errors and runner I/O failures).
    pub error: Option<String>,
    pub supervisor_holder: Option<String>,
    /// Resume pre-check inputs for a specialist successor (and timeout notices).
    pub resume_ctx: Option<ResumeContext>,
    /// Footer text to note in an orphaned/assumed-dead fallback notice (informational).
    pub note: Option<String>,
    /// ADR 009 facts for a coordinator turn that ended `failed`/`timed_out` (set by the worker,
    /// which has the transcript and the launch capture). `None` on the recovery paths, where a
    /// reactive Director turn's persisted `turn_runs.director_launch` facts stand in for it
    /// (T-58); legacy rows without facts requeue without failover.
    pub coordinator_failure: Option<CoordinatorFailure>,
    /// Recovery paths only: the transcript tail of the primary Director turn a recovered failed
    /// fallback attempt failed over from (its launched-with override's `source_turn_id`). Empty
    /// means the persisted override `reason` is used as the primary failure snippet.
    pub primary_tail_excerpt: String,
}

/// What the ADR 009 lead escalation / Director fallback needs about a failed coordinator turn.
#[derive(Debug, Clone)]
pub struct CoordinatorFailure {
    /// `exit N`, `timed out after Ns (exit N)`, or `launch error: ...`.
    pub status: String,
    /// Bounded failure snippet (transcript tail / launch error).
    pub snippet: String,
    /// Reactive `director` only: launch-time provenance and the fallback config snapshotted at
    /// launch.
    pub director: Option<DirectorFailureContext>,
}

/// Launch-time inputs of the Director fallback decision (runtime.md "Director Fallback").
#[derive(Debug, Clone)]
pub struct DirectorFailureContext {
    pub launch: EffectiveRunner,
    pub fallback: Option<DirectorFallbackConfig>,
    pub cooldown_seconds: u64,
    /// For a failed fallback attempt: the primary failure snippet.
    pub primary_snippet: Option<String>,
}

/// Board state loaded inside the completion transaction (workers and recovery share it).
#[derive(Debug, Clone)]
pub struct CompletionPlan {
    is_build_lead: bool,
    pub turn: TurnRun,
    pub job: Option<SpecialistJob>,
    pub owned_wake_ids: Vec<i64>,
    pub delivery: Option<PromptDelivery>,
    pub build_slug: Option<String>,
    pub build_status: Option<String>,
    /// The build's channel (ADR 028), `None` when the turn has no build or its channel row is gone.
    pub build_channel: Option<String>,
}

impl CompletionPlan {
    /// Loads actor, build, lease holder, delivery, resume linkage, the linked job and the exact
    /// set of `running` wakes owned by the turn.
    pub fn from_board(tx: &Transaction<'_>, turn_id: &str) -> Result<Self> {
        let turn = tx.query_row(
            "SELECT * FROM turn_runs WHERE id = ?1",
            params![turn_id],
            row_to_turn_run,
        )?;
        let job = tx
            .query_row(
                "SELECT * FROM specialist_jobs WHERE turn_id = ?1",
                params![turn_id],
                row_to_specialist_job,
            )
            .optional()?;
        if let Some(j) = &job {
            anyhow::ensure!(j.status=="running" && tx.prepare(
                "SELECT 1 FROM turn_runs t JOIN builds b ON b.id=t.build_id
                JOIN instances i ON i.id=t.instance_id AND i.build_id=b.id
                WHERE t.id=? AND i.id=? AND b.id=? AND i.role=? AND i.kind='specialist'
                AND t.actor=i.role||':'||b.slug AND (?5 IS NULL OR EXISTS(SELECT 1 FROM changes WHERE id=?5 AND build_id=b.id))"
            )?.exists(params![turn_id,j.instance_id,j.build_id,j.role,j.change_id])?,"mismatched specialist completion");
        }
        let mut stmt = tx.prepare(
            "SELECT id FROM wakes WHERE claimed_by_turn_id = ?1 AND status = 'running' ORDER BY id ASC",
        )?;
        let owned_wake_ids = stmt
            .query_map(params![turn_id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        drop(stmt);
        let delivery = turn
            .prompt_delivery
            .as_deref()
            .and_then(PromptDelivery::parse);
        let (build_slug, build_status, is_build_lead) = match turn.build_id.as_deref() {
            Some(bid) => tx
                .query_row(
                    "SELECT slug, status, lead_instance_id IS (SELECT instance_id FROM turn_runs WHERE id=?2)
                     FROM builds WHERE id = ?1",
                    params![bid,turn_id],
                    |r| Ok((Some(r.get(0)?), Some(r.get(1)?),r.get(2)?)),
                )
                .optional()?
                .unwrap_or((None, None,false)),
            None => (None, None,false),
        };
        let build_channel = match turn.build_id.as_deref() {
            Some(bid) => channel_for_build_conn(tx, bid)?,
            None => None,
        };
        Ok(Self {
            turn,
            job,
            owned_wake_ids,
            delivery,
            build_slug,
            build_status,
            is_build_lead,
            build_channel,
        })
    }

    pub fn is_coordinator(&self) -> bool {
        self.job.is_none() && (self.turn.build_id.is_none() || self.is_build_lead)
    }
}

/// What the completion transaction did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletionSummary {
    pub outcome: Option<TurnOutcome>,
    pub cause: Option<OutcomeCause>,
    pub resume_failure: bool,
    pub job_status: Option<String>,
    pub successor_job_id: Option<String>,
    pub successor_mode: Option<&'static str>,
    pub specialist_done: bool,
    pub wakes_completed: usize,
    pub wakes_requeued: usize,
    pub cursors_acked: bool,
}

/// Result of [`Board::complete_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionResult {
    Completed(CompletionSummary),
    /// The turn already had `ended_at` (idempotent no-op).
    AlreadyFinalized,
    /// The supervisor guard failed; nothing was written.
    Fenced,
}

impl Board {
    /// The idempotent completion transaction (runtime.md §2 outcome tables).
    pub fn complete_turn(&mut self, input: &CompletionInput) -> Result<CompletionResult> {
        self.complete_turn_at(input, &now_rfc3339())
    }

    /// [`Board::complete_turn`] with an explicit finalization timestamp (`ended_at` and the
    /// transaction's other `now` stamps), so a caller that also writes a transcript footer can
    /// make both agree.
    pub fn complete_turn_at(
        &mut self,
        input: &CompletionInput,
        now: &str,
    ) -> Result<CompletionResult> {
        let now = now.to_string();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, input.supervisor_holder.as_deref())? {
            return Ok(CompletionResult::Fenced);
        }
        let mut cancelled;
        let input = if terminating_turn(&tx, &input.turn_id)? {
            cancelled = input.clone();
            cancelled.classified = Classified::new(
                TurnOutcome::Interrupted,
                Some(OutcomeCause::Terminated),
                None,
            );
            &cancelled
        } else {
            input
        };
        // A fresh runner never started, so its proposed session cannot be resumed.
        if input.classified.cause == Some(OutcomeCause::HomeUnavailable) {
            tx.execute(
                "UPDATE turn_runs SET runner_session_id=NULL, session_source=NULL
                 WHERE id=? AND ended_at IS NULL AND session_source='preassigned'",
                [&input.turn_id],
            )?;
        }
        let (i, o, c, t) = input
            .usage
            .as_ref()
            .map(|u| {
                (
                    u.input_tokens,
                    u.output_tokens,
                    u.cached_tokens,
                    u.total_tokens,
                )
            })
            .unwrap_or((None, None, None, None));
        let changed = tx.execute(
            "UPDATE turn_runs
             SET ended_at = ?2, exit_code = ?3, duration_ms = ?4,
                 transcript_path = COALESCE(?5, transcript_path),
                 input_tokens = ?6, output_tokens = ?7, cached_tokens = ?8, total_tokens = ?9,
                 outcome = ?10, outcome_cause = ?11
             WHERE id = ?1 AND ended_at IS NULL",
            params![
                input.turn_id,
                now,
                input.classified.exit_code,
                input.duration_ms,
                input.transcript_path,
                i,
                o,
                c,
                t,
                input.classified.outcome.as_str(),
                input.classified.cause.map(OutcomeCause::as_str)
            ],
        )?;
        if changed == 0 {
            return Ok(CompletionResult::AlreadyFinalized);
        }
        let plan = CompletionPlan::from_board(&tx, &input.turn_id)?;
        let summary = apply_completion_tx(&tx, &plan, input, &now)?;
        tx.commit()?;
        Ok(CompletionResult::Completed(summary))
    }
}

fn terminating_turn(tx: &Transaction<'_>, turn: &str) -> Result<bool> {
    Ok(tx
        .prepare(
            "SELECT 1 FROM turn_runs JOIN assignments USING(instance_id)
         WHERE turn_runs.id=? AND state='terminating'",
        )?
        .exists([turn])?)
}

fn apply_completion_tx(
    tx: &Transaction<'_>,
    plan: &CompletionPlan,
    input: &CompletionInput,
    now: &str,
) -> Result<CompletionSummary> {
    let outcome = input.classified.outcome;
    let resume_failure = plan.turn.resumed_from_turn_id.is_some() && outcome == TurnOutcome::Failed;
    let mut summary = CompletionSummary {
        outcome: Some(outcome),
        cause: input.classified.cause,
        resume_failure,
        ..CompletionSummary::default()
    };
    // A completed turn never stays held.
    tx.execute(
        "UPDATE turn_runs SET reconcile_hold = NULL WHERE id = ?1",
        params![plan.turn.id],
    )?;
    if let Some(job) = &plan.job {
        apply_specialist_outcome_tx(tx, plan, job, input, now, &mut summary)?;
    }
    if plan.is_coordinator() {
        apply_coordinator_outcome_tx(tx, plan, input, now, &mut summary)?;
    }
    release_orphan_holds_tx(tx, &plan.turn.id)?;
    if let Some(bid) = plan.turn.build_id.as_deref() {
        unblock_build_if_ours_tx(tx, bid, now)?;
    }
    Ok(summary)
}

/// The `system` notice a failed chat-agent turn posts into its chat (ADR 027 §3).
fn chat_failure_body(turn_id: &str, status: &str, snippet: &str) -> String {
    let snippet = snippet.trim();
    let snippet = if snippet.is_empty() {
        String::new()
    } else {
        format!("\n{}", crate::stream::fenced_block(snippet))
    };
    format!("Turn `{turn_id}` failed ({status}):{snippet}\nSend another message to retry.")
}

fn apply_coordinator_outcome_tx(
    tx: &Transaction<'_>,
    plan: &CompletionPlan,
    input: &CompletionInput,
    now: &str,
    summary: &mut CompletionSummary,
) -> Result<()> {
    let outcome = input.classified.outcome;
    // A chat-archived interruption completes its wakes: the chat is closed for good (ADR 027).
    let requeue = !matches!(plan.build_status.as_deref(), Some("merged" | "aborted"))
        && ((outcome == TurnOutcome::Interrupted
            && !matches!(
                input.classified.cause,
                Some(
                    OutcomeCause::ChatArchived
                        | OutcomeCause::Terminated
                        | OutcomeCause::BuildMerged
                        | OutcomeCause::BuildAborted
                )
            ))
            || summary.resume_failure);
    // ADR 009 applies to a failed or timed-out turn that is not a resume failure (a resume
    // failure first gets one fresh retry; an interrupted turn requeues silently).
    let director=tx.query_row("SELECT EXISTS(SELECT 1 FROM turn_runs t JOIN instances i ON i.id=t.instance_id WHERE t.id=? AND i.kind='director')",[&plan.turn.id],|r|r.get::<_,bool>(0))?;
    let adr009_failure = matches!(outcome, TurnOutcome::Failed | TurnOutcome::TimedOut) && !requeue;
    if requeue {
        summary.wakes_requeued = tx.execute(
            "UPDATE wakes SET status = 'pending', claimed_by_turn_id = NULL
             WHERE claimed_by_turn_id = ?1 AND status = 'running'",
            params![plan.turn.id],
        )?;
    } else if adr009_failure && director {
        // Director fallback (runtime.md): Superseded / FailedOver requeue the wakes, GaveUp
        // completes them; a failed Director turn never acks cursors.
        let live = input
            .coordinator_failure
            .as_ref()
            .and_then(|f| f.director.as_ref().map(|d| (f, d)));
        if let Some((failure, ctx)) = live {
            run_director_failure_tx(
                tx,
                plan,
                input,
                now,
                &DirectorFailureFacts {
                    status: &failure.status,
                    snippet: &failure.snippet,
                    primary_snippet: ctx.primary_snippet.as_deref(),
                    launch: &ctx.launch,
                    fallback: ctx.fallback.as_ref(),
                    cooldown_seconds: ctx.cooldown_seconds,
                },
                summary,
            )?;
        } else if let Some(facts) = plan
            .turn
            .director_launch
            .as_deref()
            .and_then(DirectorLaunchFacts::parse)
        {
            // Recovery with persisted launch facts (T-58): the same transition as live, with the
            // status/snippet from the footer and transcript tail.
            let launch = facts.effective();
            let (status, snippet) = recovered_failure_status(input);
            let primary_snippet = launch
                .is_director_fallback()
                .then(|| recovered_primary_snippet(&launch, &input.primary_tail_excerpt));
            run_director_failure_tx(
                tx,
                plan,
                input,
                now,
                &DirectorFailureFacts {
                    status: &status,
                    snippet: &snippet,
                    primary_snippet: primary_snippet.as_deref(),
                    launch: &launch,
                    fallback: facts.fallback.as_ref(),
                    cooldown_seconds: facts.cooldown_seconds,
                },
                summary,
            )?;
        } else {
            // Legacy row (no, malformed or unknown-version launch facts): retry on the current
            // selection without failover.
            summary.wakes_requeued = tx.execute(
                "UPDATE wakes SET status = 'pending', claimed_by_turn_id = NULL
                 WHERE claimed_by_turn_id = ?1 AND status = 'running'",
                params![plan.turn.id],
            )?;
        }
    } else {
        summary.wakes_completed = tx.execute(
            "UPDATE wakes SET status = 'done', processed_at = ?2
             WHERE claimed_by_turn_id = ?1 AND status = 'running'",
            params![plan.turn.id, now],
        )?;
        if let Some(delivery) = &plan.delivery {
            for entry in &delivery.channels {
                Board::set_cursor_tx(tx, &plan.turn.actor, &entry.channel, entry.through)?;
                Board::advance_cursor_past_own_messages_tx(tx, &plan.turn.actor, &entry.channel)?;
            }
            summary.cursors_acked = true;
        }
        // ADR 009 lead escalation for every failed or timed-out lead turn (not a resume
        // failure, D1). Skipped once the build is merged or aborted. Recovery has no worker
        // facts: the status comes from the footer and the snippet from the transcript tail
        // (T-85), matching the live snippet.
        if adr009_failure && let Some(slug) = plan.build_slug.as_deref() {
            let (status, snippet) = match &input.coordinator_failure {
                Some(f) => (f.status.clone(), f.snippet.clone()),
                None => recovered_failure_status(input),
            };
            let body = lead_failure_body(
                slug,
                &plan.turn.id,
                &status,
                plan.turn.transcript_path.as_deref().unwrap_or(""),
                &snippet,
            );
            Board::lead_failure_escalation_tx(tx, slug, &body)?;
        }
        let chat_agent = plan.turn.build_id.is_none()
            && super::chat_agents::chat_agent_on(tx, &plan.turn.actor)?.is_some();
        let initial = tx
            .prepare("SELECT 1 FROM turn_bindings WHERE turn_id=? AND initial")?
            .exists([&plan.turn.id])?;
        if initial || input.classified.cause == Some(OutcomeCause::Terminated) {
            super::assignments::finish(
                tx,
                &plan.turn.actor,
                Some(&plan.turn.id),
                if input.classified.cause == Some(OutcomeCause::Terminated) {
                    "cancelled"
                } else {
                    outcome.as_str()
                },
            )?;
        } else if adr009_failure && chat_agent {
            // ADR 027 §3: a chat agent's failure is reported in its own chat (nobody else owns
            // it), skipped once the chat is archived.
            let (status, snippet) = match &input.coordinator_failure {
                Some(f) => (f.status.clone(), f.snippet.clone()),
                None => recovered_failure_status(input),
            };
            let dm: Option<String> = tx
                .query_row(
                    "SELECT id FROM channels WHERE kind = 'dm' AND peer_instance_id = ?1 AND archived_at IS NULL",
                    params![super::instances::canonical(tx,&plan.turn.actor)?],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(dm) = dm {
                Board::insert_message_tx(
                    tx,
                    &dm,
                    None,
                    "system",
                    &chat_failure_body(&plan.turn.id, &status, &snippet),
                    &[],
                    PostOptions {
                        suppress_mentions: true,
                        suppress_director_wake: true,
                        ..PostOptions::default()
                    },
                )?;
            }
        } else if adr009_failure && plan.turn.build_id.is_none() && !director {
            let (status, snippet) = match &input.coordinator_failure {
                Some(f) => (f.status.clone(), f.snippet.clone()),
                None => recovered_failure_status(input),
            };
            Board::insert_message_tx(
                tx,
                "escalations",
                None,
                "system",
                &format!(
                    "{}Reactive role `{}` turn `{}` failed ({status}).\n{snippet}",
                    if super::assignments::director(tx)? {
                        "@director "
                    } else {
                        ""
                    },
                    plan.turn.actor,
                    plan.turn.id
                ),
                &[],
                PostOptions {
                    suppress_mentions: true,
                    suppress_director_wake: tx.query_row(
                        "SELECT intake IS ? FROM board_routing",
                        [&plan.turn.actor],
                        |r| r.get(0),
                    )?,
                    director_wake_reason: Some("role_turn_failed"),
                    ..PostOptions::default()
                },
            )?;
        }
    }
    if let Some(holder) = plan.turn.lease_holder.as_deref() {
        Board::release_lease_tx(tx, &format!("turn:{}", plan.turn.actor), Some(holder))?;
    }
    Ok(())
}

/// The per-failure inputs of [`Board::director_failure_tx`] (live worker facts, or persisted
/// launch facts on recovery).
struct DirectorFailureFacts<'a> {
    status: &'a str,
    snippet: &'a str,
    primary_snippet: Option<&'a str>,
    launch: &'a EffectiveRunner,
    fallback: Option<&'a DirectorFallbackConfig>,
    cooldown_seconds: u64,
}

/// Runs the ADR 009 Director failure transition for a turn the completion transaction already
/// finished, shared by the live and recovered arms so they cannot drift. `GaveUp` completes the
/// owned wakes; every other outcome requeues them.
fn run_director_failure_tx(
    tx: &Transaction<'_>,
    plan: &CompletionPlan,
    input: &CompletionInput,
    now: &str,
    facts: &DirectorFailureFacts<'_>,
    summary: &mut CompletionSummary,
) -> Result<()> {
    let lease_key = format!("turn:{}", plan.turn.actor);
    let lease_holder = plan.turn.lease_holder.as_deref().unwrap_or("");
    let f = DirectorFailure {
        completion: TurnCompletion {
            turn_id: &plan.turn.id,
            exit_code: input.classified.exit_code.unwrap_or(-1),
            duration_ms: input.duration_ms,
            transcript_path: input.transcript_path.as_deref(),
            usage: input.usage.as_ref(),
        },
        wake_ids: &plan.owned_wake_ids,
        lease_key: &lease_key,
        lease_holder,
        status: facts.status,
        snippet: facts.snippet,
        primary_snippet: facts.primary_snippet,
        launch: facts.launch,
        fallback: facts.fallback,
        cooldown_seconds: facts.cooldown_seconds,
    };
    let now_dt = DateTime::parse_from_rfc3339(now)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    match Board::director_failure_tx(tx, &f, now_dt)? {
        DirectorFailureOutcome::GaveUp { .. } => {
            summary.wakes_completed = plan.owned_wake_ids.len();
        }
        _ => summary.wakes_requeued = plan.owned_wake_ids.len(),
    }
    Ok(())
}

/// Primary failure snippet for a recovered failed fallback attempt: the primary turn's
/// transcript tail when recovery could read it, else the launched-with override's `reason`
/// (the same fallback the live worker uses when the transcript is empty).
fn recovered_primary_snippet(launch: &EffectiveRunner, primary_tail: &str) -> String {
    if !primary_tail.trim().is_empty() {
        return crate::stream::failure_snippet(None, primary_tail);
    }
    launch
        .selected_override
        .as_ref()
        .map(|sel| crate::stream::failure_snippet(Some(&sel.reason), ""))
        .unwrap_or_default()
}

/// Status line and snippet for a coordinator failure finalized without the worker's facts
/// (startup recovery / reconcile): derived from the footer classification and stored tail.
fn recovered_failure_status(input: &CompletionInput) -> (String, String) {
    let exit = input.classified.exit_code.unwrap_or(-1);
    let status = match (&input.error, input.classified.outcome) {
        (Some(err), _) => format!(
            "launch error: {}",
            crate::stream::str_head(err.lines().next().unwrap_or("").trim(), 300)
        ),
        (None, TurnOutcome::TimedOut) => format!("timed out (exit {exit})"),
        (None, _) => format!("exit {exit}"),
    };
    let snippet = crate::stream::failure_snippet(input.error.as_deref(), &input.tail_excerpt);
    (status, snippet)
}

/// Applies the specialist outcome table to `job` (shared by completion and ended-turn repair).
fn apply_specialist_outcome_tx(
    tx: &Transaction<'_>,
    plan: &CompletionPlan,
    job: &SpecialistJob,
    input: &CompletionInput,
    now: &str,
    summary: &mut CompletionSummary,
) -> Result<()> {
    let outcome = input.classified.outcome;
    let cause = input.classified.cause;
    // A missing build channel skips the posts; the `specialist_done` wake still goes out with a
    // NULL channel so the Lead learns the job ended.
    let ch: Option<String> = plan.build_channel.clone();
    let build_finished = matches!(plan.build_status.as_deref(), Some("merged" | "aborted"));
    if build_finished {
        summary.wakes_completed=tx.execute("UPDATE wakes SET status='done',processed_at=? WHERE claimed_by_turn_id=? AND status='running'",params![now,plan.turn.id])?;
    }
    let transcript = input
        .transcript_path
        .clone()
        .or_else(|| plan.turn.transcript_path.clone());
    let transcript_note = transcript
        .as_deref()
        .map(|t| format!(" Transcript: `.autobuild/artifacts/{t}`"))
        .unwrap_or_default();

    // Exactly one of: successor, terminal (`specialist_done`), or cancelled.
    enum Plan {
        Terminal {
            status: &'static str,
            notice: Option<String>,
        },
        /// Terminal attempt whose visible record is posted by the caller (assumed-dead audit).
        TerminalSilent { status: &'static str },
        Successor {
            status: &'static str,
            mode: RetryMode,
            notice: String,
        },
    }

    let resume_check = |turn: &TurnRun| -> std::result::Result<(), String> {
        let Some(ctx) = &input.resume_ctx else {
            return Err("resume context unavailable".to_string());
        };
        let depth = resume_chain_depth_tx(tx, &turn.id, ctx.max_resume_chain)?;
        eligible(turn, depth, ctx).map_err(|e| e.to_string())
    };
    // The turn row as finalized by this transaction (outcome/cause already written).
    let finalized = tx.query_row(
        "SELECT * FROM turn_runs WHERE id = ?1",
        params![plan.turn.id],
        row_to_turn_run,
    )?;

    let decided = match outcome {
        TurnOutcome::Interrupted if cause == Some(OutcomeCause::AssumedDead) => {
            Plan::TerminalSilent {
                status: "interrupted",
            }
        }
        TurnOutcome::Interrupted => {
            let cause_s = cause.map(OutcomeCause::as_str).unwrap_or("interrupted");
            match resume_check(&finalized) {
                Ok(()) => Plan::Successor {
                    status: "interrupted",
                    mode: RetryMode::Resume,
                    notice: format!(
                        "Specialist `{}` ({}) was interrupted ({cause_s}); its native session resumes automatically as a new job.",
                        job.role, job.id
                    ),
                },
                Err(reason) => Plan::Successor {
                    status: "interrupted",
                    mode: RetryMode::FreshContinuation,
                    notice: format!(
                        "Specialist `{}` ({}) was interrupted ({cause_s}); not resumable ({reason}), so it restarts fresh with the same assignment.",
                        job.role, job.id
                    ),
                },
            }
        }
        TurnOutcome::Failed if summary.resume_failure => Plan::Successor {
            status: "failed",
            mode: RetryMode::FreshRetry,
            notice: format!(
                "Specialist `{}` ({}) failed to resume its native session (exit {}); retrying once as a fresh job with the same assignment.{transcript_note}",
                job.role,
                job.id,
                input.classified.exit_code.unwrap_or(-1)
            ),
        },
        TurnOutcome::TimedOut => {
            let elapsed = crate::duration_fmt::format_elapsed_ms(input.duration_ms);
            let resumable = match resume_check(&finalized) {
                Ok(()) => format!(
                    "native session resumable: `ab spawn {role}` resumes it, `ab spawn {role} --fresh` starts over",
                    role = job.role
                ),
                Err(reason) => format!(
                    "not resumable ({reason}): `ab spawn {role}` starts a fresh attempt with the same assignment",
                    role = job.role
                ),
            };
            Plan::Terminal {
                status: "interrupted",
                notice: Some(format!(
                    "Specialist `{}` ({}) TIMED OUT after {elapsed} — {resumable}.{transcript_note}",
                    job.role, job.id
                )),
            }
        }
        TurnOutcome::Succeeded => Plan::Terminal {
            status: "completed",
            notice: None,
        },
        TurnOutcome::Failed => Plan::Terminal {
            status: "failed",
            notice: input.error.as_ref().map(|err| {
                format!(
                    "Specialist `{}` ({}) failed to launch: {err}",
                    job.role, job.id
                )
            }),
        },
    };

    let result_summary = match (outcome, cause) {
        (TurnOutcome::Interrupted, Some(OutcomeCause::BuildMerged)) => {
            Some("build merged".to_string())
        }
        (TurnOutcome::Interrupted, Some(c)) => Some(format!("interrupted: {c}")),
        (TurnOutcome::Interrupted, None) => Some("interrupted".to_string()),
        (TurnOutcome::TimedOut, _) => Some(format!(
            "interrupted: {}",
            cause.unwrap_or(OutcomeCause::Timeout)
        )),
        _ => input
            .error
            .clone()
            .or_else(|| (!input.tail_excerpt.is_empty()).then(|| input.tail_excerpt.clone())),
    };

    let silent = matches!(decided, Plan::TerminalSilent { .. });
    let notice_for_terminal = match &decided {
        Plan::Terminal { notice, .. } => notice.clone(),
        _ => None,
    };
    // A build that merged or aborted while the turn ran gets no successor, no
    // `specialist_done` wake and no "resumes automatically" notice (forge.md §5.3).
    let (status, successor) = match decided {
        _ if cause == Some(OutcomeCause::BuildAborted) => ("cancelled", None),
        _ if cause == Some(OutcomeCause::BuildMerged) && outcome == TurnOutcome::Interrupted => {
            ("interrupted", None)
        }
        Plan::Successor { .. } if build_finished => ("cancelled", None),
        Plan::Successor {
            status,
            mode,
            notice,
        } => (status, Some((mode, notice))),
        Plan::Terminal { status, .. } | Plan::TerminalSilent { status } => (status, None),
    };

    let changed = tx.execute(
        "UPDATE specialist_jobs
         SET status = ?2, exit_code = ?3, transcript_path = COALESCE(?4, transcript_path),
             result_summary = ?5, ended_at = ?6
         WHERE id = ?1 AND status = 'running' AND turn_id IS ?7",
        params![
            job.id,
            status,
            input.classified.exit_code,
            transcript,
            result_summary,
            now,
            job.turn_id
        ],
    )?;
    summary.job_status = Some(status.to_string());
    if changed == 1 {
        if let Some((mode, notice)) = successor {
            let successor_id = insert_successor_tx(tx, job, mode, now)?;
            if let Some(ch) = ch.as_deref() {
                Board::post_message_with_options_tx(
                    tx,
                    ch,
                    job.thread_id,
                    "system",
                    &format!("{notice} (`{successor_id}`)"),
                    &[],
                    PostOptions {
                        suppress_lead_wake: true,
                        ..PostOptions::default()
                    },
                    now,
                )?;
            }
            summary.successor_job_id = Some(successor_id);
            summary.successor_mode = Some(mode.as_str());
        } else if status != "cancelled" && !build_finished {
            // Terminal attempt: fallback summary if the specialist did not report, then exactly
            // one `specialist_done` wake.
            let since = plan
                .delivery
                .as_ref()
                .and_then(|d| d.launch_hwm)
                .unwrap_or(0);
            let reported: Option<i64> = match ch.as_deref() {
                Some(ch) => tx.query_row(
                    "SELECT MAX(id) FROM messages WHERE channel_id = ?1 AND author_turn_id = ?2 AND id > ?3 AND author_instance_id=(SELECT instance_id FROM specialist_jobs WHERE id=?4)",
                    params![ch, plan.turn.id, since,job.id],
                    |r| r.get(0),
                )?,
                None => None,
            };
            let post = |body: &str| -> Result<i64> {
                let ch = ch.as_deref().context("no build channel")?;
                Board::post_message_with_options_tx(
                    tx,
                    ch,
                    job.thread_id,
                    "system",
                    body,
                    &[],
                    PostOptions {
                        suppress_lead_wake: true,
                        ..PostOptions::default()
                    },
                    now,
                )
            };
            let wake_msg = if silent || ch.is_none() {
                None
            } else if let Some(notice) = notice_for_terminal {
                Some(post(&notice)?)
            } else if reported.is_some() {
                reported
            } else {
                let status_str = match outcome {
                    TurnOutcome::Succeeded => "completed".to_string(),
                    _ => format!("failed (exit {})", input.classified.exit_code.unwrap_or(-1)),
                };
                let excerpt = if input.tail_excerpt.is_empty() {
                    String::new()
                } else {
                    format!("\n\n```\n{}\n```", input.tail_excerpt)
                };
                let transcript_rel = transcript.as_deref().unwrap_or("");
                Some(post(&format!(
                    "Specialist `{}` ({}) {status_str}. Transcript: `.autobuild/artifacts/{transcript_rel}`{excerpt}",
                    job.role, job.id
                ))?)
            };
            summary.specialist_done = notify_specialist_done_tx(
                tx,
                job,
                ch.as_deref(),
                if silent { None } else { wake_msg.or(reported) },
                now,
            )?;
        }
    }
    if job.write_access {
        tx.execute(
            "DELETE FROM leases WHERE resource LIKE 'worktree-write:%' AND holder = ?1",
            params![job.id],
        )?;
    }
    Ok(())
}

/// Inserts the single successor of `job` (the unique index rejects a second one).
fn insert_successor_tx(
    tx: &Transaction<'_>,
    job: &SpecialistJob,
    mode: RetryMode,
    now: &str,
) -> Result<String> {
    let id = new_job_id();
    let resume_of = (mode == RetryMode::Resume).then_some(job.id.as_str());
    // The per-spawn request carries to every successor (resume, fresh retry, continuation).
    let spawn_override = spawn_override_json(job.spawn_override.as_ref());
    tx.execute(
        "INSERT INTO specialist_jobs
             (id, build_id, role, thread_id, prompt, write_access, status, created_at,
              retry_of_job_id, retry_mode, resume_of_job_id, assignment_updated, spawn_override,change_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8, ?9, ?10, ?11, ?12,?13)",
        params![
            id,
            job.build_id,
            job.role,
            job.thread_id,
            job.prompt,
            job.write_access as i64,
            now,
            job.id,
            mode.as_str(),
            resume_of,
            job.assignment_updated as i64,
            spawn_override,job.change_id
        ],
    )?;
    Ok(id)
}

fn resume_chain_depth_tx(
    tx: &Transaction<'_>,
    turn_id: &str,
    cap: u32,
) -> std::result::Result<Option<u32>, String> {
    let row: Option<(i64, Option<String>)> = tx
        .query_row(
            "WITH RECURSIVE chain(id, prev, depth) AS (
                 SELECT id, resumed_from_turn_id, 0 FROM turn_runs WHERE id = ?1
                 UNION ALL
                 SELECT t.id, t.resumed_from_turn_id, chain.depth + 1
                 FROM turn_runs t JOIN chain ON t.id = chain.prev
                 WHERE chain.depth < ?2
             )
             SELECT depth, prev FROM chain ORDER BY depth DESC LIMIT 1",
            params![turn_id, cap],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((depth, prev)) = row else {
        return Ok(None);
    };
    let depth = u32::try_from(depth).unwrap_or(u32::MAX);
    if depth >= cap {
        return Ok(Some(cap));
    }
    Ok(prev.is_none().then_some(depth))
}

// --- Startup repair -------------------------------------------------------------------------

/// Result of [`Board::repair_job_for_ended_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairResult {
    Repaired(CompletionSummary),
    AlreadyRepaired,
    Fenced,
}

impl Board {
    /// Running jobs whose linked turn has ended, or that have no linked turn (legacy).
    pub fn running_jobs_needing_repair(&self) -> Result<Vec<SpecialistJob>> {
        let mut stmt = self.conn().prepare(
            "SELECT j.* FROM specialist_jobs j LEFT JOIN turn_runs t ON t.id = j.turn_id
             WHERE j.status = 'running' AND (j.turn_id IS NULL OR t.id IS NULL OR t.ended_at IS NOT NULL)
             ORDER BY j.created_at ASC, j.rowid ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_specialist_job)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Idempotent repair of a `running` job whose turn already ended (legacy two-step completion)
    /// or that has no linked turn. Never calls `complete_turn` for ended turns.
    pub fn repair_job_for_ended_turn(
        &mut self,
        job_id: &str,
        resume_ctx: Option<ResumeContext>,
        guard: Option<&str>,
    ) -> Result<RepairResult> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(RepairResult::Fenced);
        }
        let Some(job) = tx
            .query_row(
                "SELECT * FROM specialist_jobs WHERE id = ?1",
                params![job_id],
                row_to_specialist_job,
            )
            .optional()?
        else {
            return Ok(RepairResult::AlreadyRepaired);
        };
        if job.status != "running" {
            return Ok(RepairResult::AlreadyRepaired);
        }
        let turn: Option<TurnRun> = match job.turn_id.as_deref() {
            Some(tid) => tx
                .query_row(
                    "SELECT * FROM turn_runs WHERE id = ?1",
                    params![tid],
                    row_to_turn_run,
                )
                .optional()?,
            None => None,
        };
        let known = turn.as_ref().and_then(|t| {
            t.ended_at.as_ref()?;
            let outcome = TurnOutcome::parse(t.outcome.as_deref()?)?;
            Some(Classified::new(
                outcome,
                t.outcome_cause.as_deref().and_then(OutcomeCause::parse),
                t.exit_code,
            ))
        });
        if let Some(t) = &turn
            && t.ended_at.is_none()
        {
            // Still open: belongs to the normal orphan path.
            return Ok(RepairResult::AlreadyRepaired);
        }
        let mut summary = CompletionSummary::default();
        match (known, turn) {
            (Some(classified), Some(turn)) => {
                let plan = CompletionPlan::from_board(&tx, &turn.id)?;
                summary.outcome = Some(classified.outcome);
                summary.cause = classified.cause;
                summary.resume_failure = turn.resumed_from_turn_id.is_some()
                    && classified.outcome == TurnOutcome::Failed;
                let input = CompletionInput {
                    coordinator_failure: None,
                    turn_id: turn.id.clone(),
                    classified,
                    duration_ms: turn.duration_ms.unwrap_or(0),
                    transcript_path: turn.transcript_path.clone(),
                    usage: None,
                    tail_excerpt: String::new(),
                    primary_tail_excerpt: String::new(),
                    error: None,
                    supervisor_holder: guard.map(str::to_string),
                    resume_ctx,
                    note: None,
                };
                apply_specialist_outcome_tx(&tx, &plan, &job, &input, &now, &mut summary)?;
            }
            _ => {
                // Legacy: no linked turn or unknown outcome. Interrupted, no successor, one wake.
                let changed = tx.execute(
                    "UPDATE specialist_jobs SET status = 'interrupted', ended_at = ?2,
                         result_summary = 'interrupted: orphaned (legacy, no linked turn outcome)'
                     WHERE id = ?1 AND status = 'running' AND turn_id IS ?3",
                    params![job.id, now, job.turn_id],
                )?;
                if changed == 0 {
                    return Ok(RepairResult::AlreadyRepaired);
                }
                let ch = channel_for_build_conn(&tx, &job.build_id)?;
                let msg = match ch.as_deref() {
                    Some(ch) => Some(Board::post_message_with_options_tx(
                        &tx,
                        ch,
                        job.thread_id,
                        "system",
                        &format!(
                            "Specialist `{}` ({}) was still running when a previous supervisor stopped, and its outcome is unknown. Marked interrupted; `ab spawn {}` starts a fresh attempt with the same assignment.",
                            job.role, job.id, job.role
                        ),
                        &[],
                        PostOptions {
                            suppress_lead_wake: true,
                            ..PostOptions::default()
                        },
                        &now,
                    )?),
                    None => None,
                };
                summary.specialist_done =
                    notify_specialist_done_tx(&tx, &job, ch.as_deref(), msg, &now)?;
                if job.write_access {
                    tx.execute(
                        "DELETE FROM leases WHERE resource LIKE 'worktree-write:%' AND holder = ?1",
                        params![job.id],
                    )?;
                }
                summary.job_status = Some("interrupted".to_string());
            }
        }
        tx.commit()?;
        Ok(RepairResult::Repaired(summary))
    }

    /// Startup step 4: requeues `running` wakes with no owner (crash between claim and launch)
    /// and repairs wakes owned by an already-ended turn (requeue if interrupted, else done).
    /// Wakes owned by a held or open turn are untouched. Guarded.
    pub fn repair_running_wakes(&mut self, guard: Option<&str>) -> Result<(usize, usize)> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok((0, 0));
        }
        // A closed target can never consume an unowned claim again.
        let mut completed = tx.execute(
            "UPDATE wakes SET status='done', processed_at=? WHERE status='running'
             AND claimed_by_turn_id IS NULL AND target_instance_id IN (
                SELECT id FROM instances WHERE lifecycle='retired'
                UNION SELECT instance_id FROM assignments WHERE state!='active')",
            [&now],
        )?;
        completed+=tx.execute("UPDATE wakes SET status='done',processed_at=? WHERE status='running' AND claimed_by_turn_id IN
            (SELECT t.id FROM turn_runs t LEFT JOIN builds b ON b.id=t.build_id WHERE t.ended_at IS NOT NULL AND (b.status IN ('merged','aborted') OR t.outcome_cause IN ('build-merged','build-aborted')))",[&now])?;
        let mut requeued = tx.execute(
            "UPDATE wakes SET status = 'pending' WHERE status = 'running' AND claimed_by_turn_id IS NULL",
            [],
        )?;
        requeued += tx.execute(
            "UPDATE wakes SET status = 'pending', claimed_by_turn_id = NULL
             WHERE status = 'running' AND claimed_by_turn_id IN (
                 SELECT id FROM turn_runs WHERE ended_at IS NOT NULL AND outcome = 'interrupted'
                   AND (outcome_cause IS NULL OR outcome_cause NOT IN ('chat-archived','terminated')))",
            [],
        )?;
        // Permanent cancellation completes wakes, as in the completion transaction.
        completed += tx.execute(
            "UPDATE wakes SET status = 'done', processed_at = ?1
             WHERE status = 'running' AND claimed_by_turn_id IN (
                 SELECT id FROM turn_runs WHERE ended_at IS NOT NULL
                   AND (outcome IS NULL OR outcome <> 'interrupted'
                        OR outcome_cause IN ('chat-archived','terminated')))",
            params![now],
        )?;
        tx.commit()?;
        Ok((requeued, completed))
    }

    /// Startup step 5: deletes stale `turn:*` and `worktree-write:*` leases (never holds,
    /// unknown holders, `merge:*`, `ticket:*`, `director:interactive`, or `supervisor`). Guarded.
    pub fn cleanup_stale_turn_leases(&mut self, guard: Option<&str>) -> Result<usize> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(0);
        }
        let mut n = tx.execute(
            "DELETE FROM leases
             WHERE resource LIKE 'turn:%' AND holder LIKE 'supervisor:%'
               AND NOT EXISTS (SELECT 1 FROM turn_runs t WHERE t.ended_at IS NULL AND t.lease_holder = leases.holder)",
            [],
        )?;
        n += tx.execute(
            "DELETE FROM leases
             WHERE resource LIKE 'worktree-write:%'
               AND EXISTS (SELECT 1 FROM specialist_jobs j WHERE j.id = leases.holder AND j.status <> 'running')",
            [],
        )?;
        tx.commit()?;
        Ok(n)
    }
}

// --- Reconcile requests --------------------------------------------------------------------

/// A `reconcile_requests` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileRequest {
    pub id: String,
    pub batch_id: String,
    pub turn_id: String,
    pub actor: String,
    pub reason: String,
    pub status: String,
    pub result: Option<String>,
    pub created_at: String,
    pub processed_at: Option<String>,
}

fn row_to_reconcile_request(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReconcileRequest> {
    Ok(ReconcileRequest {
        id: row.get("id")?,
        batch_id: row.get("batch_id")?,
        turn_id: row.get("turn_id")?,
        actor: row.get("actor")?,
        reason: row.get("reason")?,
        status: row.get("status")?,
        result: row.get("result")?,
        created_at: row.get("created_at")?,
        processed_at: row.get("processed_at")?,
    })
}

/// Result of applying one assume-dead request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyResult {
    Applied(CompletionSummary),
    /// A CAS matched no row; the transaction rolled back.
    Superseded,
    Fenced,
}

impl Board {
    /// Inserts one pending request per held turn, sharing a fresh `batch_id`.
    pub fn insert_reconcile_requests(
        &mut self,
        turn_ids: &[String],
        actor: &str,
        reason: &str,
    ) -> Result<(String, Vec<ReconcileRequest>)> {
        let batch_id = format!("rcb_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let mut ids = Vec::new();
        for turn_id in turn_ids {
            let id = format!("rcq_{}", &Uuid::new_v4().simple().to_string()[..12]);
            tx.execute(
                "INSERT INTO reconcile_requests (id, batch_id, turn_id, actor, reason, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
                params![id, batch_id, turn_id, actor, reason, now],
            )
            .map_err(|e| {
                if is_unique_violation(&e) {
                    anyhow::anyhow!("a reconcile request for turn `{turn_id}` is already pending")
                } else {
                    e.into()
                }
            })?;
            ids.push(id);
        }
        tx.commit()?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(r) = self.get_reconcile_request(&id)? {
                out.push(r);
            }
        }
        Ok((batch_id, out))
    }

    pub fn get_reconcile_request(&self, id: &str) -> Result<Option<ReconcileRequest>> {
        self.conn()
            .query_row(
                "SELECT * FROM reconcile_requests WHERE id = ?1",
                params![id],
                row_to_reconcile_request,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_reconcile_requests(&self, batch_id: Option<&str>) -> Result<Vec<ReconcileRequest>> {
        let mut stmt = match batch_id {
            Some(_) => self.conn().prepare(
                "SELECT * FROM reconcile_requests WHERE batch_id = ?1 ORDER BY created_at ASC, rowid ASC",
            )?,
            None => self
                .conn()
                .prepare("SELECT * FROM reconcile_requests ORDER BY created_at ASC, rowid ASC")?,
        };
        let rows = match batch_id {
            Some(b) => stmt
                .query_map(params![b], row_to_reconcile_request)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => stmt
                .query_map([], row_to_reconcile_request)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows)
    }

    /// Pending batch IDs in creation order.
    pub fn pending_reconcile_batches(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT batch_id FROM reconcile_requests WHERE status = 'pending'
             GROUP BY batch_id ORDER BY MIN(created_at) ASC",
        )?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(rows)
    }

    /// Supersede sweep: pending requests whose turn has ended or is no longer held. One guarded
    /// transaction per request (`WHERE status = 'pending'`).
    pub fn supersede_resolved_requests(&mut self, guard: Option<&str>) -> Result<usize> {
        let candidates: Vec<(String, Option<String>, Option<String>)> = {
            let mut stmt = self.conn().prepare(
                "SELECT r.id, t.outcome, t.outcome_cause FROM reconcile_requests r JOIN turn_runs t ON t.id = r.turn_id
                 WHERE r.status = 'pending' AND (t.ended_at IS NOT NULL OR t.reconcile_hold IS NULL)",
            )?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut n = 0;
        for (id, outcome, cause) in candidates {
            let now = now_rfc3339();
            let result = serde_json::json!({
                "resolved_by": "normal reconciliation",
                "outcome": outcome,
                "cause": cause,
            })
            .to_string();
            let tx = self.write_tx()?;
            if !supervisor_guard_tx(&tx, guard)? {
                return Ok(n);
            }
            n += tx.execute(
                "UPDATE reconcile_requests SET status = 'superseded', result = ?2, processed_at = ?3
                 WHERE id = ?1 AND status = 'pending'",
                params![id, result, now],
            )?;
            tx.commit()?;
        }
        Ok(n)
    }

    /// Refuses a whole pending batch: writes only the request rows and one `#escalations` notice
    /// (no @-mentions). Nothing else changes.
    pub fn refuse_reconcile_batch(
        &mut self,
        batch_id: &str,
        result_json: &str,
        notice: &str,
        guard: Option<&str>,
    ) -> Result<usize> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(0);
        }
        let n = tx.execute(
            "UPDATE reconcile_requests SET status = 'refused', result = ?2, processed_at = ?3
             WHERE batch_id = ?1 AND status = 'pending'",
            params![batch_id, result_json, now],
        )?;
        if n > 0 {
            Board::post_message_with_options_tx(
                &tx,
                "escalations",
                None,
                "system",
                notice,
                &[],
                PostOptions {
                    suppress_mentions: true,
                    suppress_director_wake: true,
                    ..PostOptions::default()
                },
                &now,
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Applies one assume-dead request to an unverifiable held turn in one guarded transaction:
    /// request CAS, turn CAS (`interrupted` / `assumed-dead`), completion by owner, hold release,
    /// conditional unblock and audit posts. Either CAS missing rolls back (superseded).
    pub fn apply_assume_dead(
        &mut self,
        request_id: &str,
        unknown_reasons: &[String],
        resume_ctx: Option<ResumeContext>,
        guard: Option<&str>,
    ) -> Result<ApplyResult> {
        let now_at = Utc::now();
        let now = now_at.to_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(ApplyResult::Fenced);
        }
        let Some(req) = tx
            .query_row(
                "SELECT * FROM reconcile_requests WHERE id = ?1",
                params![request_id],
                row_to_reconcile_request,
            )
            .optional()?
        else {
            return Ok(ApplyResult::Superseded);
        };
        let changed = tx.execute(
            "UPDATE reconcile_requests SET status = 'applied', processed_at = ?2,
                 result = ?3
             WHERE id = ?1 AND status = 'pending'",
            params![
                request_id,
                now,
                serde_json::json!({"applied": true, "unknown_reasons": unknown_reasons})
                    .to_string()
            ],
        )?;
        if changed != 1 {
            return Ok(ApplyResult::Superseded);
        }
        let note = serde_json::json!({
            "actor": req.actor,
            "reason": req.reason,
            "request_id": req.id,
            "unknown_reasons": unknown_reasons,
        })
        .to_string();
        // Wall-clock from launch to this reconciliation (includes any supervisor downtime).
        let duration_ms = tx
            .query_row(
                "SELECT started_at FROM turn_runs WHERE id = ?1",
                params![req.turn_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|started| crate::duration_fmt::wall_clock_ms(&started, now_at))
            .unwrap_or(0);
        let cause = if terminating_turn(&tx, &req.turn_id)? {
            OutcomeCause::Terminated
        } else {
            OutcomeCause::AssumedDead
        };
        let changed = tx.execute(
            "UPDATE turn_runs SET ended_at = ?2, outcome = 'interrupted', outcome_cause = ?5,
                 exit_code = -1, duration_ms = ?4, reconcile_note = ?3, reconcile_hold = NULL
             WHERE id = ?1 AND ended_at IS NULL AND reconcile_hold IS NOT NULL",
            params![req.turn_id, now, note, duration_ms, cause.as_str()],
        )?;
        if changed != 1 {
            // Dropping `tx` rolls back the request CAS too.
            return Ok(ApplyResult::Superseded);
        }
        let plan = CompletionPlan::from_board(&tx, &req.turn_id)?;
        let input = CompletionInput {
            coordinator_failure: None,
            turn_id: req.turn_id.clone(),
            classified: Classified::new(TurnOutcome::Interrupted, Some(cause), Some(-1)),
            duration_ms,
            transcript_path: None,
            usage: None,
            tail_excerpt: String::new(),
            primary_tail_excerpt: String::new(),
            error: None,
            supervisor_holder: guard.map(str::to_string),
            resume_ctx,
            note: None,
        };
        let summary = apply_completion_tx(&tx, &plan, &input, &now)?;
        let audit = format!(
            "`{}` reconciled held orphaned turn `{}` (`{}`) as assumed-dead: {}. Its holds were released; it will not be auto-resumed.",
            req.actor, req.turn_id, plan.turn.actor, req.reason
        );
        let channels: Vec<String> =
            match (plan.build_slug.as_deref(), plan.build_channel.as_deref()) {
                (Some(_), Some(ch)) => vec![ch.to_string(), "escalations".to_string()],
                (Some(_), None) => vec!["escalations".to_string()],
                (None, _) => vec!["escalations".to_string(), "general".to_string()],
            };
        for ch in channels {
            Board::post_message_with_options_tx(
                &tx,
                &ch,
                None,
                "system",
                &audit,
                &[],
                PostOptions {
                    suppress_lead_wake: true,
                    suppress_director_wake: plan.build_slug.is_none(),
                    suppress_mentions: true,
                    ..PostOptions::default()
                },
                &now,
            )?;
        }
        tx.commit()?;
        Ok(ApplyResult::Applied(summary))
    }
}

/// Resolve ownership and check finalization in the same write as the wake.
fn notify_specialist_done_tx(
    tx: &Transaction<'_>,
    job: &SpecialistJob,
    channel: Option<&str>,
    message: Option<i64>,
    now: &str,
) -> Result<bool> {
    Ok(tx.execute(
        "INSERT INTO wakes (target, reason, channel_id, message_id, status, created_at,specialist_job_id)
         SELECT lead_instance_id, 'specialist_done', ?2, ?3, 'pending', ?4,?5 FROM builds
         WHERE id=?1 AND status NOT IN ('merged','aborted')",
        params![job.build_id, channel, message, now,job.id],
    )? == 1)
}

impl Board {
    pub(crate) fn abandon_job(
        &mut self,
        job: &SpecialistJob,
        error: &str,
        guard: Option<&str>,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        let now = now_rfc3339();
        if !supervisor_guard_tx(&tx,guard)? || tx.execute("UPDATE specialist_jobs SET status='failed',exit_code=-1,result_summary=?,ended_at=? WHERE id=? AND status='queued' AND instance_id=? AND build_id=? AND change_id IS ?",params![error,now,job.id,job.instance_id,job.build_id,job.change_id])?!=1{return Ok(())}
        let ch = channel_for_build_conn(&tx, &job.build_id)?;
        let msg = ch
            .as_deref()
            .map(|ch| {
                Self::post_message_with_options_tx(
                    &tx,
                    ch,
                    job.thread_id,
                    "system",
                    &format!(
                        "Specialist `{}` ({}) failed to launch: {error}",
                        job.role, job.id
                    ),
                    &[],
                    PostOptions {
                        suppress_lead_wake: true,
                        suppress_mentions: true,
                        ..Default::default()
                    },
                    &now,
                )
            })
            .transpose()?;
        notify_specialist_done_tx(&tx, job, ch.as_deref(), msg, &now)?;
        tx.commit()?;
        Ok(())
    }
}
