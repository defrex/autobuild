//! Durable build finalization (T-63, `docs/design/forge.md` §5): one atomic commit that marks a
//! build `merged` and records every owed post-commit effect in a `build_finalizations` journal
//! row, plus the claim, fencing and compare-and-set primitives the resumable executor
//! (`crate::finalize`) uses to run those effects exactly once.

use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::{Context, Result, bail};
use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use super::forge::Guarded;
use super::lifecycle::supervisor_guard_tx;
use super::queries::{row_to_build, row_to_ticket, row_to_turn_run};
use super::{Board, Build, Ticket, TurnRun, now_rfc3339};
use crate::config::TicketsConfig;
use crate::tickets::intake::is_ticket_ready_eligible_fields;

/// Default TTL of the per-run `finalize:<slug>` executor claim.
pub const FINALIZE_CLAIM_TTL_SECS: i64 = 120;
static CLAIM_TTL_OVERRIDE: AtomicI64 = AtomicI64::new(0);

/// Overrides the executor claim TTL in this process (`0` restores the default).
#[doc(hidden)]
pub fn set_finalize_claim_ttl_for_tests(secs: i64) {
    CLAIM_TTL_OVERRIDE.store(secs.max(0), Ordering::SeqCst);
}

/// The executor claim TTL: the in-process test override, then (debug builds only)
/// `AB_TEST_FINALIZE_CLAIM_TTL_SECS`, then [`FINALIZE_CLAIM_TTL_SECS`].
pub fn finalize_claim_ttl() -> i64 {
    let o = CLAIM_TTL_OVERRIDE.load(Ordering::SeqCst);
    if o > 0 {
        return o;
    }
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var("AB_TEST_FINALIZE_CLAIM_TTL_SECS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
    {
        return v;
    }
    FINALIZE_CLAIM_TTL_SECS
}

pub fn finalize_claim_resource(slug: &str) -> String {
    format!("finalize:{slug}")
}

// --- Step states -------------------------------------------------------------------------------

pub const STEP_PENDING: &str = "pending";
pub const STEP_DONE: &str = "done";
pub const STEP_FAILED: &str = "failed";
pub const STEP_NOT_APPLICABLE: &str = "not_applicable";
/// `notices_state` after the main notice was posted while cleanup was still deferred.
pub const NOTICES_DEFERRED_POSTED: &str = "deferred_posted";

pub fn step_terminal(state: &str) -> bool {
    matches!(state, STEP_DONE | STEP_FAILED | STEP_NOT_APPLICABLE)
}

/// The resumable post-commit effects, in executor order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FinalizeStep {
    Cleanup,
    Ticket,
    Refresh,
    Parent,
    Intake,
    Notices,
}

impl FinalizeStep {
    pub const ALL: [FinalizeStep; 6] = [
        Self::Cleanup,
        Self::Ticket,
        Self::Refresh,
        Self::Parent,
        Self::Intake,
        Self::Notices,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cleanup => "cleanup",
            Self::Ticket => "ticket",
            Self::Refresh => "refresh",
            Self::Parent => "parent",
            Self::Intake => "intake",
            Self::Notices => "notices",
        }
    }

    fn column(self) -> &'static str {
        match self {
            Self::Cleanup => "cleanup_state",
            Self::Ticket => "ticket_state",
            Self::Refresh => "refresh_state",
            Self::Parent => "parent_state",
            Self::Intake => "intake_state",
            Self::Notices => "notices_state",
        }
    }
}

// --- Journal inputs ----------------------------------------------------------------------------

/// How the merged SHA recorded for a landing was obtained (forge.md §5, A5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShaKind {
    LocalMergeCommit,
    ForgeMergeCommit,
    PrHeadFallback,
    BuildHeadFallback,
    Forced,
}

impl ShaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalMergeCommit => "local_merge_commit",
            Self::ForgeMergeCommit => "forge_merge_commit",
            Self::PrHeadFallback => "pr_head_fallback",
            Self::BuildHeadFallback => "build_head_fallback",
            Self::Forced => "forced",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "local_merge_commit" => Self::LocalMergeCommit,
            "forge_merge_commit" => Self::ForgeMergeCommit,
            "pr_head_fallback" => Self::PrHeadFallback,
            "build_head_fallback" => Self::BuildHeadFallback,
            "forced" => Self::Forced,
            _ => return None,
        })
    }

    /// Whether the SHA is the landing commit itself (and may overwrite `changes.head_sha`).
    pub fn is_landing_commit(self) -> bool {
        matches!(self, Self::LocalMergeCommit | Self::ForgeMergeCommit)
    }
}

/// Where a finalization came from (`build_finalizations.source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalizeSource {
    /// `ab merge approve` landed the branch locally.
    LocalMerge,
    /// `ab merge approve` landed the PR through the forge adapter (`pr.merge` → merged).
    ForgeMerge,
    /// The Supervisor observed `event.pr_merged`.
    ForgeEvent,
    /// `ab merge complete` (offline recovery after an upstream landing).
    MergeComplete,
}

impl FinalizeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalMerge => "local_merge",
            Self::ForgeMerge => "forge_merge",
            Self::ForgeEvent => "forge_event",
            Self::MergeComplete => "merge_complete",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "local_merge" => Self::LocalMerge,
            "forge_merge" => Self::ForgeMerge,
            "forge_event" => Self::ForgeEvent,
            "merge_complete" => Self::MergeComplete,
            _ => return None,
        })
    }

    /// The landing happened on the remote (the local target branch may be stale).
    pub fn is_remote(self) -> bool {
        !matches!(self, Self::LocalMerge)
    }
}

/// `--allow-active-children` override recorded with the approval.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowActiveChildren {
    pub actor: String,
    pub remaining: Vec<String>,
}

/// Durable approval facts notices and resumed CLI responses render from (R3-1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalContext {
    pub receipt_id: Option<String>,
    pub waived_reason: Option<String>,
    pub waived_by: Option<String>,
    pub allow_active_children: Option<AllowActiveChildren>,
}

/// Inputs to [`Board::commit_build_finalization`].
#[derive(Debug, Clone)]
pub struct FinalizeCommit {
    pub build_id: String,
    pub source: FinalizeSource,
    pub actor: String,
    pub summary: String,
    pub merged_sha: Option<String>,
    pub sha_kind: ShaKind,
    /// Source revision, independent of the landing commit.
    pub approved_sha: Option<String>,
    /// The landing went through a PR: the only case that sets `pr_state = 'merged'` (even
    /// without linkage). A local landing keeps the cached forge state; the journal's
    /// `source = local_merge` is the authoritative record that the PR was not merged.
    pub pr_backed: bool,
    pub pr_number: Option<i64>,
    pub merged_by: Option<String>,
    /// The build's ticket is adapter-backed (the ticket step transitions it upstream).
    pub ticket_external: bool,
    /// `[forge].provider != "local"`: a remote landing owes a local target refresh.
    pub refresh_eligible: bool,
    pub approval: ApprovalContext,
}

impl FinalizeCommit {
    /// A local merge commit approved by `actor` (the pre-T-63 `mark_build_merged` shape).
    pub fn local_merge(build_id: &str, actor: &str, merged_sha: &str) -> Self {
        Self {
            build_id: build_id.to_string(),
            source: FinalizeSource::LocalMerge,
            actor: actor.to_string(),
            summary: "Merged into target branch".to_string(),
            merged_sha: Some(merged_sha.to_string()),
            sha_kind: ShaKind::LocalMergeCommit,
            approved_sha: Some(merged_sha.to_string()),
            pr_backed: false,
            pr_number: None,
            merged_by: None,
            ticket_external: false,
            refresh_eligible: false,
            approval: ApprovalContext::default(),
        }
    }
}

// --- Journal row -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuildFinalization {
    #[serde(skip)]
    pub change_id: String,
    #[serde(skip)]
    pub parent_change_id: Option<String>,
    pub build_id: String,
    pub source: String,
    pub actor: String,
    pub merged_sha: Option<String>,
    pub sha_kind: String,
    pub pr_number: Option<i64>,
    pub merged_by: Option<String>,
    pub target_branch: String,
    pub parent_build_id: Option<String>,
    pub created_at: String,
    pub approval: ApprovalContext,
    pub owed_intake: Vec<String>,
    pub cleanup_state: String,
    pub cleanup_result: Option<String>,
    pub ticket_state: String,
    pub ticket_attempts: i64,
    pub refresh_state: String,
    pub parent_state: String,
    pub parent_result: Option<String>,
    pub intake_state: String,
    pub notices_state: String,
    pub next_attempt_at: Option<String>,
    pub last_error: Option<String>,
    pub completed_at: Option<String>,
}

impl BuildFinalization {
    pub fn is_complete(&self) -> bool {
        self.completed_at.is_some()
    }

    pub fn state(&self, step: FinalizeStep) -> &str {
        match step {
            FinalizeStep::Cleanup => &self.cleanup_state,
            FinalizeStep::Ticket => &self.ticket_state,
            FinalizeStep::Refresh => &self.refresh_state,
            FinalizeStep::Parent => &self.parent_state,
            FinalizeStep::Intake => &self.intake_state,
            FinalizeStep::Notices => &self.notices_state,
        }
    }

    pub fn step_terminal(&self, step: FinalizeStep) -> bool {
        step_terminal(self.state(step))
    }

    /// Steps 2–5 (ticket, refresh, parent, intake) are terminal: notices may post.
    pub fn effects_settled(&self) -> bool {
        [
            FinalizeStep::Ticket,
            FinalizeStep::Refresh,
            FinalizeStep::Parent,
            FinalizeStep::Intake,
        ]
        .into_iter()
        .all(|s| self.step_terminal(s))
    }

    pub fn source_kind(&self) -> Option<FinalizeSource> {
        FinalizeSource::parse(&self.source)
    }

    pub fn sha_kind_parsed(&self) -> Option<ShaKind> {
        ShaKind::parse(&self.sha_kind)
    }
}

fn row_to_finalization(row: &Row<'_>) -> rusqlite::Result<BuildFinalization> {
    let approval_json: String = row.get("approval_context_json")?;
    let owed_json: String = row.get("owed_intake_json")?;
    Ok(BuildFinalization {
        change_id: row.get("change_id")?,
        parent_change_id: row.get("parent_change_id")?,
        build_id: row.get("build_id")?,
        source: row.get("source")?,
        actor: row.get("actor")?,
        merged_sha: row.get("merged_sha")?,
        sha_kind: row.get("sha_kind")?,
        pr_number: row.get("pr_number")?,
        merged_by: row.get("merged_by")?,
        target_branch: row.get("target_branch")?,
        parent_build_id: row.get("parent_build_id")?,
        created_at: row.get("created_at")?,
        approval: serde_json::from_str(&approval_json).unwrap_or_default(),
        owed_intake: serde_json::from_str(&owed_json).unwrap_or_default(),
        cleanup_state: row.get("cleanup_state")?,
        cleanup_result: row.get("cleanup_result")?,
        ticket_state: row.get("ticket_state")?,
        ticket_attempts: row.get("ticket_attempts")?,
        refresh_state: row.get("refresh_state")?,
        parent_state: row.get("parent_state")?,
        parent_result: row.get("parent_result")?,
        intake_state: row.get("intake_state")?,
        notices_state: row.get("notices_state")?,
        next_attempt_at: row.get("next_attempt_at")?,
        last_error: row.get("last_error")?,
        completed_at: row.get("completed_at")?,
    })
}

// --- Commit ------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum CommitOutcome {
    /// This call marked the build merged and inserted the journal.
    Committed {
        build: Build,
        journal: BuildFinalization,
        newly_unblocked: Vec<Ticket>,
    },
    /// The build was already merged; nothing was written. `journal` is `None` for a build that
    /// merged before T-63 (or through a path that predates the journal).
    AlreadyMerged {
        build: Build,
        journal: Option<BuildFinalization>,
    },
}

// --- Executor claim ----------------------------------------------------------------------------

/// A per-run `finalize:<slug>` executor claim (R3-3: the token is unique to one executor run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeClaim {
    pub slug: String,
    pub token: String,
}

impl FinalizeClaim {
    pub fn resource(&self) -> String {
        finalize_claim_resource(&self.slug)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    Acquired,
    /// A different unexpired executor holds the claim.
    HeldBy(String),
}

/// Result of a guarded, claim-checked executor transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepTx<T> {
    Done(T),
    /// The supervisor lease no longer belongs to the caller's guard holder.
    Fenced,
    /// The executor's `finalize:<slug>` claim expired or was taken over.
    ClaimLost,
}

fn expiry_after(secs: i64) -> String {
    (Utc::now() + ChronoDuration::seconds(secs)).to_rfc3339()
}

/// Re-verifies and renews `claim` inside `tx`. `false` ⇒ the claim is lost.
pub(crate) fn renew_claim_tx(
    tx: &Transaction<'_>,
    claim: &FinalizeClaim,
    now: &str,
) -> Result<bool> {
    let n = tx.execute(
        "UPDATE leases SET expires_at = ?3
         WHERE resource = ?1 AND holder = ?2 AND expires_at > ?4",
        params![
            claim.resource(),
            claim.token,
            expiry_after(finalize_claim_ttl()),
            now
        ],
    )?;
    Ok(n == 1)
}

/// What the cleanup gate needs to decide whether the worktree may be removed.
pub(crate) fn open_turns_for_build_tx(
    conn: &rusqlite::Connection,
    build_id: &str,
) -> Result<Vec<TurnRun>> {
    let mut stmt = conn.prepare(
        "SELECT * FROM turn_runs WHERE build_id = ?1 AND ended_at IS NULL
         ORDER BY started_at ASC, rowid ASC",
    )?;
    let rows = stmt
        .query_map(params![build_id], row_to_turn_run)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Back-out result of [`Board::release_unlaunched_lead_wakes`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReleasedWakes {
    pub requeued: usize,
    pub retired: usize,
}

/// A ticket-step failure to record.
#[derive(Debug, Clone)]
pub struct TicketFailure<'a> {
    pub error: &'a str,
    pub max_attempts: i64,
    /// Base backoff; attempt `n` (1-based) waits `base·2^(n-1)`.
    pub backoff_base_secs: i64,
    /// `#merges` warning posted (by `system`) in the same tx when the step becomes `failed`.
    pub final_warning: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketFailureOutcome {
    WillRetry { attempts: i64 },
    Failed { attempts: i64 },
}

/// One message posted by an executor step in the same tx as its CAS.
#[derive(Debug, Clone)]
pub struct StepPost {
    pub channel: String,
    pub author: String,
    pub body: String,
    pub attachments: Vec<super::Attachment>,
    pub options: super::PostOptions<'static>,
}

impl Board {
    /// The atomic finalization commit (forge.md §5.1). Exactly one caller wins the
    /// `status NOT IN ('merged','aborted')` CAS; everyone else gets `AlreadyMerged` and writes
    /// nothing.
    pub fn commit_build_finalization(
        &mut self,
        guard: Option<&str>,
        commit: &FinalizeCommit,
    ) -> Result<Guarded<CommitOutcome>> {
        self.commit_change(guard, commit, None)
    }
    pub(crate) fn commit_change(
        &mut self,
        guard: Option<&str>,
        commit: &FinalizeCommit,
        selected: Option<&super::Change>,
    ) -> Result<Guarded<CommitOutcome>> {
        let tx = self.write_tx()?;
        // Stamped under the write lock so `created_at` orders after every launch that
        // committed first (a pre-lock stamp can predate a launch that won the lock race).
        let now = now_rfc3339();
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let build = tx
            .query_row(
                "SELECT * FROM build_compat WHERE id = ?1 OR slug = ?1",
                params![commit.build_id],
                row_to_build,
            )
            .optional()?
            .with_context(|| format!("build not found: {}", commit.build_id))?;
        super::coordination::no_pending(&tx, &build.id)?;
        let change = match selected {
            Some(c) => super::changes::by_id(&tx, &c.id)?,
            None => super::require_single_change_tx(&tx, &build.id)?,
        };
        anyhow::ensure!(
            change.build_id == build.id && change.landing_state != "aborted",
            "foreign or aborted change"
        );
        if change.landing_state == "merged" {
            return Ok(Guarded::Done(CommitOutcome::AlreadyMerged {
                build: change.project(build),
                journal: Self::journal_for(&tx, &change.id)?,
            }));
        }
        if let Some(c) = selected {
            let external = matches!(
                commit.source,
                FinalizeSource::MergeComplete | FinalizeSource::ForgeEvent
            );
            // A watch may invalidate a queue while reporting a newer external landing.
            anyhow::ensure!(
                c.same_binding(&change)
                    && (c.landing_state == change.landing_state
                        || (external
                            && c.landing_state == "queued"
                            && change.landing_state == "active")),
                "change binding or landing state changed"
            );
            if commit.pr_backed {
                let identity = |row: &super::Change| super::forge::PrIdentity {
                    number: row.pr_number,
                    url: row.pr_url.clone(),
                };
                let requested = identity(c);
                let current = identity(&change);
                // Legacy branch discovery can have no link at either snapshot.
                anyhow::ensure!(
                    (requested == current || requested.still_names(&current))
                        && !matches!((commit.pr_number, current.number), (Some(a), Some(b)) if a != b)
                        && (external
                            || c.pr_head_sha == change.pr_head_sha
                            || change.pr_head_sha == commit.approved_sha),
                    "change or PR binding changed"
                );
            }
            change.check_destination(&tx, external)?;
        }
        let terminal = build.completion_mode == "automatic" && build.change_count == 1;
        match build.status.as_str() {
            "aborted" => bail!("cannot merge `{}`: build is aborted", build.slug),
            "merged" => {
                let journal = Self::get_build_finalization_conn(&tx, &build.id)?;
                return Ok(Guarded::Done(CommitOutcome::AlreadyMerged {
                    build,
                    journal,
                }));
            }
            _ => {}
        }

        let direct = commit.approval != ApprovalContext::default();
        // A completion can learn the number before the first PR observation.
        // Only a URL-only link permits this, and a recognizable URL must agree.
        let number_matches = match (change.pr_number, commit.pr_number) {
            (None, Some(n)) => change.pr_url.as_deref().is_some_and(|url| {
                crate::forge::parse_pr_number(url).is_none_or(|linked| linked == n)
            }),
            (stored, supplied) => stored == supplied,
        };
        let queued = if !direct
            && commit.pr_backed
            && commit.sha_kind != ShaKind::Forced
            && commit.approved_sha.is_some()
            && commit.approved_sha == change.merge_approved_sha
            && number_matches
        {
            super::forge::queued_for_change(&tx, &change)?
        } else {
            None
        };
        // A signed legacy queue can preserve a waiver without a recorded tree.
        let authorized = direct || queued.is_some();
        let (approval, tree, actor, at) = if let Some(a) = queued {
            (
                a,
                super::evidence::check(&tx, "queue", &change.id)?,
                change.merge_approved_by.as_deref(),
                change.merge_approved_at.as_deref(),
            )
        } else if direct {
            let tree = change.check_approval(
                &tx,
                &commit.approval,
                &commit.actor,
                commit.approved_sha.as_deref(),
            )?;
            (
                commit.approval.clone(),
                Some(tree),
                Some(commit.actor.as_str()),
                Some(now.as_str()),
            )
        } else {
            // Preserve the external landing actor for display, without approval authority.
            (
                ApprovalContext::default(),
                None,
                commit
                    .actor
                    .starts_with("forge:")
                    .then_some(commit.actor.as_str()),
                None,
            )
        };
        let approved = commit.approved_sha.as_deref().filter(|_| authorized);
        if terminal {
            Self::drain_build_work_tx(
                &tx,
                &build.id,
                &build.slug,
                "cancelled: build merged",
                &now,
            )?;
        }

        let known_merged_sha = commit
            .sha_kind
            .is_landing_commit()
            .then_some(commit.merged_sha.as_deref())
            .flatten();
        tx.execute(
            "UPDATE changes SET landing_state='merged',head_sha=coalesce(?,head_sha),
          merge_approved_by=?,merge_approved_sha=?,merge_approved_at=?,merge_approval_json=NULL,
          pr_state=CASE WHEN ? THEN 'merged' ELSE pr_state END,
          pr_number=coalesce(pr_number,?),pr_head_sha=CASE WHEN ? THEN coalesce(?,pr_head_sha) ELSE pr_head_sha END
          WHERE id=? AND landing_state IN ('active','queued')",
            params![
                known_merged_sha,
                actor,
                approved,
                at,
                commit.pr_backed,commit.pr_number,commit.pr_backed,commit.approved_sha,
                change.id
            ],
        )?;
        tx.execute(
            "DELETE FROM evidence WHERE kind='queue' AND subject=?",
            [&change.id],
        )?;
        let mut newly_unblocked = Vec::new();
        if terminal {
            let changed=tx.execute("UPDATE builds SET status='merged',stage='merged',summary=?,blocked_reason=NULL,updated_at=?
        WHERE id=? AND status NOT IN ('merged','aborted')",params![commit.summary,now,build.id])?;
            if changed != 1 {
                bail!("build `{}` changed during finalization commit", build.slug);
            }

            // Board-only effects, atomic with the commit (moved verbatim from the pre-T-63 path).

            if let Some(tid) = build.ticket_id.as_deref() {
                newly_unblocked = super::terminal::finish_ticket(&tx, &build, tid, &now)?;
            }
            // Only the compatibility API owns the historical un-tokenized lease.
            if selected.is_none() {
                tx.execute(
                    "DELETE FROM leases WHERE resource = ?1 AND holder = ?2",
                    params![
                        format!("merge:{}", change.target_branch),
                        format!("merge:{}", build.slug)
                    ],
                )?;
            }
        }
        let parent: Option<(String, bool)> = tx
            .query_row(
                "SELECT b.id, b.status NOT IN ('merged','aborted') AND c.landing_state IN ('active','queued')
                 FROM changes c JOIN builds b ON b.id=c.build_id
                 WHERE c.id=? AND c.repository_id=? AND c.branch=?",
                params![
                    change.integration_change_id,
                    change.repository_id,
                    change.target_branch
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let parent_build_id = parent.as_ref().map(|(id, _)| id);
        let parent_active = matches!(parent, Some((_, true)));
        if let Some((parent, true)) = &parent {
            super::coordination::no_pending(&tx, parent)?;
        }
        let ticket_state = if tx
            .prepare("SELECT 1 FROM tickets WHERE id=? AND source!='local'")?
            .exists([&build.ticket_id])?
        {
            STEP_PENDING
        } else {
            STEP_NOT_APPLICABLE
        };
        let refresh_state =
            if commit.source.is_remote() && commit.refresh_eligible && parent_build_id.is_none() {
                STEP_PENDING
            } else {
                STEP_NOT_APPLICABLE
            };
        let parent_state = if parent_active {
            STEP_PENDING
        } else {
            STEP_NOT_APPLICABLE
        };
        let owed: Vec<&str> = newly_unblocked.iter().map(|t| t.id.as_str()).collect();
        let intake_state = if owed.is_empty() {
            STEP_NOT_APPLICABLE
        } else {
            STEP_PENDING
        };
        tx.execute(
            "INSERT INTO build_finalizations (
                build_id, source, actor, merged_sha, sha_kind, pr_number, merged_by,
                target_branch, parent_build_id, created_at, approval_context_json,
                owed_intake_json, cleanup_state, ticket_state, refresh_state, parent_state,
                intake_state, notices_state,change_id,parent_change_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'pending', ?13, ?14, ?15,
                     ?16, 'pending',?17,?18)",
            params![
                build.id,
                commit.source.as_str(),
                commit.actor,
                commit.merged_sha,
                commit.sha_kind.as_str(),
                commit.pr_number,
                commit.merged_by,
                change.target_branch,
                parent_build_id,
                now,
                if authorized {
                    serde_json::to_string(&approval)?
                } else {
                    "{}".to_owned()
                },
                serde_json::to_string(&owed)?,
                ticket_state,
                refresh_state,
                parent_state,
                intake_state,
                change.id,
                change.integration_change_id
            ],
        )?;
        super::evidence::seal(&tx, "journal", &change.id, tree.as_deref())?;
        if !terminal {
            tx.execute(
                "UPDATE build_finalizations SET cleanup_state='not_applicable',cleanup_result=?,
                 ticket_state='not_applicable',refresh_state='not_applicable',parent_state=?,
                 intake_state='not_applicable',notices_state='done',completed_at=? WHERE change_id=?",
                params![(!change.owns_worktree).then_some("external"),
                        if parent_active {STEP_DONE}else{STEP_NOT_APPLICABLE},now,change.id])?;
            let body = format!(
                "Landed {}/{} into {} at {}. Build remains open.{}",
                build.slug,
                crate::forge::ForgeText(&change.name),
                crate::forge::ForgeText(&change.target_branch),
                crate::forge::ForgeText(commit.merged_sha.as_deref().unwrap_or("unknown")),
                crate::forge::neutralize_mentions(&crate::finalize::approval_notes(&approval))
            );
            let quiet = super::PostOptions {
                build_id: Some(&build.id),
                suppress_mentions: true,
                suppress_lead_wake: true,
                suppress_director_wake: true,
                ..Default::default()
            };
            for channel in [
                Some("merges".to_owned()),
                super::queries::channel_for_build_conn(&tx, &build.id)?,
            ]
            .into_iter()
            .flatten()
            {
                Self::post_message_with_options_tx(
                    &tx,
                    &channel,
                    None,
                    &commit.actor,
                    &body,
                    &[],
                    quiet,
                    &now,
                )?;
            }
            if let (Some((parent, true)), Some(id)) = (&parent, &change.integration_change_id) {
                let head = if commit.source.is_remote() {
                    None
                } else {
                    known_merged_sha
                };
                let update = Self::record_integration_child_merged_tx(&tx, id, head, &now)?;
                let result = crate::finalize::ParentResult {
                    slug: update.parent.slug.clone(),
                    verify_invalidated: update.verify_invalidated,
                    ..Default::default()
                };
                tx.execute(
                    "UPDATE build_finalizations SET parent_result=? WHERE change_id=?",
                    params![serde_json::to_string(&result)?, change.id],
                )?;
                if let Some(ch) = super::queries::channel_for_build_conn(&tx, parent)? {
                    let instruction = if head.is_none() {
                        "Run git pull --ff-only before verifying."
                    } else {
                        ""
                    };
                    let name =
                        crate::forge::neutralize_mentions(&super::changes::by_id(&tx, id)?.name);
                    let notice = format!(
                        "@lead:{} {body} {instruction} Re-verify --change {name}. Remaining children: {}",
                        update.parent.slug,
                        crate::forge::neutralize_mentions(&update.active_children.join(", "))
                    );
                    Self::post_message_with_options_tx(
                        &tx,
                        &ch,
                        None,
                        "system",
                        &notice,
                        &[],
                        super::PostOptions {
                            build_id: Some(parent),
                            ..Default::default()
                        },
                        &now,
                    )?;
                }
            }
        }
        let journal = Self::journal_for(&tx, &change.id)?
            .context("finalization journal missing after insert")?;
        let build = tx.query_row(
            "SELECT * FROM build_compat WHERE id = ?1",
            params![build.id],
            row_to_build,
        )?;
        let build = super::changes::by_id(&tx, &change.id)?.project(build);
        tx.commit()?;
        Ok(Guarded::Done(CommitOutcome::Committed {
            build,
            journal,
            newly_unblocked,
        }))
    }

    pub(crate) fn journal_for(
        db: &rusqlite::Connection,
        id: &str,
    ) -> Result<Option<BuildFinalization>> {
        let row = db
            .query_row(
                "SELECT * FROM build_finalizations WHERE change_id=?",
                [id],
                row_to_finalization,
            )
            .optional()?;
        if let Some(j) = &row {
            Self::validate_journal(db, j)?;
        }
        Ok(row)
    }
    fn get_build_finalization_conn(
        conn: &rusqlite::Connection,
        build_id: &str,
    ) -> Result<Option<BuildFinalization>> {
        let mut stmt = conn.prepare(
            "SELECT * FROM build_finalizations
             WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1)",
        )?;
        let mut rows = stmt.query([build_id])?;
        let result = rows.next()?.map(row_to_finalization).transpose()?;
        if let Some(row) = &result {
            Self::validate_journal(conn, row)?;
        }
        Ok(result)
    }
    fn validate_journal(conn: &rusqlite::Connection, row: &BuildFinalization) -> Result<()> {
        super::evidence::check(conn, "journal", &row.change_id)?;
        if let Some(id) = row.approval.receipt_id.as_deref() {
            super::evidence::check(conn, "receipt", id)?;
        }
        Ok(())
    }

    pub fn get_build_finalization(&self, build_id: &str) -> Result<Option<BuildFinalization>> {
        Self::get_build_finalization_conn(self.conn(), build_id)
    }

    /// Incomplete journal rows. `due_only` skips rows whose `next_attempt_at` is in the future.
    pub fn list_incomplete_finalizations(&self, due_only: bool) -> Result<Vec<BuildFinalization>> {
        let now = now_rfc3339();
        let tx = self.conn().unchecked_transaction()?;
        let mut stmt = tx.prepare(
            "SELECT * FROM build_finalizations
             WHERE completed_at IS NULL
               AND (?1 = 0 OR next_attempt_at IS NULL OR next_attempt_at <= ?2)
             ORDER BY created_at ASC, build_id ASC",
        )?;
        let rows = stmt
            .query_map(params![due_only, now], row_to_finalization)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for row in &rows {
            Self::validate_journal(self.conn(), row)?;
        }
        Ok(rows)
    }

    /// Acquires the per-run executor claim (guarded). A same-token renew succeeds; any other
    /// unexpired holder wins.
    pub fn acquire_finalize_claim(
        &mut self,
        guard: Option<&str>,
        claim: &FinalizeClaim,
    ) -> Result<Guarded<ClaimOutcome>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let got = super::lifecycle::acquire_lease_tx(
            &tx,
            &claim.resource(),
            &claim.token,
            finalize_claim_ttl(),
        )?;
        let out = if got {
            ClaimOutcome::Acquired
        } else {
            let holder: String = tx.query_row(
                "SELECT holder FROM leases WHERE resource = ?1",
                params![claim.resource()],
                |r| r.get(0),
            )?;
            ClaimOutcome::HeldBy(holder)
        };
        tx.commit()?;
        Ok(Guarded::Done(out))
    }

    /// Releases the claim if (and only if) `claim.token` still holds it.
    pub fn release_finalize_claim(&mut self, claim: &FinalizeClaim) -> Result<()> {
        self.release_lease(&claim.resource(), Some(&claim.token))
    }

    /// Runs `f` inside one `BEGIN IMMEDIATE` that first verifies the supervisor guard and
    /// re-verifies (and renews) the executor claim. Any refusal rolls back with nothing written.
    pub fn finalize_step_tx<T>(
        &mut self,
        guard: Option<&str>,
        claim: &FinalizeClaim,
        f: impl FnOnce(&Transaction<'_>, &str) -> Result<T>,
    ) -> Result<StepTx<T>> {
        let tx = self.write_tx()?;
        // Stamped under the write lock: claim/lease expiry must be judged against the time the
        // fence actually runs, not a pre-lock time that a long lock wait made stale.
        let now = now_rfc3339();
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(StepTx::Fenced);
        }
        if !renew_claim_tx(&tx, claim, &now)? {
            return Ok(StepTx::ClaimLost);
        }
        let out = f(&tx, &now)?;
        tx.commit()?;
        Ok(StepTx::Done(out))
    }

    /// The guarded authorization immediately before destructive cleanup Git (B3): re-checks the
    /// holder, renews the claim, and returns the build's open `turn_runs` rows (cleanup may run
    /// only when this is empty).
    pub fn authorize_destructive_step(
        &mut self,
        guard: Option<&str>,
        claim: &FinalizeClaim,
        build_id: &str,
    ) -> Result<StepTx<Vec<TurnRun>>> {
        self.finalize_step_tx(guard, claim, |tx, _| open_turns_for_build_tx(tx, build_id))
    }

    /// Open (`ended_at IS NULL`) turn rows of a build.
    pub fn open_turns_for_build(&self, build_id: &str) -> Result<Vec<TurnRun>> {
        open_turns_for_build_tx(self.conn(), build_id)
    }

    /// Lead back-out after a claimed wake set was not launched (R3-2): in one transaction,
    /// retires `running` unstamped wakes of a finished build (else requeues them) and releases
    /// the holder-checked `turn:lead:<slug>` lease.
    pub fn release_unlaunched_lead_wakes(
        &mut self,
        wake_ids: &[i64],
        build_id: &str,
        lease_key: &str,
        lease_holder: &str,
    ) -> Result<ReleasedWakes> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM builds WHERE id = ?1",
                params![build_id],
                |r| r.get(0),
            )
            .optional()?;
        let finished = status
            .as_deref()
            .is_none_or(|s| matches!(s, "merged" | "aborted"));
        let mut out = ReleasedWakes::default();
        for id in wake_ids {
            let n = if finished {
                tx.execute(
                    "UPDATE wakes SET status = 'done', processed_at = ?2
                     WHERE id = ?1 AND status = 'running' AND claimed_by_turn_id IS NULL",
                    params![id, now],
                )?
            } else {
                tx.execute(
                    "UPDATE wakes SET status = 'pending', claimed_by_turn_id = NULL
                     WHERE id = ?1 AND status = 'running' AND claimed_by_turn_id IS NULL",
                    params![id],
                )?
            };
            if finished {
                out.retired += n;
            } else {
                out.requeued += n;
            }
        }
        Self::release_lease_tx(&tx, lease_key, Some(lease_holder))?;
        tx.commit()?;
        Ok(out)
    }

    /// Test helper: expires a lease immediately (a crashed executor's claim, a dead holder).
    #[doc(hidden)]
    pub fn expire_lease_for_tests(&mut self, resource: &str) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = tx.execute(
            "UPDATE leases SET expires_at = '1970-01-01T00:00:00+00:00' WHERE resource = ?1",
            params![resource],
        )?;
        tx.commit()?;
        Ok(n)
    }
}

// --- Step CAS helpers (run inside `finalize_step_tx`) -------------------------------------------

/// CAS `step` from `from` to `to`. Returns whether the row changed.
pub(crate) fn cas_step_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    step: FinalizeStep,
    from: &str,
    to: &str,
) -> Result<bool> {
    let sql = format!(
        "UPDATE build_finalizations SET {col} = ?3 WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1) AND {col} = ?2",
        col = step.column()
    );
    Ok(tx.execute(&sql, params![build_id, from, to])? == 1)
}

/// Sets `completed_at` when every step is terminal (`notices_state = 'done'` implies cleanup
/// finished). Returns whether the journal is now complete.
pub(crate) fn complete_if_settled_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    now: &str,
) -> Result<bool> {
    let Some(j) = Board::get_build_finalization_conn(tx, build_id)? else {
        return Ok(false);
    };
    if j.completed_at.is_some() {
        return Ok(true);
    }
    let all = FinalizeStep::ALL.iter().all(|s| j.step_terminal(*s));
    if all {
        tx.execute(
            "UPDATE build_finalizations SET completed_at = ?2, next_attempt_at = NULL
             WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1) AND completed_at IS NULL",
            params![build_id, now],
        )?;
    }
    Ok(all)
}

pub(crate) fn get_finalization_tx(
    tx: &Transaction<'_>,
    build_id: &str,
) -> Result<Option<BuildFinalization>> {
    Board::get_build_finalization_conn(tx, build_id)
}

/// Appends a warning line to `last_error` (newline-separated).
pub(crate) fn append_last_error_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    warning: &str,
) -> Result<()> {
    tx.execute(
        "UPDATE build_finalizations
         SET last_error = CASE WHEN last_error IS NULL OR last_error = '' THEN ?2
                               ELSE last_error || char(10) || ?2 END
         WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1)",
        params![build_id, warning],
    )?;
    Ok(())
}

/// Pushes `next_attempt_at` to `at` (keeps an earlier pending retry time).
pub(crate) fn schedule_retry_tx(tx: &Transaction<'_>, build_id: &str, at: &str) -> Result<()> {
    tx.execute(
        "UPDATE build_finalizations
         SET next_attempt_at = CASE WHEN next_attempt_at IS NULL OR next_attempt_at > ?2 THEN ?2
                                    ELSE next_attempt_at END
         WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1)",
        params![build_id, at],
    )?;
    Ok(())
}

pub(crate) fn record_cleanup_done_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    result: &str,
) -> Result<bool> {
    let n = tx.execute(
        "UPDATE build_finalizations SET cleanup_state = 'done', cleanup_result = ?2
         WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1) AND cleanup_state = 'pending'",
        params![build_id, result],
    )?;
    Ok(n == 1)
}

/// Records a failed `ticket.update` attempt: bumps `ticket_attempts`, schedules the retry, and
/// on the last attempt marks the step `failed` and posts `final_warning` to `#merges` once.
pub(crate) fn record_ticket_failure_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    failure: &TicketFailure<'_>,
    now: &str,
) -> Result<TicketFailureOutcome> {
    let attempts: i64 = tx.query_row(
        "SELECT ticket_attempts FROM build_finalizations WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1) AND ticket_state = 'pending'",
        params![build_id],
        |r| r.get(0),
    )?;
    let attempts = attempts + 1;
    if attempts >= failure.max_attempts {
        tx.execute(
            "UPDATE build_finalizations
             SET ticket_attempts = ?2, ticket_state = 'failed', last_error = ?3
             WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1) AND ticket_state = 'pending'",
            params![build_id, attempts, failure.error],
        )?;
        Board::post_message_with_options_tx(
            tx,
            "merges",
            None,
            "system",
            failure.final_warning,
            &[],
            super::PostOptions {
                build_id: Some(build_id),
                ..Default::default()
            },
            now,
        )?;
        return Ok(TicketFailureOutcome::Failed { attempts });
    }
    let backoff = failure.backoff_base_secs.max(0) * (1i64 << (attempts - 1).clamp(0, 16));
    tx.execute(
        "UPDATE build_finalizations SET ticket_attempts = ?2, last_error = ?3
         WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1) AND ticket_state = 'pending'",
        params![build_id, attempts, failure.error],
    )?;
    schedule_retry_tx(tx, build_id, &expiry_after(backoff))?;
    Ok(TicketFailureOutcome::WillRetry { attempts })
}

/// Posts `posts` in the caller's tx (each step's posts commit with its CAS).
pub(crate) fn post_all_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    posts: &[StepPost],
    now: &str,
) -> Result<()> {
    for p in posts {
        Board::post_message_with_options_tx(
            tx,
            &p.channel,
            None,
            &p.author,
            &p.body,
            &p.attachments,
            super::PostOptions {
                build_id: Some(build_id),
                ..p.options
            },
            now,
        )?;
    }
    Ok(())
}

/// The intake step (R3-1): announces each owed ticket that is still eligible against the
/// **current** row and config, then CASes `intake_state` to `done`. Once-only comes from the CAS.
pub(crate) fn run_intake_step_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    owed: &[String],
    tickets_cfg: &TicketsConfig,
    now: &str,
) -> Result<Vec<String>> {
    let announced = announce_tx(tx, owed, tickets_cfg, now)?;
    cas_step_tx(tx, build_id, FinalizeStep::Intake, STEP_PENDING, STEP_DONE)?;
    Ok(announced)
}
pub(crate) fn announce_tx(
    tx: &Transaction<'_>,
    owed: &[String],
    tickets_cfg: &TicketsConfig,
    now: &str,
) -> Result<Vec<String>> {
    let mut announced = Vec::new();
    for id in owed {
        let Some(ticket) = tx
            .query_row(
                "SELECT * FROM tickets WHERE id = ?1",
                params![id],
                row_to_ticket,
            )
            .optional()?
        else {
            continue;
        };
        let eligible = is_ticket_ready_eligible_fields(&ticket, tickets_cfg);
        if Board::sync_intake_announcement_tx(
            tx,
            &ticket,
            eligible,
            Some(false),
            "system",
            tickets_cfg.intake_wake,
            now,
        )? {
            announced.push(ticket.id.clone());
        }
    }
    Ok(announced)
}
