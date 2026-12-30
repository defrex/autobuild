//! Board-side forge state (T-63, `docs/design/forge.md` §3): PR linkage on changes, forge event
//! deduplication, and ownership-guarded writes for Supervisor-originated forge routing.

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::finalize::ApprovalContext;
use super::lifecycle::supervisor_guard_tx;
use super::queries::row_to_build;
use super::{Board, Build, PostOptions, normalize_channel_id, now_rfc3339};

/// Result of a write that a Supervisor thread performs under its ownership guard (B3).
///
/// The transaction begins with [`supervisor_guard_tx`]; when the caller's expected holder no
/// longer owns the `supervisor` lease it rolls back and returns [`Guarded::Fenced`] without
/// writing anything. CLI callers pass `guard = None` and are authorized by actor checks instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guarded<T> {
    Done(T),
    Fenced,
}

impl<T> Guarded<T> {
    pub fn is_fenced(&self) -> bool {
        matches!(self, Self::Fenced)
    }

    pub fn done(self) -> Option<T> {
        match self {
            Self::Done(v) => Some(v),
            Self::Fenced => None,
        }
    }
}

/// `ab build update --pr/--pr-number/--clear-pr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrLinkUpdate {
    Set {
        url: Option<String>,
        number: Option<i64>,
    },
    Clear,
}

/// A forge-observed PR snapshot applied to a build (auto-attach + cached state/head).
#[derive(Debug, Clone, Default)]
pub struct PrObservation<'a> {
    pub url: Option<&'a str>,
    pub number: Option<i64>,
    /// Board `pr_state` (`draft|open|merged|closed`); `None` leaves the cached state unchanged.
    pub state: Option<&'a str>,
    pub head_sha: Option<&'a str>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrObservationOutcome {
    /// The build had no PR linked before and now has one (auto-attach).
    pub attached: bool,
    /// `(old, new)` when the cached `pr_state` changed.
    pub state_changed: Option<(Option<String>, String)>,
    pub head_changed: bool,
    /// The observation was ignored because the build is already `merged`/`aborted`.
    pub ignored_finished: bool,
}

/// One message posted atomically with a forge event's dedupe-key insert.
#[derive(Debug, Clone)]
pub struct ForgePost {
    pub channel: String,
    pub body: String,
    pub options: PostOptions<'static>,
}

/// The PR a build names (`pr_url`, `pr_number`): what a `pr.merge` request was built from, and
/// the queued-merge marker's identity (forge.md §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PrIdentity {
    pub url: Option<String>,
    pub number: Option<i64>,
}

impl PrIdentity {
    pub fn of(build: &Build) -> Self {
        Self {
            url: build.pr_url.clone(),
            number: build.pr_number,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.url.is_none() && self.number.is_none()
    }

    /// True when `current` still names the PR `self` named: `self` is non-empty and every field
    /// `self` has is present and equal in `current`. `current` may have *gained* a field (an
    /// explicit `--pr-number` completing a numberless URL, or a forge observation filling a
    /// gap); a field that changed or disappeared (relink, clear, or an observation that
    /// replaced it) does not name the same PR.
    pub fn still_names(&self, current: &PrIdentity) -> bool {
        if self.is_empty() {
            return false;
        }
        let url_ok = self.url.is_none() || self.url == current.url;
        let number_ok = self.number.is_none() || self.number == current.number;
        url_ok && number_ok
    }

    /// `PR #n`, `PR <url>` (mentions neutralized), or `no PR`.
    pub fn label(&self) -> String {
        match (self.number, self.url.as_deref()) {
            (Some(n), _) => format!("PR #{n}"),
            (None, Some(url)) => format!("PR {}", crate::forge::ForgeText(url)),
            (None, None) => "no PR".to_string(),
        }
    }
}

/// `changes.merge_approval_json` as written by [`Board::record_merge_queued`]: the plain
/// [`ApprovalContext`] plus the identity of the PR the queued notice was posted for.
/// `ApprovalContext` ignores unknown keys, so every other reader (and the finalization journal
/// transfer) drops `queued_pr`.
#[derive(Debug, Serialize, Deserialize, Default)]
struct QueuedApprovalRecord {
    #[serde(flatten)]
    approval: ApprovalContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queued_pr: Option<PrIdentity>,
}

pub(super) fn queued_for(raw: Option<&str>, pr: &PrIdentity) -> bool {
    QueuedApprovalRecord::parse(raw)
        .and_then(|r| r.queued_pr)
        .is_some_and(|q| q.still_names(pr))
}
impl QueuedApprovalRecord {
    /// Parses a stored approval; legacy or unparsable JSON yields `None` (fail open).
    fn parse(raw: Option<&str>) -> Option<Self> {
        raw.and_then(|j| serde_json::from_str(j).ok())
    }
}

/// Inputs to [`Board::record_merge_queued`].
#[derive(Debug, Clone, Copy)]
pub struct QueuedMergeRequest<'a> {
    pub build_id: &'a str,
    pub actor: &'a str,
    pub head_sha: &'a str,
    pub approval: &'a ApprovalContext,
    /// The PR identity `PrMergeParams` was built from.
    pub requested: &'a PrIdentity,
    /// Notices posted (author = `actor`) in the same transaction, only on a fresh record.
    pub notices: &'a [ForgePost],
}

/// Result of [`Board::record_merge_queued`].
#[derive(Debug, Clone)]
pub enum QueuedMergeOutcome {
    /// Recorded and the notices were posted.
    Recorded(Build),
    /// Recorded (latest approval wins), but the same PR was already queued at the same SHA:
    /// no notices were posted.
    AlreadyQueued(Build),
    /// The build no longer names the requested PR (relinked or cleared while `pr.merge` was
    /// in flight). Nothing was written.
    Stale { current: PrIdentity },
}

/// A different PR cannot inherit either the marker or the approval.
pub(crate) fn invalidate_queued_marker_tx(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM evidence WHERE kind='queue' AND subject=?",
        [id],
    )?;
    tx.execute("UPDATE changes SET merge_approval_json=NULL,merge_approved_by=NULL,merge_approved_at=NULL,merge_approved_sha=NULL,landing_state='active' WHERE id=? AND landing_state='queued'",[id])?;
    Ok(())
}

impl Board {
    /// Links, relinks or clears a build's PR (CLI only; authorized by actor checks).
    ///
    /// A `Set` that changes the URL or number resets the cached head SHA and sets
    /// `pr_state = 'open'`; re-linking the same PR keeps any cached state (`COALESCE(.., 'open')`).
    pub fn set_build_pr(&mut self, slug: &str, update: PrLinkUpdate) -> Result<Build> {
        self.set_build_pr_for_writer(slug, update, None)
    }
    pub(crate) fn set_build_pr_for_writer(
        &mut self,
        slug: &str,
        update: PrLinkUpdate,
        writer: Option<(&str, Option<&str>, &str)>,
    ) -> Result<Build> {
        let tx = self.write_tx()?;
        let result = Self::pr_tx(&tx, slug, update, writer, None)?;
        tx.commit()?;
        Ok(result)
    }
    pub(crate) fn pr_tx(
        tx: &Transaction<'_>,
        slug: &str,
        update: PrLinkUpdate,
        writer: Option<(&str, Option<&str>, &str)>,
        selected: Option<&super::Change>,
    ) -> Result<Build> {
        let now = now_rfc3339();
        let existing = tx
            .query_row(
                "SELECT * FROM build_compat WHERE slug = ?1 OR id = ?1",
                params![slug],
                row_to_build,
            )
            .optional()?
            .with_context(|| format!("build not found: {slug}"))?;
        let c = match selected {
            Some(c) => c.current(tx)?,
            None => super::require_single_change_tx(tx, &existing.id)?,
        };
        anyhow::ensure!(
            c.build_id == existing.id && matches!(c.landing_state.as_str(), "active" | "queued"),
            "inactive or foreign PR change"
        );
        let existing = c.project(existing);
        if let Some((actor, turn, instance)) = writer {
            anyhow::ensure!(
                super::instances::running_job(tx, actor, turn)?.is_some_and(|j| j.instance
                    == instance
                    && j.write
                    && j.slug == existing.slug
                    && j.change_id.as_ref() == Some(&c.id)),
                "permission denied: stale specialist writer"
            );
        }

        tx.execute(
            "UPDATE builds SET updated_at=? WHERE id=?",
            params![now, existing.id],
        )?;
        match update {
            PrLinkUpdate::Clear => {
                tx.execute(
                    "UPDATE changes
                     SET pr_url = NULL, pr_number = NULL, pr_state = NULL, pr_head_sha = NULL WHERE id = ?1",
                    params![c.id],
                )?;
                invalidate_queued_marker_tx(tx, &c.id)?;
            }
            PrLinkUpdate::Set { url, number } => {
                if url.is_none() && number.is_none() {
                    bail!("a PR link needs a URL or a number");
                }
                let (new_url, new_number) = match url {
                    Some(u) => (Some(u), number),
                    None => {
                        // Number-only relink keeps the URL when it still names this number: the
                        // same number, or a numberless link whose URL names no other number (the
                        // explicit number completes it). A URL naming a different number is stale.
                        let keep_url = existing.pr_number == number
                            || (existing.pr_number.is_none()
                                && existing.pr_url.as_deref().is_some_and(|u| {
                                    crate::forge::parse_pr_number(u)
                                        .is_none_or(|n| Some(n) == number)
                                }));
                        (
                            if keep_url {
                                existing.pr_url.clone()
                            } else {
                                None
                            },
                            number,
                        )
                    }
                };
                if selected.is_some() {
                    unique_link(tx, &c, new_number, new_url.as_deref())?;
                }
                let changed = new_url != existing.pr_url || new_number != existing.pr_number;
                if changed {
                    tx.execute(
                        "UPDATE changes
                         SET pr_url = ?2, pr_number = ?3, pr_state = 'open', pr_head_sha = NULL WHERE id = ?1",
                        params![c.id, new_url, new_number],
                    )?;
                    invalidate_queued_marker_tx(tx, &c.id)?;
                } else {
                    tx.execute(
                        "UPDATE changes
                         SET pr_state = COALESCE(pr_state, 'open') WHERE id = ?1",
                        params![c.id],
                    )?;
                }
            }
        }
        let build = tx.query_row(
            "SELECT * FROM build_compat WHERE id = (SELECT build_id FROM changes WHERE id=?1)",
            params![c.id],
            row_to_build,
        )?;

        Ok(super::changes::by_id(tx, &c.id)?.project(build))
    }

    /// Applies a forge-observed PR snapshot (auto-attach URL/number, cache state and head).
    /// Ignored for `merged`/`aborted` builds; the status check runs inside the transaction.
    pub fn apply_forge_pr_observation(
        &mut self,
        guard: Option<&str>,
        build_id: &str,
        obs: &PrObservation<'_>,
    ) -> Result<Guarded<PrObservationOutcome>> {
        self.observe(guard, build_id, obs, None)
    }
    pub(crate) fn observe(
        &mut self,
        guard: Option<&str>,
        build_id: &str,
        obs: &PrObservation<'_>,
        selected: Option<&super::Change>,
    ) -> Result<Guarded<PrObservationOutcome>> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let Some(build) = tx
            .query_row(
                "SELECT * FROM build_compat WHERE id = ?1",
                params![build_id],
                row_to_build,
            )
            .optional()?
        else {
            bail!("build not found: {build_id}");
        };
        if matches!(build.status.as_str(), "merged" | "aborted") {
            return Ok(Guarded::Done(PrObservationOutcome {
                ignored_finished: true,
                ..PrObservationOutcome::default()
            }));
        }
        let c = event_change(&tx, build_id, selected)?;
        let build = c.project(build);
        let had_pr = build.has_pr();
        let new_url = obs.url.map(str::to_string).or(build.pr_url.clone());
        let new_number = obs.number.or(build.pr_number);
        if selected.is_some() {
            unique_link(&tx, &c, new_number, new_url.as_deref())?;
        }
        let link_changed = new_url != build.pr_url || new_number != build.pr_number;
        let state_changed = match obs.state {
            Some(st) if build.pr_state.as_deref() != Some(st) => {
                Some((build.pr_state.clone(), st.to_string()))
            }
            _ => None,
        };
        let head_changed = obs
            .head_sha
            .is_some_and(|h| !h.is_empty() && build.pr_head_sha.as_deref() != Some(h));
        if link_changed || state_changed.is_some() || head_changed {
            tx.execute(
                "UPDATE builds SET updated_at=? WHERE id=?",
                params![now, build.id],
            )?;
            let next_state = match &state_changed {
                Some((_, new)) => Some(new.clone()),
                None if link_changed && build.pr_state.is_none() => Some("open".to_string()),
                None => build.pr_state.clone(),
            };
            let next_head = if head_changed {
                obs.head_sha.map(str::to_string)
            } else {
                build.pr_head_sha.clone()
            };
            tx.execute(
                "UPDATE changes
                 SET pr_url = ?2, pr_number = ?3, pr_state = ?4, pr_head_sha = ?5 WHERE id = ?1 AND landing_state NOT IN ('merged','aborted')",
                params![c.id, new_url, new_number, next_state, next_head],
            )?;
        }
        if obs.state == Some("closed")
            || head_changed
            || link_changed
                && !PrIdentity::of(&build).still_names(&PrIdentity {
                    url: new_url.clone(),
                    number: new_number,
                })
        {
            invalidate_queued_marker_tx(&tx, &c.id)?;
        }
        tx.commit()?;
        Ok(Guarded::Done(PrObservationOutcome {
            attached: !had_pr && (new_url.is_some() || new_number.is_some()),
            state_changed,
            head_changed,
            ignored_finished: false,
        }))
    }

    /// Records `dedupe_key` in `forge_events_seen` and, **in the same transaction**, posts `posts`
    /// only if the key was new. Returns `Done(true)` when the event was new (and posted).
    pub fn record_forge_event_and_post(
        &mut self,
        guard: Option<&str>,
        dedupe_key: &str,
        build_id: &str,
        posts: &[ForgePost],
    ) -> Result<Guarded<bool>> {
        self.record_event(guard, dedupe_key, build_id, posts, None)
    }
    pub(crate) fn record_event(
        &mut self,
        guard: Option<&str>,
        dedupe_key: &str,
        build_id: &str,
        posts: &[ForgePost],
        selected: Option<&super::Change>,
    ) -> Result<Guarded<bool>> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let c = event_change(&tx, build_id, selected)?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO forge_events_seen (dedupe_key, change_id, seen_at)
             VALUES (?1, ?2, ?3)",
            params![dedupe_key, c.id, now],
        )?;
        if inserted == 0 {
            return Ok(Guarded::Done(false));
        }
        for post in posts {
            Self::post_message_with_options_tx(
                &tx,
                &post.channel,
                None,
                "system",
                &post.body,
                &[],
                PostOptions {
                    build_id: Some(build_id),
                    ..post.options
                },
                &now,
            )?;
        }
        tx.commit()?;
        Ok(Guarded::Done(true))
    }

    /// Posts one `system` message under the supervisor ownership guard (forge diagnostics).
    pub fn post_guarded(
        &mut self,
        guard: Option<&str>,
        channel: &str,
        body: &str,
        options: PostOptions<'static>,
    ) -> Result<Guarded<i64>> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let id = Self::post_message_with_options_tx(
            &tx,
            channel,
            None,
            "system",
            body,
            &[],
            options,
            &now,
        )?;
        tx.commit()?;
        Ok(Guarded::Done(id))
    }

    /// [`Self::post_guarded`] that posts nothing when `channel` already has a message with the
    /// exact same body (deduplicated notices). `Done(None)` ⇒ already posted.
    pub fn post_guarded_dedup(
        &mut self,
        guard: Option<&str>,
        channel: &str,
        body: &str,
        build_id: Option<&str>,
    ) -> Result<Guarded<Option<i64>>> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE channel_id = ?1 AND body = ?2)",
            rusqlite::params![channel, body],
            |r| r.get(0),
        )?;
        if exists {
            return Ok(Guarded::Done(None));
        }
        let id = Self::post_message_with_options_tx(
            &tx,
            channel,
            None,
            "system",
            body,
            &[],
            PostOptions {
                build_id,
                suppress_mentions: true,
                ..Default::default()
            },
            &now,
        )?;
        tx.commit()?;
        Ok(Guarded::Done(Some(id)))
    }

    /// Sets `pr_state = 'closed'` for a non-finished build (guarded).
    pub fn mark_forge_pr_closed(
        &mut self,
        guard: Option<&str>,
        build_id: &str,
    ) -> Result<Guarded<bool>> {
        self.close_pr(guard, build_id, None)
    }
    pub(crate) fn close_pr(
        &mut self,
        guard: Option<&str>,
        build_id: &str,
        selected: Option<&super::Change>,
    ) -> Result<Guarded<bool>> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, guard)? {
            return Ok(Guarded::Fenced);
        }
        let c = event_change(&tx, build_id, selected)?;
        let n = tx.execute(
            "UPDATE changes SET pr_state = 'closed' WHERE id = ?1 AND landing_state NOT IN ('merged','aborted')
               AND (pr_state IS NULL OR pr_state != 'closed')",
            params![c.id],
        )?;
        invalidate_queued_marker_tx(&tx, &c.id)?;
        if n > 0 {
            tx.execute(
                "UPDATE builds SET updated_at=? WHERE id=?",
                params![now, build_id],
            )?;
        }
        tx.commit()?;
        Ok(Guarded::Done(n > 0))
    }

    /// Whether a forge dedupe key has been recorded.
    pub fn forge_event_seen(&self, change_id: &str, dedupe_key: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM forge_events_seen WHERE dedupe_key = ?1 AND change_id=?2)",
            params![dedupe_key, change_id],
            |r| r.get(0),
        )?)
    }

    /// Active (non-finished) builds, ordered by build id: the forge watch's tracked set.
    pub fn list_forge_tracked_builds(&self) -> Result<Vec<Build>> {
        let mut stmt = self.conn().prepare(
            "SELECT * FROM build_compat WHERE change_count=1 AND status NOT IN ('merged', 'aborted') ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], row_to_build)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Records a queued forge merge (auto-merge / merge queue): approver, verified SHA and time,
    /// and `stage = 'merging'`. The build stays active until `event.pr_merged` finalizes it.
    ///
    /// Runs in one `BEGIN IMMEDIATE` transaction (forge.md §5.2):
    /// - if the row no longer names `req.requested` (relinked or cleared while `pr.merge` was in
    ///   flight) nothing is written and the result is [`QueuedMergeOutcome::Stale`];
    /// - otherwise the approval is written (latest wins) with the queued-PR marker, and
    ///   `req.notices` are posted in the same transaction unless the same PR was already queued
    ///   at the same SHA while still `merging` and not closed ([`QueuedMergeOutcome::AlreadyQueued`]).
    ///
    /// A notice whose channel does not exist is skipped; any other insert error rolls back the
    /// whole record, so the marker never commits without its notices.
    pub fn record_merge_queued(
        &mut self,
        req: &QueuedMergeRequest<'_>,
    ) -> Result<QueuedMergeOutcome> {
        let before = self.single_change(req.build_id)?.pr_head_sha;
        self.record_merge_queued_observed(req, before.as_deref())
    }
    pub(crate) fn record_merge_queued_observed(
        &mut self,
        req: &QueuedMergeRequest<'_>,
        before: Option<&str>,
    ) -> Result<QueuedMergeOutcome> {
        self.queue_change(req, before, None)
    }
    pub(crate) fn queue_change(
        &mut self,
        req: &QueuedMergeRequest<'_>,
        before: Option<&str>,
        selected: Option<&super::Change>,
    ) -> Result<QueuedMergeOutcome> {
        let tx = self.write_tx()?;
        let now = now_rfc3339();
        let row = tx
            .query_row(
                "SELECT * FROM build_compat WHERE id = ?1",
                params![req.build_id],
                row_to_build,
            )
            .optional()?
            .filter(|b| !matches!(b.status.as_str(), "merged" | "aborted"));
        let Some(row) = row else {
            bail!(
                "cannot record queued merge: build `{}` is missing or already finished",
                req.build_id
            );
        };
        super::coordination::no_pending(&tx, &row.id)?;
        let change = match selected {
            Some(c) => super::changes::by_id(&tx, &c.id)?,
            None => super::require_single_change_tx(&tx, &row.id)?,
        };
        anyhow::ensure!(
            change.build_id == row.id
                && matches!(change.landing_state.as_str(), "active" | "queued"),
            "inactive change"
        );
        let row = change.project(row);
        let current = PrIdentity::of(&row);
        if !req.requested.still_names(&current)
            || (row.pr_head_sha.as_deref() != before
                && row.pr_head_sha.as_deref() != Some(req.head_sha))
        {
            // Dropping `tx` rolls back; nothing was written.
            return Ok(QueuedMergeOutcome::Stale { current });
        }
        let tree = change.check_approval(&tx, req.approval, req.actor, Some(req.head_sha))?;
        let stored = change.merge_approval_json;
        let already_queued = super::evidence::check(&tx, "queue", &change.id).is_ok()
            && QueuedApprovalRecord::parse(stored.as_deref())
                .is_some_and(|rec| rec.queued_pr.as_ref() == Some(&current))
            && row.merge_approved_sha.as_deref() == Some(req.head_sha)
            && (row.stage == "merging"
                || row.change_count > 1
                || row.completion_mode == "explicit")
            && row.pr_state.as_deref() != Some("closed");
        let approval_json = serde_json::to_string(&QueuedApprovalRecord {
            approval: req.approval.clone(),
            queued_pr: Some(current),
        })?;
        tx.execute(
            "UPDATE changes
             SET merge_approved_by = ?2, merge_approved_sha = ?3, merge_approved_at = ?4,
                 merge_approval_json = ?5, pr_head_sha=?3, landing_state='queued'
             WHERE id = ?1",
            params![change.id, req.actor, req.head_sha, now, approval_json],
        )?;
        super::evidence::seal(&tx, "queue", &change.id, Some(&tree))?;
        tx.execute(
            "UPDATE builds SET stage=CASE WHEN completion_mode='automatic' AND ?=1 THEN 'merging' ELSE stage END,updated_at=? WHERE id=?",
            params![row.change_count,now, row.id],
        )?;
        if !already_queued {
            for post in req.notices {
                if Self::get_channel_tx(&tx, &normalize_channel_id(&post.channel))?.is_none() {
                    continue;
                }
                Self::post_message_with_options_tx(
                    &tx,
                    &post.channel,
                    None,
                    req.actor,
                    &post.body,
                    &[],
                    PostOptions {
                        build_id: Some(&row.id),
                        ..post.options
                    },
                    &now,
                )?;
            }
        }
        let build = tx.query_row(
            "SELECT * FROM build_compat WHERE id = ?1",
            params![row.id],
            row_to_build,
        )?;
        let build = super::changes::by_id(&tx, &change.id)?.project(build);
        tx.commit()?;
        Ok(if already_queued {
            QueuedMergeOutcome::AlreadyQueued(build)
        } else {
            QueuedMergeOutcome::Recorded(build)
        })
    }

    /// The approval recorded by [`Board::record_merge_queued`], if any.
    pub fn queued_merge_approval(&self, build_id: &str) -> Result<Option<ApprovalContext>> {
        let tx = self.conn.unchecked_transaction()?;
        queued_merge_approval_conn(&tx, build_id)
    }
}

fn unique_link(
    tx: &Transaction<'_>,
    c: &super::Change,
    number: Option<i64>,
    url: Option<&str>,
) -> Result<()> {
    anyhow::ensure!(
        !tx.prepare(
            "SELECT 1 FROM changes WHERE repository_id=? AND id<>?
         AND landing_state IN ('active','queued') AND (pr_number=? OR pr_url=?)"
        )?
        .exists(params![c.repository_id, c.id, number, url])?,
        "PR already linked to another active change"
    );
    Ok(())
}

fn event_change(
    tx: &Transaction<'_>,
    build: &str,
    selected: Option<&super::Change>,
) -> Result<super::Change> {
    let Some(c) = selected else {
        return super::require_single_change_tx(tx, build);
    };
    let c = c.current(tx)?;
    anyhow::ensure!(
        c.build_id == build && matches!(c.landing_state.as_str(), "queued" | "active"),
        "inactive PR binding"
    );
    Ok(c)
}
/// Verify before transferring approval to the landing journal.
pub(crate) fn queued_merge_approval_conn(
    conn: &rusqlite::Connection,
    build_id: &str,
) -> Result<Option<ApprovalContext>> {
    queued_for_change(conn, &super::require_single_change_tx(conn, build_id)?)
}
pub(crate) fn queued_for_change(
    conn: &rusqlite::Connection,
    c: &super::Change,
) -> Result<Option<ApprovalContext>> {
    if c.landing_state != "queued" {
        return Ok(None);
    }
    let (version, tree) = super::evidence::checked_version(conn, "queue", &c.id)?;
    let raw = c
        .merge_approval_json
        .as_deref()
        .context("missing queued approval")?;
    let record: QueuedApprovalRecord = serde_json::from_str(raw)?;
    let pr = PrIdentity {
        number: c.pr_number,
        url: c.pr_url.clone(),
    };
    let legacy_waiver = version == 0
        && record.approval.receipt_id.is_none()
        && record
            .approval
            .waived_reason
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    if !record.queued_pr.is_some_and(|p| p.still_names(&pr))
        || c.pr_head_sha != c.merge_approved_sha
        || c.merge_approved_sha.is_none()
        || c.merge_approved_by
            .as_deref()
            .is_none_or(|a| a.trim().is_empty())
        || (tree.is_none() && !legacy_waiver)
    {
        return Ok(None);
    }
    if let Some(id) = record.approval.receipt_id.as_deref() {
        super::evidence::check(conn, "receipt", id)?;
    }
    Ok(Some(record.approval))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::lifecycle::SUPERVISOR_LEASE;
    use tempfile::TempDir;

    fn board() -> (TempDir, Board) {
        let tmp = TempDir::new().unwrap();
        let board = Board::open_and_init(&tmp.path().join("board.db")).unwrap();
        (tmp, board)
    }

    fn build(board: &mut Board, slug: &str) -> Build {
        board
            .create_build(
                slug,
                None,
                "main",
                &format!("ab/{slug}"),
                &format!("/tmp/{slug}"),
                None,
                25,
            )
            .unwrap()
    }

    #[test]
    fn set_and_clear_pr_link() {
        let (_tmp, mut board) = board();
        build(&mut board, "a");
        let b = board
            .set_build_pr(
                "a",
                PrLinkUpdate::Set {
                    url: Some("https://github.com/o/r/pull/42".into()),
                    number: Some(42),
                },
            )
            .unwrap();
        assert_eq!(b.pr_number, Some(42));
        assert_eq!(b.pr_state.as_deref(), Some("open"));
        assert_eq!(b.pr_label().as_deref(), Some("PR #42 [open]"));

        // Cache a state + head, then relink the same PR: state kept, head kept.
        board
            .apply_forge_pr_observation(
                None,
                &b.id,
                &PrObservation {
                    state: Some("draft"),
                    head_sha: Some("abc"),
                    ..PrObservation::default()
                },
            )
            .unwrap();
        let b = board
            .set_build_pr(
                "a",
                PrLinkUpdate::Set {
                    url: Some("https://github.com/o/r/pull/42".into()),
                    number: Some(42),
                },
            )
            .unwrap();
        assert_eq!(b.pr_state.as_deref(), Some("draft"));
        assert_eq!(b.pr_head_sha.as_deref(), Some("abc"));

        // A different PR resets head and state.
        let b = board
            .set_build_pr(
                "a",
                PrLinkUpdate::Set {
                    url: Some("https://github.com/o/r/pull/43".into()),
                    number: Some(43),
                },
            )
            .unwrap();
        assert_eq!(b.pr_state.as_deref(), Some("open"));
        assert_eq!(b.pr_head_sha, None);

        // Number-only relink to a different number drops the stale URL.
        let b = board
            .set_build_pr(
                "a",
                PrLinkUpdate::Set {
                    url: None,
                    number: Some(44),
                },
            )
            .unwrap();
        assert_eq!(b.pr_url, None);
        assert_eq!(b.pr_number, Some(44));

        let b = board.set_build_pr("a", PrLinkUpdate::Clear).unwrap();
        assert!(!b.has_pr());
        assert_eq!(b.pr_state, None);
        assert_eq!(b.pr_head_sha, None);
    }

    #[test]
    fn pr_state_check_rejects_bogus_values() {
        let (_tmp, mut board) = board();
        let b = build(&mut board, "a");
        let err = board
            .conn()
            .execute(
                "UPDATE changes SET pr_state = 'bogus' WHERE build_id = ?1",
                params![b.id],
            )
            .unwrap_err();
        assert!(err.to_string().contains("CHECK"), "{err}");
    }

    #[test]
    fn observation_auto_attaches_and_ignores_finished_builds() {
        let (_tmp, mut board) = board();
        let b = build(&mut board, "a");
        let out = board
            .apply_forge_pr_observation(
                None,
                &b.id,
                &PrObservation {
                    url: Some("https://github.com/o/r/pull/7"),
                    number: Some(7),
                    state: Some("open"),
                    head_sha: Some("h1"),
                },
            )
            .unwrap()
            .done()
            .unwrap();
        assert!(out.attached);
        assert!(out.head_changed);
        let again = board
            .apply_forge_pr_observation(
                None,
                &b.id,
                &PrObservation {
                    url: Some("https://github.com/o/r/pull/7"),
                    number: Some(7),
                    state: Some("open"),
                    head_sha: Some("h1"),
                },
            )
            .unwrap()
            .done()
            .unwrap();
        assert_eq!(again, PrObservationOutcome::default());

        board.abort_build("a", "user", None).unwrap();
        let ignored = board
            .apply_forge_pr_observation(
                None,
                &b.id,
                &PrObservation {
                    state: Some("closed"),
                    ..PrObservation::default()
                },
            )
            .unwrap()
            .done()
            .unwrap();
        assert!(ignored.ignored_finished);
        let b = board.get_build_by_slug("a").unwrap().unwrap();
        assert_eq!(b.pr_state.as_deref(), Some("open"));
    }

    #[test]
    fn record_forge_event_posts_once_and_cascades_on_build_delete() {
        let (_tmp, mut board) = board();
        let b = build(&mut board, "a");
        let post = ForgePost {
            channel: "a".into(),
            body: "@lead:a CI failed".into(),
            options: PostOptions::default(),
        };
        let first = board
            .record_forge_event_and_post(
                None,
                "ci:1:abc:failed:test",
                &b.id,
                std::slice::from_ref(&post),
            )
            .unwrap();
        assert_eq!(first, Guarded::Done(true));
        let second = board
            .record_forge_event_and_post(None, "ci:1:abc:failed:test", &b.id, &[post])
            .unwrap();
        assert_eq!(second, Guarded::Done(false));
        let posts: i64 = board
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE channel_id = 'a' AND body LIKE '%CI failed%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(posts, 1);
        let change_id = board.single_change(&b.id).unwrap().id;
        assert!(
            board
                .forge_event_seen(&change_id, "ci:1:abc:failed:test")
                .unwrap()
        );

        // ON DELETE CASCADE removes the dedupe rows with the build.
        board
            .conn()
            .execute("DELETE FROM channels WHERE build_id = ?1", params![b.id])
            .unwrap();
        board
            .conn()
            .execute("DELETE FROM builds WHERE id = ?1", params![b.id])
            .unwrap();
        assert!(
            !board
                .forge_event_seen(&change_id, "ci:1:abc:failed:test")
                .unwrap()
        );
    }

    #[test]
    fn guarded_writes_are_fenced_for_a_foreign_supervisor_holder() {
        let (_tmp, mut board) = board();
        let b = build(&mut board, "a");
        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES (?1, 'sup|other', '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![SUPERVISOR_LEASE],
            )
            .unwrap();
        let fenced = board
            .apply_forge_pr_observation(
                Some("sup|me"),
                &b.id,
                &PrObservation {
                    state: Some("closed"),
                    ..PrObservation::default()
                },
            )
            .unwrap();
        assert!(fenced.is_fenced());
        let fenced = board
            .record_forge_event_and_post(Some("sup|me"), "k", &b.id, &[])
            .unwrap();
        assert!(fenced.is_fenced());
        assert!(
            !board
                .forge_event_seen(&board.single_change(&b.id).unwrap().id, "k")
                .unwrap()
        );
        assert!(
            board
                .mark_forge_pr_closed(Some("sup|me"), &b.id)
                .unwrap()
                .is_fenced()
        );
        let ok = board
            .record_forge_event_and_post(Some("sup|other"), "k", &b.id, &[])
            .unwrap();
        assert_eq!(ok, Guarded::Done(true));
    }

    #[test]
    fn tracked_builds_and_merge_queued() {
        let (_tmp, mut board) = board();
        let a = build(&mut board, "a");
        let _b = build(&mut board, "b");
        board.abort_build("b", "user", None).unwrap();
        let tracked = board.list_forge_tracked_builds().unwrap();
        assert_eq!(
            tracked.iter().map(|b| b.slug.as_str()).collect::<Vec<_>>(),
            vec!["a"]
        );
        let approval = crate::board::finalize::ApprovalContext {
            receipt_id: Some("vfy_1".into()),
            ..Default::default()
        };
        let requested = PrIdentity::default();
        // An empty requested identity never names the row's PR: stale, nothing written.
        let stale = board
            .record_merge_queued(&QueuedMergeRequest {
                build_id: &a.id,
                actor: "director",
                head_sha: "sha1",
                approval: &approval,
                requested: &requested,
                notices: &[],
            })
            .unwrap();
        assert!(matches!(stale, QueuedMergeOutcome::Stale { .. }));
        let a = link(
            &mut board,
            "a",
            Some("https://github.com/o/r/pull/1"),
            Some(1),
        );
        board
            .record_verify_receipt(&a.id, "vfy_1", "sha1", "tree", true, true, &[], "log")
            .unwrap();
        let q = record(&mut board, &a, &PrIdentity::of(&a), "sha1", &approval, &[]);
        let QueuedMergeOutcome::Recorded(q) = q else {
            panic!("{q:?}")
        };
        assert_eq!(q.stage, "merging");
        assert_eq!(q.status, "active");
        assert_eq!(q.merge_approved_by.as_deref(), Some("director"));
        assert_eq!(q.merge_approved_sha.as_deref(), Some("sha1"));
        // The queued-PR marker never leaks into the plain approval (or the journal).
        assert_eq!(
            board.queued_merge_approval(&a.id).unwrap(),
            Some(approval.clone())
        );
        assert!(
            board
                .record_merge_queued(&QueuedMergeRequest {
                    build_id: "bld_missing",
                    actor: "d",
                    head_sha: "x",
                    approval: &approval,
                    requested: &PrIdentity::of(&a),
                    notices: &[],
                })
                .is_err()
        );
    }

    fn link(board: &mut Board, slug: &str, url: Option<&str>, number: Option<i64>) -> Build {
        board
            .set_build_pr(
                slug,
                PrLinkUpdate::Set {
                    url: url.map(str::to_string),
                    number,
                },
            )
            .unwrap()
    }

    fn record(
        board: &mut Board,
        build: &Build,
        requested: &PrIdentity,
        sha: &str,
        approval: &ApprovalContext,
        notices: &[ForgePost],
    ) -> QueuedMergeOutcome {
        board
            .record_merge_queued(&QueuedMergeRequest {
                build_id: &build.id,
                actor: "director",
                head_sha: sha,
                approval,
                requested,
                notices,
            })
            .unwrap()
    }

    fn notices_for(slug: &str, label: &str) -> Vec<ForgePost> {
        let quiet = PostOptions {
            suppress_lead_wake: true,
            ..PostOptions::default()
        };
        // A new build's channel is its slug (ADR 028).
        ["merges".to_string(), slug.to_string()]
            .into_iter()
            .map(|channel| ForgePost {
                channel,
                body: format!("{label} for `{slug}` queued for merge"),
                options: quiet,
            })
            .collect()
    }

    fn queued_notice_count(board: &Board, label: &str) -> i64 {
        board
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE body LIKE ?1",
                params![format!("{label} for %queued for merge")],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn message_count(board: &Board) -> i64 {
        board
            .conn()
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap()
    }

    /// `(merge_approved_by, merge_approved_sha, merge_approval_json, stage)`.
    fn approval_row(
        board: &Board,
        id: &str,
    ) -> (Option<String>, Option<String>, Option<String>, String) {
        board
            .conn()
            .query_row(
                "SELECT merge_approved_by, merge_approved_sha, merge_approval_json, stage
                 FROM build_compat WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn pr_identity_still_names_table() {
        let id = |url: Option<&str>, number: Option<i64>| PrIdentity {
            url: url.map(str::to_string),
            number,
        };
        let a = Some("https://x/o/r/pull/1");
        let b = Some("https://x/o/r/pull/2");
        let cases = [
            (id(a, Some(1)), id(a, Some(1)), true),
            (id(a, None), id(a, Some(1)), true),
            (id(None, Some(1)), id(a, Some(1)), true),
            (id(a, Some(1)), id(a, Some(2)), false),
            (id(a, Some(1)), id(b, Some(1)), false),
            (id(a, None), id(b, None), false),
            (id(a, Some(1)), id(None, Some(1)), false),
            (id(a, Some(1)), id(None, None), false),
            (id(None, None), id(None, None), false),
            (id(None, None), id(a, Some(1)), false),
        ];
        for (requested, current, want) in cases {
            assert_eq!(
                requested.still_names(&current),
                want,
                "{requested:?} vs {current:?}"
            );
        }
        assert_eq!(id(a, Some(7)).label(), "PR #7");
        assert_eq!(
            id(Some("https://x/@director"), None).label(),
            "PR https://x/\u{FF20}director"
        );
        assert_eq!(id(None, None).label(), "no PR");
    }

    #[test]
    fn legacy_journal_keeps_history_without_sealing_obsolete_queue() -> anyhow::Result<()> {
        use crate::board::{evidence, finalize::FinalizeCommit};
        let (_tmp, mut board) = board();
        let b = build(&mut board, "a");
        board.record_verify_receipt(&b.id, "pass", "new", "tree", true, true, &[], "log")?;
        let mut commit = FinalizeCommit::local_merge(&b.id, "director", "new");
        commit.approval.receipt_id = Some("pass".into());
        board.commit_build_finalization(None, &commit)?;
        let id = board.single_change(&b.id)?.id;
        // Reproduce v4's retained approval columns after unlink and re-verification.
        let db = board.conn();
        db.execute_batch(
            "DELETE FROM evidence; DELETE FROM change_pins;
            UPDATE changes SET merge_approved_sha='old', merge_approval_json='{}'",
        )?;
        evidence::initialize(db)?;
        assert!(
            !db.prepare("SELECT 1 FROM evidence WHERE kind='queue'")?
                .exists([])?
        );
        assert_eq!(evidence::check(db, "journal", &id)?, None);
        assert_eq!(
            board.get_build_finalization(&b.id)?.unwrap().approval,
            commit.approval
        );
        db.execute_batch(
            "DELETE FROM evidence; DELETE FROM change_pins; UPDATE verify_receipts SET passed=0",
        )?;
        assert!(evidence::initialize(db).is_err());
        Ok(())
    }

    #[test]
    fn landing_commit_distinguishes_observation_from_relink() -> anyhow::Result<()> {
        use crate::board::finalize::{FinalizeCommit, FinalizeSource, ShaKind};
        use FinalizeSource::*;
        for (source, observed, number, allowed) in [
            (LocalMerge, "other", 42, true),
            (ForgeMerge, "approved", 42, true),
            (ForgeMerge, "other", 42, false),
            (ForgeMerge, "approved", 43, false),
            (MergeComplete, "other", 42, true),
            (ForgeEvent, "other", 42, true),
            (MergeComplete, "approved", 43, false),
            (ForgeEvent, "approved", 43, false),
        ] {
            let (_tmp, mut db) = board();
            build(&mut db, "a");
            let b = link(&mut db, "a", None, Some(42));
            let selected = db.single_change(&b.id)?;
            let mut commit = FinalizeCommit::local_merge(&b.id, "user", "landed");
            commit.source = source;
            commit.approved_sha = Some("approved".into());
            if source != LocalMerge {
                commit.pr_backed = true;
                commit.pr_number = Some(42);
                commit.sha_kind = ShaKind::ForgeMergeCommit;
            }
            if matches!(source, LocalMerge | ForgeMerge) {
                db.record_verify_receipt(
                    &b.id,
                    "receipt",
                    "approved",
                    "tree",
                    true,
                    true,
                    &[],
                    "log",
                )?;
                commit.approval.receipt_id = Some("receipt".into());
            }
            if commit.pr_backed {
                db.set_build_pr("a", PrLinkUpdate::Clear)?;
                assert!(db.commit_change(None, &commit, Some(&selected)).is_err());
                assert!(Board::journal_for(db.conn(), &selected.id)?.is_none());
                link(&mut db, "a", None, Some(42));
            }
            // The adapter returns after a watch poll has completed the PR link.
            if number != 42 {
                link(&mut db, "a", None, Some(number));
            }
            db.apply_forge_pr_observation(
                None,
                &b.id,
                &PrObservation {
                    url: Some(&format!("https://example.org/project/pull/{number}")),
                    number: Some(number),
                    head_sha: Some(observed),
                    state: Some("open"),
                },
            )?;
            let outcome = db.commit_change(None, &commit, Some(&selected));
            assert_eq!(
                outcome.is_ok(),
                allowed,
                "{source:?} {observed} {number}: {outcome:?}"
            );
            let journal = Board::journal_for(db.conn(), &selected.id)?;
            assert_eq!(journal.is_some(), allowed);
            if let Some(j) = journal {
                assert_eq!(j.approval, commit.approval);
            }
        }
        Ok(())
    }

    #[test]
    fn external_landing_survives_watch_invalidating_queue() -> anyhow::Result<()> {
        use crate::board::finalize::{FinalizeCommit, FinalizeSource, ShaKind};
        let (_tmp, mut db) = board();
        build(&mut db, "a");
        let b = link(&mut db, "a", None, Some(42));
        db.record_verify_receipt(&b.id, "old", "before", "tree", true, true, &[], "log")?;
        let approval = ApprovalContext {
            receipt_id: Some("old".into()),
            ..Default::default()
        };
        record(&mut db, &b, &PrIdentity::of(&b), "before", &approval, &[]);
        let selected = db.single_change(&b.id)?;
        assert_eq!(selected.landing_state, "queued");
        let commit = FinalizeCommit {
            source: FinalizeSource::MergeComplete,
            sha_kind: ShaKind::ForgeMergeCommit,
            approved_sha: Some("after".into()),
            pr_backed: true,
            pr_number: Some(42),
            ..FinalizeCommit::local_merge(&b.id, "user", "landed")
        };
        db.apply_forge_pr_observation(
            None,
            &b.id,
            &PrObservation {
                head_sha: Some("after"),
                ..Default::default()
            },
        )?;
        let active = db.single_change(&b.id)?;
        assert_eq!(active.landing_state, "active");
        db.commit_change(None, &commit, Some(&selected))?;
        let journal = Board::journal_for(db.conn(), &selected.id)?.unwrap();
        assert_eq!(journal.approval, ApprovalContext::default());
        Ok(())
    }

    #[test]
    fn concurrent_pr_head_refuses_queue_and_edited_queue_is_untrusted() {
        let (_tmp, mut board) = board();
        build(&mut board, "a");
        let a = link(&mut board, "a", None, Some(3));
        let pr = PrIdentity::of(&a);
        board
            .record_verify_receipt(&a.id, "vfy", "s1", "tree", true, true, &[], "log")
            .unwrap();
        let approval = ApprovalContext {
            receipt_id: Some("vfy".into()),
            ..Default::default()
        };
        let req = QueuedMergeRequest {
            build_id: &a.id,
            actor: "director",
            head_sha: "s1",
            approval: &approval,
            requested: &pr,
            notices: &[],
        };
        board
            .apply_forge_pr_observation(
                None,
                &a.id,
                &PrObservation {
                    head_sha: Some("observed"),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(matches!(
            board.record_merge_queued_observed(&req, None).unwrap(),
            QueuedMergeOutcome::Stale { .. }
        ));
        assert!(matches!(
            board
                .record_merge_queued_observed(&req, Some("observed"))
                .unwrap(),
            QueuedMergeOutcome::Recorded(_)
        ));
        assert_eq!(
            board.single_change(&a.id).unwrap().pr_head_sha.as_deref(),
            Some("s1")
        );
        board
            .conn()
            .execute("UPDATE changes SET merge_approved_by='impostor'", [])
            .unwrap();
        assert!(board.queued_merge_approval(&a.id).is_err());
    }

    #[test]
    fn record_merge_queued_dedupes_only_same_pr_same_sha() {
        let (_tmp, mut board) = board();
        build(&mut board, "a");
        let approval = ApprovalContext {
            receipt_id: Some("vfy_1".into()),
            ..Default::default()
        };
        let a = link(
            &mut board,
            "a",
            Some("https://github.com/o/r/pull/5"),
            Some(5),
        );
        let req_a = PrIdentity::of(&a);
        let na = notices_for("a", "PR #5");
        let check_plain = |board: &Board, approval: &ApprovalContext| {
            assert_eq!(
                board.queued_merge_approval(&a.id).unwrap(),
                Some(approval.clone()),
                "(h) the marker never leaks into ApprovalContext"
            );
        };

        board
            .record_verify_receipt(&a.id, "vfy_1", "s1", "tree", true, true, &[], "log")
            .unwrap();
        // (a) first record posts both notices.
        let out = record(&mut board, &a, &req_a, "s1", &approval, &na);
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #5"), 2);
        check_plain(&board, &approval);
        // (b) same PR, same SHA: no new notice.
        let out = record(&mut board, &a, &req_a, "s1", &approval, &na);
        assert!(
            matches!(out, QueuedMergeOutcome::AlreadyQueued(_)),
            "{out:?}"
        );
        assert_eq!(queued_notice_count(&board, "PR #5"), 2);
        check_plain(&board, &approval);
        // (c) a new SHA re-arms with evidence for that SHA.
        board
            .record_verify_receipt(&a.id, "vfy_2", "s2", "tree", true, true, &[], "log")
            .unwrap();
        let approval = ApprovalContext {
            receipt_id: Some("vfy_2".into()),
            ..approval
        };
        let out = record(&mut board, &a, &req_a, "s2", &approval, &na);
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #5"), 4);
        // (d) a closed PR re-arms.
        board
            .apply_forge_pr_observation(
                None,
                &a.id,
                &PrObservation {
                    state: Some("closed"),
                    ..PrObservation::default()
                },
            )
            .unwrap();
        assert_eq!(board.single_change(&a.id).unwrap().landing_state, "active");
        assert!(board.queued_merge_approval(&a.id).unwrap().is_none());
        let out = record(&mut board, &a, &req_a, "s2", &approval, &na);
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #5"), 6);
        check_plain(&board, &approval);

        // (e) a sequential relink to B re-arms at the same SHA; a repeat dedupes.
        let b = link(
            &mut board,
            "a",
            Some("https://github.com/o/r/pull/6"),
            Some(6),
        );
        let req_b = PrIdentity::of(&b);
        let nb = notices_for("a", "PR #6");
        let out = record(&mut board, &b, &req_b, "s2", &approval, &nb);
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #6"), 2);
        let out = record(&mut board, &b, &req_b, "s2", &approval, &nb);
        assert!(
            matches!(out, QueuedMergeOutcome::AlreadyQueued(_)),
            "{out:?}"
        );
        assert_eq!(queued_notice_count(&board, "PR #6"), 2);
        check_plain(&board, &approval);

        // (f) clear then relink to the same PR re-arms.
        board.set_build_pr("a", PrLinkUpdate::Clear).unwrap();
        assert!(board.queued_merge_approval(&a.id).unwrap().is_none());
        assert_eq!(approval_row(&board, &a.id).2, None);
        let b = link(
            &mut board,
            "a",
            Some("https://github.com/o/r/pull/6"),
            Some(6),
        );
        let out = record(&mut board, &b, &req_b, "s2", &approval, &nb);
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #6"), 4);

        // (g) edited JSON cannot supply approval or suppress a new notice.
        board
            .conn()
            .execute(
                "UPDATE changes SET merge_approval_json = ?2,landing_state=CASE WHEN landing_state='queued' THEN 'active' ELSE landing_state END WHERE build_id = ?1",
                params![a.id, serde_json::to_string(&approval).unwrap()],
            )
            .unwrap();
        assert!(board.queued_merge_approval(&a.id).unwrap().is_none());
        let out = record(&mut board, &b, &req_b, "s2", &approval, &nb);
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #6"), 6);
        check_plain(&board, &approval);
    }

    #[test]
    fn record_merge_queued_rejects_pr_relinked_during_rpc() {
        let (_tmp, mut board) = board();
        build(&mut board, "a");
        let approval = ApprovalContext {
            receipt_id: Some("vfy_1".into()),
            ..Default::default()
        };
        // 1. A queued once at S0: the row is `merging` with marker A.
        let a = link(
            &mut board,
            "a",
            Some("https://github.com/o/r/pull/5"),
            Some(5),
        );
        let req_a = PrIdentity::of(&a);
        board
            .record_verify_receipt(&a.id, "vfy_1", "s0", "tree", true, true, &[], "log")
            .unwrap();
        board
            .record_verify_receipt(&a.id, "vfy_2", "s1", "tree", true, true, &[], "log")
            .unwrap();
        let out = record(
            &mut board,
            &a,
            &req_a,
            "s0",
            &approval,
            &notices_for("a", "PR #5"),
        );
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)));

        // 2-3. The service snapshots A, then the build is relinked to B while `pr.merge(A)` is
        // still outstanding.
        let b = link(
            &mut board,
            "a",
            Some("https://github.com/o/r/pull/6"),
            Some(6),
        );
        let before = approval_row(&board, &a.id);
        let messages_before = message_count(&board);

        // 4. A's queued result is stale: nothing written, nothing posted.
        let newer = ApprovalContext {
            receipt_id: Some("vfy_2".into()),
            ..Default::default()
        };
        let out = record(
            &mut board,
            &a,
            &req_a,
            "s1",
            &newer,
            &notices_for("a", "PR #5"),
        );
        let QueuedMergeOutcome::Stale { current } = out else {
            panic!("{out:?}")
        };
        assert_eq!(current, PrIdentity::of(&b));
        assert_eq!(approval_row(&board, &a.id), before);
        assert_eq!(message_count(&board), messages_before);

        // 5. B's first approval at the same SHA is recorded and posted (not deduped).
        let req_b = PrIdentity::of(&b);
        let nb = notices_for("a", "PR #6");
        let out = record(&mut board, &b, &req_b, "s1", &newer, &nb);
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #6"), 2);
        let out = record(&mut board, &b, &req_b, "s1", &newer, &nb);
        assert!(
            matches!(out, QueuedMergeOutcome::AlreadyQueued(_)),
            "{out:?}"
        );

        // 6a. Clear during the "RPC": stale with an empty current identity.
        board.set_build_pr("a", PrLinkUpdate::Clear).unwrap();
        let before = approval_row(&board, &a.id);
        let out = record(&mut board, &b, &req_b, "s2", &newer, &nb);
        let QueuedMergeOutcome::Stale { current } = out else {
            panic!("{out:?}")
        };
        assert!(current.is_empty());
        assert_eq!(approval_row(&board, &a.id), before);

        // 6b. An observation that only fills a gap (number on a URL-only link) still names the
        // requested PR; the stored marker is the fuller identity.
        let url_only = link(
            &mut board,
            "a",
            Some("https://forge.example/x/review/abc"),
            None,
        );
        let req_url = PrIdentity::of(&url_only);
        board
            .apply_forge_pr_observation(
                None,
                &a.id,
                &PrObservation {
                    number: Some(9),
                    ..PrObservation::default()
                },
            )
            .unwrap();
        board
            .record_verify_receipt(&a.id, "vfy_3", "s3", "tree", true, true, &[], "log")
            .unwrap();
        let newer = ApprovalContext {
            receipt_id: Some("vfy_3".into()),
            ..newer
        };
        let out = record(&mut board, &url_only, &req_url, "s3", &newer, &[]);
        let QueuedMergeOutcome::Recorded(row) = out else {
            panic!("{out:?}")
        };
        let (_, _, json, _) = approval_row(&board, &a.id);
        let stored: QueuedApprovalRecord = serde_json::from_str(&json.unwrap()).unwrap();
        assert_eq!(stored.queued_pr, Some(PrIdentity::of(&row)));
        assert_eq!(row.pr_number, Some(9));

        // 6c. An observation that *replaces* a requested field (`obs.url.or(..)`) is stale.
        let req_full = PrIdentity::of(&row);
        board
            .apply_forge_pr_observation(
                None,
                &a.id,
                &PrObservation {
                    url: Some("https://forge.example/x/review/other"),
                    ..PrObservation::default()
                },
            )
            .unwrap();
        let before = approval_row(&board, &a.id);
        let out = record(&mut board, &row, &req_full, "s4", &newer, &[]);
        assert!(matches!(out, QueuedMergeOutcome::Stale { .. }), "{out:?}");
        assert_eq!(approval_row(&board, &a.id), before);
    }

    #[test]
    fn record_merge_queued_skips_missing_channel_but_commits_atomically() {
        let (_tmp, mut board) = board();
        build(&mut board, "a");
        let a = link(&mut board, "a", None, Some(3));
        board
            .record_verify_receipt(&a.id, "vfy", "s1", "tree", true, true, &[], "log")
            .unwrap();
        let notices = vec![
            ForgePost {
                channel: "merges".into(),
                body: "PR #3 for `a` queued for merge".into(),
                options: PostOptions::default(),
            },
            ForgePost {
                channel: "build-does-not-exist".into(),
                body: "PR #3 for `a` queued for merge".into(),
                options: PostOptions::default(),
            },
        ];
        let out = record(
            &mut board,
            &a,
            &PrIdentity::of(&a),
            "s1",
            &ApprovalContext {
                receipt_id: Some("vfy".into()),
                ..Default::default()
            },
            &notices,
        );
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #3"), 1);
        let (_, sha, json, stage) = approval_row(&board, &a.id);
        assert_eq!(sha.as_deref(), Some("s1"));
        assert_eq!(stage, "merging");
        assert!(json.unwrap().contains("queued_pr"));
    }

    #[test]
    fn record_merge_queued_rolls_back_on_notice_insert_failure() {
        let (_tmp, mut board) = board();
        build(&mut board, "a");
        let a = link(&mut board, "a", None, Some(3));
        board
            .record_verify_receipt(&a.id, "vfy", "s1", "tree", true, true, &[], "log")
            .unwrap();
        // Fail the *second* notice's insert (the build channel), after `#merges` succeeded.
        board
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_build_notice BEFORE INSERT ON main.messages
                 WHEN NEW.channel_id = 'a'
                 BEGIN SELECT RAISE(ABORT, 'injected notice failure'); END;",
            )
            .unwrap();
        let before = approval_row(&board, &a.id);
        let messages_before = message_count(&board);
        let err = board
            .record_merge_queued(&QueuedMergeRequest {
                build_id: &a.id,
                actor: "director",
                head_sha: "s1",
                approval: &ApprovalContext {
                    receipt_id: Some("vfy".into()),
                    ..Default::default()
                },
                requested: &PrIdentity::of(&a),
                notices: &notices_for("a", "PR #3"),
            })
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("injected notice failure"),
            "{err:#}"
        );
        assert_eq!(
            message_count(&board),
            messages_before,
            "no notice committed"
        );
        assert_eq!(
            approval_row(&board, &a.id),
            before,
            "no marker/stage committed"
        );

        // Once inserts work again the record (and both notices) commit together.
        board
            .conn()
            .execute_batch("DROP TRIGGER temp.fail_build_notice")
            .unwrap();
        let out = record(
            &mut board,
            &a,
            &PrIdentity::of(&a),
            "s1",
            &ApprovalContext {
                receipt_id: Some("vfy".into()),
                ..Default::default()
            },
            &notices_for("a", "PR #3"),
        );
        assert!(matches!(out, QueuedMergeOutcome::Recorded(_)), "{out:?}");
        assert_eq!(queued_notice_count(&board, "PR #3"), 2);
    }

    #[test]
    fn number_only_relink_completes_numberless_url_but_drops_stale_one() {
        let (_tmp, mut board) = board();
        build(&mut board, "a");
        link(
            &mut board,
            "a",
            Some("https://forge.example/x/review/abc"),
            None,
        );
        let b = link(&mut board, "a", None, Some(7));
        assert_eq!(
            b.pr_url.as_deref(),
            Some("https://forge.example/x/review/abc")
        );
        assert_eq!(b.pr_number, Some(7));

        link(&mut board, "a", Some("https://github.com/o/r/pull/5"), None);
        let b = board.set_build_pr("a", PrLinkUpdate::Clear).unwrap();
        assert!(!b.has_pr());
        link(&mut board, "a", Some("https://github.com/o/r/pull/5"), None);
        let b = link(&mut board, "a", None, Some(6));
        assert_eq!(b.pr_url, None, "a URL naming #5 is stale for #6");
        assert_eq!(b.pr_number, Some(6));

        link(&mut board, "a", Some("https://github.com/o/r/pull/5"), None);
        let b = link(&mut board, "a", None, Some(5));
        assert_eq!(b.pr_url.as_deref(), Some("https://github.com/o/r/pull/5"));
        assert_eq!(b.pr_number, Some(5));

        // An explicit different number on a numbered link still drops the URL.
        let b = link(&mut board, "a", None, Some(8));
        assert_eq!(b.pr_url, None);
        assert_eq!(b.pr_number, Some(8));
    }

    #[test]
    fn pr_label_marks_local_landing() {
        let (_tmp, mut board) = board();
        build(&mut board, "a");
        let b = link(&mut board, "a", None, Some(99));
        assert_eq!(b.pr_label().as_deref(), Some("PR #99 [open]"));
        let mut merged = b.clone();
        merged.status = "merged".into();
        assert_eq!(
            merged.pr_label().as_deref(),
            Some("PR #99 [open; landed locally]")
        );
        merged.pr_state = Some("merged".into());
        assert_eq!(merged.pr_label().as_deref(), Some("PR #99 [merged]"));
        assert_eq!(merged.pr_inline_label().as_deref(), Some("PR #99 merged"));
    }

    fn seed_legacy_builds_db(db_path: &std::path::Path) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tickets (
                id TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL CHECK (status IN ('triage', 'ready', 'in_progress', 'done', 'closed')),
                target_branch TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE builds (
                id TEXT PRIMARY KEY, slug TEXT NOT NULL UNIQUE, ticket_id TEXT REFERENCES tickets(id),
                target_branch TEXT NOT NULL, branch TEXT NOT NULL, worktree_path TEXT NOT NULL,
                status TEXT NOT NULL CHECK (status IN ('active', 'waiting', 'blocked', 'ready_to_merge', 'merged', 'aborted')),
                stage TEXT NOT NULL, summary TEXT NOT NULL DEFAULT '', head_sha TEXT,
                verify_receipt_id TEXT, verify_sha TEXT,
                verify_status TEXT NOT NULL DEFAULT 'none' CHECK (verify_status IN ('none', 'passed', 'failed', 'dirty')),
                blocked_reason TEXT, turns_used INTEGER NOT NULL DEFAULT 0, turns_budget INTEGER NOT NULL,
                merge_approved_by TEXT, merge_approved_sha TEXT, merge_approved_at TEXT,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE counters (name TEXT PRIMARY KEY, value INTEGER NOT NULL);
            INSERT INTO builds (id, slug, target_branch, branch, worktree_path, status, stage,
                summary, verify_status, turns_used, turns_budget, created_at, updated_at)
            VALUES ('bld_legacy', 'legacy', 'main', 'ab/legacy', '/tmp/legacy', 'active', 'coding',
                'In flight', 'none', 1, 20, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            "#,
        )
        .unwrap();
    }

    #[test]
    fn legacy_builds_gain_pr_columns_and_forge_tables_idempotently() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("board.db");
        seed_legacy_builds_db(&db);
        let mut board =
            Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()]).unwrap();
        assert!(Board::schema_is_current(board.conn()).unwrap());
        let legacy = board.get_build_by_slug("legacy").unwrap().unwrap();
        assert_eq!(legacy.summary, "In flight");
        assert!(!legacy.has_pr());
        for table in ["forge_events_seen", "build_finalizations"] {
            let exists: bool = board
                .conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    params![table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "{table} missing");
        }
        board
            .set_build_pr(
                "legacy",
                PrLinkUpdate::Set {
                    url: Some("https://github.com/o/r/pull/1".into()),
                    number: Some(1),
                },
            )
            .unwrap();
        drop(board);
        let board =
            Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()]).unwrap();
        assert_eq!(
            board
                .get_build_by_slug("legacy")
                .unwrap()
                .unwrap()
                .pr_number,
            Some(1)
        );
    }

    #[test]
    fn concurrent_open_of_legacy_db_migrates_once() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("board.db");
        seed_legacy_builds_db(&db);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let db = db.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let board =
                        Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()])
                            .expect("concurrent open");
                    assert!(board.get_build_by_slug("legacy").unwrap().is_some());
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let board =
            Board::open_with_checkouts(&db, false, &[crate::board::changes::fixture()]).unwrap();
        assert!(Board::schema_is_current(board.conn()).unwrap());
    }

    #[test]
    fn schema_is_not_current_when_only_a_forge_index_is_missing() {
        let (_tmp, board) = board();
        assert!(Board::schema_is_current(board.conn()).unwrap());
        board
            .conn()
            .execute("DROP INDEX idx_build_finalizations_incomplete", [])
            .unwrap();
        assert!(!Board::schema_is_current(board.conn()).unwrap());
        let db = board.path().to_path_buf();
        drop(board);
        let board = Board::open_with_checkouts(
            &db,
            false,
            &[crate::context::CheckoutBinding {
                main_root: "/fixture".into(),
                common_dir: "/fixture/.git".into(),
            }],
        )
        .unwrap();
        assert!(Board::schema_is_current(board.conn()).unwrap());
    }
}
