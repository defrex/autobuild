//! Forge event routing (T-63, `docs/design/forge.md` §4): turns adapter push events into Board
//! state, deduplicated build-channel / `#merges` / `#escalations` posts and durable
//! finalization commits. Board-level and process-free so it is unit-testable.
//!
//! Every write carries the Supervisor ownership guard (B3); a [`Guarded::Fenced`] result aborts
//! routing. Every forge-sourced string interpolated into a post goes through [`ForgeText`] (A8);
//! core adds the routing mentions (`@lead:<slug>`, `@director`) as literals.

use std::collections::HashSet;
use std::path::Path;
use std::sync::mpsc;

use ab_forge_protocol::{
    CiState, DiagnosticLevel, EventCiStatus, EventDiagnostic, EventPrClosed, EventPrMerged,
    EventPrReview, EventPrUpdated, ForgeEvent,
};
use anyhow::Result;
use rusqlite::params;

use super::{ForgeText, short_sha};
use crate::board::finalize::{CommitOutcome, FinalizeSource};
use crate::board::forge::{ForgePost, Guarded, PrObservation};
use crate::board::queries::row_to_build;
use crate::board::{Board, Build, Change, PostOptions};
use crate::config::Config;
use crate::finalize::{FinalizeEnv, FinalizeRequest, FinalizeShas, finalize_commit_for};

/// Max review excerpt characters rendered into a post.
pub const EXCERPT_MAX_CHARS: usize = 500;
/// Max failed checks listed in a CI post.
pub const MAX_FAILED_CHECKS: usize = 10;

/// In-memory outage episodes (A7): each condition alerts once per episode.
#[derive(Debug, Default)]
pub struct DiagState {
    open: Vec<&'static str>,
    alerted: HashSet<&'static str>,
    logged: HashSet<String>,
}

impl DiagState {
    fn condition(code: &str) -> Option<&'static str> {
        match code {
            "upstream_unreachable" => Some("unreachable"),
            "rate_limited" => Some("rate_limited"),
            "auth_error" => Some("auth"),
            _ => None,
        }
    }
}

pub struct RouteCtx<'a> {
    pub repo_root: &'a Path,
    pub config: &'a Config,
    /// Supervisor holder (`None` only in Board-level tests without a lease).
    pub guard: Option<&'a str>,
    pub adapter_name: &'a str,
    pub nudge: Option<&'a mpsc::Sender<()>>,
    pub log: &'a dyn Fn(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteOutcome {
    /// Handled (posted, updated, committed or deduplicated).
    Routed,
    /// No matching build (or a finished build): logged and dropped (A4).
    Dropped,
    /// The supervisor lease is no longer ours: nothing was written.
    Fenced,
}

fn lead(slug: &str) -> String {
    format!("@lead:{slug}")
}

fn pr_label(n: Option<u64>) -> String {
    n.map(|n| format!("PR #{n}"))
        .unwrap_or_else(|| "PR".to_string())
}

fn url_part(url: Option<&str>) -> String {
    url.map(|u| format!(" ({})", ForgeText(u)))
        .unwrap_or_default()
}

/// A post to the build's channel (`channel` comes from [`Board::build_channel`], ADR 028).
fn build_post(channel: &str, body: String) -> ForgePost {
    ForgePost {
        channel: channel.to_string(),
        body,
        options: PostOptions::default(),
    }
}

fn merges_post(body: String) -> ForgePost {
    ForgePost {
        channel: "merges".to_string(),
        body,
        options: PostOptions::default(),
    }
}

/// Matches an event to a build (forge.md §4.1): `build_id`, else `pr_number`, else `branch`.
/// Candidates are non-finished builds; `include_merged` also matches merged builds by id or
/// branch (a duplicate `pr_merged` resumes or no-ops).
pub fn match_build(
    board: &Board,
    build_id: Option<&str>,
    pr_number: Option<u64>,
    branch: &str,
    include_merged: bool,
) -> Result<Option<Build>> {
    match_in_repo(board, None, build_id, pr_number, branch, include_merged)
}

/// Watch identifiers are hints only in the legacy lookup above. Mutations require
/// all supplied identifiers to agree in the watcher's repository.
fn match_event(
    board: &Board,
    ctx: &RouteCtx<'_>,
    id: Option<&str>,
    pr: Option<u64>,
    url: Option<&str>,
    branch: &str,
    merged: bool,
) -> Result<Option<(Build, Change)>> {
    let repo = crate::git::common_dir(ctx.repo_root)?;
    let url = url.filter(|s| !s.is_empty());
    let id = id.filter(|s| !s.is_empty());
    let number = pr.map(i64::try_from).transpose()?;
    if number.is_some()
        && url
            .and_then(crate::forge::parse_pr_number)
            .is_some_and(|n| Some(n) != number)
    {
        return Ok(None);
    }
    let mut q = board.conn().prepare(
        "SELECT c.id FROM changes c JOIN build_compat b ON b.id=c.build_id
      WHERE c.repository_id=? AND b.status!='aborted' AND c.landing_state!='aborted'
      AND (? OR (b.status!='merged' AND c.landing_state!='merged'))
      AND (?3 IS NULL OR c.id=?3 OR (b.change_count=1 AND (b.id=?3 OR b.slug=?3)))
      AND (?4='' OR c.branch=?4)
      AND (?5 IS NULL OR c.pr_number IS NULL OR c.pr_number=?5)
      AND (?6 IS NULL OR c.pr_url IS NULL OR c.pr_url=?6)
      AND (?3 IS NOT NULL OR ?4!='' OR c.pr_number=?5 OR c.pr_url=?6)
      AND NOT EXISTS (SELECT 1 FROM changes other WHERE other.repository_id=c.repository_id
        AND other.id<>c.id AND other.landing_state IN ('active','queued')
        AND (other.pr_number=?5 OR other.pr_url=?6)) LIMIT 2",
    )?;
    let mut rows = q.query_map(
        params![repo.to_str(), merged, id, branch, number, url],
        |r| r.get::<_, String>(0),
    )?;
    let Some(key) = rows.next().transpose()? else {
        return Ok(None);
    };
    if rows.next().transpose()?.is_some() {
        return Ok(None);
    }
    let c = crate::board::changes::by_id(board.conn(), &key)?;
    let Some(b) = board.get_build_by_slug(&c.build_id)? else {
        return Ok(None);
    };
    Ok(Some((c.project(b), c)))
}
fn owner(board: &Board, b: &Build) -> Result<String> {
    Ok(board
        .instance(&b.project_lead_instance_id)?
        .ok_or_else(|| anyhow::anyhow!("missing Project Lead"))?
        .address)
}

fn match_in_repo(
    board: &Board,
    repo: Option<&str>,
    build_id: Option<&str>,
    pr: Option<u64>,
    branch: &str,
    merged: bool,
) -> Result<Option<Build>> {
    if let Some(id) = build_id.filter(|s| !s.is_empty())
        && let Some(b) = board.get_build_by_slug(id)?
    {
        return Ok((b.status != "aborted"
            && (merged || b.status != "merged")
            && b.branch.is_some()
            && repo.is_none_or(|r| b.repository_id.as_deref() == Some(r)))
        .then_some(b));
    }
    // Keep ambiguous Builds in the candidate set until uniqueness is established.
    let mut stmt = board.conn().prepare(
        "SELECT b.* FROM changes c JOIN build_compat b ON b.id=c.build_id
    WHERE (?1 IS NULL OR c.repository_id=?1)
    AND CASE WHEN ?2 THEN b.status='merged' ELSE b.status NOT IN ('merged','aborted') END
    AND CASE WHEN ?3 IS NOT NULL THEN c.pr_number=?3 ELSE c.branch=?4 END LIMIT 2",
    )?;
    for (number, finished) in [(pr, false), (None, false), (None, true)] {
        if finished && !merged {
            break;
        }
        if number.is_none() && branch.is_empty() {
            continue;
        }
        let mut rows = stmt.query_map(params![repo, finished, number, branch], row_to_build)?;
        if let Some(b) = rows.next().transpose()? {
            return Ok((rows.next().is_none() && b.branch.is_some()).then_some(b));
        }
    }
    Ok(None)
}

/// Routes one decoded event. `diag` persists across events of one watch session.
pub fn route_event(
    board: &mut Board,
    ctx: &RouteCtx<'_>,
    diag: &mut DiagState,
    event: &ForgeEvent,
) -> Result<RouteOutcome> {
    match event {
        ForgeEvent::PrUpdated(ev) => route_pr_updated(board, ctx, ev),
        ForgeEvent::CiStatus(ev) => route_ci_status(board, ctx, ev),
        ForgeEvent::PrReview(ev) => route_pr_review(board, ctx, ev),
        ForgeEvent::PrMerged(ev) => route_pr_merged(board, ctx, ev),
        ForgeEvent::PrClosed(ev) => route_pr_closed(board, ctx, ev),
        ForgeEvent::Diagnostic(ev) => route_diagnostic(board, ctx, diag, ev),
    }
}

fn unmatched(ctx: &RouteCtx<'_>, method: &str, branch: &str) -> Result<RouteOutcome> {
    (ctx.log)(format!(
        "[ab up] [forge:{}] {method} for `{}` matched no active build; dropped",
        ForgeText(ctx.adapter_name),
        ForgeText(branch)
    ));
    Ok(RouteOutcome::Dropped)
}

fn fenced<T>(g: Guarded<T>) -> Option<T> {
    g.done()
}

fn route_pr_updated(
    board: &mut Board,
    ctx: &RouteCtx<'_>,
    ev: &EventPrUpdated,
) -> Result<RouteOutcome> {
    let pr = &ev.pr;
    let Some((build, selected)) = match_event(
        board,
        ctx,
        ev.build_id.as_deref(),
        Some(pr.number).filter(|n| *n > 0),
        Some(&pr.url),
        &ev.branch,
        false,
    )?
    else {
        return unmatched(ctx, "event.pr_updated", &ev.branch);
    };
    if (!pr.head_branch.is_empty() && pr.head_branch != selected.branch)
        || (!pr.base_branch.is_empty()
            && pr.base_branch != selected.target_branch
            && !ev.changes.iter().any(|v| v == "base_changed"))
    {
        return unmatched(ctx, "event.pr_updated", &ev.branch);
    }
    let build_ch = board.build_channel(&build)?;
    let obs = PrObservation {
        url: Some(pr.url.as_str()).filter(|u| !u.is_empty()),
        number: (pr.number > 0).then_some(pr.number as i64),
        state: pr.state.as_board_state(),
        head_sha: Some(pr.head_sha.as_str()).filter(|h| !h.is_empty()),
    };
    if fenced(board.observe(ctx.guard, &build.id, &obs, Some(&selected))?).is_none() {
        return Ok(RouteOutcome::Fenced);
    }
    let selected = crate::board::changes::by_id(board.conn(), &selected.id)?;
    let n = Some(pr.number).filter(|n| *n > 0);
    for change in &ev.changes {
        let (key_part, body) = match change.as_str() {
            "merge_conflict_detected" => (
                pr.head_sha.clone(),
                format!(
                    "{} {}{}: merge conflict detected with `{}` at head `{}`.",
                    lead(&build.slug),
                    pr_label(n),
                    url_part(Some(pr.url.as_str()).filter(|u| !u.is_empty())),
                    ForgeText(&pr.base_branch),
                    ForgeText(short_sha(&pr.head_sha, 7))
                ),
            ),
            "base_changed" => (
                pr.base_branch.clone(),
                format!(
                    "{} {}{}: base branch changed to `{}`; make sure it still targets `{}`.",
                    lead(&build.slug),
                    pr_label(n),
                    url_part(Some(pr.url.as_str()).filter(|u| !u.is_empty())),
                    ForgeText(&pr.base_branch),
                    build.target_branch.as_deref().unwrap_or("—")
                ),
            ),
            _ => continue,
        };
        let key = format!(
            "pr:{}:{}:{}",
            n.map(|n| n.to_string())
                .unwrap_or_else(|| build.branch.clone().unwrap_or_default()),
            change,
            key_part
        );
        if fenced(board.record_event(
            ctx.guard,
            &key,
            &build.id,
            &[build_post(&build_ch, body)],
            Some(&selected),
        )?)
        .is_none()
        {
            return Ok(RouteOutcome::Fenced);
        }
    }
    Ok(RouteOutcome::Routed)
}

fn route_ci_status(
    board: &mut Board,
    ctx: &RouteCtx<'_>,
    ev: &EventCiStatus,
) -> Result<RouteOutcome> {
    let Some((build, selected)) = match_event(
        board,
        ctx,
        ev.build_id.as_deref(),
        ev.pr_number,
        ev.pr_url.as_deref(),
        &ev.branch,
        false,
    )?
    else {
        return unmatched(ctx, "event.ci_status", &ev.branch);
    };
    let build_ch = board.build_channel(&build)?;
    let obs = PrObservation {
        url: ev.pr_url.as_deref().filter(|u| !u.is_empty()),
        number: ev.pr_number.map(|n| n as i64),
        state: None,
        head_sha: Some(ev.head_sha.as_str()).filter(|h| !h.is_empty()),
    };
    if fenced(board.observe(ctx.guard, &build.id, &obs, Some(&selected))?).is_none() {
        return Ok(RouteOutcome::Fenced);
    }
    let selected = crate::board::changes::by_id(board.conn(), &selected.id)?;
    let n = ev.pr_number.or(build.pr_number.map(|n| n as u64));
    let sha7 = ForgeText(short_sha(&ev.head_sha, 7)).to_string();
    let posts = match ev.state {
        CiState::Failed => {
            let checks: Vec<String> = ev
                .failed_checks
                .iter()
                .take(MAX_FAILED_CHECKS)
                .map(|c| format!("{}{}", ForgeText(&c.name), url_part(c.url.as_deref())))
                .collect();
            let more = ev.failed_checks.len().saturating_sub(MAX_FAILED_CHECKS);
            let more = if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            };
            let listing = if checks.is_empty() {
                ForgeText(&ev.summary).to_string()
            } else {
                checks.join(", ")
            };
            vec![build_post(
                &build_ch,
                format!(
                    "{} CI failed on {} at `{sha7}`: {listing}{more} — inspect with `gh run view --log-failed`.",
                    lead(&build.slug),
                    pr_label(n)
                ),
            )]
        }
        CiState::Passed => {
            let mut posts = vec![build_post(
                &build_ch,
                format!(
                    "{} CI passed on {} at `{sha7}`.",
                    lead(&build.slug),
                    pr_label(n)
                ),
            )];
            if build.status == "ready_to_merge" {
                posts.push(merges_post(format!(
                    "@{} CI passed on {} for `{}` (ready to merge).",
                    owner(board, &build)?,
                    pr_label(n),
                    build.slug
                )));
            }
            posts
        }
        _ => return Ok(RouteOutcome::Routed),
    };
    let mut names: Vec<&str> = ev.failed_checks.iter().map(|c| c.name.as_str()).collect();
    names.sort_unstable();
    let key = format!(
        "ci:{}:{}:{}:{}",
        n.map(|n| n.to_string())
            .unwrap_or_else(|| build.branch.clone().unwrap_or_default()),
        ev.head_sha,
        ev.state.as_str(),
        names.join(",")
    );
    Ok(
        match board.record_event(ctx.guard, &key, &build.id, &posts, Some(&selected))? {
            Guarded::Fenced => RouteOutcome::Fenced,
            Guarded::Done(_) => RouteOutcome::Routed,
        },
    )
}

fn excerpt(text: &str) -> String {
    let mut out: String = text.chars().take(EXCERPT_MAX_CHARS).collect();
    if text.chars().count() > EXCERPT_MAX_CHARS {
        out.push('…');
    }
    // Keep the quote on one line.
    out.replace(['\n', '\r'], " ")
}

fn route_pr_review(
    board: &mut Board,
    ctx: &RouteCtx<'_>,
    ev: &EventPrReview,
) -> Result<RouteOutcome> {
    let Some((build, selected)) = match_event(
        board,
        ctx,
        ev.build_id.as_deref(),
        ev.pr_number,
        ev.pr_url.as_deref(),
        &ev.branch,
        false,
    )?
    else {
        return unmatched(ctx, "event.pr_review", &ev.branch);
    };
    let build_ch = board.build_channel(&build)?;
    let n = ev.pr_number.or(build.pr_number.map(|n| n as u64));
    let key = format!(
        "review:{}:{}",
        n.map(|n| n.to_string())
            .unwrap_or_else(|| build.branch.clone().unwrap_or_default()),
        ev.event_id
    );
    // Agent-authored posts (forge.md §7.1, always) and suppressed bot activity are recorded
    // without a post or wake, so a replay or toggling the bot setting later never surfaces them.
    let silent =
        ev.agent_authored || (ctx.config.forge.github.ignore_bot_comments && ev.author_is_bot);
    let posts = if silent {
        Vec::new()
    } else {
        let state = ev
            .state
            .map(|s| format!(" ({})", s.as_str()))
            .unwrap_or_default();
        let url = ev
            .url
            .as_deref()
            .or(ev.pr_url.as_deref())
            .map(|u| format!(" — {}", ForgeText(u)))
            .unwrap_or_default();
        let quote = if ev.body_excerpt.trim().is_empty() {
            String::new()
        } else {
            format!(": > {}", ForgeText(&excerpt(&ev.body_excerpt)))
        };
        vec![build_post(
            &build_ch,
            format!(
                "{} New {} {} by {}{state}{quote}{url}",
                lead(&build.slug),
                pr_label(n),
                ev.kind.as_str(),
                ForgeText(&ev.author)
            ),
        )]
    };
    Ok(
        match board.record_event(ctx.guard, &key, &build.id, &posts, Some(&selected))? {
            Guarded::Fenced => RouteOutcome::Fenced,
            Guarded::Done(_) => RouteOutcome::Routed,
        },
    )
}

fn nudge(ctx: &RouteCtx<'_>) {
    if let Some(n) = ctx.nudge {
        let _ = n.send(());
    }
}

fn route_pr_merged(
    board: &mut Board,
    ctx: &RouteCtx<'_>,
    ev: &EventPrMerged,
) -> Result<RouteOutcome> {
    let Some((build, selected)) = match_event(
        board,
        ctx,
        ev.build_id.as_deref(),
        ev.pr_number,
        ev.pr_url.as_deref(),
        &ev.branch,
        true,
    )?
    else {
        return unmatched(ctx, "event.pr_merged", &ev.branch);
    };
    if ev.target_branch != selected.target_branch || ev.branch != selected.branch {
        return unmatched(ctx, "event.pr_merged", &ev.branch);
    }
    if selected.landing_state == "merged" {
        // A4: a duplicate resumes an incomplete journal (via the finalizer) or is a no-op.
        if Board::journal_for(board.conn(), &selected.id)?.is_some_and(|j| !j.is_complete()) {
            nudge(ctx);
        }
        return Ok(RouteOutcome::Routed);
    }
    let mut head = ev.head_sha.clone().filter(|v| !v.is_empty());
    let url = ev.pr_url.as_deref().filter(|u| !u.is_empty());
    let queued = selected.landing_state == "queued";
    // Branch matching alone cannot bind a URL-only approval to this event.
    let confirm_identity =
        queued && selected.pr_number.is_none() && selected.pr_url.is_some() && url.is_none();
    let mut number = ev.pr_number;
    if confirm_identity
        || (head.is_none()
            && (queued || build.change_count > 1 || build.completion_mode == "explicit"))
    {
        let got = crate::forge::client::ForgeAdapterClient::for_config(ctx.repo_root, ctx.config)?
            .pr_get(&ab_forge_protocol::PrGetParams {
                pr_number: ev.pr_number,
                pr_url: ev.pr_url.clone(),
                branch: Some(ev.branch.clone()),
                include_merge_status: false,
            })?;
        let Some(pr) = got.pr else {
            return unmatched(ctx, "event.pr_merged", &ev.branch);
        };
        selected.validate_pr(&pr)?;
        anyhow::ensure!(
            pr.merged
                && ev.pr_number.is_none_or(|n| n == pr.number)
                && url.is_none_or(|u| u == pr.url)
                && head.as_deref().is_none_or(|h| h == pr.head_sha),
            "cannot confirm merged PR identity and head for event"
        );
        number = Some(pr.number);
        head = Some(pr.head_sha);
    }
    if (build.change_count > 1 || build.completion_mode == "explicit")
        && ev.pr_number.is_none()
        && ev.pr_url.as_deref().is_none_or(str::is_empty)
    {
        return unmatched(ctx, "event.pr_merged", &ev.branch);
    }
    let merged_by = ev.merged_by.clone().filter(|s| !s.is_empty());
    let req = FinalizeRequest {
        source: FinalizeSource::ForgeEvent,
        actor: format!(
            "forge:{}",
            merged_by
                .as_deref()
                .map(super::neutralize_mentions)
                .unwrap_or_else(|| "external".into())
        ),
        // The PR stays in `pr_number`, the PR label and the journal; repeating it here made
        // `ab status` print "via PR #77 PR #77 [merged]".
        summary: "Merged into target branch via the forge".to_string(),
        shas: FinalizeShas::from_pr_fields(ev.merge_commit_sha.as_deref(), head.as_deref(), None),
        pr_backed: true,
        pr_number: number.map(i64::try_from).transpose()?.or(build.pr_number),
        merged_by,
        approval: Default::default(),
    };
    let env = FinalizeEnv {
        repo_root: ctx.repo_root,
        config: ctx.config,
    };
    let commit = finalize_commit_for(env, &build.id, &req);
    // The same commit point as `finalize_merged_build` (debug env hooks only on this path).
    crate::finalize::fire_env_point(&crate::finalize::FinalizePoint::BeforeCommit);
    match board.commit_change(ctx.guard, &commit, Some(&selected))? {
        Guarded::Fenced => Ok(RouteOutcome::Fenced),
        Guarded::Done(CommitOutcome::Committed { .. }) => {
            (ctx.log)(format!(
                "[ab up] [forge:{}] `{}` merged upstream; finalizing",
                ForgeText(ctx.adapter_name),
                build.slug
            ));
            nudge(ctx);
            Ok(RouteOutcome::Routed)
        }
        Guarded::Done(CommitOutcome::AlreadyMerged { journal, .. }) => {
            if journal.is_some_and(|j| !j.is_complete()) {
                nudge(ctx);
            }
            Ok(RouteOutcome::Routed)
        }
    }
}

fn route_pr_closed(
    board: &mut Board,
    ctx: &RouteCtx<'_>,
    ev: &EventPrClosed,
) -> Result<RouteOutcome> {
    let Some((build, selected)) = match_event(
        board,
        ctx,
        ev.build_id.as_deref(),
        ev.pr_number,
        ev.pr_url.as_deref(),
        &ev.branch,
        false,
    )?
    else {
        return unmatched(ctx, "event.pr_closed", &ev.branch);
    };
    let build_ch = board.build_channel(&build)?;
    let n = ev.pr_number.or(build.pr_number.map(|n| n as u64));
    let who = ev
        .closed_by
        .as_deref()
        .map(|w| format!(" by {}", ForgeText(w)))
        .unwrap_or_default();
    let mut posts = vec![build_post(
        &build_ch,
        format!(
            "{} {} was closed without merging{who}.",
            lead(&build.slug),
            pr_label(n)
        ),
    )];
    if build.status == "ready_to_merge" {
        posts.push(merges_post(format!(
            "@{} {} for `{}` was closed without merging{who}.",
            owner(board, &build)?,
            pr_label(n),
            build.slug
        )));
    }
    let key = format!(
        "closed:{}:{}",
        n.map(|n| n.to_string())
            .unwrap_or_else(|| build.branch.clone().unwrap_or_default()),
        ev.closed_at.as_deref().unwrap_or("na")
    );
    if fenced(board.record_event(ctx.guard, &key, &build.id, &posts, Some(&selected))?).is_none() {
        return Ok(RouteOutcome::Fenced);
    }
    Ok(
        match board.close_pr(ctx.guard, &build.id, Some(&selected))? {
            Guarded::Fenced => RouteOutcome::Fenced,
            Guarded::Done(_) => RouteOutcome::Routed,
        },
    )
}

fn route_diagnostic(
    board: &mut Board,
    ctx: &RouteCtx<'_>,
    diag: &mut DiagState,
    ev: &EventDiagnostic,
) -> Result<RouteOutcome> {
    let log_key = format!("{}:{}:{}", ev.level.as_str(), ev.code, ev.message);
    if diag.logged.len() > 1024 {
        diag.logged.clear();
    }
    if diag.logged.insert(log_key) {
        (ctx.log)(format!(
            "[ab up] [forge:{}] [{}:{}] {}",
            ForgeText(ctx.adapter_name),
            ev.level.as_str(),
            ForgeText(&ev.code),
            ForgeText(&ev.message)
        ));
    }
    let name = ForgeText(ctx.adapter_name).to_string();
    if ev.code == "upstream_recovered" {
        let cleared: Vec<&'static str> = diag
            .open
            .drain(..)
            .filter(|c| diag.alerted.contains(c))
            .collect();
        diag.alerted.clear();
        if cleared.is_empty() {
            return Ok(RouteOutcome::Routed);
        }
        let body = format!(
            "Forge adapter `{name}` recovered ({} cleared).",
            cleared.join(", ")
        );
        return Ok(
            match board.post_guarded(ctx.guard, "escalations", &body, PostOptions::default())? {
                Guarded::Fenced => RouteOutcome::Fenced,
                Guarded::Done(_) => RouteOutcome::Routed,
            },
        );
    }
    let Some(cond) = DiagState::condition(&ev.code) else {
        return Ok(RouteOutcome::Routed);
    };
    if ev.level == DiagnosticLevel::Info || diag.open.contains(&cond) {
        return Ok(RouteOutcome::Routed);
    }
    let body = format!(
        "Forge adapter `{name}`: {} — {}. Agents can land locally with `ab merge approve <slug> --local` until it recovers.",
        ForgeText(&ev.code),
        ForgeText(&ev.message)
    );
    match board.post_guarded(ctx.guard, "escalations", &body, PostOptions::default())? {
        Guarded::Fenced => Ok(RouteOutcome::Fenced),
        Guarded::Done(_) => {
            diag.open.push(cond);
            diag.alerted.insert(cond);
            Ok(RouteOutcome::Routed)
        }
    }
}

#[cfg(test)]
mod tests;
