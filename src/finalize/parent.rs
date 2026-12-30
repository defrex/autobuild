//! Finalizer step 4: record a child landing on an active parent integration build and wake its
//! Lead, exactly once (forge.md §5.2, A6).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::Transaction;

use super::{FinalizePoint, ParentResult, Run, RunStatus, fire, short};
use crate::board::finalize::{
    BuildFinalization, FinalizeStep, STEP_DONE, STEP_PENDING, StepPost, cas_step_tx,
    complete_if_settled_tx, post_all_tx,
};
use crate::board::lifecycle::acquire_lease_tx;
use crate::board::queries::channel_for_build_conn;
use crate::board::{Attachment, Board, Build, PostOptions};
use crate::git::{self, BoundedGit, FetchOutcome, InheritLock, sync::QUIET_GIT_CONFIG};
use crate::worktree_lock::{LockDiag, WorktreeLock, describe_holder};

/// What the parent step publishes.
#[derive(Debug)]
pub struct ParentPublish {
    /// `Some(sha)`: the parent's local HEAD is verified to be `sha`. `None`: the parent branch
    /// moved but the parent worktree was not (provably) updated.
    pub new_head: Option<String>,
    /// `local` (local merge), `p_held` (parent write lease held by this run) or `p_free`.
    pub variant: &'static str,
    /// `parent_sync` result name, when it ran.
    pub sync: Option<String>,
    /// `(resource, holder)` of the parent write lease this run holds (P-held only).
    pub held_lease: Option<(String, String)>,
    /// Replaces the default wake headline (remote landings).
    pub headline: Option<String>,
    /// Extra sentence for the parent Lead (e.g. the `git pull --ff-only` instruction).
    pub instruction: Option<String>,
    /// Worktree lock still held in-process (P-held `Dirty`/`Diverged`): dropped after publish.
    pub lock: Option<WorktreeLock>,
}

impl ParentPublish {
    pub fn local(merged_sha: Option<String>) -> Self {
        Self {
            new_head: merged_sha,
            variant: "local",
            sync: None,
            held_lease: None,
            headline: None,
            instruction: None,
            lock: None,
        }
    }

    pub fn variant(&self) -> &'static str {
        self.variant
    }
}

pub enum ParentSyncStep {
    Stop(RunStatus),
    Retry { backoff_secs: i64, note: String },
    Publish(ParentPublish),
}

/// TTL of the parent write lease held by a finalizer run (`finalize-parent|<token>`).
pub const PARENT_FENCE_TTL: i64 = 120;
const PARENT_FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const PARENT_GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// A worktree lock held longer than this posts one `#escalations` notice.
const LOCK_ESCALATE_SECS: i64 = 120;

/// Why the parent worktree was not fast-forwarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    Busy,
    Held,
    Dirty,
    Diverged,
    FetchFailed(String),
    MissingRemote,
    GitFailed(String),
    Unsupported,
}

impl SkipReason {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Held => "held",
            Self::Dirty => "dirty",
            Self::Diverged => "diverged",
            Self::FetchFailed(_) => "fetch_failed",
            Self::MissingRemote => "missing_remote",
            Self::GitFailed(_) => "git_failed",
            Self::Unsupported => "unsupported",
        }
    }

    /// Reached after fence tx A acquired the parent lease (publish P-held).
    pub fn is_held(&self) -> bool {
        matches!(self, Self::Dirty | Self::Diverged | Self::GitFailed(_))
    }

    fn describe(&self, parent: &Build) -> String {
        match self {
            Self::Busy => format!("another writer holds `worktree-write:{}`", parent.slug),
            Self::Held => "a parent turn is held for reconciliation".to_string(),
            Self::Dirty => "the parent worktree has local changes".to_string(),
            Self::Diverged => format!(
                "the parent worktree HEAD is not an ancestor of `origin/{}`",
                parent.branch.as_deref().unwrap_or("—")
            ),
            Self::FetchFailed(e) => format!(
                "fetching `origin/{}` failed: {e}",
                parent.branch.as_deref().unwrap_or("—")
            ),
            Self::MissingRemote => format!(
                "`origin` has no `{}` branch",
                parent.branch.as_deref().unwrap_or("—")
            ),
            Self::GitFailed(e) => format!("`git merge --ff-only` failed: {e}"),
            Self::Unsupported => {
                "parent worktree sync is not supported on this platform".to_string()
            }
        }
    }
}

#[derive(Debug)]
enum ParentSync {
    Synced {
        new_head: String,
        lock: Option<WorktreeLock>,
    },
    Skipped {
        reason: SkipReason,
        lock: Option<WorktreeLock>,
    },
    LockHeld {
        /// The lock file's diagnostics at refusal time (informational only).
        diag: Option<LockDiag>,
    },
    Stopped,
    OwnershipLost(RunStatus),
}

static FORCE_UNSUPPORTED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Test seam (debug builds): make `parent_sync` for the repository at `repo_root` behave as on a
/// platform without worktree locks. Keyed by repository so parallel tests stay independent.
#[doc(hidden)]
pub fn force_parent_sync_unsupported_for_tests(repo_root: &Path, on: bool) {
    if let Ok(mut v) = FORCE_UNSUPPORTED.lock() {
        v.retain(|p| p != repo_root);
        if on {
            v.push(repo_root.to_path_buf());
        }
    }
}

fn unsupported(repo_root: &Path) -> bool {
    !crate::worktree_lock::supported()
        || (cfg!(debug_assertions)
            && FORCE_UNSUPPORTED
                .lock()
                .is_ok_and(|v| v.iter().any(|p| p == repo_root)))
}

fn lock_escalate_secs() -> i64 {
    if cfg!(debug_assertions)
        && let Some(v) = std::env::var("AB_TEST_PARENT_LOCK_ESCALATE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
    {
        return v;
    }
    LOCK_ESCALATE_SECS
}

/// Holder prefix of a finalizer run's parent lease (and of its lock diag after the hand-off).
const PARENT_LEASE_HOLDER_PREFIX: &str = "finalize-parent|";

/// The holder of this run's parent lease: unique per executor run, never shared.
pub fn parent_lease_holder(finalize_token: &str) -> String {
    format!("{PARENT_LEASE_HOLDER_PREFIX}{finalize_token}")
}

/// Retry note for a parent worktree lock held by someone else. The trailing parenthetical names
/// the holder kind from the lock diag; an unknown kind (or no diag) gets none (message only).
fn lock_held_note(parent_slug: &str, diag: Option<&LockDiag>) -> String {
    let kind = diag.and_then(|d| {
        if d.holder.starts_with(PARENT_LEASE_HOLDER_PREFIX) {
            Some("previous finalizer git child")
        } else if d.holder == git::LOCAL_MERGE_HOLDER {
            Some("local merge CLI or its git child")
        } else if d.holder == "specialist-launch" {
            Some("specialist launch")
        } else {
            None
        }
    });
    let suffix = kind.map(|k| format!(" ({k})")).unwrap_or_default();
    format!(
        "parent worktree lock for `{parent_slug}` held by {}{suffix}",
        describe_holder(diag)
    )
}

pub fn parent_lease_resource(parent_slug: &str) -> String {
    format!("worktree-write:{parent_slug}")
}

/// `fence_lease_tx` (c): our parent lease is unexpired; renews it by [`PARENT_FENCE_TTL`].
fn renew_parent_lease_tx(
    tx: &Transaction<'_>,
    resource: &str,
    holder: &str,
    now: &str,
) -> Result<bool> {
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(PARENT_FENCE_TTL)).to_rfc3339();
    let n = tx.execute(
        "UPDATE leases SET expires_at = ?3 WHERE resource = ?1 AND holder = ?2 AND expires_at > ?4",
        rusqlite::params![resource, holder, expires, now],
    )?;
    Ok(n == 1)
}

/// Best-effort, holder-checked release of our parent lease (a no-op if it is gone).
fn release_parent_lease(board: &mut Board, resource: &str, holder: &str) {
    let _ = board.release_lease(resource, Some(holder));
}

/// Remote landing into an active parent (A6): fetch the parent branch and fast-forward the
/// parent worktree under the parent lease **and** the parent worktree lock, then publish exactly
/// once (P-held or P-free, forge.md §5.4).
pub(super) fn sync_parent(
    run: &mut Run<'_, '_>,
    parent: &Build,
    j: &BuildFinalization,
) -> Result<ParentSyncStep> {
    if run.ctx.stopped() {
        return Ok(ParentSyncStep::Stop(RunStatus::Interrupted));
    }
    let change = crate::board::changes::by_id(
        run.board.conn(),
        j.parent_change_id
            .as_deref()
            .context("missing parent change")?,
    )?;
    let pin = crate::board::assignments::Pin::resolve(Path::new(&change.worktree_path))?;
    let compat = parent.change_count == 1
        && !crate::board::read_identity(run.board.conn())?
            .is_some_and(|i| i.profile.is_some() || i.checkouts.len() > 1);
    let resource = if compat {
        parent_lease_resource(&parent.slug)
    } else {
        pin.resource()
    };
    let holder = parent_lease_holder(&run.claim.token);
    let result = parent_sync(run, parent, &change, &pin, compat, &resource, &holder)?;
    // A stop observed after the probes/fast-forward (e.g. raised just as a child exited) must
    // not settle the step: drop any lock, release our own lease (holder-checked, so a foreign
    // `Busy` lease is untouched) and leave it pending. The re-run is idempotent: it re-fetches,
    // re-probes and the fast-forward is then a no-op.
    if run.ctx.stopped()
        && matches!(
            result,
            ParentSync::Synced { .. } | ParentSync::Skipped { .. }
        )
    {
        drop(result);
        release_parent_lease(run.board, &resource, &holder);
        return Ok(ParentSyncStep::Stop(RunStatus::Interrupted));
    }
    let remote_sha = j
        .merged_sha
        .as_deref()
        .map(|s| format!("remote commit `{}`", short(s)))
        .unwrap_or_else(|| "merge commit unknown".to_string());
    let pr = j.pr_number.map(|n| format!(" PR #{n}")).unwrap_or_default();
    let child = run.build.slug.clone();
    Ok(match result {
        ParentSync::Stopped => ParentSyncStep::Stop(RunStatus::Interrupted),
        ParentSync::OwnershipLost(s) => ParentSyncStep::Stop(s),
        ParentSync::LockHeld { diag } => ParentSyncStep::Retry {
            backoff_secs: super::PARENT_LOCK_BACKOFF_SECS,
            note: lock_held_note(&parent.slug, diag.as_ref()),
        },
        ParentSync::Synced { new_head, lock } => ParentSyncStep::Publish(ParentPublish {
            headline: Some(format!(
                "@lead:{} Child build `{child}`{pr} merged into `{}` at `{}` (parent worktree fast-forwarded).",
                parent.slug,
                parent.branch.as_deref().unwrap_or("—"),
                short(&new_head)
            )),
            new_head: Some(new_head),
            variant: "p_held",
            sync: Some("synced".to_string()),
            held_lease: Some((resource, holder)),
            instruction: None,
            lock,
        }),
        ParentSync::Skipped { reason, lock } => {
            let held = reason.is_held();
            ParentSyncStep::Publish(ParentPublish {
                new_head: None,
                variant: if held { "p_held" } else { "p_free" },
                sync: Some(reason.name().to_string()),
                held_lease: held.then_some((resource, holder)),
                headline: Some(format!(
                    "@lead:{} Child `{child}`{pr} merged into `{}` on the forge ({remote_sha}); the local parent worktree was **not** updated ({}).",
                    parent.slug,
                    parent.branch.as_deref().unwrap_or("—"),
                    reason.describe(parent)
                )),
                instruction: Some(format!(
                    "Run `git pull --ff-only origin {}` in the parent worktree, then re-run `ab verify`.",
                    parent.branch.as_deref().unwrap_or("—")
                )),
                lock,
            })
        }
    })
}

fn parent_sync(
    run: &mut Run<'_, '_>,
    parent: &Build,
    change: &crate::board::Change,
    pin: &crate::board::assignments::Pin,
    compat: bool,
    resource: &str,
    holder: &str,
) -> Result<ParentSync> {
    // 0. No worktree lock on this platform ⇒ never touch the lease or the worktree.
    if unsupported(run.env.repo_root) {
        return Ok(ParentSync::Skipped {
            reason: SkipReason::Unsupported,
            lock: None,
        });
    }
    let repo_root = run.env.repo_root.to_path_buf();
    let stop = run.ctx.stop.clone();
    let opts = BoundedGit::new(PARENT_FETCH_TIMEOUT).with_stop(stop.as_deref());

    // 1. Fetch (only touches `refs/remotes`, serialized by Git's ref locks).
    match git::fetch_origin_branch(&repo_root, &change.branch, opts) {
        FetchOutcome::Fetched => {}
        FetchOutcome::Stopped => return Ok(ParentSync::Stopped),
        FetchOutcome::MissingRemoteBranch => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::MissingRemote,
                lock: None,
            });
        }
        other => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::FetchFailed(other.reason()),
                lock: None,
            });
        }
    }

    // 2. Fence tx A: claim + no held parent turn + acquire the parent lease, all in one tx.
    let parent_id = parent.id.clone();
    let (res, hold) = (resource.to_string(), holder.to_string());
    let a = run.guarded(move |tx, _| {
        let held: i64 = tx.query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE build_id = ?1 AND ended_at IS NULL
             AND reconcile_hold IS NOT NULL",
            rusqlite::params![parent_id],
            |r| r.get(0),
        )?;
        if held > 0 {
            return Ok(Some(SkipReason::Held));
        }
        if !acquire_lease_tx(tx, &res, &hold, PARENT_FENCE_TTL)? {
            return Ok(Some(SkipReason::Busy));
        }
        Ok(None)
    })?;
    match a {
        Err(s) => return Ok(ParentSync::OwnershipLost(s)),
        Ok(Some(reason)) => return Ok(ParentSync::Skipped { reason, lock: None }),
        Ok(None) => {}
    }

    // 3. The worktree lock: a live Git child of an earlier executor still holds it ⇒ retry.
    let legacy = compat.then_some((repo_root.as_path(), parent.slug.as_str()));
    let lock = match WorktreeLock::parent(run.board, pin, legacy, holder) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            release_parent_lease(run.board, resource, holder);
            let diag = WorktreeLock::parent_diag(run.board, &pin.resource(), legacy);
            escalate_lock(run.board, &parent.slug, run.ctx.guard(), diag.clone());
            return Ok(ParentSync::LockHeld { diag });
        }
        Err(e) => {
            release_parent_lease(run.board, resource, holder);
            return Err(e);
        }
    };

    // 4. Under the lock: clean, and HEAD is an ancestor of the fetched tip. Every probe is
    //    bounded and stop-aware; a stop releases our lease (and lock) and leaves the step pending.
    let wt = PathBuf::from(&change.worktree_path);
    if let Err(e) = change.check_live(run.board.conn()) {
        return Ok(ParentSync::Skipped {
            reason: SkipReason::GitFailed(e.to_string()),
            lock: Some(lock),
        });
    }
    let local = BoundedGit::new(git::LOCAL_GIT_TIMEOUT).with_stop(stop.as_deref());
    let stopped = |run: &mut Run<'_, '_>, lock: WorktreeLock| {
        drop(lock);
        release_parent_lease(run.board, resource, holder);
        Ok(ParentSync::Stopped)
    };
    let tip = match git::run_git_bounded(
        &repo_root,
        &[
            "rev-parse",
            "--verify",
            &format!(
                "refs/remotes/origin/{}^{{commit}}",
                parent.branch.as_deref().unwrap_or("—")
            ),
        ],
        local,
    ) {
        Ok(o) if o.stopped => return stopped(run, lock),
        Ok(o) if o.success() => o.stdout.trim().to_string(),
        Ok(o) => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::GitFailed(format!(
                    "cannot resolve fetched tip: {}",
                    o.failure_text()
                )),
                lock: Some(lock),
            });
        }
        Err(e) => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::GitFailed(format!("{e:#}")),
                lock: Some(lock),
            });
        }
    };
    if !wt.is_dir() {
        return Ok(ParentSync::Skipped {
            reason: SkipReason::GitFailed(format!("parent worktree {} is missing", wt.display())),
            lock: Some(lock),
        });
    }
    match git::is_clean_bounded(&wt, local) {
        Ok(true) => {}
        Ok(false) => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::Dirty,
                lock: Some(lock),
            });
        }
        Err(e) if git::is_git_stopped(&e) => return stopped(run, lock),
        Err(e) => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::GitFailed(format!("{e:#}")),
                lock: Some(lock),
            });
        }
    }
    let ancestor =
        git::run_git_bounded(&wt, &["merge-base", "--is-ancestor", "HEAD", &tip], local)?;
    if ancestor.stopped {
        return stopped(run, lock);
    }
    match (ancestor.timed_out, ancestor.code) {
        (false, Some(0)) => {}
        // Exit 1 is the only "not an ancestor" answer; anything else is an undecided probe.
        (false, Some(1)) => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::Diverged,
                lock: Some(lock),
            });
        }
        _ => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::GitFailed(format!(
                    "cannot compare parent HEAD with the fetched tip: {}",
                    ancestor.failure_text()
                )),
                lock: Some(lock),
            });
        }
    }

    // 5. Fence tx B (claim + our lease), then the fast-forward with the lock moved into the child.
    fire(
        run.ctx.hooks.as_ref(),
        FinalizePoint::BeforeDestructiveGit(FinalizeStep::Parent),
    )?;
    let (res, hold) = (resource.to_string(), holder.to_string());
    let b = run.guarded(move |tx, now| renew_parent_lease_tx(tx, &res, &hold, now))?;
    match b {
        Ok(true) => {}
        Ok(false) => {
            drop(lock);
            return Ok(ParentSync::OwnershipLost(RunStatus::OwnershipLost));
        }
        Err(s) => {
            drop(lock);
            release_parent_lease(run.board, resource, holder);
            return Ok(ParentSync::OwnershipLost(s));
        }
    }
    let cmd = parent_git_command(&wt, &tip, stop.as_deref());
    let git_opts = BoundedGit::new(PARENT_GIT_TIMEOUT).with_stop(stop.as_deref());
    let retained = (parent.change_count > 1)
        .then(|| lock.duplicate())
        .transpose()?;
    let out = git::run_bounded(
        cmd,
        git_opts,
        Some(InheritLock {
            lock,
            holder: holder.to_string(),
        }),
    );
    fire(run.ctx.hooks.as_ref(), FinalizePoint::ParentAfterGit)?;
    let out = match out {
        Ok(o) => o,
        Err(e) => {
            return Ok(ParentSync::Skipped {
                reason: SkipReason::GitFailed(format!("{e:#}")),
                lock: None,
            });
        }
    };
    if out.stopped {
        release_parent_lease(run.board, resource, holder);
        return Ok(ParentSync::Stopped);
    }
    let head = match git::head_sha_bounded(&wt, local) {
        Ok(h) => h,
        Err(e) if git::is_git_stopped(&e) => {
            // The ff child already exited (lock released with it); re-read HEAD next run.
            release_parent_lease(run.board, resource, holder);
            return Ok(ParentSync::Stopped);
        }
        Err(e) => format!("unreadable ({e:#})"),
    };
    if !out.success() || head != tip {
        let why = if out.success() {
            "HEAD did not reach the fetched tip".to_string()
        } else {
            out.failure_text()
        };
        return Ok(ParentSync::Skipped {
            reason: SkipReason::GitFailed(format!(
                "{why}; observed HEAD `{}`, expected `{}`",
                short(&head),
                short(&tip)
            )),
            lock: None,
        });
    }
    Ok(ParentSync::Synced {
        new_head: head,
        lock: retained,
    })
}

/// The parent fast-forward command. Debug builds honour `AB_TEST_PARENT_GIT_CMD=<script>` (a
/// stand-in that still inherits the lock fd).
fn parent_git_command(wt: &Path, tip: &str, stop: Option<&AtomicBool>) -> Command {
    if cfg!(debug_assertions)
        && let Some(script) = std::env::var_os("AB_TEST_PARENT_GIT_CMD")
    {
        let mut cmd = Command::new(script);
        cmd.current_dir(wt);
        return cmd;
    }
    let mut args: Vec<&str> = QUIET_GIT_CONFIG.to_vec();
    args.extend(["merge", "--ff-only", "--quiet", tip]);
    git::git_command_with_stop(wt, &args, stop)
}

/// Posts one deduplicated `#escalations` notice when `slug`'s worktree lock has been held longer
/// than the escalation threshold (judged from the diagnostic `started_at`). Never signals the
/// holder. Best effort.
pub fn maybe_escalate_stale_lock(
    board: &mut Board,
    repo_root: &Path,
    slug: &str,
    guard: Option<&str>,
) {
    escalate_lock(board, slug, guard, WorktreeLock::read_diag(repo_root, slug))
}

pub(crate) fn escalate_lock(
    board: &mut Board,
    slug: &str,
    guard: Option<&str>,
    diag: Option<LockDiag>,
) {
    let Some(diag) = diag else {
        return;
    };
    let Ok(started) = chrono::DateTime::parse_from_rfc3339(&diag.started_at) else {
        return;
    };
    let age = chrono::Utc::now().signed_duration_since(started.with_timezone(&chrono::Utc));
    if age.num_seconds() < lock_escalate_secs() {
        return;
    }
    let mention = board
        .intake_instance()
        .ok()
        .flatten()
        .map(|i| format!("@{} ", i.address))
        .unwrap_or_default();
    let body = format!(
        "{mention}The worktree lock for `{slug}` has been held for over {}s by pid {} (pgid {}, `{}`, since {}). Autobuild never signals it: inspect that process and kill its process group if it is stuck (`kill -TERM -{}`). Parent writers for `{slug}` stay refused until it exits.",
        lock_escalate_secs(),
        diag.pid,
        diag.pgid,
        diag.holder,
        diag.started_at,
        diag.pgid
    );
    let build = board.get_build_by_slug(slug).ok().flatten();
    let _ = board.post_guarded_dedup(
        guard,
        "escalations",
        &body,
        build.as_ref().map(|b| b.id.as_str()),
    );
}

/// The parent publish tx: landing bookkeeping + the wake post + the `parent_state` CAS, in the
/// caller's guarded, claim-checked tx. `Ok(None)` ⇒ a P-held lease is no longer ours (publish
/// nothing).
#[allow(clippy::too_many_arguments)]
pub(super) fn publish_parent_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    parent: &Build,
    child_slug: &str,
    author: &str,
    merged_sha: Option<&str>,
    plan: &ParentPublish,
    now: &str,
) -> Result<Option<ParentResult>> {
    if let Some((resource, holder)) = &plan.held_lease {
        let n = tx.execute(
            "DELETE FROM leases WHERE resource = ?1 AND holder = ?2 AND expires_at > ?3",
            rusqlite::params![resource, holder, now],
        )?;
        if n != 1 {
            return Ok(None);
        }
    }
    let mut result = ParentResult {
        slug: parent.slug.clone(),
        sync: plan.sync.clone(),
        ..ParentResult::default()
    };
    let parent_change: String = tx.query_row(
        "SELECT parent_change_id FROM build_finalizations WHERE build_id=?",
        [build_id],
        |r| r.get(0),
    )?;
    let status: Option<String> = tx
        .query_row(
            "SELECT b.status FROM builds b JOIN changes c ON c.build_id=b.id WHERE b.id=? AND c.id=? AND c.landing_state IN ('active','queued')",
            rusqlite::params![parent.id,parent_change],
            |r| r.get(0),
        )
        .ok();
    let mut posts = Vec::new();
    let sha_text = merged_sha.map(short).unwrap_or("unknown");
    if matches!(status.as_deref(), Some("merged" | "aborted") | None) {
        result.error = Some(format!(
            "parent build `{}` is no longer active",
            parent.slug
        ));
    } else {
        let landing = Board::record_integration_child_merged_tx(
            tx,
            &parent_change,
            plan.new_head.as_deref(),
            now,
        )?;
        result.verify_invalidated = landing.verify_invalidated;
        let mut parts = vec![match &plan.headline {
            Some(h) => format!(
                "{h} ({}/{} child builds landed.)",
                landing.landed_children, landing.total_children
            ),
            None => format!(
                "@lead:{} Child build `{child_slug}` merged into `{}` at `{sha_text}` ({}/{} child builds landed).",
                parent.slug,
                parent.branch.as_deref().unwrap_or("—"),
                landing.landed_children,
                landing.total_children
            ),
        }];
        if let Some(i) = &plan.instruction {
            parts.push(i.clone());
        }
        if landing.verify_invalidated {
            parts.push(format!(
                "Previous verification (`{}`) is now stale and has been reset (`verify_status` -> `none`).",
                landing.previous_verify_status
            ));
        }
        parts.push(
            "Any in-flight review, verification, or acceptance run in the parent worktree is now stale and must be re-run against the new integrated HEAD."
                .to_string(),
        );
        if !landing.active_children.is_empty() {
            parts.push(format!(
                "Remaining active child build(s): {}.",
                landing.active_children.join(", ")
            ));
        } else {
            parts.push(
                "All child builds have settled. Run `ab verify` plus integration code review and acceptance testing on the integrated HEAD before requesting final merge in `#merges`."
                    .to_string(),
            );
        }
        if let Some(parent_ch) = channel_for_build_conn(tx, &parent.id)? {
            posts.push(StepPost {
                channel: parent_ch,
                author: author.to_string(),
                body: parts.join(" "),
                attachments: merged_sha
                    .map(|s| Attachment {
                        kind: "commit".to_string(),
                        reference: s.to_string(),
                    })
                    .into_iter()
                    .collect(),
                options: PostOptions::default(),
            });
        } else {
            result.error = Some(format!(
                "parent build `{}` has no build channel",
                parent.slug
            ));
        }
    }
    finish_parent_tx(
        tx, build_id, parent, child_slug, sha_text, result, posts, now,
    )
}

/// Records a parent publish that failed with an error (its tx rolled back): CAS `done` with the
/// error in `parent_result` and one `#merges` warning.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_parent_failure_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    parent: &Build,
    child_slug: &str,
    merged_sha: Option<&str>,
    sync: Option<String>,
    error: &str,
    now: &str,
) -> Result<Option<ParentResult>> {
    let result = ParentResult {
        slug: parent.slug.clone(),
        sync,
        error: Some(error.to_string()),
        ..ParentResult::default()
    };
    let sha_text = merged_sha.map(short).unwrap_or("unknown");
    finish_parent_tx(
        tx,
        build_id,
        parent,
        child_slug,
        sha_text,
        result,
        Vec::new(),
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_parent_tx(
    tx: &Transaction<'_>,
    build_id: &str,
    parent: &Build,
    child_slug: &str,
    sha_text: &str,
    result: ParentResult,
    mut posts: Vec<StepPost>,
    now: &str,
) -> Result<Option<ParentResult>> {
    if let Some(err) = &result.error {
        let child_target = parent.branch.as_deref().unwrap_or("—");
        posts.push(StepPost {
            channel: "merges".to_string(),
            author: "system".to_string(),
            body: format!(
                "Warning: child `{child_slug}` merged into `{child_target}` at `{sha_text}`, but updating/notifying parent integration build `{}` failed: {err}",
                parent.slug
            ),
            attachments: Vec::new(),
            options: PostOptions::default(),
        });
    }
    if !cas_step_tx(tx, build_id, FinalizeStep::Parent, STEP_PENDING, STEP_DONE)? {
        return Ok(Some(result));
    }
    tx.execute(
        "UPDATE build_finalizations SET parent_result = ?2 WHERE change_id=(SELECT change_id FROM build_compat WHERE id=?1)",
        rusqlite::params![build_id, serde_json::to_string(&result)?],
    )?;
    post_all_tx(tx, &parent.id, &posts, now)?;
    complete_if_settled_tx(tx, build_id, now)?;
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diag(holder: &str) -> LockDiag {
        LockDiag {
            pid: 42,
            pgid: 42,
            started_at: "2026-01-01T00:00:00+00:00".into(),
            holder: holder.into(),
        }
    }

    #[test]
    fn lock_held_note_finalizer_holder() {
        let d = diag(&parent_lease_holder("tok"));
        assert_eq!(
            lock_held_note("p", Some(&d)),
            "parent worktree lock for `p` held by pid 42 (pgid 42, finalize-parent|tok, since \
             2026-01-01T00:00:00+00:00) (previous finalizer git child)"
        );
    }

    #[test]
    fn lock_held_note_merge_local_holder() {
        let d = diag(git::LOCAL_MERGE_HOLDER);
        let note = lock_held_note("p", Some(&d));
        assert_eq!(
            note,
            "parent worktree lock for `p` held by pid 42 (pgid 42, merge-local, since \
             2026-01-01T00:00:00+00:00) (local merge CLI or its git child)"
        );
        assert!(!note.contains("finalizer"), "{note}");
    }

    #[test]
    fn lock_held_note_specialist_launch_holder() {
        let d = diag("specialist-launch");
        let note = lock_held_note("p", Some(&d));
        assert_eq!(
            note,
            "parent worktree lock for `p` held by pid 42 (pgid 42, specialist-launch, since \
             2026-01-01T00:00:00+00:00) (specialist launch)"
        );
        assert!(!note.contains("finalizer"), "{note}");
    }

    #[test]
    fn lock_held_note_unknown_or_missing_holder() {
        let d = diag("something-else");
        assert_eq!(
            lock_held_note("p", Some(&d)),
            "parent worktree lock for `p` held by pid 42 (pgid 42, something-else, since \
             2026-01-01T00:00:00+00:00)"
        );
        // Exact-match kinds: a near miss is not attributed.
        let d = diag("merge-local-ish");
        assert!(lock_held_note("p", Some(&d)).ends_with("since 2026-01-01T00:00:00+00:00)"));
        assert_eq!(
            lock_held_note("p", None),
            "parent worktree lock for `p` held by an unknown process"
        );
    }
}
