//! Finalizer step 4: record a child landing on an active parent integration build and wake its
//! Lead, exactly once (forge.md §5.2, A6).

use anyhow::Result;
use rusqlite::Transaction;

use super::{ParentResult, Run, RunStatus, short};
use crate::board::finalize::{
    BuildFinalization, FinalizeStep, STEP_DONE, STEP_PENDING, StepPost, cas_step_tx,
    complete_if_settled_tx, post_all_tx,
};
use crate::board::{Attachment, Board, Build, PostOptions, build_channel_id};

/// What the parent step publishes.
#[derive(Debug, Clone)]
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
    /// Extra sentence for the parent Lead (e.g. the `git pull --ff-only` instruction).
    pub instruction: Option<String>,
}

impl ParentPublish {
    pub fn local(merged_sha: Option<String>) -> Self {
        Self {
            new_head: merged_sha,
            variant: "local",
            sync: None,
            held_lease: None,
            instruction: None,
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

/// Remote landing into an active parent. Without a parent-worktree sync the parent is never
/// claimed to be at any SHA: verification is invalidated and the Lead is told to fast-forward.
pub(super) fn sync_parent(
    run: &mut Run<'_, '_>,
    parent: &Build,
    _j: &BuildFinalization,
) -> Result<ParentSyncStep> {
    if run.ctx.stopped() {
        return Ok(ParentSyncStep::Stop(RunStatus::Interrupted));
    }
    Ok(ParentSyncStep::Publish(ParentPublish {
        new_head: None,
        variant: "p_free",
        sync: Some("unsupported".to_string()),
        held_lease: None,
        instruction: Some(format!(
            "The landing happened on the remote; run `git pull --ff-only` in the `{}` worktree before continuing.",
            parent.slug
        )),
    }))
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
    let status: Option<String> = tx
        .query_row(
            "SELECT status FROM builds WHERE id = ?1",
            rusqlite::params![parent.id],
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
            &parent.id,
            plan.new_head.as_deref(),
            now,
        )?;
        result.verify_invalidated = landing.verify_invalidated;
        let mut parts = vec![format!(
            "@lead:{} Child build `{child_slug}` merged into `{}` at `{sha_text}` ({}/{} child builds landed).",
            parent.slug, parent.branch, landing.landed_children, landing.total_children
        )];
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
        let parent_ch = build_channel_id(&parent.slug);
        if Board::get_channel_tx(tx, &parent_ch)?.is_none() {
            result.error = Some(format!(
                "parent build channel `#{parent_ch}` does not exist"
            ));
        } else {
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
        let child_target = parent.branch.as_str();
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
        "UPDATE build_finalizations SET parent_result = ?2 WHERE build_id = ?1",
        rusqlite::params![build_id, serde_json::to_string(&result)?],
    )?;
    post_all_tx(tx, &posts, now)?;
    complete_if_settled_tx(tx, build_id, now)?;
    Ok(Some(result))
}
