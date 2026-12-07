//! Pure GitHub issue ↔ ticket mapping and write planning.
//!
//! Nothing here performs IO. `ops` feeds issues fetched from GitHub through
//! [`classify`], [`reopen_verdict`] and [`plan_write`], then executes the
//! resulting [`WritePlan`].

use std::collections::HashSet;

use ab_ticket_protocol::WireTicket;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::config::{STATE_LABEL_PREFIX, StateLabels};
use crate::error::AdapterError;
use crate::ids::fmt_id;
use crate::priority::{Priority, is_priority_label, priority_of};
use crate::tree::{Kind, NODE_LABEL, is_node_label, kind_of};

/// The six canonical ticket statuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    Triage,
    Icebox,
    Ready,
    InProgress,
    Done,
    Closed,
}

impl Status {
    pub const ALL: [Status; 6] = [
        Status::Triage,
        Status::Icebox,
        Status::Ready,
        Status::InProgress,
        Status::Done,
        Status::Closed,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == raw)
    }

    /// Parses a caller-supplied status, refusing unknown values with `-32002`.
    pub fn parse_param(raw: &str) -> Result<Self, AdapterError> {
        Self::parse(raw).ok_or_else(|| {
            AdapterError::invalid_input(format!(
                "unknown ticket status `{raw}` (expected one of triage, icebox, ready, in_progress, done, closed)"
            ))
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Triage => "triage",
            Self::Icebox => "icebox",
            Self::Ready => "ready",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Closed => "closed",
        }
    }

    pub fn is_closed(self) -> bool {
        matches!(self, Self::Done | Self::Closed)
    }

    /// The GitHub `state_reason` written when closing into this status.
    pub fn close_reason(self) -> Option<&'static str> {
        match self {
            Self::Done => Some("completed"),
            Self::Closed => Some("not_planned"),
            _ => None,
        }
    }
}

/// Whether `name` carries the reserved, case-insensitive `autobuild:` prefix.
pub fn is_reserved(name: &str) -> bool {
    name.get(..STATE_LABEL_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(STATE_LABEL_PREFIX))
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Label {
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct User {
    pub login: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct SubIssuesSummary {
    #[serde(default)]
    pub total: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct DependencySummary {
    #[serde(default)]
    pub total_blocked_by: Option<u64>,
    #[serde(default)]
    pub blocked_by: Option<u64>,
}

/// The subset of a GitHub REST issue the adapter reads.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Issue {
    pub number: u64,
    /// The database id (dependency and sub-issue endpoints take it).
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    pub state_reason: Option<String>,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub pull_request: Option<Value>,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub assignees: Vec<User>,
    /// The API URL of the sub-issue parent (any repository).
    #[serde(default)]
    pub parent_issue_url: Option<String>,
    /// `…/repos/{owner}/{repo}` of the issue itself.
    #[serde(default)]
    pub repository_url: Option<String>,
    /// The issue's own API URL.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sub_issues_summary: Option<SubIssuesSummary>,
    #[serde(default)]
    pub issue_dependencies_summary: Option<DependencySummary>,
}

impl Issue {
    /// Assignee logins, deduplicated case-insensitively in API order.
    pub fn assignee_logins(&self) -> Vec<String> {
        let logins: Vec<String> = self.assignees.iter().map(|u| u.login.clone()).collect();
        union_dedup_ci(&logins, &[])
    }

    /// Whether the issue is closed as `completed` (or with no reason).
    pub fn is_closed_completed(&self) -> bool {
        !self.is_open() && matches!(self.state_reason.as_deref(), None | Some("completed"))
    }

    /// `issue_dependencies_summary` says there are no blockers at all.
    pub fn summary_says_unblocked(&self) -> bool {
        self.issue_dependencies_summary
            .and_then(|s| s.total_blocked_by.or(s.blocked_by))
            == Some(0)
    }

    pub fn label_names(&self) -> Vec<String> {
        self.labels.iter().map(|l| l.name.clone()).collect()
    }

    pub fn is_open(&self) -> bool {
        self.state.eq_ignore_ascii_case("open")
    }

    pub fn is_pr(&self) -> bool {
        self.pull_request.as_ref().is_some_and(|v| !v.is_null())
    }

    pub fn is_reopened(&self) -> bool {
        self.state_reason.as_deref() == Some("reopened")
    }
}

fn contains_ci(list: &[String], name: &str) -> bool {
    list.iter().any(|l| l.eq_ignore_ascii_case(name))
}

/// The configured state labels present on `issue`, in issue order.
pub fn state_labels_of(issue: &Issue, sl: &StateLabels) -> Vec<String> {
    issue
        .labels
        .iter()
        .filter(|l| sl.is_state_label(&l.name))
        .map(|l| l.name.clone())
        .collect()
}

/// Whether `name` is the configured scope label (case-insensitive, the same
/// comparison as [`labels_eq_ci`]).
pub fn is_scope_label(name: &str, scope: &str) -> bool {
    name.to_lowercase() == scope.to_lowercase()
}

/// Whether `issue` carries a label named `name` (case-insensitive, as
/// [`is_scope_label`]).
pub fn has_label_ci(issue: &Issue, name: &str) -> bool {
    issue.labels.iter().any(|l| is_scope_label(&l.name, name))
}

/// Every label except the managed ones: `autobuild:*`, `priority:*`, the
/// exact `node` label and the scope label (when one is configured).
pub fn visible_labels(names: &[String], scope: Option<&str>) -> Vec<String> {
    names
        .iter()
        .filter(|n| !is_reserved(n) && !is_priority_label(n) && !is_node_label(n))
        .filter(|n| !scope.is_some_and(|sc| is_scope_label(n, sc)))
        .cloned()
        .collect()
}

/// Every `autobuild:*` label, configured state labels and unknown ones alike.
pub fn reserved_labels_of(names: &[String]) -> Vec<String> {
    names.iter().filter(|n| is_reserved(n)).cloned().collect()
}

/// `a` then `b`, dropping case-insensitive duplicates and keeping the
/// first-seen casing.
pub fn union_dedup_ci(a: &[String], b: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    a.iter()
        .chain(b)
        .filter(|l| seen.insert(l.to_lowercase()))
        .cloned()
        .collect()
}

/// Case-insensitive set equality.
pub fn labels_eq_ci(a: &[String], b: &[String]) -> bool {
    let set = |l: &[String]| l.iter().map(|s| s.to_lowercase()).collect::<HashSet<_>>();
    set(a) == set(b)
}

/// Refuses explicit label writes naming a reserved label (`-32002`).
pub fn refuse_reserved(labels: &[String]) -> Result<(), AdapterError> {
    let reserved: Vec<&str> = labels
        .iter()
        .filter(|l| is_reserved(l))
        .map(String::as_str)
        .collect();
    if reserved.is_empty() {
        return Ok(());
    }
    Err(AdapterError::invalid_input(format!(
        "labels {} use the reserved `autobuild:` prefix; ticket states are managed by Autobuild (use --status instead)",
        reserved
            .iter()
            .map(|l| format!("`{l}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

/// How an issue maps onto a ticket before any network-dependent check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Classified {
    /// A pull request; never a ticket.
    Pr,
    /// An open issue with 2+ configured state labels (quarantined).
    Conflict {
        labels: Vec<String>,
    },
    /// Open, reopened, with exactly one state label: the label may predate
    /// the reopen, so the timeline decides (see [`reopen_verdict`]).
    NeedsReopenCheck {
        label: String,
        state: Status,
    },
    Open {
        state: Status,
    },
    /// Closed; `diagnostic` names an unrecognized `state_reason`.
    Closed {
        state: Status,
        diagnostic: Option<String>,
    },
}

pub fn classify(issue: &Issue, sl: &StateLabels) -> Classified {
    if issue.is_pr() {
        return Classified::Pr;
    }
    if !issue.is_open() {
        return match issue.state_reason.as_deref() {
            None | Some("completed") => Classified::Closed {
                state: Status::Done,
                diagnostic: None,
            },
            Some("not_planned") | Some("duplicate") => Classified::Closed {
                state: Status::Closed,
                diagnostic: None,
            },
            Some(other) => Classified::Closed {
                state: Status::Done,
                diagnostic: Some(format!(
                    "github {}: unrecognized close reason `{other}`; treating as done",
                    fmt_id(issue.number)
                )),
            },
        };
    }
    let labels = state_labels_of(issue, sl);
    match labels.as_slice() {
        [] => Classified::Open {
            state: Status::Triage,
        },
        [label] => {
            let state = sl.status_of(label).expect("filtered to state labels");
            if issue.is_reopened() {
                Classified::NeedsReopenCheck {
                    label: label.clone(),
                    state,
                }
            } else {
                Classified::Open { state }
            }
        }
        _ => Classified::Conflict { labels },
    }
}

/// The quarantine message for an open issue with several state labels.
pub fn conflict_message(number: u64, labels: &[String]) -> String {
    let id = fmt_id(number);
    format!(
        "github {id}: open issue has multiple autobuild state labels ({}); omitted until resolved — run `ab ticket update {id} --status <state>` or remove the extra labels",
        labels.join(", ")
    )
}

/// One `REOPENED_EVENT` / `LABELED_EVENT` timeline node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimelineNode {
    Reopened,
    Labeled(String),
    Other,
}

impl TimelineNode {
    pub fn from_graphql(node: &Value) -> Self {
        match node.get("__typename").and_then(Value::as_str) {
            Some("ReopenedEvent") => Self::Reopened,
            Some("LabeledEvent") => node
                .pointer("/label/name")
                .and_then(Value::as_str)
                .map(|n| Self::Labeled(n.to_string()))
                .unwrap_or(Self::Other),
            _ => Self::Other,
        }
    }
}

/// The API base the REST-shaped URLs of a GraphQL issue node are synthesized
/// under. Only their `…/repos/{o}/{r}[/issues/{n}]` suffix is ever read
/// ([`crate::refs`] matches by suffix), so the host is irrelevant on GHES too.
const SYNTH_API_BASE: &str = "https://api.github.com";

/// One `AbIssueList` GraphQL node renamed into the REST issue JSON shape, so
/// it decodes through the same [`Issue`] serde model as every REST read.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphQlIssueNode {
    pub number: u64,
    /// The REST-shaped issue JSON.
    pub rest: Value,
    /// The node returned fewer labels or assignees than it has
    /// (`totalCount` > nodes): only a REST re-read is exact.
    pub overflow: bool,
    /// The node's `blockedBy` connection as REST-shaped blocker issues, only
    /// when it is complete (`totalCount` == nodes and no `null` node).
    /// `None` means the inline list may be incomplete (more than the query's
    /// `first:` blockers, or a blocker the token cannot see): the caller
    /// reads `GET …/dependencies/blocked_by`, which stays authoritative.
    pub blocked_by: Option<Vec<Value>>,
}

type Obj = Map<String, Value>;

fn gq_obj<'a>(o: &'a Obj, key: &str) -> Result<&'a Obj, String> {
    o.get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("`{key}` is missing or not an object"))
}

fn gq_str<'a>(o: &'a Obj, key: &str) -> Result<&'a str, String> {
    o.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{key}` is missing or not a string"))
}

fn gq_u64(o: &Obj, key: &str) -> Result<u64, String> {
    o.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("`{key}` is missing or not a non-negative integer"))
}

/// `null` or a string.
fn gq_opt_str<'a>(o: &'a Obj, key: &str) -> Result<Option<&'a str>, String> {
    match o.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        _ => Err(format!("`{key}` is missing or not a string or null")),
    }
}

/// A `{totalCount, nodes: [{leaf: String}]}` connection: its values and
/// whether it was truncated.
fn gq_connection(o: &Obj, key: &str, leaf: &str) -> Result<(Vec<String>, bool), String> {
    let c = gq_obj(o, key)?;
    let total = gq_u64(c, "totalCount").map_err(|e| format!("`{key}`: {e}"))?;
    let nodes = c
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("`{key}.nodes` is missing or not an array"))?;
    let values = nodes
        .iter()
        .map(|n| {
            n.as_object()
                .and_then(|n| n.get(leaf))
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("`{key}.nodes[]` has no string `{leaf}`"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let returned = values.len() as u64;
    if total < returned {
        return Err(format!(
            "`{key}.totalCount` ({total}) is less than the {returned} nodes returned"
        ));
    }
    Ok((values, total > returned))
}

/// `nameWithOwner` of the `repository` object under `key` (`owner/name`).
fn gq_nwo<'a>(o: &'a Obj, key: &str) -> Result<&'a str, String> {
    let nwo = gq_str(gq_obj(o, key)?, "nameWithOwner").map_err(|e| format!("`{key}`: {e}"))?;
    match nwo.split_once('/') {
        Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
            Ok(nwo)
        }
        _ => Err(format!("`{key}.nameWithOwner` `{nwo}` is not `owner/name`")),
    }
}

/// One non-null `blockedBy` node renamed into the REST issue JSON the
/// dependency endpoint serves: enough for [`crate::refs::ref_of`] and
/// [`Issue::is_closed_completed`] (labels and title are not selected).
fn gq_blocker(b: &Obj) -> Result<Value, String> {
    let number = b
        .get("number")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| "a blocker has no valid `number`".to_string())?;
    let at = |e: String| format!("blocker {}: {e}", fmt_id(number));
    let id = gq_u64(b, "databaseId").map_err(at)?;
    let state = gq_str(b, "state").map_err(at)?.to_lowercase();
    let state_reason = gq_opt_str(b, "stateReason")
        .map_err(at)?
        .map(str::to_lowercase);
    let html_url = gq_str(b, "url").map_err(at)?;
    let nwo = gq_nwo(b, "repository").map_err(at)?;
    Ok(serde_json::json!({
        "id": id,
        "number": number,
        "title": "",
        "state": state,
        "state_reason": state_reason,
        "labels": [],
        "pull_request": null,
        "html_url": html_url,
        "repository_url": format!("{SYNTH_API_BASE}/repos/{nwo}"),
        "url": format!("{SYNTH_API_BASE}/repos/{nwo}/issues/{number}"),
    }))
}

/// The `blockedBy {totalCount nodes {…}}` connection: `Some` blockers when
/// complete, `None` when truncated or holding a `null` node (every non-null
/// node is still validated). `totalCount` below the nodes returned is
/// malformed.
fn gq_blocked_by(o: &Obj) -> Result<Option<Vec<Value>>, String> {
    let c = gq_obj(o, "blockedBy")?;
    let total = gq_u64(c, "totalCount").map_err(|e| format!("`blockedBy`: {e}"))?;
    let nodes = c
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "`blockedBy.nodes` is missing or not an array".to_string())?;
    let returned = nodes.len() as u64;
    if total < returned {
        return Err(format!(
            "`blockedBy.totalCount` ({total}) is less than the {returned} nodes returned"
        ));
    }
    let mut complete = total == returned;
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        match n {
            Value::Null => complete = false,
            Value::Object(b) => {
                out.push(gq_blocker(b).map_err(|e| format!("`blockedBy.nodes[]`: {e}"))?)
            }
            _ => return Err("`blockedBy.nodes[]` is not an object or null".into()),
        }
    }
    Ok(complete.then_some(out))
}

/// Renames one `AbIssueList` node (see the query in [`crate::github`]) into
/// the REST issue JSON. Every field the query selects is required and type
/// checked here, so a malformed node is an error rather than an [`Issue`]
/// with silently defaulted labels, assignees or summaries. Enum values are
/// lowercased (`NOT_PLANNED` → `not_planned`, the REST spelling; an unknown
/// value round-trips the same way).
pub fn graphql_issue_to_rest(node: &Value) -> Result<GraphQlIssueNode, String> {
    let o = node
        .as_object()
        .ok_or_else(|| "issue node is not an object".to_string())?;
    let number = o
        .get("number")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| "issue node has no valid `number`".to_string())?;
    let at = |e: String| format!("{}: {e}", fmt_id(number));
    let id = gq_u64(o, "databaseId").map_err(at)?;
    let title = gq_str(o, "title").map_err(at)?;
    let body = gq_str(o, "body").map_err(at)?;
    let state = gq_str(o, "state").map_err(at)?.to_lowercase();
    let state_reason = gq_opt_str(o, "stateReason")
        .map_err(at)?
        .map(str::to_lowercase);
    let created_at = gq_str(o, "createdAt").map_err(at)?;
    let updated_at = gq_str(o, "updatedAt").map_err(at)?;
    let html_url = gq_str(o, "url").map_err(at)?;
    let nwo = gq_nwo(o, "repository").map_err(at)?;
    let (labels, labels_over) = gq_connection(o, "labels", "name").map_err(at)?;
    let (assignees, assignees_over) = gq_connection(o, "assignees", "login").map_err(at)?;
    let parent_issue_url = match o.get("parent") {
        Some(Value::Null) => None,
        Some(Value::Object(p)) => {
            let pn = gq_u64(p, "number").map_err(|e| at(format!("`parent`: {e}")))?;
            let pnwo = gq_nwo(p, "repository").map_err(|e| at(format!("`parent`: {e}")))?;
            Some(format!("{SYNTH_API_BASE}/repos/{pnwo}/issues/{pn}"))
        }
        _ => return Err(at("`parent` is missing or not an object or null".into())),
    };
    let subs = gq_obj(o, "subIssuesSummary").map_err(at)?;
    let sub_total = gq_u64(subs, "total").map_err(|e| at(format!("`subIssuesSummary`: {e}")))?;
    let deps = gq_obj(o, "issueDependenciesSummary").map_err(at)?;
    let dep = |k: &str| gq_u64(deps, k).map_err(|e| at(format!("`issueDependenciesSummary`: {e}")));
    let (blocked_by, total_blocked_by) = (dep("blockedBy")?, dep("totalBlockedBy")?);
    let blockers = gq_blocked_by(o).map_err(at)?;
    let rest = serde_json::json!({
        "id": id,
        "number": number,
        "title": title,
        "body": body,
        "state": state,
        "state_reason": state_reason,
        "labels": labels.iter().map(|n| serde_json::json!({"name": n})).collect::<Vec<_>>(),
        "assignees": assignees.iter().map(|l| serde_json::json!({"login": l})).collect::<Vec<_>>(),
        "pull_request": null,
        "html_url": html_url,
        "created_at": created_at,
        "updated_at": updated_at,
        "repository_url": format!("{SYNTH_API_BASE}/repos/{nwo}"),
        "url": format!("{SYNTH_API_BASE}/repos/{nwo}/issues/{number}"),
        "parent_issue_url": parent_issue_url,
        "sub_issues_summary": {"total": sub_total},
        "issue_dependencies_summary": {
            "blocked_by": blocked_by,
            "total_blocked_by": total_blocked_by,
        },
    });
    Ok(GraphQlIssueNode {
        number,
        rest,
        overflow: labels_over || assignees_over,
        blocked_by: blockers,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReopenVerdict {
    /// The state label was applied after the most recent reopen.
    Fresh,
    /// The issue was reopened after the label was applied.
    Stale,
    /// Neither event is in the window; fail closed.
    Undecidable,
}

/// Decides whether a reopened issue's state label is current. GitHub returns
/// `timelineItems(last: N)` in chronological order, so the nodes are walked
/// **newest-first**: the first decisive event wins.
pub fn reopen_verdict(nodes: &[TimelineNode], label: &str) -> ReopenVerdict {
    for node in nodes.iter().rev() {
        match node {
            TimelineNode::Reopened => return ReopenVerdict::Stale,
            TimelineNode::Labeled(name) if name.eq_ignore_ascii_case(label) => {
                return ReopenVerdict::Fresh;
            }
            _ => {}
        }
    }
    ReopenVerdict::Undecidable
}

/// Hydrated relations of one issue (blockers and integration parent).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relations {
    pub blocked_by: Vec<String>,
    pub unresolved_blockers: Vec<String>,
    pub parent_id: Option<String>,
}

/// Case-insensitive set equality of logins/labels.
pub fn set_eq_ci(a: &[String], b: &[String]) -> bool {
    labels_eq_ci(a, b)
}

/// Projects an issue onto the canonical wire ticket.
pub fn to_wire(issue: &Issue, status: Status, rel: &Relations, scope: Option<&str>) -> WireTicket {
    let labels = issue.label_names();
    WireTicket {
        id: fmt_id(issue.number),
        title: issue.title.clone(),
        body: issue.body.clone().unwrap_or_default(),
        status: status.as_str().to_string(),
        // OPEN-4: not stored; core defaults to `base_branch`.
        target_branch: None,
        labels: visible_labels(&labels, scope),
        priority: priority_of(&labels).as_str().to_string(),
        assignees: issue.assignee_logins(),
        blocked_by: rel.blocked_by.clone(),
        blockers_resolved: rel.unresolved_blockers.is_empty(),
        unresolved_blockers: rel.unresolved_blockers.clone(),
        kind: kind_of(issue).as_str().to_string(),
        parent_id: rel.parent_id.clone(),
        external_url: (!issue.html_url.is_empty()).then(|| issue.html_url.clone()),
        created_at: issue.created_at.clone(),
        updated_at: issue.updated_at.clone(),
    }
}

/// The current state of an issue being updated, resolved before planning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedState {
    /// The current status is known (open, closed, or a Fresh reopen).
    Known(Status),
    /// A quarantined conflict; only an explicit status may repair it.
    Repair,
    /// A reopened issue with one state label and an explicit target status
    /// (no timeline lookup was made).
    ReopenedLabel { label: String, state: Status },
    /// A reopened issue whose state label is stale; the edit must heal it and
    /// the result projects as `triage`.
    StaleLabel { label: String },
}

/// The caller's requested changes (already validated).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteParams {
    pub title: Option<String>,
    pub body: Option<String>,
    pub status: Option<Status>,
    /// Visible labels only (managed labels already refused).
    pub labels: Option<Vec<String>>,
    pub priority: Option<Priority>,
    pub kind: Option<Kind>,
    /// Already-resolved logins (`Some([])` clears).
    pub assignees: Option<Vec<String>>,
}

/// One `PATCH /repos/{o}/{r}/issues/{n}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Patch {
    pub state: Option<&'static str>,
    pub state_reason: Option<&'static str>,
    /// The full label set (GitHub replaces labels wholesale).
    pub labels: Option<Vec<String>>,
    pub title: Option<String>,
    pub body: Option<String>,
    /// The full assignee set (GitHub replaces assignees wholesale).
    pub assignees: Option<Vec<String>>,
    /// Names the partial state if this (second) step fails.
    pub failure_context: Option<&'static str>,
}

impl Patch {
    pub fn is_empty(&self) -> bool {
        self.state.is_none()
            && self.state_reason.is_none()
            && self.labels.is_none()
            && self.title.is_none()
            && self.body.is_none()
            && self.assignees.is_none()
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        if let Some(t) = &self.title {
            map.insert("title".into(), Value::String(t.clone()));
        }
        if let Some(b) = &self.body {
            map.insert("body".into(), Value::String(b.clone()));
        }
        if let Some(s) = self.state {
            map.insert("state".into(), Value::String(s.into()));
        }
        if let Some(r) = self.state_reason {
            map.insert("state_reason".into(), Value::String(r.into()));
        }
        if let Some(l) = &self.labels {
            map.insert(
                "labels".into(),
                Value::Array(l.iter().cloned().map(Value::String).collect()),
            );
        }
        if let Some(a) = &self.assignees {
            map.insert(
                "assignees".into(),
                Value::Array(a.iter().cloned().map(Value::String).collect()),
            );
        }
        Value::Object(map)
    }
}

/// How the final ticket status is derived after the patches run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Projection {
    /// The status is known by construction.
    Status(Status),
    /// Classify the final response (closed targets map from `state_reason`).
    ClassifyClosed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WritePlan {
    pub patches: Vec<Patch>,
    pub projection: Projection,
}

/// Plans the PATCH sequence for `ticket.update`.
///
/// - Labels are only sent when they must change (explicit `labels`, a
///   state-label change, a heal, a repair or a relabel), so a title/body-only
///   edit never clobbers concurrent label writers.
/// - A closed issue keeps its `state`/`state_reason` unless done-ness changes.
/// - Reopening (or relabelling a reopened issue with the same label) is a
///   two-step write so the label's `LabeledEvent` is newer than the
///   `ReopenedEvent` and reads back as Fresh.
/// - Closing strips only configured state labels; unknown `autobuild:*`
///   labels are preserved (OPEN-2).
/// - Every label set sent keeps the scope label (`scope`, when configured),
///   in the issue's own casing when it already carries it.
pub fn plan_write(
    issue: &Issue,
    sl: &StateLabels,
    resolved: &ResolvedState,
    params: &WriteParams,
    scope: Option<&str>,
) -> Result<WritePlan, AdapterError> {
    let current = issue.label_names();
    let cur_open = issue.is_open();
    let cur_status = match resolved {
        ResolvedState::Known(s) => Some(*s),
        ResolvedState::Repair => None,
        ResolvedState::ReopenedLabel { state, .. } => Some(*state),
        ResolvedState::StaleLabel { .. } => Some(Status::Triage),
    };
    let target = params.status.or(cur_status).ok_or_else(|| {
        AdapterError::internal("plan_write: a conflicting issue requires an explicit status")
    })?;

    let title = params.title.clone().filter(|t| *t != issue.title);
    let body = params
        .body
        .clone()
        .filter(|b| b != issue.body.as_deref().unwrap_or(""));

    let visible = match &params.labels {
        Some(l) => union_dedup_ci(l, &[]),
        None => visible_labels(&current, scope),
    };
    let mut reserved_keep: Vec<String> = reserved_labels_of(&current)
        .into_iter()
        .filter(|l| !sl.is_state_label(l))
        .collect();
    if let Some(sc) = scope {
        let present: Vec<String> = current
            .iter()
            .filter(|l| is_scope_label(l, sc))
            .cloned()
            .collect();
        reserved_keep = union_dedup_ci(&union_dedup_ci(&reserved_keep, &present), &[sc.into()]);
    }
    // A priority write replaces every `priority:*` label (collapsing
    // hand-added duplicates); otherwise they are kept verbatim.
    let prio_part: Vec<String> = match params.priority {
        Some(p) => p.label().map(str::to_string).into_iter().collect(),
        None => current
            .iter()
            .filter(|l| is_priority_label(l))
            .cloned()
            .collect(),
    };
    let node_part: Vec<String> = match params.kind {
        Some(Kind::Node) => vec![NODE_LABEL.to_string()],
        Some(Kind::Work) => Vec::new(),
        None => current
            .iter()
            .filter(|l| is_node_label(l))
            .cloned()
            .collect(),
    };
    let label_intent =
        params.labels.is_some() || params.priority.is_some() || params.kind.is_some();
    let without_target = union_dedup_ci(
        &union_dedup_ci(&union_dedup_ci(&visible, &reserved_keep), &prio_part),
        &node_part,
    );
    let target_label = sl.for_status(target);
    let full = match target_label {
        Some(t) => union_dedup_ci(&without_target, &[t.to_string()]),
        None => without_target.clone(),
    };
    let cur_state_labels = state_labels_of(issue, sl);
    let desired_state_labels: Vec<String> = target_label.map(str::to_string).into_iter().collect();
    let labels_differ = !labels_eq_ci(&full, &current);

    let mut patches = Vec::new();
    let projection;

    if target.is_closed() {
        projection = Projection::ClassifyClosed;
        let state_reason = target.close_reason();
        if !cur_open {
            if cur_status == Some(target) {
                // Same done-ness: never rewrite the reason or reopen.
                patches.push(Patch {
                    labels: (label_intent && labels_differ).then(|| full.clone()),
                    title,
                    body,
                    ..Patch::default()
                });
            } else {
                patches.push(Patch {
                    state: Some("open"),
                    labels: Some(full.clone()),
                    ..Patch::default()
                });
                patches.push(Patch {
                    state: Some("closed"),
                    state_reason,
                    labels: Some(full),
                    title,
                    body,
                    failure_context: Some("reopened but re-close failed"),
                    ..Patch::default()
                });
            }
        } else {
            let needs_labels = (label_intent || !cur_state_labels.is_empty()) && labels_differ;
            patches.push(Patch {
                state: Some("closed"),
                state_reason,
                labels: needs_labels.then_some(full),
                title,
                body,
                ..Patch::default()
            });
        }
    } else {
        projection = Projection::Status(target);
        if !cur_open {
            match target_label {
                Some(_) => {
                    patches.push(Patch {
                        state: Some("open"),
                        labels: Some(without_target),
                        title,
                        body,
                        ..Patch::default()
                    });
                    patches.push(Patch {
                        labels: Some(full),
                        failure_context: Some("reopened but re-label failed"),
                        ..Patch::default()
                    });
                }
                // Triage has no state label: a single reopen suffices.
                None => patches.push(Patch {
                    state: Some("open"),
                    labels: Some(full),
                    title,
                    body,
                    ..Patch::default()
                }),
            }
        } else {
            let target_present = target_label.is_some_and(|t| contains_ci(&current, t));
            let relabel = match resolved {
                ResolvedState::ReopenedLabel { label, .. } => {
                    target_label.is_some_and(|t| t.eq_ignore_ascii_case(label))
                }
                ResolvedState::Repair => issue.is_reopened() && target_present,
                _ => false,
            };
            if relabel {
                patches.push(Patch {
                    labels: Some(without_target),
                    title,
                    body,
                    ..Patch::default()
                });
                patches.push(Patch {
                    labels: Some(full),
                    failure_context: Some("label cleared but re-label failed"),
                    ..Patch::default()
                });
            } else {
                let state_change = !labels_eq_ci(&cur_state_labels, &desired_state_labels);
                let needs_labels = (label_intent || state_change) && labels_differ;
                patches.push(Patch {
                    labels: needs_labels.then_some(full),
                    title,
                    body,
                    ..Patch::default()
                });
            }
        }
    }

    patches.retain(|p| !p.is_empty());
    let projection = if patches.is_empty() {
        Projection::Status(cur_status.unwrap_or(target))
    } else {
        projection
    };
    if let Some(wanted) = &params.assignees
        && !set_eq_ci(wanted, &issue.assignee_logins())
    {
        match patches.first_mut() {
            Some(first) => first.assignees = Some(wanted.clone()),
            None => patches.push(Patch {
                assignees: Some(wanted.clone()),
                ..Patch::default()
            }),
        }
    }
    Ok(WritePlan {
        patches,
        projection,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sl() -> StateLabels {
        StateLabels::default()
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn issue(state: &str, reason: Option<&str>, labels: &[&str]) -> Issue {
        Issue {
            number: 7,
            title: "Title".into(),
            body: Some("Body".into()),
            state: state.into(),
            state_reason: reason.map(Into::into),
            labels: labels
                .iter()
                .map(|n| Label {
                    name: n.to_string(),
                })
                .collect(),
            pull_request: None,
            html_url: "https://github.com/octo/widgets/issues/7".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-02T00:00:00Z".into(),
            ..Issue::default()
        }
    }

    fn open(labels: &[&str]) -> Issue {
        issue("open", None, labels)
    }

    fn closed(reason: Option<&str>, labels: &[&str]) -> Issue {
        issue("closed", reason, labels)
    }

    fn status_params(st: Status) -> WriteParams {
        WriteParams {
            status: Some(st),
            ..WriteParams::default()
        }
    }

    fn plan(i: &Issue, r: ResolvedState, p: WriteParams) -> WritePlan {
        plan_write(i, &sl(), &r, &p, None).unwrap()
    }

    /// The issue as it looks after applying `plan` (labels and state only).
    fn apply(i: &Issue, plan: &WritePlan) -> Issue {
        let mut out = i.clone();
        for p in &plan.patches {
            if let Some(st) = p.state {
                out.state = st.into();
                out.state_reason = match st {
                    "open" => Some("reopened".into()),
                    _ => Some(p.state_reason.unwrap_or("completed").into()),
                };
            }
            if let Some(l) = &p.labels {
                out.labels = l.iter().map(|n| Label { name: n.clone() }).collect();
            }
        }
        out
    }

    // --- classify ---

    #[test]
    fn classify_all_six_statuses() {
        let c = |i: &Issue| classify(i, &sl());
        assert_eq!(
            c(&open(&["bug"])),
            Classified::Open {
                state: Status::Triage
            }
        );
        assert_eq!(
            c(&open(&["autobuild:icebox"])),
            Classified::Open {
                state: Status::Icebox
            }
        );
        assert_eq!(
            c(&open(&["autobuild:ready", "bug"])),
            Classified::Open {
                state: Status::Ready
            }
        );
        assert_eq!(
            c(&open(&["autobuild:in-progress"])),
            Classified::Open {
                state: Status::InProgress
            }
        );
        for reason in [None, Some("completed")] {
            assert_eq!(
                c(&closed(reason, &[])),
                Classified::Closed {
                    state: Status::Done,
                    diagnostic: None
                }
            );
        }
        for reason in ["not_planned", "duplicate"] {
            assert_eq!(
                c(&closed(Some(reason), &[])),
                Classified::Closed {
                    state: Status::Closed,
                    diagnostic: None
                }
            );
        }
    }

    #[test]
    fn classify_unknown_close_reason_is_done_with_diagnostic() {
        match classify(&closed(Some("archived"), &[]), &sl()) {
            Classified::Closed {
                state: Status::Done,
                diagnostic: Some(d),
            } => assert!(d.contains("archived") && d.contains("#7")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn classify_pr_conflict_case_and_custom_labels() {
        let mut pr = open(&[]);
        pr.pull_request = Some(json!({"url": "x"}));
        assert_eq!(classify(&pr, &sl()), Classified::Pr);
        let mut not_pr = open(&[]);
        not_pr.pull_request = Some(Value::Null);
        assert_ne!(classify(&not_pr, &sl()), Classified::Pr);

        assert_eq!(
            classify(&open(&["autobuild:ready", "AUTOBUILD:In-Progress"]), &sl()),
            Classified::Conflict {
                labels: s(&["autobuild:ready", "AUTOBUILD:In-Progress"])
            }
        );
        assert_eq!(
            classify(&open(&["AutoBuild:READY"]), &sl()),
            Classified::Open {
                state: Status::Ready
            }
        );
        let custom = StateLabels {
            ready: "autobuild:go".into(),
            ..StateLabels::default()
        };
        assert_eq!(
            classify(&open(&["autobuild:go"]), &custom),
            Classified::Open {
                state: Status::Ready
            }
        );
        assert_eq!(
            classify(&open(&["autobuild:ready"]), &custom),
            Classified::Open {
                state: Status::Triage
            }
        );
    }

    #[test]
    fn classify_closed_ignores_leftover_state_labels() {
        assert_eq!(
            classify(
                &closed(Some("completed"), &["autobuild:ready", "autobuild:icebox"]),
                &sl()
            ),
            Classified::Closed {
                state: Status::Done,
                diagnostic: None
            }
        );
    }

    #[test]
    fn unknown_reserved_labels_are_not_state() {
        let i = open(&["autobuild:doing", "autobuild:ready", "autobuild:aborted"]);
        assert_eq!(
            classify(&i, &sl()),
            Classified::Open {
                state: Status::Ready
            }
        );
        assert_eq!(
            classify(&open(&["autobuild:doing"]), &sl()),
            Classified::Open {
                state: Status::Triage
            }
        );
        assert_eq!(
            to_wire(&i, Status::Ready, &Relations::default(), None).labels,
            Vec::<String>::new(),
            "every autobuild:* label is hidden"
        );
    }

    #[test]
    fn classify_reopened_needs_check() {
        assert_eq!(
            classify(
                &issue("open", Some("reopened"), &["autobuild:ready"]),
                &sl()
            ),
            Classified::NeedsReopenCheck {
                label: "autobuild:ready".into(),
                state: Status::Ready
            }
        );
        assert_eq!(
            classify(&issue("open", Some("reopened"), &["bug"]), &sl()),
            Classified::Open {
                state: Status::Triage
            }
        );
    }

    // --- reopen_verdict ---

    #[test]
    fn reopen_verdicts() {
        use TimelineNode::*;
        let l = |n: &str| Labeled(n.into());
        assert_eq!(
            reopen_verdict(&[Reopened, l("autobuild:ready")], "autobuild:ready"),
            ReopenVerdict::Fresh
        );
        assert_eq!(
            reopen_verdict(&[l("autobuild:ready"), Reopened], "autobuild:ready"),
            ReopenVerdict::Stale
        );
        assert_eq!(
            reopen_verdict(&[], "autobuild:ready"),
            ReopenVerdict::Undecidable
        );
        assert_eq!(
            reopen_verdict(&[l("bug"), Other], "autobuild:ready"),
            ReopenVerdict::Undecidable
        );
        // Newest wins regardless of older history.
        assert_eq!(
            reopen_verdict(
                &[
                    Reopened,
                    l("autobuild:ready"),
                    Reopened,
                    l("AUTOBUILD:READY")
                ],
                "autobuild:ready"
            ),
            ReopenVerdict::Fresh
        );
        assert_eq!(
            reopen_verdict(
                &[
                    l("autobuild:ready"),
                    Reopened,
                    l("autobuild:ready"),
                    Reopened
                ],
                "autobuild:ready"
            ),
            ReopenVerdict::Stale
        );
        // A different label after the reopen is ignored.
        assert_eq!(
            reopen_verdict(
                &[
                    l("autobuild:ready"),
                    Reopened,
                    l("autobuild:icebox"),
                    l("bug")
                ],
                "autobuild:ready"
            ),
            ReopenVerdict::Stale
        );
    }

    #[test]
    fn timeline_node_from_graphql() {
        assert_eq!(
            TimelineNode::from_graphql(&json!({"__typename": "ReopenedEvent"})),
            TimelineNode::Reopened
        );
        assert_eq!(
            TimelineNode::from_graphql(
                &json!({"__typename": "LabeledEvent", "label": {"name": "x"}})
            ),
            TimelineNode::Labeled("x".into())
        );
        assert_eq!(
            TimelineNode::from_graphql(&json!({"__typename": "LabeledEvent", "label": null})),
            TimelineNode::Other
        );
        assert_eq!(TimelineNode::from_graphql(&json!({})), TimelineNode::Other);
    }

    // --- to_wire ---

    #[test]
    fn to_wire_projection() {
        let mut i = open(&[
            "bug",
            "autobuild:ready",
            "Priority:HIGH",
            "priority:p1",
            "node",
        ]);
        i.body = None;
        i.assignees = vec![
            User {
                login: "alice".into(),
            },
            User {
                login: "ALICE".into(),
            },
            User {
                login: "bob".into(),
            },
        ];
        let t = to_wire(&i, Status::Ready, &Relations::default(), None);
        assert_eq!(t.id, "#7");
        assert_eq!(t.body, "");
        assert_eq!(t.status, "ready");
        assert_eq!(t.labels, s(&["bug"]), "managed labels are hidden");
        assert_eq!(t.target_branch, None);
        assert_eq!(t.priority, "high");
        assert_eq!(t.kind, "node");
        assert_eq!(t.assignees, s(&["alice", "bob"]));
        assert!(t.blocked_by.is_empty());
        assert!(t.blockers_resolved);
        assert_eq!(t.parent_id, None);
        let rel = Relations {
            blocked_by: s(&["#2", "other/repo#3"]),
            unresolved_blockers: s(&["other/repo#3"]),
            parent_id: Some("#1".into()),
        };
        let t = to_wire(&open(&["Node"]), Status::Triage, &rel, None);
        assert_eq!(t.kind, "work", "a `Node` stand-in is not a node");
        assert_eq!(t.labels, s(&["Node"]));
        assert_eq!(t.blocked_by, rel.blocked_by);
        assert!(!t.blockers_resolved);
        assert_eq!(t.unresolved_blockers, s(&["other/repo#3"]));
        assert_eq!(t.parent_id.as_deref(), Some("#1"));
        assert_eq!(
            t.external_url.as_deref(),
            Some("https://github.com/octo/widgets/issues/7")
        );
        assert_eq!(t.created_at, "2026-01-01T00:00:00Z");
        assert_eq!(t.updated_at, "2026-01-02T00:00:00Z");
    }

    // --- labels ---

    #[test]
    fn union_and_equality() {
        assert_eq!(
            union_dedup_ci(&s(&["Bug", "x"]), &s(&["bug", "autobuild", "X", "new"])),
            s(&["Bug", "x", "autobuild", "new"])
        );
        assert!(labels_eq_ci(&s(&["A", "b"]), &s(&["B", "a"])));
        assert!(labels_eq_ci(&[], &[]));
        assert!(!labels_eq_ci(&s(&["a"]), &s(&["a", "b"])));
    }

    #[test]
    fn reserved_refusal() {
        assert!(refuse_reserved(&s(&["bug", "autobuilder"])).is_ok());
        let e = refuse_reserved(&s(&["bug", "AutoBuild:ready"])).unwrap_err();
        assert_eq!(e.code, ab_ticket_protocol::ERR_INVALID_INPUT);
        assert!(e.message.contains("AutoBuild:ready"));
        assert!(is_reserved("autobuild:"));
        assert!(!is_reserved("autobuild"));
        assert!(!is_reserved("é"));
    }

    // --- plan_write ---

    fn known_issue(st: Status) -> Issue {
        match st {
            Status::Triage => open(&["bug"]),
            Status::Icebox => open(&["bug", "autobuild:icebox"]),
            Status::Ready => open(&["bug", "autobuild:ready"]),
            Status::InProgress => open(&["bug", "autobuild:in-progress"]),
            Status::Done => closed(Some("completed"), &["bug"]),
            Status::Closed => closed(Some("not_planned"), &["bug"]),
        }
    }

    #[test]
    fn plan_every_current_target_pair() {
        for cur in Status::ALL {
            for target in Status::ALL {
                let i = known_issue(cur);
                let p = plan(&i, ResolvedState::Known(cur), status_params(target));
                let after = apply(&i, &p);
                let ctx = format!("{cur:?} -> {target:?}: {p:?}");
                if cur == target {
                    assert!(p.patches.is_empty(), "{ctx}");
                    assert_eq!(p.projection, Projection::Status(cur), "{ctx}");
                    continue;
                }
                // The resulting issue classifies as the target.
                let got = match classify(&after, &sl()) {
                    Classified::Open { state } | Classified::Closed { state, .. } => state,
                    // A reopened issue with a label we just (re)applied.
                    Classified::NeedsReopenCheck { state, .. } => state,
                    other => panic!("{ctx}: {other:?}"),
                };
                assert_eq!(got, target, "{ctx}");
                // Visible labels survive.
                assert!(contains_ci(&after.label_names(), "bug"), "{ctx}");
                // Labels sent are always verified-full sets.
                let two_step = cur.is_closed() != target.is_closed()
                    && !target.is_closed()
                    && target != Status::Triage
                    || cur.is_closed() && target.is_closed();
                assert_eq!(p.patches.len(), if two_step { 2 } else { 1 }, "{ctx}");
                if target.is_closed() {
                    assert_eq!(p.projection, Projection::ClassifyClosed, "{ctx}");
                } else {
                    assert_eq!(p.projection, Projection::Status(target), "{ctx}");
                }
            }
        }
    }

    #[test]
    fn plan_done_to_closed_reopens_then_recloses() {
        let i = closed(Some("completed"), &["bug"]);
        let p = plan(
            &i,
            ResolvedState::Known(Status::Done),
            WriteParams {
                status: Some(Status::Closed),
                title: Some("New".into()),
                ..Default::default()
            },
        );
        assert_eq!(p.patches.len(), 2);
        assert_eq!(
            p.patches[0].to_json(),
            json!({"state": "open", "labels": ["bug"]})
        );
        assert_eq!(
            p.patches[1].to_json(),
            json!({"state": "closed", "state_reason": "not_planned", "labels": ["bug"], "title": "New"})
        );
        assert_eq!(
            p.patches[1].failure_context,
            Some("reopened but re-close failed")
        );
        let back = plan(
            &closed(Some("duplicate"), &[]),
            ResolvedState::Known(Status::Closed),
            status_params(Status::Done),
        );
        assert_eq!(back.patches[1].state_reason, Some("completed"));
    }

    #[test]
    fn plan_two_step_reopen() {
        let i = closed(Some("completed"), &["bug", "autobuild:ready"]);
        let p = plan(
            &i,
            ResolvedState::Known(Status::Done),
            WriteParams {
                status: Some(Status::Ready),
                body: Some("b2".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            p.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![
                json!({"state": "open", "labels": ["bug"], "body": "b2"}),
                json!({"labels": ["bug", "autobuild:ready"]}),
            ]
        );
        assert_eq!(
            p.patches[1].failure_context,
            Some("reopened but re-label failed")
        );
        // Reopening to triage is a single PATCH (triage has no state label).
        let t = plan(
            &i,
            ResolvedState::Known(Status::Done),
            status_params(Status::Triage),
        );
        assert_eq!(
            t.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![json!({"state": "open", "labels": ["bug"]})]
        );
        assert_eq!(t.projection, Projection::Status(Status::Triage));
    }

    #[test]
    fn plan_reopened_label_same_vs_different() {
        let i = issue("open", Some("reopened"), &["bug", "autobuild:ready"]);
        let resolved = ResolvedState::ReopenedLabel {
            label: "autobuild:ready".into(),
            state: Status::Ready,
        };
        let same = plan(&i, resolved.clone(), status_params(Status::Ready));
        assert_eq!(
            same.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![
                json!({"labels": ["bug"]}),
                json!({"labels": ["bug", "autobuild:ready"]})
            ]
        );
        assert_eq!(
            same.patches[1].failure_context,
            Some("label cleared but re-label failed")
        );
        assert_eq!(same.projection, Projection::Status(Status::Ready));

        let diff = plan(&i, resolved.clone(), status_params(Status::InProgress));
        assert_eq!(
            diff.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![json!({"labels": ["bug", "autobuild:in-progress"]})]
        );
        let triage = plan(&i, resolved, status_params(Status::Triage));
        assert_eq!(
            triage
                .patches
                .iter()
                .map(Patch::to_json)
                .collect::<Vec<_>>(),
            vec![json!({"labels": ["bug"]})]
        );
        assert_eq!(triage.projection, Projection::Status(Status::Triage));
    }

    #[test]
    fn plan_stale_label_edits_heal() {
        let i = issue("open", Some("reopened"), &["bug", "autobuild:ready"]);
        let resolved = ResolvedState::StaleLabel {
            label: "autobuild:ready".into(),
        };
        let title_only = plan(
            &i,
            resolved.clone(),
            WriteParams {
                title: Some("T2".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            title_only
                .patches
                .iter()
                .map(Patch::to_json)
                .collect::<Vec<_>>(),
            vec![json!({"title": "T2", "labels": ["bug"]})]
        );
        assert_eq!(title_only.projection, Projection::Status(Status::Triage));

        let labels_only = plan(
            &i,
            resolved,
            WriteParams {
                labels: Some(s(&["docs"])),
                ..Default::default()
            },
        );
        assert_eq!(
            labels_only
                .patches
                .iter()
                .map(Patch::to_json)
                .collect::<Vec<_>>(),
            vec![json!({"labels": ["docs"]})]
        );
        assert_eq!(labels_only.projection, Projection::Status(Status::Triage));
    }

    #[test]
    fn plan_fresh_title_only_sends_no_labels() {
        let i = issue("open", Some("reopened"), &["bug", "autobuild:ready"]);
        let p = plan(
            &i,
            ResolvedState::Known(Status::Ready),
            WriteParams {
                title: Some("T2".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            p.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![json!({"title": "T2"})]
        );
        assert_eq!(p.projection, Projection::Status(Status::Ready));

        // A labels-only edit keeps the (already present) state label.
        let l = plan(
            &i,
            ResolvedState::Known(Status::Ready),
            WriteParams {
                labels: Some(s(&["docs"])),
                ..Default::default()
            },
        );
        assert_eq!(
            l.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![json!({"labels": ["docs", "autobuild:ready"]})]
        );
    }

    #[test]
    fn plan_closed_duplicate_edits_never_touch_state() {
        let i = closed(Some("duplicate"), &["bug", "autobuild:ready"]);
        let k = ResolvedState::Known(Status::Closed);
        let title = plan(
            &i,
            k.clone(),
            WriteParams {
                title: Some("T2".into()),
                body: Some("B2".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            title.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![json!({"title": "T2", "body": "B2"})]
        );
        let labels = plan(
            &i,
            k.clone(),
            WriteParams {
                labels: Some(s(&["docs"])),
                ..Default::default()
            },
        );
        assert_eq!(
            labels
                .patches
                .iter()
                .map(Patch::to_json)
                .collect::<Vec<_>>(),
            vec![json!({"labels": ["docs"]})]
        );
        let explicit = plan(&i, k, status_params(Status::Closed));
        assert!(explicit.patches.is_empty(), "{explicit:?}");
        assert_eq!(explicit.projection, Projection::Status(Status::Closed));
    }

    #[test]
    fn plan_noop() {
        let i = open(&["bug", "autobuild:ready"]);
        let p = plan(
            &i,
            ResolvedState::Known(Status::Ready),
            WriteParams {
                title: Some("Title".into()),
                body: Some("Body".into()),
                status: Some(Status::Ready),
                labels: Some(s(&["BUG"])),
                ..Default::default()
            },
        );
        assert!(p.patches.is_empty(), "{p:?}");
        assert_eq!(p.projection, Projection::Status(Status::Ready));
        let none = plan(
            &i,
            ResolvedState::Known(Status::Ready),
            WriteParams::default(),
        );
        assert!(none.patches.is_empty());
    }

    #[test]
    fn plan_close_strips_only_configured_state_labels() {
        let i = open(&["bug", "autobuild:ready", "autobuild:doing"]);
        let p = plan(
            &i,
            ResolvedState::Known(Status::Ready),
            status_params(Status::Done),
        );
        assert_eq!(
            p.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![json!({
                "state": "closed",
                "state_reason": "completed",
                "labels": ["bug", "autobuild:doing"]
            })]
        );
        // Closing a triage issue sends no labels at all.
        let t = plan(
            &open(&["bug"]),
            ResolvedState::Known(Status::Triage),
            status_params(Status::Closed),
        );
        assert_eq!(
            t.patches[0].to_json(),
            json!({"state": "closed", "state_reason": "not_planned"})
        );
    }

    #[test]
    fn plan_repair_conflict() {
        let i = open(&["bug", "autobuild:ready", "autobuild:in-progress"]);
        let p = plan(&i, ResolvedState::Repair, status_params(Status::Ready));
        assert_eq!(
            p.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![json!({"labels": ["bug", "autobuild:ready"]})]
        );
        // On a reopened issue whose target label is already present, the
        // repair relabels in two steps so it reads back Fresh.
        let r = issue(
            "open",
            Some("reopened"),
            &["autobuild:ready", "autobuild:in-progress"],
        );
        let p = plan(&r, ResolvedState::Repair, status_params(Status::Ready));
        assert_eq!(p.patches.len(), 2);
        assert_eq!(p.patches[0].to_json(), json!({"labels": []}));
        assert_eq!(
            p.patches[1].to_json(),
            json!({"labels": ["autobuild:ready"]})
        );
        assert!(
            plan_write(
                &i,
                &sl(),
                &ResolvedState::Repair,
                &WriteParams::default(),
                None
            )
            .is_err()
        );
    }

    // --- T-26 label composition ---

    fn labels_of(p: &WritePlan) -> Vec<Option<Vec<String>>> {
        p.patches.iter().map(|x| x.labels.clone()).collect()
    }

    #[test]
    fn plan_priority_only_keeps_visible_and_state() {
        let i = open(&["bug", "autobuild:ready", "autobuild:doing"]);
        let p = plan(
            &i,
            ResolvedState::Known(Status::Ready),
            WriteParams {
                priority: Some(Priority::High),
                ..Default::default()
            },
        );
        assert_eq!(
            labels_of(&p),
            vec![Some(s(&[
                "bug",
                "autobuild:doing",
                "priority:high",
                "autobuild:ready"
            ]))]
        );
        assert_eq!(p.projection, Projection::Status(Status::Ready));
    }

    #[test]
    fn plan_priority_collapses_and_normal_strips() {
        let i = open(&["bug", "priority:low", "Priority:Urgent", "priority:p1"]);
        let k = ResolvedState::Known(Status::Triage);
        let p = plan(
            &i,
            k.clone(),
            WriteParams {
                priority: Some(Priority::Urgent),
                ..Default::default()
            },
        );
        assert_eq!(labels_of(&p), vec![Some(s(&["bug", "priority:urgent"]))]);
        let n = plan(
            &i,
            k.clone(),
            WriteParams {
                priority: Some(Priority::Normal),
                ..Default::default()
            },
        );
        assert_eq!(labels_of(&n), vec![Some(s(&["bug"]))]);
        // Writing the priority already present sends nothing.
        let same = plan(
            &open(&["bug", "priority:high"]),
            k,
            WriteParams {
                priority: Some(Priority::High),
                ..Default::default()
            },
        );
        assert!(same.patches.is_empty(), "{same:?}");
    }

    #[test]
    fn plan_labels_only_keeps_priority_and_node() {
        let i = open(&["bug", "priority:high", "node", "autobuild:icebox"]);
        let p = plan(
            &i,
            ResolvedState::Known(Status::Icebox),
            WriteParams {
                labels: Some(s(&["docs"])),
                ..Default::default()
            },
        );
        assert_eq!(
            labels_of(&p),
            vec![Some(s(&[
                "docs",
                "priority:high",
                "node",
                "autobuild:icebox"
            ]))]
        );
    }

    #[test]
    fn plan_kind_promotes_and_demotes() {
        let k = ResolvedState::Known(Status::Triage);
        let up = plan(
            &open(&["bug", "Node.js"]),
            k.clone(),
            WriteParams {
                kind: Some(Kind::Node),
                ..Default::default()
            },
        );
        assert_eq!(labels_of(&up), vec![Some(s(&["bug", "Node.js", "node"]))]);
        let down = plan(
            &open(&["bug", "node", "priority:low"]),
            k.clone(),
            WriteParams {
                kind: Some(Kind::Work),
                ..Default::default()
            },
        );
        assert_eq!(labels_of(&down), vec![Some(s(&["bug", "priority:low"]))]);
        let same = plan(
            &open(&["node"]),
            k,
            WriteParams {
                kind: Some(Kind::Node),
                ..Default::default()
            },
        );
        assert!(same.patches.is_empty());
    }

    #[test]
    fn plan_assignees_attach_to_first_patch_or_stand_alone() {
        let mut i = open(&["bug"]);
        i.assignees = vec![User {
            login: "Alice".into(),
        }];
        let k = ResolvedState::Known(Status::Triage);
        let same = plan(
            &i,
            k.clone(),
            WriteParams {
                assignees: Some(s(&["alice"])),
                ..Default::default()
            },
        );
        assert!(same.patches.is_empty(), "case-insensitive set compare");
        let lone = plan(
            &i,
            k.clone(),
            WriteParams {
                assignees: Some(Vec::new()),
                ..Default::default()
            },
        );
        assert_eq!(
            lone.patches.iter().map(Patch::to_json).collect::<Vec<_>>(),
            vec![json!({"assignees": []})]
        );
        assert_eq!(lone.projection, Projection::Status(Status::Triage));
        let combined = plan(
            &i,
            k,
            WriteParams {
                status: Some(Status::Ready),
                priority: Some(Priority::Low),
                kind: Some(Kind::Node),
                labels: Some(s(&["docs"])),
                assignees: Some(s(&["bob"])),
                ..Default::default()
            },
        );
        assert_eq!(
            combined
                .patches
                .iter()
                .map(Patch::to_json)
                .collect::<Vec<_>>(),
            vec![json!({
                "labels": ["docs", "priority:low", "node", "autobuild:ready"],
                "assignees": ["bob"],
            })]
        );
        // A two-step reopen carries the assignees on the first PATCH.
        let mut c = closed(Some("completed"), &["bug"]);
        c.assignees = Vec::new();
        let r = plan(
            &c,
            ResolvedState::Known(Status::Done),
            WriteParams {
                status: Some(Status::Ready),
                assignees: Some(s(&["bob"])),
                ..Default::default()
            },
        );
        assert_eq!(r.patches.len(), 2);
        assert_eq!(r.patches[0].assignees, Some(s(&["bob"])));
        assert_eq!(r.patches[1].assignees, None);
    }

    #[test]
    fn plan_stale_heal_with_default_params() {
        let i = issue(
            "open",
            Some("reopened"),
            &["bug", "autobuild:ready", "priority:high", "node"],
        );
        let p = plan(
            &i,
            ResolvedState::StaleLabel {
                label: "autobuild:ready".into(),
            },
            WriteParams::default(),
        );
        assert_eq!(
            labels_of(&p),
            vec![Some(s(&["bug", "priority:high", "node"]))]
        );
        assert_eq!(p.projection, Projection::Status(Status::Triage));
        let k = plan(
            &closed(Some("duplicate"), &[]),
            ResolvedState::Known(Status::Closed),
            WriteParams::default(),
        );
        assert!(k.patches.is_empty());
        assert_eq!(k.projection, Projection::Status(Status::Closed));
    }

    #[test]
    fn visible_labels_hide_managed() {
        assert_eq!(
            visible_labels(
                &s(&[
                    "bug",
                    "autobuild:ready",
                    "priority:x",
                    "PRIORITY:HIGH",
                    "node",
                    "Node",
                    "nodes"
                ]),
                None
            ),
            s(&["bug", "Node", "nodes"])
        );
    }

    #[test]
    fn scope_label_is_hidden_and_detected_case_insensitively() {
        let names = s(&["bug", "AB-Managed", "autobuild:ready"]);
        assert_eq!(visible_labels(&names, None), s(&["bug", "AB-Managed"]));
        assert_eq!(visible_labels(&names, Some("ab-managed")), s(&["bug"]));
        let i = open(&["bug", "Auto Build ✓"]);
        assert!(has_label_ci(&i, "auto build ✓"));
        assert!(has_label_ci(&i, "AUTO BUILD ✓"));
        assert!(!has_label_ci(&i, "auto build"));
        let t = to_wire(
            &i,
            Status::Triage,
            &Relations::default(),
            Some("AUTO build ✓"),
        );
        assert_eq!(t.labels, s(&["bug"]));
    }

    fn scoped_plan(i: &Issue, r: ResolvedState, p: WriteParams) -> WritePlan {
        plan_write(i, &sl(), &r, &p, Some("ab-managed")).unwrap()
    }

    #[test]
    fn every_label_write_keeps_the_scope_label() {
        // Explicit labels replace the visible set; the scope label survives in the
        // issue's own casing and is not duplicated.
        let i = open(&["bug", "AB-Managed", "autobuild:ready"]);
        let p = scoped_plan(
            &i,
            ResolvedState::Known(Status::Ready),
            WriteParams {
                labels: Some(s(&["feature"])),
                ..WriteParams::default()
            },
        );
        assert_eq!(
            labels_of(&p),
            vec![Some(s(&["feature", "AB-Managed", "autobuild:ready"]))]
        );

        // Status change and close keep it.
        let p = scoped_plan(
            &i,
            ResolvedState::Known(Status::Ready),
            status_params(Status::InProgress),
        );
        assert_eq!(
            labels_of(&p),
            vec![Some(s(&["bug", "AB-Managed", "autobuild:in-progress"]))]
        );
        let p = scoped_plan(
            &i,
            ResolvedState::Known(Status::Ready),
            status_params(Status::Done),
        );
        assert_eq!(labels_of(&p), vec![Some(s(&["bug", "AB-Managed"]))]);

        // Reopen two-step (closed → ready): both steps keep it.
        let c = closed(Some("completed"), &["bug", "ab-managed"]);
        let p = scoped_plan(
            &c,
            ResolvedState::Known(Status::Done),
            status_params(Status::Ready),
        );
        assert_eq!(
            labels_of(&p),
            vec![
                Some(s(&["bug", "ab-managed"])),
                Some(s(&["bug", "ab-managed", "autobuild:ready"]))
            ]
        );

        // Heal of a stale label keeps it.
        let p = scoped_plan(
            &i,
            ResolvedState::StaleLabel {
                label: "autobuild:ready".into(),
            },
            WriteParams::default(),
        );
        assert_eq!(labels_of(&p), vec![Some(s(&["bug", "AB-Managed"]))]);

        // A title-only edit sends no labels at all.
        let p = scoped_plan(
            &i,
            ResolvedState::Known(Status::Ready),
            WriteParams {
                title: Some("New".into()),
                ..WriteParams::default()
            },
        );
        assert_eq!(labels_of(&p), vec![None]);
    }

    fn gq_node(state: &str, reason: Value) -> Value {
        serde_json::json!({
            "number": 7, "databaseId": 1007, "title": "T", "body": "B",
            "state": state, "stateReason": reason,
            "createdAt": "2026-01-01T00:00:01Z", "updatedAt": "2026-01-01T00:00:02Z",
            "url": "https://github.com/octo/widgets/issues/7",
            "repository": {"nameWithOwner": "octo/widgets"},
            "labels": {"totalCount": 2, "nodes": [{"name": "zeta"}, {"name": "alpha"}]},
            "assignees": {"totalCount": 2, "nodes": [{"login": "zed"}, {"login": "amy"}]},
            "parent": {"number": 3, "repository": {"nameWithOwner": "other/repo"}},
            "subIssuesSummary": {"total": 4},
            "issueDependenciesSummary": {"blockedBy": 1, "totalBlockedBy": 2},
            "blockedBy": {"totalCount": 2, "nodes": [
                gq_blocker_node(9, "octo/widgets", "OPEN", Value::Null),
                gq_blocker_node(4, "Other/Repo", "CLOSED", "NOT_PLANNED".into()),
            ]},
        })
    }

    fn gq_blocker_node(n: u64, nwo: &str, state: &str, reason: Value) -> Value {
        serde_json::json!({
            "number": n, "databaseId": 5000 + n, "state": state, "stateReason": reason,
            "url": format!("https://github.com/{nwo}/issues/{n}"),
            "repository": {"nameWithOwner": nwo},
        })
    }

    #[test]
    fn graphql_blockers_complete_truncated_null_and_malformed() {
        // Complete: REST-shaped blockers, in the order served.
        let g = graphql_issue_to_rest(&gq_node("OPEN", Value::Null)).unwrap();
        let got: Vec<Issue> = g
            .blocked_by
            .unwrap()
            .into_iter()
            .map(|v| serde_json::from_value(v).unwrap())
            .collect();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].number, 9);
        assert_eq!(got[0].id, 5009);
        assert!(got[0].is_open());
        assert_eq!(got[0].html_url, "https://github.com/octo/widgets/issues/9");
        assert_eq!(
            crate::refs::ref_of(&got[0]).map(|r| (r.owner, r.repo, r.number)),
            Some(("octo".into(), "widgets".into(), 9))
        );
        assert_eq!(got[1].state, "closed");
        assert_eq!(got[1].state_reason.as_deref(), Some("not_planned"));
        assert!(!got[1].is_closed_completed());
        assert_eq!(
            crate::refs::ref_of(&got[1]).map(|r| (r.owner, r.repo, r.number)),
            Some(("Other".into(), "Repo".into(), 4))
        );
        // A closed-completed blocker resolves.
        let mut v = gq_node("OPEN", Value::Null);
        v["blockedBy"]["nodes"][0] =
            gq_blocker_node(9, "octo/widgets", "CLOSED", "COMPLETED".into());
        let b: Issue = serde_json::from_value(
            graphql_issue_to_rest(&v).unwrap().blocked_by.unwrap()[0].clone(),
        )
        .unwrap();
        assert!(b.is_closed_completed());
        // No blockers at all is complete and empty.
        let mut v = gq_node("OPEN", Value::Null);
        v["blockedBy"] = serde_json::json!({"totalCount": 0, "nodes": []});
        assert_eq!(graphql_issue_to_rest(&v).unwrap().blocked_by, Some(vec![]));

        // Truncated (more than `first:`) or a null node: REST decides.
        let mut v = gq_node("OPEN", Value::Null);
        v["blockedBy"]["totalCount"] = 21.into();
        let g = graphql_issue_to_rest(&v).unwrap();
        assert_eq!(g.blocked_by, None);
        assert!(!g.overflow, "blocker truncation never re-reads the issue");
        let mut v = gq_node("OPEN", Value::Null);
        v["blockedBy"]["nodes"][1] = Value::Null;
        assert_eq!(graphql_issue_to_rest(&v).unwrap().blocked_by, None);

        // Malformed: an error, never a defaulted list.
        type Edit = fn(&mut Value);
        let cases: Vec<(&str, Edit)> = vec![
            ("`blockedBy` is missing", |v| {
                v.as_object_mut().unwrap().remove("blockedBy");
            }),
            ("`blockedBy` is missing or not an object", |v| {
                v["blockedBy"] = serde_json::json!([])
            }),
            ("`blockedBy`: `totalCount`", |v| {
                v["blockedBy"].as_object_mut().unwrap().remove("totalCount");
            }),
            ("`blockedBy.nodes`", |v| {
                v["blockedBy"]["nodes"] = serde_json::json!({})
            }),
            ("`blockedBy.totalCount` (1)", |v| {
                v["blockedBy"]["totalCount"] = 1.into()
            }),
            ("`blockedBy.nodes[]` is not an object", |v| {
                v["blockedBy"]["nodes"][0] = 5.into()
            }),
            ("a blocker has no valid `number`", |v| {
                v["blockedBy"]["nodes"][0]["number"] = 0.into()
            }),
            ("blocker #9: `databaseId`", |v| {
                v["blockedBy"]["nodes"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("databaseId");
            }),
            ("blocker #9: `state`", |v| {
                v["blockedBy"]["nodes"][0]["state"] = Value::Null
            }),
            ("blocker #9: `stateReason`", |v| {
                v["blockedBy"]["nodes"][0]["stateReason"] = 3.into()
            }),
            ("blocker #9: `url`", |v| {
                v["blockedBy"]["nodes"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("url");
            }),
            ("blocker #9: `repository`", |v| {
                v["blockedBy"]["nodes"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("repository");
            }),
            ("blocker #9: `repository.nameWithOwner`", |v| {
                v["blockedBy"]["nodes"][0]["repository"]["nameWithOwner"] = "widgets".into()
            }),
        ];
        for (needle, f) in cases {
            let mut v = gq_node("OPEN", Value::Null);
            f(&mut v);
            let e = graphql_issue_to_rest(&v).unwrap_err();
            assert!(e.starts_with("#7: "), "{needle}: {e}");
            assert!(e.contains(needle), "{e:?} lacks {needle:?}");
        }
        // A malformed node next to a null one is still malformed.
        let mut v = gq_node("OPEN", Value::Null);
        v["blockedBy"]["nodes"][0] = Value::Null;
        v["blockedBy"]["nodes"][1]["url"] = Value::Null;
        assert!(graphql_issue_to_rest(&v).is_err());
    }

    #[test]
    fn graphql_node_decodes_like_the_rest_issue() {
        for (state, gq_reason, rest_reason) in [
            ("OPEN", Value::Null, Value::Null),
            ("OPEN", "REOPENED".into(), "reopened".into()),
            ("CLOSED", "COMPLETED".into(), "completed".into()),
            ("CLOSED", "NOT_PLANNED".into(), "not_planned".into()),
            ("CLOSED", "DUPLICATE".into(), "duplicate".into()),
            ("CLOSED", Value::Null, Value::Null),
            ("CLOSED", "MYSTERY".into(), "mystery".into()),
        ] {
            let g = graphql_issue_to_rest(&gq_node(state, gq_reason)).unwrap();
            assert_eq!(g.number, 7);
            assert!(!g.overflow);
            let rest = serde_json::json!({
                "id": 1007, "number": 7, "title": "T", "body": "B",
                "state": state.to_lowercase(), "state_reason": rest_reason,
                "labels": [{"name": "zeta", "color": "ededed"}, {"name": "alpha", "color": "ededed"}],
                "assignees": [{"login": "zed"}, {"login": "amy"}],
                "html_url": "https://github.com/octo/widgets/issues/7",
                "url": "https://api.github.com/repos/octo/widgets/issues/7",
                "repository_url": "https://api.github.com/repos/octo/widgets",
                "parent_issue_url": "https://api.github.com/repos/other/repo/issues/3",
                "sub_issues_summary": {"total": 4, "completed": 0, "percent_completed": 0},
                "issue_dependencies_summary": {"blocked_by": 1, "total_blocked_by": 2, "blocking": 0, "total_blocking": 0},
                "created_at": "2026-01-01T00:00:01Z", "updated_at": "2026-01-01T00:00:02Z",
            });
            let got: Issue = serde_json::from_value(g.rest).unwrap();
            let want: Issue = serde_json::from_value(rest).unwrap();
            assert_eq!(got, want, "{state} {:?}", want.state_reason);
            assert!(!got.is_pr());
            assert_eq!(
                crate::refs::ref_of(&got).map(|r| (r.owner, r.repo, r.number)),
                Some(("octo".into(), "widgets".into(), 7))
            );
        }
    }

    #[test]
    fn graphql_node_overflow_and_validation() {
        let mut v = gq_node("OPEN", Value::Null);
        v["labels"]["totalCount"] = 101.into();
        assert!(graphql_issue_to_rest(&v).unwrap().overflow);
        let mut v = gq_node("OPEN", Value::Null);
        v["assignees"]["totalCount"] = 21.into();
        assert!(graphql_issue_to_rest(&v).unwrap().overflow);
        let mut v = gq_node("OPEN", Value::Null);
        v["parent"] = Value::Null;
        let got: Issue = serde_json::from_value(graphql_issue_to_rest(&v).unwrap().rest).unwrap();
        assert_eq!(got.parent_issue_url, None);

        assert!(graphql_issue_to_rest(&Value::Null).is_err());
        let mut v = gq_node("OPEN", Value::Null);
        v["number"] = 0.into();
        assert!(graphql_issue_to_rest(&v).is_err());
        let mut v = gq_node("OPEN", Value::Null);
        v["assignees"]["nodes"] = serde_json::json!([{"login": 5}]);
        let e = graphql_issue_to_rest(&v).unwrap_err();
        assert!(e.starts_with("#7: `assignees.nodes[]`"), "{e}");
        let mut v = gq_node("OPEN", Value::Null);
        v["repository"]["nameWithOwner"] = "a/b/c".into();
        assert!(graphql_issue_to_rest(&v).is_err());
    }

    #[test]
    fn summaries_and_helpers() {
        let mut i = closed(Some("completed"), &[]);
        assert!(i.is_closed_completed());
        i.state_reason = None;
        assert!(i.is_closed_completed());
        i.state_reason = Some("not_planned".into());
        assert!(!i.is_closed_completed());
        assert!(!open(&[]).is_closed_completed());
        assert!(!i.summary_says_unblocked());
        i.issue_dependencies_summary = Some(DependencySummary {
            total_blocked_by: None,
            blocked_by: Some(0),
        });
        assert!(i.summary_says_unblocked());
        i.issue_dependencies_summary = Some(DependencySummary {
            total_blocked_by: Some(1),
            blocked_by: Some(0),
        });
        assert!(!i.summary_says_unblocked());
        let v: Issue = serde_json::from_value(json!({
            "number": 3, "id": 1003, "state": "open",
            "assignees": [{"login": "a"}],
            "parent_issue_url": null,
            "sub_issues_summary": {"total": 2, "completed": 0, "percent_completed": 0},
            "issue_dependencies_summary": {"blocked_by": 1, "total_blocked_by": 2, "blocking": 0, "total_blocking": 0},
        }))
        .unwrap();
        assert_eq!(v.id, 1003);
        assert_eq!(v.sub_issues_summary.unwrap().total, 2);
        assert_eq!(
            v.issue_dependencies_summary.unwrap().total_blocked_by,
            Some(2)
        );
    }
}
