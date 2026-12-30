//! `pr.get`, `pr.create` and `pr.merge` (forge.md §6.3).
//!
//! `pr.create` POSTs first and, on a non-rate-limited `422`, re-queries the open
//! PRs for `head -> base`: a match (an existing or concurrently created PR) is
//! returned unchanged with `existing: true`.
//!
//! `pr.merge` applies one reconciliation function, in a fixed merged-first
//! order, to **every** fetch of the PR: the pre-check and each re-fetch after
//! a PUT `409`/`405`/`422` or a GraphQL error. A PR that is already merged
//! always yields `already_merged` (with a diagnostic when it landed at a head
//! other than the verified one) and nothing further is sent.

use ab_forge_protocol::{
    PrCreateParams, PrCreateResult, PrGetParams, PrGetResult, PrMergeParams, PrMergeResult,
    PrMergeStatus,
};
use ab_github::{GitHubApiError, Method, RestOutcome, RestRequest, encode_path_segment};
use serde_json::{Value, json};

use crate::config::MERGE_METHODS;
use crate::ctx::{Ctx, Repo};
use crate::error::AdapterError;
use crate::model::{PullInfo, parse_pr_url, pull_from_json};

/// Most GitHub API calls one `pr.merge` makes, on its longest path: PR `GET` pre-check →
/// repository metadata `GET` (method `auto`, uncached) → `PUT` merge → re-fetch after a `405` →
/// GraphQL auto-merge mutation → re-fetch after a GraphQL error. The `200` path is
/// `GET` → metadata → `PUT` → branch `DELETE` (4 calls).
///
/// This bounds API *calls*, not HTTP sends or wall time:
/// - each call may refresh its credential and resend once after a `401` (`ab-github`), so one
///   call can be two HTTP requests;
/// - the `gh auth token` refresh subprocess has no timeout of its own;
/// - rate limits fail fast instead of sleeping.
///
/// The host's [`ab_forge_protocol::PR_MERGE_TIMEOUT`] (420s) is a *chosen* budget that covers
/// this many calls at [`ab_github::transport::REQUEST_TIMEOUT`] (60s) each plus 60s for spawn,
/// auth and slack. A `401` resend on every call (720s+) is out of scope: the adapter then
/// answers late and the host reports that the merge may have landed (forge.md §4.5, §5.2).
/// `tests/server.rs` counts the calls on the longest path, so adding one fails a test and forces
/// this budget to be revisited.
pub const MAX_PR_MERGE_API_CALLS: u32 = 6;

const AUTO_MERGE_MUTATION: &str = "mutation($id:ID!,$oid:GitObjectID!,$m:PullRequestMergeMethod!){\
enablePullRequestAutoMerge(input:{pullRequestId:$id, expectedHeadOid:$oid, mergeMethod:$m}){\
pullRequest{ number autoMergeRequest{ enabledAt } } } }";

/// `GET /repos/{o}/{r}/pulls/{n}`; `Ok(None)` on 404/410.
pub fn get_pull(repo: &Repo<'_>, number: u64) -> Result<Option<PullInfo>, GitHubApiError> {
    match repo
        .client
        .get_json::<Value>(&format!("{}/pulls/{number}", repo.base()))
    {
        Ok(v) => pull_from_json(&v)
            .map(Some)
            .map_err(|message| GitHubApiError::Decode { message }),
        Err(e) if matches!(e.status(), Some(404 | 410)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Resolves a `pr_url` to a number in this repository.
fn number_from_url(repo: &Repo<'_>, url: &str) -> Result<u64, AdapterError> {
    let parsed = parse_pr_url(url).ok_or_else(|| {
        AdapterError::invalid_input(
            "malformed PR URL; expected https://github.com/{owner}/{repo}/pull/{number}",
        )
    })?;
    if !parsed.owner.eq_ignore_ascii_case(repo.slug.owner())
        || !parsed.repo.eq_ignore_ascii_case(repo.slug.name())
    {
        return Err(AdapterError::invalid_input(format!(
            "PR URL belongs to another repository (this adapter serves {})",
            repo.slug
        )));
    }
    Ok(parsed.number)
}

/// `pr.get`: by `pr_number` > `pr_url` > `branch`.
pub fn pr_get(ctx: &Ctx, p: PrGetParams) -> Result<PrGetResult, AdapterError> {
    let repo = ctx.gate()?;
    let number = match (p.pr_number, p.pr_url.as_deref(), p.branch.as_deref()) {
        (Some(n), _, _) => n,
        (None, Some(url), _) => number_from_url(&repo, url)?,
        (None, None, Some(branch)) if !branch.trim().is_empty() => {
            match find_by_branch(&repo, branch).map_err(|e| ctx.map_err(&e))? {
                Some(n) => n,
                None => {
                    return Ok(PrGetResult {
                        merge_status: None,
                        pr: None,
                        diagnostics: vec![format!("no pull request found for branch `{branch}`")],
                    });
                }
            }
        }
        _ => {
            return Err(AdapterError::invalid_input(
                "pr.get needs one of pr_number, pr_url or branch",
            ));
        }
    };
    match get_pull(&repo, number).map_err(|e| ctx.map_err(&e))? {
        Some(pr) => Ok(PrGetResult {
            merge_status: if p.include_merge_status
                && !pr.wire.merged
                && matches!(
                    pr.wire.state,
                    ab_forge_protocol::PrState::Open | ab_forge_protocol::PrState::Draft
                ) {
                Some(merge_status(ctx, &repo, &pr)?)
            } else {
                None
            },
            pr: Some(pr.wire),
            diagnostics: Vec::new(),
        }),
        None => Ok(PrGetResult {
            merge_status: None,
            pr: None,
            diagnostics: vec![format!("pull request #{number} not found in {}", repo.slug)],
        }),
    }
}

/// The newest open PR for `{owner}:{branch}`, else the newest of any state
/// (`state=all`, so already-merged PRs are found by `ab merge complete`).
fn find_by_branch(repo: &Repo<'_>, branch: &str) -> Result<Option<u64>, GitHubApiError> {
    let req = RestRequest::get(format!("{}/pulls", repo.base()))
        .query("state", "all")
        .query("head", format!("{}:{branch}", repo.slug.owner()))
        .query("sort", "updated")
        .query("direction", "desc")
        .query("per_page", "10");
    let body = match repo.client.rest(req)? {
        RestOutcome::Modified(resp) => resp.body,
        RestOutcome::NotModified { .. } => {
            return Err(GitHubApiError::Decode {
                message: "unexpected 304 Not Modified for an unconditional request".into(),
            });
        }
    };
    let items = body.as_array().cloned().unwrap_or_default();
    let number = |v: &Value| v.get("number").and_then(Value::as_u64);
    Ok(items
        .iter()
        .find(|v| v.get("state").and_then(Value::as_str) == Some("open"))
        .and_then(number)
        .or_else(|| items.first().and_then(number)))
}

/// `pr.create`: open a PR for `head -> base`, or return the open one unchanged.
pub fn pr_create(ctx: &Ctx, p: PrCreateParams) -> Result<PrCreateResult, AdapterError> {
    let repo = ctx.gate()?;
    let head = p.head.trim();
    let base = p.base.trim();
    let title = p.title.trim();
    for (name, value) in [("head", head), ("base", base), ("title", title)] {
        if value.is_empty() {
            return Err(AdapterError::invalid_input(format!(
                "pr.create needs a non-empty {name}"
            )));
        }
    }
    if head.contains(':') {
        return Err(AdapterError::invalid_input(
            "pr.create head must be a branch in this repository; fork heads (`owner:branch`) are not supported",
        ));
    }
    let post = RestRequest::new(Method::Post, format!("{}/pulls", repo.base())).json(json!({
        "title": title,
        "head": head,
        "base": base,
        "body": p.body,
        "draft": p.draft,
    }));
    match repo.client.rest(post) {
        Ok(RestOutcome::Modified(resp)) => {
            let pr = pull_from_json(&resp.body).map_err(|message| {
                ctx.map_err(&GitHubApiError::Decode {
                    message: format!("create pull request response: {message}"),
                })
            })?;
            Ok(create_result(pr, false))
        }
        Ok(RestOutcome::NotModified { .. }) => Err(AdapterError::upstream(
            "unexpected 304 Not Modified from the create pull request endpoint",
        )),
        Err(e) if e.status() == Some(422) && !e.is_rate_limited() => {
            match find_open_pull(&repo, head, base).map_err(|e| ctx.map_err(&e))? {
                Some(pr) => Ok(create_result(pr, true)),
                None => {
                    let mut message = format!(
                        "GitHub refused to create the pull request: {}",
                        e.message().unwrap_or("validation failed")
                    );
                    if !e.details().is_empty() {
                        message.push_str(": ");
                        message.push_str(&e.details().join("; "));
                    }
                    Err(AdapterError::invalid_input(message))
                }
            }
        }
        Err(e) => Err(ctx.map_err(&e)),
    }
}

fn create_result(pr: PullInfo, existing: bool) -> PrCreateResult {
    PrCreateResult {
        number: pr.wire.number,
        url: pr.wire.url,
        head_sha: pr.wire.head_sha,
        state: pr.wire.state,
        existing,
    }
}

/// The newest open PR for `{owner}:{head}` into `base`.
fn find_open_pull(
    repo: &Repo<'_>,
    head: &str,
    base: &str,
) -> Result<Option<PullInfo>, GitHubApiError> {
    let req = RestRequest::get(format!("{}/pulls", repo.base()))
        .query("state", "open")
        .query("head", format!("{}:{head}", repo.slug.owner()))
        .query("base", base)
        .query("per_page", "10");
    let body = match repo.client.rest(req)? {
        RestOutcome::Modified(resp) => resp.body,
        RestOutcome::NotModified { .. } => {
            return Err(GitHubApiError::Decode {
                message: "unexpected 304 Not Modified for an unconditional request".into(),
            });
        }
    };
    let Some(items) = body.as_array() else {
        return Err(GitHubApiError::Decode {
            message: "open pull request list is not a JSON array".into(),
        });
    };
    items
        .first()
        .map(|v| pull_from_json(v).map_err(|message| GitHubApiError::Decode { message }))
        .transpose()
}

/// A terminal `pr.merge` outcome.
type Outcome = Result<PrMergeResult, AdapterError>;

/// The fixed-order reconciliation (steps 4–5 only on the pre-check).
fn reconcile(pr: &PullInfo, head_sha: &str, precheck: bool) -> Result<(), Outcome> {
    let w = &pr.wire;
    if w.merged {
        let mut res = PrMergeResult {
            status: PrMergeStatus::AlreadyMerged,
            head_sha: Some(w.head_sha.clone()),
            merge_commit_sha: w.merge_commit_sha.clone(),
            message: None,
            diagnostics: Vec::new(),
        };
        if w.head_sha != head_sha {
            let d = format!(
                "PR #{} was merged at head {}, which differs from the verified head {head_sha}",
                w.number, w.head_sha
            );
            res.message = Some(d.clone());
            res.diagnostics.push(d);
        }
        return Err(Ok(res));
    }
    if w.state == ab_forge_protocol::PrState::Closed {
        return Err(Err(AdapterError::not_mergeable(format!(
            "PR #{} is closed",
            w.number
        ))));
    }
    if w.head_sha != head_sha {
        return Err(Err(AdapterError::sha_mismatch(&w.head_sha, head_sha)));
    }
    if precheck {
        if w.state == ab_forge_protocol::PrState::Draft {
            return Err(Err(AdapterError::not_mergeable(format!(
                "PR #{} is a draft; mark it ready for review first",
                w.number
            ))));
        }
        if w.mergeable == Some(false) {
            return Err(Err(AdapterError::not_mergeable(format!(
                "PR #{} has a merge conflict with {}",
                w.number, w.base_branch
            ))));
        }
    }
    Ok(())
}

fn check_binding(pr: &PullInfo, p: &PrMergeParams, number: u64) -> Result<(), AdapterError> {
    if p.expected_head_branch
        .as_ref()
        .is_some_and(|v| v != &pr.wire.head_branch)
        || p.expected_base_branch
            .as_ref()
            .is_some_and(|v| v != &pr.wire.base_branch)
        || p.pr_url.as_ref().is_some_and(|u| u != &pr.wire.url)
        || pr.wire.number != number
    {
        return Err(AdapterError::invalid_input(
            "PR identity or branch mismatch",
        ));
    }
    Ok(())
}

/// Re-fetches after a failed mutation and reconciles (steps 1–3).
fn refetch(
    ctx: &Ctx,
    repo: &Repo<'_>,
    number: u64,
    head_sha: &str,
    p: &PrMergeParams,
) -> Result<PullInfo, Outcome> {
    match get_pull(repo, number) {
        Ok(Some(pr)) => {
            check_binding(&pr, p, number).map_err(Err)?;
            reconcile(&pr, head_sha, false).map(|()| pr)
        }
        Ok(None) => Err(Err(AdapterError::not_found(format!(
            "pull request #{number} not found in {}",
            repo.slug
        )))),
        Err(e) => Err(Err(ctx.map_err(&e))),
    }
}

/// `pr.merge`.
pub fn pr_merge(ctx: &Ctx, p: PrMergeParams) -> Outcome {
    let repo = ctx.gate()?;
    let number = match (p.pr_number, p.pr_url.as_deref()) {
        (Some(n), _) => n,
        (None, Some(url)) => number_from_url(&repo, url)?,
        (None, None) => {
            return Err(AdapterError::invalid_input(
                "pr.merge needs pr_number or pr_url",
            ));
        }
    };
    let head_sha = p.head_sha.trim().to_owned();
    if head_sha.is_empty() {
        return Err(AdapterError::invalid_input(
            "pr.merge needs a non-empty head_sha",
        ));
    }
    let method = p
        .method
        .as_deref()
        .map(|m| m.trim().to_ascii_lowercase())
        .unwrap_or_else(|| ctx.cfg.merge_method.clone());
    if !MERGE_METHODS.contains(&method.as_str()) {
        return Err(AdapterError::invalid_input(format!(
            "unknown merge method `{method}`; expected auto, merge, squash or rebase"
        )));
    }
    let auto_merge = p.auto_merge.unwrap_or(ctx.cfg.auto_merge);
    let delete = p.delete_branch.unwrap_or(ctx.cfg.delete_branch_on_merge);

    // 1. Pre-check.
    let mut pr = match get_pull(&repo, number).map_err(|e| ctx.map_err(&e))? {
        Some(pr) => pr,
        None => {
            return Err(AdapterError::not_found(format!(
                "pull request #{number} not found in {}",
                repo.slug
            )));
        }
    };
    check_binding(&pr, &p, number)?;
    if let Err(outcome) = reconcile(&pr, &head_sha, true) {
        return outcome;
    }
    // 2. Method.
    let mut diagnostics = Vec::new();
    let method = if method == "auto" {
        resolve_auto_method(ctx, &repo, &mut diagnostics)?
    } else {
        method
    };
    // 3. PUT.
    let put = RestRequest::new(Method::Put, format!("{}/pulls/{number}/merge", repo.base()))
        .json(json!({ "sha": head_sha, "merge_method": method }));
    let gated_message = match repo.client.rest(put) {
        Ok(RestOutcome::Modified(resp)) => {
            let merge_commit_sha = resp
                .body
                .get("sha")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if delete {
                delete_head_branch(&repo, &pr, &mut diagnostics);
            }
            return Ok(PrMergeResult {
                status: PrMergeStatus::Merged,
                head_sha: Some(head_sha),
                merge_commit_sha,
                message: None,
                diagnostics,
            });
        }
        Ok(RestOutcome::NotModified { .. }) => {
            return Err(AdapterError::upstream(
                "unexpected 304 Not Modified from the merge endpoint",
            ));
        }
        Err(e) => match e.status() {
            Some(code @ (405 | 409 | 422)) if !e.is_rate_limited() => {
                let message = e.message().unwrap_or("merge refused").to_owned();
                pr = match refetch(ctx, &repo, number, &head_sha, &p) {
                    Ok(pr) => pr,
                    Err(outcome) => return with_diagnostics(outcome, diagnostics),
                };
                match code {
                    409 => {
                        return Err(AdapterError::sha_mismatch(&pr.wire.head_sha, &head_sha));
                    }
                    422 => {
                        return Err(AdapterError::not_mergeable(format!(
                            "GitHub refused the merge: {message}"
                        )));
                    }
                    _ => message,
                }
            }
            _ => return Err(ctx.map_err(&e)),
        },
    };
    // Gated (405): branch protection or a merge queue.
    if !auto_merge {
        return Err(AdapterError::not_mergeable(format!(
            "GitHub refused the merge (branch protection or merge queue): {gated_message}; set `[forge.github].auto_merge = true` or pass --auto to queue it"
        )));
    }
    let Some(node_id) = pr.node_id.clone() else {
        return Err(AdapterError::upstream(
            "pull request has no node_id; cannot enable auto-merge",
        ));
    };
    let variables = json!({
        "id": node_id,
        "oid": head_sha,
        "m": method.to_ascii_uppercase(),
    });
    match repo.client.graphql(AUTO_MERGE_MUTATION, variables) {
        Ok(_) => Ok(PrMergeResult {
            status: PrMergeStatus::Queued,
            head_sha: Some(head_sha),
            merge_commit_sha: None,
            message: Some(format!(
                "auto-merge enabled for PR #{number}; it lands when GitHub's requirements pass"
            )),
            diagnostics,
        }),
        Err(e @ GitHubApiError::GraphQl(_)) => {
            if let Err(outcome) = refetch(ctx, &repo, number, &head_sha, &p) {
                return with_diagnostics(outcome, diagnostics);
            }
            Err(AdapterError::not_mergeable(format!(
                "GitHub refused to enable auto-merge: {}",
                e.message().unwrap_or("unknown GraphQL error")
            )))
        }
        Err(e) => Err(ctx.map_err(&e)),
    }
}

fn with_diagnostics(outcome: Outcome, diagnostics: Vec<String>) -> Outcome {
    outcome.map(|mut res| {
        res.diagnostics.extend(diagnostics);
        res
    })
}

/// `auto` → the first allowed of squash > merge > rebase (cached repo GET).
fn resolve_auto_method(
    ctx: &Ctx,
    repo: &Repo<'_>,
    diagnostics: &mut Vec<String>,
) -> Result<String, AdapterError> {
    let cached = ctx
        .repo_meta
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let meta = match cached {
        Some(meta) => meta,
        None => {
            let meta: Value = repo
                .client
                .get_json(&repo.base())
                .map_err(|e| ctx.map_err(&e))?;
            *ctx.repo_meta
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(meta.clone());
            meta
        }
    };
    let flags = [
        ("allow_squash_merge", "squash"),
        ("allow_merge_commit", "merge"),
        ("allow_rebase_merge", "rebase"),
    ];
    let known: Vec<(bool, &str)> = flags
        .iter()
        .filter_map(|(k, m)| meta.get(*k).and_then(Value::as_bool).map(|b| (b, *m)))
        .collect();
    if known.is_empty() {
        diagnostics.push(
            "repository merge settings are not visible to this token; using merge method `merge`"
                .into(),
        );
        return Ok("merge".into());
    }
    known
        .iter()
        .find(|(allowed, _)| *allowed)
        .map(|(_, m)| (*m).to_owned())
        .ok_or_else(|| {
            AdapterError::not_mergeable(
                "the repository allows no merge method (squash, merge and rebase are all disabled)",
            )
        })
}

/// Best-effort remote head deletion after a `200` merge. Never fails it.
fn delete_head_branch(repo: &Repo<'_>, pr: &PullInfo, diagnostics: &mut Vec<String>) {
    let full = repo.slug.to_string();
    match pr.head_repo.as_deref() {
        Some(head) if head.eq_ignore_ascii_case(&full) => {}
        Some(_) => {
            diagnostics.push(format!(
                "head branch `{}` lives in a fork; not deleting it",
                pr.wire.head_branch
            ));
            return;
        }
        None => {
            diagnostics.push(format!(
                "head repository of PR #{} is gone; not deleting `{}`",
                pr.wire.number, pr.wire.head_branch
            ));
            return;
        }
    }
    if pr.wire.head_branch.is_empty() {
        return;
    }
    let path = pr
        .wire
        .head_branch
        .split('/')
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    let req = RestRequest::new(
        Method::Delete,
        format!("{}/git/refs/heads/{path}", repo.base()),
    );
    match repo.client.rest(req) {
        Ok(_) => {}
        Err(e) if matches!(e.status(), Some(404 | 422)) && !e.is_rate_limited() => {}
        Err(e) => diagnostics.push(format!(
            "merged, but deleting remote branch `{}` failed: {e}",
            pr.wire.head_branch
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::MAX_PR_MERGE_API_CALLS;
    use std::time::Duration;

    #[test]
    fn pr_merge_api_call_budget_fits_host_timeout() {
        // A guard on the constants only; `tests/server.rs` counts the real calls.
        let slack = Duration::from_secs(60);
        assert!(
            ab_github::transport::REQUEST_TIMEOUT * MAX_PR_MERGE_API_CALLS + slack
                <= ab_forge_protocol::PR_MERGE_TIMEOUT
        );
    }
}

fn merge_status(
    ctx: &Ctx,
    repo: &Repo<'_>,
    pull: &PullInfo,
) -> Result<ab_forge_protocol::MergeStatus, AdapterError> {
    use crate::pages::{PageError, Shape, fetch_chain};
    use ab_forge_protocol::{CiState, MergeCiStatus as Ci, MergeStatus};
    let fetch = |path: String, shape| {
        fetch_chain(
            repo.client,
            &ab_github::EtagCache::new(),
            &format!("{}/{path}?per_page=100", repo.base()),
            shape,
            &mut || true,
            &mut vec![],
        )
        .map(|chain| chain.items)
        .map_err(|e| match e {
            PageError::Api(a) => ctx.map_err(&a),
            other => AdapterError::upstream(other.to_string()),
        })
    };
    let sha = encode_path_segment(&pull.wire.head_sha);
    let checks = fetch(
        format!("commits/{sha}/check-runs"),
        Shape::Object("check_runs"),
    )?;
    let statuses = fetch(format!("commits/{sha}/status"), Shape::Object("statuses"))?;
    let reviews = fetch(format!("pulls/{}/reviews", pull.wire.number), Shape::Array)?;
    let ci = match crate::ci::aggregate(&checks, &statuses) {
        None => Ci::None,
        Some(c) if !c.failed.is_empty() => Ci::Failed,
        Some(c) => match c.state {
            CiState::Passed => Ci::Passed,
            CiState::Failed => Ci::Failed,
            CiState::Pending => Ci::Pending,
            _ => Ci::Unknown,
        },
    };
    Ok(MergeStatus {
        head_sha: pull.wire.head_sha.clone(),
        ci,
        human_changes_requested: objections(&reviews)?,
        auto_merge_enabled: Some(pull.auto_merge_enabled),
    })
}

fn objections(reviews: &[Value]) -> Result<bool, AdapterError> {
    let mut blocking = std::collections::HashSet::new();
    for r in reviews {
        if crate::model::is_bot(r.get("user"))
            || crate::model::is_agent_authored(r["body"].as_str().unwrap_or_default())
        {
            continue;
        }
        // Deleted accounts have no stable identity. Their approval cannot
        // supersede another review, and an outstanding objection still blocks.
        if r.get("user").is_some_and(Value::is_null) {
            match r["state"].as_str() {
                Some("CHANGES_REQUESTED") => return Ok(true),
                Some("APPROVED" | "DISMISSED" | "COMMENTED" | "PENDING") => continue,
                _ => return Err(AdapterError::upstream("unknown review state")),
            }
        }
        let login = r["user"]["login"]
            .as_str()
            .ok_or_else(|| AdapterError::upstream("missing reviewer"))?
            .to_ascii_lowercase();
        match r["state"].as_str() {
            Some("CHANGES_REQUESTED") => {
                blocking.insert(login);
            }
            Some("APPROVED") => {
                blocking.remove(&login);
            }
            Some("COMMENTED" | "PENDING" | "DISMISSED") => {}
            _ => return Err(AdapterError::upstream("unknown review state")),
        }
    }
    Ok(!blocking.is_empty())
}

#[test]
fn comments_do_not_withdraw_objections() {
    let review = |s| json!({"user":{"login":"person"},"state":s});
    assert!(!objections(&[review("DISMISSED")]).unwrap());
    assert!(objections(&[review("CHANGES_REQUESTED"), review("DISMISSED")]).unwrap());
    assert!(objections(&[json!({"user":null,"state":"CHANGES_REQUESTED"})]).unwrap());
    assert!(!objections(&[json!({"user":null,"state":"COMMENTED"})]).unwrap());
    let mut list = vec![
        review("CHANGES_REQUESTED"),
        review("COMMENTED"),
        review("PENDING"),
    ];
    assert!(objections(&list).unwrap());
    list.push(review("APPROVED"));
    assert!(!objections(&list).unwrap());
}
