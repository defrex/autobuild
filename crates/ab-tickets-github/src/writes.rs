//! `ticket.create` / `ticket.update` (tickets.md §5.2–§5.4).
//!
//! Each write runs a **validation phase** (pure checks and GETs only; every
//! refusal happens here) and then a **write phase**. A stale reopened label
//! found during validation is healed by the planned writes, never by a
//! separate read-triggered PATCH. Failures *after* the first write (a
//! concurrent upstream edit, a post-write hydration error) are execution
//! failures and may leave earlier writes applied; their messages name what
//! was done.
//!
//! With `[tickets].scope_label` set, the target must be in scope before any
//! write, and every later issue response (PATCH, POST, read-back, re-fetch)
//! is checked before anything further is written, hydrated or returned
//! (tickets.md §5.3, "Scope during writes").

use std::sync::PoisonError;

use ab_ticket_protocol::{
    TicketCreateParams, TicketCreateResult, TicketUpdateParams, TicketUpdateResult,
};
use serde_json::json;

use crate::assignees::{check_login_form, verify_assignees};
use crate::error::AdapterError;
use crate::github::{GitHubRepo, is_http};
use crate::ids::{fmt_id, parse_id};
use crate::mapping::{
    Classified, Issue, Patch, Projection, Status, WriteParams, WritePlan, classify, is_scope_label,
    plan_write, refuse_reserved, to_wire, union_dedup_ci,
};
use crate::ops::{Ctx, LabelCheck, dropped_labels};
use crate::priority::{Priority, refuse_priority_labels};
use crate::refs::{parse_ref, require_local};
use crate::relations::{Edge, ParentWrite, RelCache, current_parent};
use crate::tree::{
    Kind, NODE_LABEL, NODE_LABEL_COLOR, NODE_LABEL_DESCRIPTION, is_node, refuse_node_label,
};

fn stand_in(name: &str) -> AdapterError {
    AdapterError::invalid_input(format!(
        "repository label `{name}` stands in for `node`; rename it to exactly `node` on GitHub"
    ))
}

/// Refuses managed labels in a raw label write; drops a redundant `node`
/// when the request also sets `kind: node`, and a redundant scope label (it
/// is always applied and kept).
fn check_labels(
    labels: &[String],
    kind: Option<Kind>,
    scope: Option<&str>,
) -> Result<Vec<String>, AdapterError> {
    refuse_reserved(labels)?;
    refuse_priority_labels(labels)?;
    let labels = refuse_node_label(labels, kind)?;
    Ok(match scope {
        Some(sc) => labels
            .into_iter()
            .filter(|l| !is_scope_label(l, sc))
            .collect(),
        None => labels,
    })
}

/// A failed post-PATCH check; `scope_lost` marks an observed loss of the
/// scope label (the PATCH itself was applied).
pub(crate) struct PatchFailure {
    pub err: AdapterError,
    pub scope_lost: bool,
}

impl From<PatchFailure> for AdapterError {
    fn from(f: PatchFailure) -> Self {
        f.err
    }
}

/// Labels minus `node` (any case): the managed label never goes through the
/// generic, case-insensitively memoized `ensure_labels`.
fn without_node(labels: &[String]) -> Vec<String> {
    labels
        .iter()
        .filter(|l| !l.eq_ignore_ascii_case(NODE_LABEL))
        .cloned()
        .collect()
}

fn not_found(n: u64) -> AdapterError {
    AdapterError::not_found(format!("ticket {} not found", fmt_id(n)))
}

/// A validated `ticket.update`.
struct UpdatePlan {
    issue: Issue,
    write: WritePlan,
    parent_write: Option<ParentWrite>,
    labels_to_ensure: Vec<String>,
    create_node: bool,
    cache: RelCache,
}

/// A validated `ticket.create`.
struct CreatePlan {
    title: String,
    body: String,
    status: Status,
    labels: Vec<String>,
    assignees: Vec<String>,
    blockers: Vec<Issue>,
    parent: Option<u64>,
    create_node: bool,
    staged: bool,
    cache: RelCache,
}

impl Ctx {
    fn check_target_branch(&self, branch: Option<&str>) -> Result<(), AdapterError> {
        match branch {
            Some(b) if b != self.cfg.base_branch => Err(AdapterError::unsupported(format!(
                "target_branch `{b}` unsupported by github adapter: tickets always target the base branch `{}`",
                self.cfg.base_branch
            ))),
            _ => Ok(()),
        }
    }

    /// Validation-phase inspection of the `node` label: `Ok(true)` when it
    /// must be created in the write phase. A different spelling (e.g.
    /// `Node`) is refused rather than silently reused.
    pub(crate) fn inspect_node_label(&self, gh: &GitHubRepo<'_>) -> Result<bool, AdapterError> {
        if *self
            .node_label_ok
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Ok(false);
        }
        match gh.label_name_raw(NODE_LABEL) {
            Ok(Some(name)) if name == NODE_LABEL => {
                self.set_node_label_ok();
                Ok(false)
            }
            Ok(Some(name)) => Err(stand_in(&name)),
            Ok(None) => Ok(true),
            Err(e) => Err(gh.map(&e)),
        }
    }

    fn set_node_label_ok(&self) {
        *self
            .node_label_ok
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
    }

    /// Write-phase creation of the exact `node` label. A 422 counts as
    /// success only if a re-read finds exactly `node`.
    pub(crate) fn create_node_label(&self, gh: &GitHubRepo<'_>) -> Result<(), AdapterError> {
        match gh.post_label_raw(NODE_LABEL, NODE_LABEL_COLOR, NODE_LABEL_DESCRIPTION) {
            Ok(()) => {}
            Err(e) if is_http(&e, 422) => match gh.label_name_raw(NODE_LABEL) {
                Ok(Some(name)) if name == NODE_LABEL => {}
                Ok(Some(name)) => return Err(stand_in(&name)),
                Ok(None) => return Err(gh.map(&e)),
                Err(e2) => return Err(gh.map(&e2)),
            },
            Err(e) => return Err(gh.map(&e)),
        }
        self.set_node_label_ok();
        Ok(())
    }

    /// Runs one PATCH and verifies GitHub kept the sent labels and
    /// assignees (`-32004` otherwise) and the scope label (`-32001`).
    pub(crate) fn run_patch(
        &self,
        gh: &GitHubRepo<'_>,
        n: u64,
        patch: &Patch,
        op: &str,
    ) -> Result<Issue, AdapterError> {
        let resp = self.send_patch(gh, n, patch)?;
        self.check_patch(op, patch, &resp)?;
        Ok(resp)
    }

    /// Sends one PATCH (no response checks).
    fn send_patch(
        &self,
        gh: &GitHubRepo<'_>,
        n: u64,
        patch: &Patch,
    ) -> Result<Issue, AdapterError> {
        gh.patch_issue(n, patch.to_json())
            .map_err(|e| match patch.failure_context {
                Some(ctx) => e.context(format!("{} {ctx}: ", fmt_id(n))),
                None => e,
            })
    }

    /// Verifies one PATCH response. With labels sent, the shared label
    /// classification decides between dropped labels and an observed scope
    /// loss; without, the scope check runs first, so a concurrent removal is
    /// never reported as a permissions problem.
    fn check_patch(&self, op: &str, patch: &Patch, resp: &Issue) -> Result<(), PatchFailure> {
        let lost = |ctx: &Self| PatchFailure {
            err: ctx.scope_lost(resp.number),
            scope_lost: true,
        };
        if let Some(sent) = &patch.labels {
            match self.classify_labels(&resp.label_names(), sent) {
                LabelCheck::Kept => {}
                LabelCheck::ScopeLost => return Err(lost(self)),
                LabelCheck::Dropped => {
                    return Err(PatchFailure {
                        err: dropped_labels(op, resp),
                        scope_lost: false,
                    });
                }
            }
        }
        if !self.in_scope(resp) {
            return Err(lost(self));
        }
        if let Some(sent) = &patch.assignees {
            verify_assignees(op, resp, sent).map_err(|err| PatchFailure {
                err,
                scope_lost: false,
            })?;
        }
        Ok(())
    }

    /// `POST …/dependencies/blocked_by`; a 422 is success only if a
    /// read-back finds the edge.
    pub(crate) fn attach_blocker(
        &self,
        gh: &GitHubRepo<'_>,
        n: u64,
        blocker: &Issue,
    ) -> Result<(), AdapterError> {
        match gh.add_blocked_by_raw(n, blocker.id) {
            Ok(()) => Ok(()),
            Err(e) if is_http(&e, 422) => {
                let edges = self.fetch_edges(gh, n)?;
                if has_edge(gh, &edges, blocker) {
                    Ok(())
                } else {
                    Err(gh.map(&e).context(format!(
                        "GitHub refused blocker {} for {}: ",
                        fmt_id(blocker.number),
                        fmt_id(n)
                    )))
                }
            }
            Err(e) => Err(gh.map(&e)),
        }
    }

    /// `POST /issues/{parent}/sub_issues`; a 422 is success only if the
    /// child now reads back with that parent (the fresh child is returned).
    fn attach_parent(
        &self,
        gh: &GitHubRepo<'_>,
        n: u64,
        child_db_id: u64,
        parent: u64,
    ) -> Result<Option<Issue>, AdapterError> {
        match gh.add_sub_issue_raw(parent, child_db_id) {
            Ok(()) => Ok(None),
            Err(e) if is_http(&e, 422) => {
                let child = gh.get_issue(n)?.ok_or_else(|| not_found(n))?;
                if current_parent(&child).is_some_and(|r| r.is_local(gh.slug) && r.number == parent)
                {
                    Ok(Some(child))
                } else {
                    Err(gh.map(&e).context(format!(
                        "GitHub refused to make {} a sub-issue of {}: ",
                        fmt_id(n),
                        fmt_id(parent)
                    )))
                }
            }
            Err(e) => Err(gh.map(&e)),
        }
    }

    // --- ticket.create ---

    pub fn create(&self, p: TicketCreateParams) -> Result<TicketCreateResult, AdapterError> {
        let gh = self.gate()?;
        let plan = self.validate_create(&gh, &p)?;
        self.execute_create(&gh, plan)
    }

    fn validate_create(
        &self,
        gh: &GitHubRepo<'_>,
        p: &TicketCreateParams,
    ) -> Result<CreatePlan, AdapterError> {
        // Pure checks: no request of any kind before these pass.
        if p.title.trim().is_empty() {
            return Err(AdapterError::invalid_input(
                "ticket title must not be empty",
            ));
        }
        let status = Status::parse_param(&p.status)?;
        let kind = p.kind.as_deref().map(Kind::parse_param).transpose()?;
        let labels = check_labels(&p.labels, kind, self.scope())?;
        let priority = p
            .priority
            .as_deref()
            .map(Priority::parse_param)
            .transpose()?;
        let raw_assignees: Vec<String> = if p.assignees.is_empty() {
            self.cfg.create_assignee.clone().into_iter().collect()
        } else {
            p.assignees.clone()
        };
        for a in &raw_assignees {
            check_login_form(a)?;
        }
        let mut blocker_numbers: Vec<u64> = Vec::new();
        for raw in &p.blocked_by {
            let b = require_local(&parse_ref(raw, gh.slug)?, gh.slug, "blockers")?;
            if !blocker_numbers.contains(&b) {
                blocker_numbers.push(b);
            }
        }
        let parent = p
            .parent_id
            .as_deref()
            .map(|r| require_local(&parse_ref(r, gh.slug)?, gh.slug, "parents"))
            .transpose()?;
        self.check_target_branch(p.target_branch.as_deref())?;

        // Network reads (GETs only).
        let assignees = if raw_assignees.is_empty() {
            Vec::new()
        } else {
            self.resolve_assignees(gh, &raw_assignees)?
        };
        let mut blockers = Vec::with_capacity(blocker_numbers.len());
        for b in blocker_numbers {
            match gh.get_issue(b)? {
                Some(i) if !i.is_pr() => {
                    if i.id == 0 {
                        return Err(AdapterError::upstream(format!(
                            "GitHub returned no database id for blocker {}",
                            fmt_id(b)
                        )));
                    }
                    blockers.push(i);
                }
                _ => {
                    return Err(AdapterError::invalid_input(format!(
                        "unknown blocker {}",
                        fmt_id(b)
                    )));
                }
            }
        }
        let mut cache = RelCache::new();
        if let Some(pn) = parent {
            self.check_parent_target(gh, &mut cache, pn)?;
        }
        let create_node = kind == Some(Kind::Node) && self.inspect_node_label(gh)?;

        let sl = &self.cfg.state_labels;
        let mut full = union_dedup_ci(&labels, &self.cfg.create_labels);
        if let Some(sc) = self.scope() {
            full = union_dedup_ci(&full, &[sc.to_string()]);
        }
        if let Some(l) = priority.and_then(Priority::label) {
            full = union_dedup_ci(&full, &[l.to_string()]);
        }
        if kind == Some(Kind::Node) {
            full = union_dedup_ci(&full, &[NODE_LABEL.to_string()]);
        }
        if let Some(l) = sl.for_status(status) {
            full = union_dedup_ci(&full, &[l.to_string()]);
        }
        Ok(CreatePlan {
            title: p.title.trim().to_string(),
            body: p.body.clone(),
            status,
            staged: status == Status::Ready && !blockers.is_empty(),
            labels: full,
            assignees,
            blockers,
            parent,
            create_node,
            cache,
        })
    }

    fn execute_create(
        &self,
        gh: &GitHubRepo<'_>,
        plan: CreatePlan,
    ) -> Result<TicketCreateResult, AdapterError> {
        let sl = &self.cfg.state_labels;
        let CreatePlan {
            title,
            body,
            status,
            labels,
            assignees,
            blockers,
            parent,
            create_node,
            staged,
            mut cache,
        } = plan;
        gh.ensure_labels(&without_node(&labels), sl)?;
        if create_node {
            self.create_node_label(gh)?;
        }
        let ready_label = sl.for_status(Status::Ready).unwrap_or_default().to_string();
        let initial: Vec<String> = if staged {
            labels
                .iter()
                .filter(|l| !l.eq_ignore_ascii_case(&ready_label))
                .cloned()
                .collect()
        } else {
            labels.clone()
        };
        let mut req = json!({ "title": title, "body": body, "labels": initial });
        if !assignees.is_empty() {
            req["assignees"] = json!(assignees);
        }
        let created = gh.create_issue(req)?;
        let n = created.number;
        let scope_lost_on_create = || {
            AdapterError::not_found(format!(
                "{} ({}) was created, but GitHub's response lacks the scope label `{}`; it is outside this tracker's scope, so no further writes were made",
                fmt_id(n),
                created.html_url,
                self.scope().unwrap_or_default()
            ))
        };
        match self.classify_labels(&created.label_names(), &initial) {
            LabelCheck::Kept => {}
            LabelCheck::ScopeLost => return Err(scope_lost_on_create()),
            LabelCheck::Dropped => {
                return Err(AdapterError::auth(format!(
                    "github create: token lacks triage/push access; labels were dropped on created issue {} ({}); it was left open — fix the token's permissions, then update or close it",
                    fmt_id(n),
                    created.html_url
                )));
            }
        }
        if !self.in_scope(&created) {
            return Err(scope_lost_on_create());
        }
        verify_assignees("create", &created, &assignees)?;
        let left_in = if staged || status.is_closed() {
            Status::Triage
        } else {
            status
        };
        let url = created.html_url.clone();
        let partial = |what: String| {
            format!(
                "{} ({url}) was created and left in {}, but {what} failed: ",
                fmt_id(n),
                left_in.as_str()
            )
        };
        let mut related = false;
        if let Some(pn) = parent {
            let what = || partial(format!("setting parent {}", fmt_id(pn)));
            let read_back = self
                .attach_parent(gh, n, created.id, pn)
                .map_err(|e| e.context(what()))?;
            if let Some(child) = read_back {
                self.guard_scope(&child).map_err(|e| e.context(what()))?;
            }
            related = true;
        }
        for b in &blockers {
            self.attach_blocker(gh, n, b).map_err(|e| {
                e.context(partial(format!("attaching blocker {}", fmt_id(b.number))))
            })?;
            related = true;
        }
        let mut issue = created;
        if staged {
            let patch = Patch {
                labels: Some(labels.clone()),
                ..Patch::default()
            };
            issue = self
                .run_patch(gh, n, &patch, "create")
                .map_err(|e| e.context(partial("applying the ready label".into())))?;
        } else if let Some(reason) = status.close_reason() {
            let closed = gh
                .patch_issue(n, json!({ "state": "closed", "state_reason": reason }))
                .map_err(|e| e.context(format!("{} created but closing failed: ", fmt_id(n))))?;
            let closed_ctx = format!("{} ({url}) was created and closed, but ", fmt_id(n));
            match self.classify_labels(&closed.label_names(), &labels) {
                LabelCheck::Kept => {}
                LabelCheck::ScopeLost => {
                    return Err(self.scope_lost(n).context(closed_ctx));
                }
                LabelCheck::Dropped => return Err(dropped_labels("create", &closed)),
            }
            self.guard_scope(&closed)
                .map_err(|e| e.context(&closed_ctx))?;
            issue = closed;
        }
        if related {
            issue = gh.get_issue(n)?.ok_or_else(|| not_found(n))?;
            self.guard_scope(&issue).map_err(|e| {
                e.context(format!(
                    "{} ({url}) was created as {}, but ",
                    fmt_id(n),
                    status.as_str()
                ))
            })?;
        }
        cache.insert(n, Some(issue.clone()));
        let rel = self.hydrate(gh, &issue, &mut cache, None)?;
        Ok(TicketCreateResult {
            ticket: to_wire(&issue, status, &rel, self.scope()),
            diagnostics: Vec::new(),
        })
    }

    // --- ticket.update ---

    pub fn update(&self, p: TicketUpdateParams) -> Result<TicketUpdateResult, AdapterError> {
        let gh = self.gate()?;
        let plan = self.validate_update(&gh, &p)?;
        self.execute_update(&gh, plan)
    }

    fn validate_update(
        &self,
        gh: &GitHubRepo<'_>,
        p: &TicketUpdateParams,
    ) -> Result<UpdatePlan, AdapterError> {
        // Pure checks.
        let n = parse_id(&p.id)?;
        if p.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
            return Err(AdapterError::invalid_input(
                "ticket title must not be empty",
            ));
        }
        let status = p.status.as_deref().map(Status::parse_param).transpose()?;
        let kind = p.kind.as_deref().map(Kind::parse_param).transpose()?;
        let labels = p
            .labels
            .as_deref()
            .map(|l| check_labels(l, kind, self.scope()))
            .transpose()?;
        let priority = p
            .priority
            .as_deref()
            .map(Priority::parse_param)
            .transpose()?;
        if let Some(a) = &p.assignees {
            for login in a {
                check_login_form(login)?;
            }
        }
        let parent: Option<Option<u64>> = match &p.parent_id {
            None => None,
            Some(None) => Some(None),
            Some(Some(raw)) => {
                let k = require_local(&parse_ref(raw, gh.slug)?, gh.slug, "parents")?;
                if k == n {
                    return Err(AdapterError::invalid_input(format!(
                        "{} cannot be its own parent",
                        fmt_id(n)
                    )));
                }
                Some(Some(k))
            }
        };
        self.check_target_branch(p.target_branch.as_deref())?;

        // Network reads (GETs and GraphQL only).
        let issue = gh.get_issue(n)?.ok_or_else(|| not_found(n))?;
        self.require_in_scope(&issue)?;
        let resolved = self.resolve_for_update(gh, &issue, status)?;
        let mut cache = RelCache::from([(n, Some(issue.clone()))]);
        if kind == Some(Kind::Work) && is_node(&issue) {
            self.check_demotion(gh, &issue)?;
        }
        let parent_write = match parent {
            None => None,
            Some(None) => self.plan_clear_parent(gh, &issue, &mut cache)?,
            Some(Some(k)) => self.plan_set_parent(gh, &issue, k, &mut cache)?,
        };
        if parent_write.is_some() && issue.id == 0 {
            return Err(AdapterError::upstream(format!(
                "GitHub returned no database id for {}",
                fmt_id(n)
            )));
        }
        let assignees = p
            .assignees
            .as_deref()
            .map(|a| self.resolve_assignees(gh, a))
            .transpose()?;
        let create_node =
            kind == Some(Kind::Node) && !is_node(&issue) && self.inspect_node_label(gh)?;
        let params = WriteParams {
            title: p.title.as_deref().map(|t| t.trim().to_string()),
            body: p.body.clone(),
            status,
            labels,
            priority,
            kind,
            assignees,
        };
        let write = plan_write(
            &issue,
            &self.cfg.state_labels,
            &resolved,
            &params,
            self.scope(),
        )?;
        let labels_to_ensure = without_node(
            &write
                .patches
                .iter()
                .filter_map(|p| p.labels.clone())
                .fold(Vec::new(), |acc, l| union_dedup_ci(&acc, &l)),
        );
        Ok(UpdatePlan {
            issue,
            write,
            parent_write,
            labels_to_ensure,
            create_node,
            cache,
        })
    }

    fn execute_update(
        &self,
        gh: &GitHubRepo<'_>,
        plan: UpdatePlan,
    ) -> Result<TicketUpdateResult, AdapterError> {
        let sl = &self.cfg.state_labels;
        let UpdatePlan {
            issue,
            write,
            parent_write,
            labels_to_ensure,
            create_node,
            mut cache,
        } = plan;
        let n = issue.number;
        if !write.patches.is_empty() {
            gh.seed_known(issue.label_names().iter());
            gh.ensure_labels(&labels_to_ensure, sl)?;
        }
        if create_node {
            self.create_node_label(gh)?;
        }

        let mut read_back = None;
        let mut parent_ctx = None;
        match parent_write {
            Some(ParentWrite::Set { parent }) => {
                read_back = self.attach_parent(gh, n, issue.id, parent)?;
                parent_ctx = Some(format!(
                    "{} parent set to {} but update failed: ",
                    fmt_id(n),
                    fmt_id(parent)
                ));
            }
            Some(ParentWrite::Clear { parent }) => {
                match gh.remove_sub_issue_raw(parent, issue.id) {
                    Ok(()) => {}
                    Err(e) if is_http(&e, 404) => {}
                    Err(e) => return Err(gh.map(&e)),
                }
                parent_ctx = Some(format!(
                    "{} removed from parent {} but update failed: ",
                    fmt_id(n),
                    fmt_id(parent)
                ));
            }
            None => {}
        }

        let with_parent_ctx = |e: AdapterError| match &parent_ctx {
            Some(ctx) => e.context(ctx),
            None => e,
        };
        if let Some(child) = &read_back {
            self.guard_scope(child).map_err(with_parent_ctx)?;
        }

        let mut last = issue;
        let m = write.patches.len();
        for (i, patch) in write.patches.iter().enumerate() {
            let resp = self.send_patch(gh, n, patch).map_err(with_parent_ctx)?;
            self.check_patch("update", patch, &resp).map_err(|f| {
                // The PATCH landed: name what a multi-step write left behind.
                let err = if f.scope_lost && m > 1 {
                    let left = if patch.state == Some("open") {
                        " (left reopened)"
                    } else {
                        ""
                    };
                    f.err.context(format!(
                        "{}: {} of {m} writes applied{left}; ",
                        fmt_id(n),
                        i + 1
                    ))
                } else {
                    f.err
                };
                with_parent_ctx(err)
            })?;
            last = resp;
        }

        let base = match (parent_write, read_back) {
            (None, _) => last,
            (Some(_), Some(fresh)) if write.patches.is_empty() => fresh,
            (Some(_), _) => {
                let fresh = gh.get_issue(n)?.ok_or_else(|| not_found(n))?;
                self.guard_scope(&fresh).map_err(with_parent_ctx)?;
                fresh
            }
        };
        let status = match write.projection {
            Projection::Status(s) => s,
            Projection::ClassifyClosed => match classify(&base, sl) {
                Classified::Closed { state, .. } => state,
                _ => {
                    return Err(AdapterError::upstream(format!(
                        "GitHub did not close {}; re-run the update",
                        fmt_id(n)
                    )));
                }
            },
        };
        cache.insert(n, Some(base.clone()));
        let rel = self.hydrate(gh, &base, &mut cache, None)?;
        Ok(TicketUpdateResult {
            ticket: to_wire(&base, status, &rel, self.scope()),
            diagnostics: Vec::new(),
        })
    }
}

/// Whether `edges` holds the local edge to `blocker` (same number and
/// database id).
pub(crate) fn has_edge(gh: &GitHubRepo<'_>, edges: &[Edge], blocker: &Issue) -> bool {
    edges
        .iter()
        .any(|e| e.r.is_local(gh.slug) && e.r.number == blocker.number && e.issue.id == blocker.id)
}
