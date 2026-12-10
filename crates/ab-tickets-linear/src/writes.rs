//! `ticket.create` / `ticket.update` (tickets.md §6.5): a validation phase
//! of pure checks and reads (every refusal happens there), then a write
//! phase. Failures after the first issue write are execution failures whose
//! message names what was already done.

use ab_ticket_protocol::{
    TicketCreateParams, TicketCreateResult, TicketUpdateParams, TicketUpdateResult,
};
use serde_json::{Map, Value, json};

use crate::NODE_LABEL;
use crate::error::AdapterError;
use crate::ids::{IssueRef, parse_ref};
use crate::labels;
use crate::mapping::{
    Gone, classify, is_scope, status_of, to_wire, visible_labels, write_priority,
};
use crate::model::{Issue, decode_field};
use crate::ops::{Api, Ctx};
use crate::queries;
use crate::status::Status;
use crate::team::Team;
use crate::users;

/// Most ancestors walked when checking a parent for cycles.
pub const MAX_ANCESTOR_HOPS: usize = 10;

/// How a write response's labels compare with what the write expected
/// (tickets.md §6.4, "Scope during writes").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelCheck {
    Kept,
    ScopeLost,
    Dropped,
}

fn dedup_ci(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in names {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(&n)) {
            out.push(n);
        }
    }
    out
}

/// Classifies a label-sending write's response `got` against the labels
/// before the write (`prior`) and those `added` / `removed`. Concurrent
/// additions by others are tolerated.
pub fn check_labels(
    scope: Option<&str>,
    got: &[String],
    prior: &[String],
    added: &[String],
    removed: &[String],
) -> LabelCheck {
    let has = |n: &str| got.iter().any(|g| g.eq_ignore_ascii_case(n));
    let added_ok = added.iter().all(|a| has(a));
    let removed_ok = removed.iter().all(|r| !has(r));
    let scope_ok = scope.is_none_or(has);
    if added_ok && removed_ok && scope_ok {
        return LabelCheck::Kept;
    }
    if got.is_empty() {
        return LabelCheck::Dropped;
    }
    let expected: Vec<&String> = prior
        .iter()
        .chain(added)
        .filter(|l| !removed.iter().any(|r| r.eq_ignore_ascii_case(l)))
        .filter(|l| !is_scope(l, scope))
        .collect();
    let rest_ok = added.iter().filter(|a| !is_scope(a, scope)).all(|a| has(a));
    if !scope_ok && !expected.is_empty() && rest_ok && removed_ok {
        LabelCheck::ScopeLost
    } else {
        LabelCheck::Dropped
    }
}

/// The raw label list of a write: trimmed, deduplicated, the scope label
/// dropped as redundant, `node` refused.
fn raw_labels(ctx: &Ctx, labels: &[String]) -> Result<Vec<String>, AdapterError> {
    let mut out = Vec::new();
    for l in labels {
        let t = l.trim();
        if t.is_empty() {
            return Err(AdapterError::invalid_input("labels must be non-empty"));
        }
        if t.eq_ignore_ascii_case(NODE_LABEL) {
            return Err(AdapterError::invalid_input(format!(
                "`{t}` is managed by Autobuild; set --kind node (or work) instead"
            )));
        }
        if is_scope(t, ctx.scope()) {
            continue;
        }
        out.push(t.to_string());
    }
    Ok(dedup_ci(out))
}

fn parse_kind(kind: Option<&str>) -> Result<Option<bool>, AdapterError> {
    match kind {
        None => Ok(None),
        Some("node") => Ok(Some(true)),
        Some("work") => Ok(Some(false)),
        Some(other) => Err(AdapterError::invalid_input(format!(
            "unknown kind {:?} (expected work or node)",
            ab_ticket_protocol::sanitize_display(other)
        ))),
    }
}

impl Ctx {
    pub(crate) fn check_target_branch(&self, tb: Option<&str>) -> Result<(), AdapterError> {
        match tb {
            Some(b) if b != self.cfg.base_branch => Err(AdapterError::unsupported(format!(
                "ab-tickets-linear does not store per-ticket target branches; only the base branch `{}` is supported",
                self.cfg.base_branch
            ))),
            _ => Ok(()),
        }
    }

    /// Verifies one issue response of a write. `prior` / `added` / `removed`
    /// are `None` for writes that sent no labels (only the scope is checked).
    pub(crate) fn verify_response(
        &self,
        issue: &Issue,
        labels: Option<(&[String], &[String], &[String])>,
    ) -> Result<(), AdapterError> {
        let got: Vec<String> = issue.labels.nodes.iter().map(|l| l.name.clone()).collect();
        let id = issue.canonical_id();
        let verdict = match labels {
            Some((prior, added, removed)) => {
                check_labels(self.scope(), &got, prior, added, removed)
            }
            None if self.in_scope(issue) => LabelCheck::Kept,
            None => LabelCheck::ScopeLost,
        };
        match verdict {
            LabelCheck::Kept => Ok(()),
            LabelCheck::ScopeLost => Err(AdapterError::not_found(format!(
                "{id} lost the scope label `{}` (removed concurrently in Linear); nothing further was written",
                self.scope().unwrap_or_default()
            ))),
            LabelCheck::Dropped => Err(AdapterError::auth(format!(
                "Linear did not apply the expected labels to {id} (it now has: {}); check that the API key may edit labels in team {}",
                if got.is_empty() {
                    "none".to_string()
                } else {
                    got.join(", ")
                },
                self.cfg.team_key
            ))),
        }
    }

    /// A parent target: ours, live, exact `node`, and (for an existing
    /// `child`) neither the child itself nor one of its descendants.
    pub(crate) fn check_parent(
        &self,
        api: &Api<'_>,
        team: &Team,
        child: Option<&Issue>,
        raw: &str,
    ) -> Result<Issue, AdapterError> {
        let r = parse_ref(raw, &team.key)?;
        let id = r.identifier(&team.key);
        if matches!(r, IssueRef::Foreign { .. }) {
            return Err(AdapterError::invalid_input(format!(
                "parent {id} belongs to another team; cross-team parents must be set in Linear"
            )));
        }
        let parent = self
            .read_issue(api, &id)?
            .filter(|p| classify(p).is_ok())
            .ok_or_else(|| AdapterError::invalid_input(format!("parent {id} not found")))?;
        if !parent.team.key.eq_ignore_ascii_case(&team.key) {
            return Err(AdapterError::invalid_input(format!(
                "parent {id} moved to another team; cross-team parents must be set in Linear"
            )));
        }
        if !parent.is_node() {
            return Err(AdapterError::invalid_input(format!(
                "parent {id} is not an integration node (kind node); promote it first"
            )));
        }
        let Some(child) = child else {
            return Ok(parent);
        };
        if parent.id == child.id {
            return Err(AdapterError::invalid_input(format!(
                "{id} cannot be its own parent"
            )));
        }
        // Walk the parent's ancestors: reaching the child is a cycle.
        let mut visited = vec![parent.id.clone()];
        let mut next = parent
            .parent
            .as_ref()
            .map(|p| (p.id.clone(), p.team.key.clone()));
        for _ in 0..MAX_ANCESTOR_HOPS {
            let Some((aid, akey)) = next else {
                return Ok(parent);
            };
            if !akey.eq_ignore_ascii_case(&team.key) {
                return Ok(parent);
            }
            if aid == child.id {
                return Err(AdapterError::invalid_input(format!(
                    "setting parent {id} on {} would create a cycle in the integration tree",
                    child.canonical_id()
                )));
            }
            if visited.contains(&aid) {
                return Err(AdapterError::invalid_input(format!(
                    "the ancestors of {id} already form a loop in Linear; fix it there first"
                )));
            }
            visited.push(aid.clone());
            let r = api.q(
                "AbIssueAncestor",
                queries::ISSUE_ANCESTOR,
                json!({ "id": aid }),
            )?;
            next = r
                .data
                .get("issue")
                .and_then(|i| i.get("parent"))
                .filter(|p| !p.is_null())
                .and_then(|p| {
                    Some((
                        p.get("id")?.as_str()?.to_string(),
                        p.get("team")?.get("key")?.as_str()?.to_string(),
                    ))
                });
        }
        if next.is_none() {
            return Ok(parent);
        }
        Err(AdapterError::invalid_input(format!(
            "the ancestors of {id} are deeper than {MAX_ANCESTOR_HOPS} levels; cannot check for cycles"
        )))
    }

    fn mutate_issue(
        &self,
        api: &Api<'_>,
        op: &str,
        query: &str,
        field: &str,
        vars: Value,
    ) -> Result<Issue, AdapterError> {
        let r = api.q(op, query, vars)?;
        let payload = r
            .data
            .get(field)
            .ok_or_else(|| AdapterError::upstream(format!("linear {op}: no `{field}` payload")))?;
        if payload.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(AdapterError::upstream(format!(
                "linear {op}: Linear reported failure"
            )));
        }
        let mut issue = decode_field::<Issue>(payload, "issue", op)?
            .ok_or_else(|| AdapterError::upstream(format!("linear {op}: no issue returned")))?;
        self.complete(api, &mut issue)?;
        Ok(issue)
    }

    pub(crate) fn update_issue(
        &self,
        api: &Api<'_>,
        id: &str,
        input: Value,
    ) -> Result<Issue, AdapterError> {
        self.mutate_issue(
            api,
            "AbIssueUpdate",
            queries::ISSUE_UPDATE,
            "issueUpdate",
            json!({ "id": id, "input": input }),
        )
    }

    pub(crate) fn relation_create(
        &self,
        api: &Api<'_>,
        blocker_uuid: &str,
        blocked_uuid: &str,
    ) -> Result<(), AdapterError> {
        let r = api.q(
            "AbRelationCreate",
            queries::RELATION_CREATE,
            json!({ "input": { "issueId": blocker_uuid, "relatedIssueId": blocked_uuid, "type": "blocks" } }),
        )?;
        if r.data
            .get("issueRelationCreate")
            .and_then(|p| p.get("success"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return Err(AdapterError::upstream(
                "linear AbRelationCreate: Linear reported failure",
            ));
        }
        Ok(())
    }

    /// A blocker reference: any live issue of the workspace.
    pub(crate) fn blocker_issue(
        &self,
        api: &Api<'_>,
        team: &Team,
        raw: &str,
    ) -> Result<Issue, AdapterError> {
        let id = parse_ref(raw, &team.key)?.identifier(&team.key);
        match self.read_issue(api, &id)? {
            Some(i) if classify(&i) != Err(Gone::Trashed) => Ok(i),
            _ => Err(AdapterError::invalid_input(format!(
                "blocker {id} not found"
            ))),
        }
    }

    pub fn create(&self, p: TicketCreateParams) -> Result<TicketCreateResult, AdapterError> {
        let api = self.gate()?;
        let team = self.team(&api)?;
        // Validation phase.
        let status = Status::parse_param(&p.status)?;
        self.check_target_branch(p.target_branch.as_deref())?;
        if p.title.trim().is_empty() {
            return Err(AdapterError::invalid_input("title must be non-empty"));
        }
        let staged = status == Status::Ready && !p.blocked_by.is_empty();
        let target = team.target(status)?.clone();
        let initial = if staged {
            team.target(Status::Triage)?.clone()
        } else {
            target.clone()
        };
        let node = parse_kind(p.kind.as_deref())?.unwrap_or(false);
        let mut names = raw_labels(self, &p.labels)?;
        for l in &self.cfg.create_labels {
            if !is_scope(l, self.scope()) {
                names.push(l.clone());
            }
        }
        let names = dedup_ci(names);
        for n in &names {
            labels::lookup(self, &api, &team, n)?;
        }
        if let Some(s) = self.scope() {
            labels::lookup(self, &api, &team, s)?;
        }
        if node {
            labels::node_label(self, &api, &team)?;
        }
        let priority = p
            .priority
            .as_deref()
            .map(|pr| write_priority(pr, None))
            .transpose()?
            .flatten();
        let assignee_names: Vec<String> = if p.assignees.is_empty() {
            self.cfg.create_assignee.clone().into_iter().collect()
        } else {
            p.assignees.clone()
        };
        let assignee = match users::single(&assignee_names)? {
            Some(n) => Some(users::resolve(self, &api, n)?),
            None => None,
        };
        let parent = p
            .parent_id
            .as_deref()
            .map(|raw| self.check_parent(&api, &team, None, raw))
            .transpose()?;
        let mut blockers: Vec<Issue> = Vec::new();
        for raw in &p.blocked_by {
            let b = self.blocker_issue(&api, &team, raw)?;
            if !blockers.iter().any(|x| x.id == b.id) {
                blockers.push(b);
            }
        }
        // Write phase.
        let mut label_ids = Vec::new();
        let mut added = Vec::new();
        for n in names.iter().map(String::as_str).chain(self.scope()) {
            let l = labels::ensure(self, &api, &team, n)?;
            label_ids.push(l.id);
            added.push(n.to_string());
        }
        if node {
            label_ids.push(labels::ensure_node(self, &api, &team)?.id);
            added.push(NODE_LABEL.to_string());
        }
        let mut input = Map::new();
        input.insert("teamId".into(), json!(team.id));
        input.insert("title".into(), json!(p.title));
        input.insert("description".into(), json!(p.body));
        input.insert("stateId".into(), json!(initial.id));
        if !label_ids.is_empty() {
            input.insert("labelIds".into(), json!(label_ids));
        }
        if let Some(pr) = priority {
            input.insert("priority".into(), json!(pr));
        }
        if let Some(u) = &assignee {
            input.insert("assigneeId".into(), json!(u.id));
        }
        if let Some(par) = &parent {
            input.insert("parentId".into(), json!(par.id));
        }
        let created = self.mutate_issue(
            &api,
            "AbIssueCreate",
            queries::ISSUE_CREATE,
            "issueCreate",
            json!({ "input": Value::Object(input) }),
        )?;
        let cid = created.canonical_id();
        let done = if staged {
            format!(
                "{cid} ({}) was created and left in {}",
                created.url, initial.name
            )
        } else {
            format!("{cid} ({}) was created", created.url)
        };
        let fail = |what: &str, e: AdapterError| e.context(format!("{done}, but {what}: "));
        let check: (&[String], &[String], &[String]) = (&[], &added, &[]);
        self.verify_response(&created, Some(check))
            .map_err(|e| fail("verifying it", e))?;
        let mut latest = created.clone();
        for b in &blockers {
            self.relation_create(&api, &b.id, &created.id)
                .map_err(|e| fail(&format!("attaching blocker {} failed", b.canonical_id()), e))?;
        }
        if staged {
            // The move's response is read after every relation, so it is
            // already the final state: no re-read.
            latest = self
                .update_issue(&api, &created.id, json!({ "stateId": target.id }))
                .map_err(|e| fail(&format!("moving it to {} failed", target.name), e))?;
            self.verify_response(&latest, None).map_err(|e| {
                e.context(format!(
                    "{cid} ({}) was created and moved to {}, but verifying it: ",
                    created.url, target.name
                ))
            })?;
        } else if !blockers.is_empty() {
            latest = self
                .read_issue(&api, &created.id)
                .and_then(|i| i.ok_or_else(|| AdapterError::not_found("it is gone")))
                .map_err(|e| fail("re-reading it failed", e))?;
            self.verify_response(&latest, None)
                .map_err(|e| fail("re-reading it", e))?;
        }
        Ok(TicketCreateResult {
            ticket: to_wire(&latest, &team, self.scope()),
            diagnostics: Vec::new(),
        })
    }

    pub fn update(&self, p: TicketUpdateParams) -> Result<TicketUpdateResult, AdapterError> {
        let api = self.gate()?;
        let team = self.team(&api)?;
        let issue = self.resolve_target(&api, &team, &p.id)?;
        let id = issue.canonical_id();
        // Validation phase.
        self.check_target_branch(p.target_branch.as_deref())?;
        let mut input = Map::new();
        if let Some(t) = &p.title {
            if t.trim().is_empty() {
                return Err(AdapterError::invalid_input("title must be non-empty"));
            }
            if *t != issue.title {
                input.insert("title".into(), json!(t));
            }
        }
        if let Some(b) = &p.body
            && Some(b) != issue.description.as_ref()
            && !(b.is_empty() && issue.description.is_none())
        {
            input.insert("description".into(), json!(b));
        }
        if let Some(s) = &p.status {
            let s = Status::parse_param(s)?;
            if status_of(&issue, &team) != s {
                input.insert("stateId".into(), json!(team.target(s)?.id));
            }
        }
        if let Some(pr) = &p.priority
            && let Some(v) = write_priority(pr, Some(issue.priority))?
        {
            input.insert("priority".into(), json!(v));
        }
        if let Some(list) = &p.assignees {
            let current = issue.assignee.as_ref().map(|a| a.id.as_str());
            match users::single(list)? {
                None if current.is_some() => {
                    input.insert("assigneeId".into(), Value::Null);
                }
                None => {}
                Some(n) => {
                    let u = users::resolve(self, &api, n)?;
                    if current != Some(u.id.as_str()) {
                        input.insert("assigneeId".into(), json!(u.id));
                    }
                }
            }
        }
        let mut add_names: Vec<String> = Vec::new();
        let mut remove: Vec<(String, String)> = Vec::new(); // (id, name)
        let mut add_node = false;
        match parse_kind(p.kind.as_deref())? {
            Some(true) if !issue.is_node() => {
                labels::node_label(self, &api, &team)?;
                add_node = true;
            }
            Some(false) if issue.is_node() => {
                let r = api.q(
                    "AbIssueChildren",
                    queries::ISSUE_CHILDREN,
                    json!({ "id": issue.id }),
                )?;
                let has_children = r
                    .data
                    .get("issue")
                    .and_then(|i| i.get("children"))
                    .and_then(|c| c.get("nodes"))
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                if has_children {
                    return Err(AdapterError::invalid_input(format!(
                        "{id} has sub-issues; move or detach them before demoting it to work"
                    )));
                }
                for l in issue.labels.nodes.iter().filter(|l| l.name == NODE_LABEL) {
                    remove.push((l.id.clone(), l.name.clone()));
                }
            }
            _ => {}
        }
        if let Some(list) = &p.labels {
            let desired = raw_labels(self, list)?;
            let current = visible_labels(&issue, self.scope());
            for d in &desired {
                if !current.iter().any(|c| c.eq_ignore_ascii_case(d)) {
                    labels::lookup(self, &api, &team, d)?;
                    add_names.push(d.clone());
                }
            }
            for l in &issue.labels.nodes {
                let visible = !crate::mapping::is_managed(&l.name, self.scope());
                if visible && !desired.iter().any(|d| d.eq_ignore_ascii_case(&l.name)) {
                    remove.push((l.id.clone(), l.name.clone()));
                }
            }
        }
        match &p.parent_id {
            None => {}
            Some(None) => {
                if let Some(par) = &issue.parent
                    && par.team.key.eq_ignore_ascii_case(&team.key)
                    && par.is_node()
                {
                    input.insert("parentId".into(), Value::Null);
                }
            }
            Some(Some(raw)) => {
                let wanted = parse_ref(raw, &team.key)?.identifier(&team.key);
                let current = issue.parent.as_ref();
                let same = current.is_some_and(|c| {
                    c.team.key.eq_ignore_ascii_case(&team.key)
                        && c.is_node()
                        && crate::ids::split_identifier(&c.identifier)
                            .is_some_and(|(k, n)| crate::ids::fmt_id(&k, n) == wanted)
                });
                if !same {
                    if let Some(c) = current
                        && (!c.team.key.eq_ignore_ascii_case(&team.key) || !c.is_node())
                    {
                        return Err(AdapterError::invalid_input(format!(
                            "{id} is a sub-issue of {} in Linear, which is not an integration node of team {}; remove it there first",
                            c.identifier, team.key
                        )));
                    }
                    let par = self.check_parent(&api, &team, Some(&issue), raw)?;
                    input.insert("parentId".into(), json!(par.id));
                }
            }
        }
        // Write phase.
        let mut added_ids = Vec::new();
        for n in &add_names {
            added_ids.push(labels::ensure(self, &api, &team, n)?.id);
        }
        if add_node {
            added_ids.push(labels::ensure_node(self, &api, &team)?.id);
            add_names.push(NODE_LABEL.to_string());
        }
        let sends_labels = !added_ids.is_empty() || !remove.is_empty();
        if !added_ids.is_empty() {
            input.insert("addedLabelIds".into(), json!(added_ids));
        }
        if !remove.is_empty() {
            let ids: Vec<&String> = remove.iter().map(|(i, _)| i).collect();
            input.insert("removedLabelIds".into(), json!(ids));
        }
        if input.is_empty() {
            return Ok(TicketUpdateResult {
                ticket: to_wire(&issue, &team, self.scope()),
                diagnostics: Vec::new(),
            });
        }
        let updated = self.update_issue(&api, &issue.id, Value::Object(input))?;
        let prior: Vec<String> = issue.labels.nodes.iter().map(|l| l.name.clone()).collect();
        let removed: Vec<String> = remove.into_iter().map(|(_, n)| n).collect();
        let check =
            sends_labels.then_some((prior.as_slice(), add_names.as_slice(), removed.as_slice()));
        self.verify_response(&updated, check)
            .map_err(|e| e.context(format!("{id} was updated, but: ")))?;
        Ok(TicketUpdateResult {
            ticket: to_wire(&updated, &team, self.scope()),
            diagnostics: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn label_check_precedence() {
        let sc = Some("ab");
        // Kept, tolerating concurrent additions.
        assert_eq!(
            check_labels(sc, &s(&["ab", "x", "y"]), &s(&["ab"]), &s(&["x"]), &[]),
            LabelCheck::Kept
        );
        // Empty response to a label write: dropped.
        assert_eq!(
            check_labels(sc, &[], &s(&["ab"]), &s(&["x"]), &[]),
            LabelCheck::Dropped
        );
        // Only the scope label missing: an observed scope loss.
        assert_eq!(
            check_labels(sc, &s(&["x"]), &s(&["ab"]), &s(&["x"]), &[]),
            LabelCheck::ScopeLost
        );
        // The scope label was the only expected label: indistinguishable → dropped.
        assert_eq!(
            check_labels(sc, &s(&["other"]), &[], &s(&["ab"]), &[]),
            LabelCheck::Dropped
        );
        // A removed label still present: dropped.
        assert_eq!(
            check_labels(sc, &s(&["ab", "x"]), &s(&["ab", "x"]), &[], &s(&["x"])),
            LabelCheck::Dropped
        );
        // Unscoped.
        assert_eq!(
            check_labels(None, &s(&["x"]), &[], &s(&["X"]), &[]),
            LabelCheck::Kept
        );
        assert_eq!(
            check_labels(None, &[], &[], &s(&["x"]), &[]),
            LabelCheck::Dropped
        );
    }
}
