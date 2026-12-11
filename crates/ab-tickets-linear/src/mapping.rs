//! Pure Linear issue → canonical ticket mapping (tickets.md §6.2–§6.5) and
//! the archived/trashed classifier (§6.3).

use ab_ticket_protocol::WireTicket;

use crate::NODE_LABEL;
use crate::error::AdapterError;
use crate::ids::cmp_ids;
use crate::model::Issue;
use crate::status::Status;
use crate::team::Team;

/// Why an issue does not exist for Autobuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gone {
    /// `trashed: true`: not found everywhere (watch reason `deleted`).
    Trashed,
    /// Archived in an open state type (watch reason `archived`).
    ArchivedOpen,
}

impl Gone {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Trashed => "deleted",
            Self::ArchivedOpen => "archived",
        }
    }
}

/// The one archived/trashed rule shared by get, list, search, writes and
/// both watch poll kinds. Archived completed/canceled issues are live (Linear
/// auto-archives closed issues).
pub fn classify(issue: &Issue) -> Result<(), Gone> {
    if issue.is_trashed() {
        Err(Gone::Trashed)
    } else if issue.is_archived() && !issue.is_terminal() {
        Err(Gone::ArchivedOpen)
    } else {
        Ok(())
    }
}

/// Linear priority (0 none, 1 urgent, 2 high, 3 medium, 4 low) → canonical.
pub fn read_priority(p: f64) -> &'static str {
    match p.round() as i64 {
        1 => "urgent",
        2 => "high",
        4 => "low",
        _ => "normal",
    }
}

/// The Linear value to write for a canonical priority, or `None` when the
/// current value already means it (`normal` never churns 0 ↔ 3).
pub fn write_priority(p: &str, current: Option<f64>) -> Result<Option<i64>, AdapterError> {
    let want = match p {
        "urgent" => 1,
        "high" => 2,
        "normal" => 3,
        "low" => 4,
        other => {
            return Err(AdapterError::invalid_input(format!(
                "unknown priority {:?} (expected urgent, high, normal or low)",
                ab_ticket_protocol::sanitize_display(other)
            )));
        }
    };
    Ok(match current {
        Some(c) if read_priority(c) == p => None,
        _ => Some(want),
    })
}

/// Whether `name` is the scope label (case-insensitive).
pub fn is_scope(name: &str, scope: Option<&str>) -> bool {
    scope.is_some_and(|s| s.eq_ignore_ascii_case(name))
}

/// Whether `name` is managed (hidden from visible labels).
pub fn is_managed(name: &str, scope: Option<&str>) -> bool {
    name == NODE_LABEL || is_scope(name, scope)
}

/// Visible labels, sorted case-insensitively (stable across reads).
pub fn visible_labels(issue: &Issue, scope: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in &issue.labels.nodes {
        if !is_managed(&l.name, scope) && !out.iter().any(|o| o.eq_ignore_ascii_case(&l.name)) {
            out.push(l.name.clone());
        }
    }
    out.sort_by_key(|a| a.to_lowercase());
    out
}

/// The status of one of our team's issues.
pub fn status_of(issue: &Issue, team: &Team) -> Status {
    team.read(&issue.state.id, &issue.state.kind)
}

/// The canonical `parent_id`: a same-team parent with the exact `node`
/// label, in or out of scope; anything else is plain Linear grouping.
pub fn parent_id(issue: &Issue, team: &Team) -> Option<String> {
    issue
        .parent
        .as_ref()
        .filter(|p| p.team.key.eq_ignore_ascii_case(&team.key) && p.is_node())
        .map(|p| crate::model::Issue {
            identifier: p.identifier.clone(),
            ..Default::default()
        })
        .map(|i| i.canonical_id())
}

/// Projects one of our team's issues (all relation pages already read).
pub fn to_wire(issue: &Issue, team: &Team, scope: Option<&str>) -> WireTicket {
    let mut blockers: Vec<(String, bool)> = Vec::new();
    for (_, b) in issue.blockers() {
        let id = Issue {
            identifier: b.identifier.clone(),
            ..Default::default()
        }
        .canonical_id();
        if !blockers.iter().any(|(x, _)| *x == id) {
            blockers.push((id, b.state.kind == "completed"));
        }
    }
    blockers.sort_by(|a, b| cmp_ids(&team.key, &a.0, &b.0));
    let unresolved: Vec<String> = blockers
        .iter()
        .filter(|(_, done)| !done)
        .map(|(id, _)| id.clone())
        .collect();
    WireTicket {
        id: issue.canonical_id(),
        title: issue.title.clone(),
        body: issue.description.clone().unwrap_or_default(),
        status: status_of(issue, team).as_str().to_string(),
        target_branch: None,
        labels: visible_labels(issue, scope),
        priority: read_priority(issue.priority).to_string(),
        assignees: issue
            .assignee
            .as_ref()
            .map(|a| vec![a.display_name.clone()])
            .unwrap_or_default(),
        blockers_resolved: unresolved.is_empty(),
        blocked_by: blockers.into_iter().map(|(id, _)| id).collect(),
        unresolved_blockers: unresolved,
        kind: if issue.is_node() { "node" } else { "work" }.to_string(),
        parent_id: parent_id(issue, team),
        external_url: Some(issue.url.clone()).filter(|u| !u.is_empty()),
        created_at: issue.created_at.clone(),
        updated_at: issue.updated_at.clone(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::team::tests::default_states;
    use crate::team::{StateMap, Team};

    pub fn team() -> Team {
        let states = default_states();
        Team {
            id: "team-eng".into(),
            key: "ENG".into(),
            name: "Engineering".into(),
            map: StateMap::resolve("ENG", &states, &Default::default()),
            states,
        }
    }

    pub fn issue_json(n: u64, state: (&str, &str)) -> Value {
        json!({
            "id": format!("uuid-{n}"),
            "identifier": format!("ENG-{n}"),
            "title": format!("Issue {n}"),
            "description": "body",
            "url": format!("https://linear.app/acme/issue/ENG-{n}"),
            "priority": 0,
            "createdAt": "2026-12-01T00:00:00.000Z",
            "updatedAt": "2026-12-02T00:00:00.000Z",
            "archivedAt": null,
            "trashed": null,
            "team": { "id": "team-eng", "key": "ENG" },
            "state": { "id": state.0, "name": "x", "type": state.1 },
            "assignee": null,
            "labels": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } },
            "parent": null,
            "inverseRelations": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } }
        })
    }

    fn issue(v: Value) -> Issue {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn priority_read_and_write() {
        for (p, want) in [
            (0.0, "normal"),
            (1.0, "urgent"),
            (2.0, "high"),
            (3.0, "normal"),
            (4.0, "low"),
        ] {
            assert_eq!(read_priority(p), want);
        }
        assert_eq!(write_priority("normal", Some(0.0)).unwrap(), None);
        assert_eq!(write_priority("normal", Some(3.0)).unwrap(), None);
        assert_eq!(write_priority("normal", Some(1.0)).unwrap(), Some(3));
        assert_eq!(write_priority("urgent", None).unwrap(), Some(1));
        assert_eq!(write_priority("low", Some(2.0)).unwrap(), Some(4));
        assert!(write_priority("meh", None).is_err());
    }

    #[test]
    fn classify_matrix() {
        let mut v = issue_json(1, ("s-todo", "unstarted"));
        assert_eq!(classify(&issue(v.clone())), Ok(()));
        v["trashed"] = json!(true);
        assert_eq!(classify(&issue(v.clone())), Err(Gone::Trashed));
        v["trashed"] = json!(false);
        for kind in ["triage", "backlog", "unstarted", "started"] {
            v["archivedAt"] = json!("2026-12-03T00:00:00Z");
            v["state"]["type"] = json!(kind);
            assert_eq!(
                classify(&issue(v.clone())),
                Err(Gone::ArchivedOpen),
                "{kind}"
            );
        }
        for kind in ["completed", "canceled"] {
            v["state"]["type"] = json!(kind);
            assert_eq!(classify(&issue(v.clone())), Ok(()), "{kind}");
        }
    }

    #[test]
    fn projection() {
        let t = team();
        let mut v = issue_json(5, ("s-review", "started"));
        v["priority"] = json!(2);
        v["assignee"] = json!({ "id": "u1", "displayName": "alice" });
        v["labels"]["nodes"] = json!([
            { "id": "l1", "name": "zeta" }, { "id": "l2", "name": "node" },
            { "id": "l3", "name": "Autobuild" }, { "id": "l4", "name": "Node" }, { "id": "l5", "name": "Alpha" }
        ]);
        v["parent"] = json!({ "id": "p", "identifier": "eng-2", "team": { "key": "ENG" }, "labels": { "nodes": [{ "name": "node" }] } });
        v["inverseRelations"]["nodes"] = json!([
            { "id": "r1", "type": "blocks", "issue": { "id": "b1", "identifier": "OPS-1", "team": { "key": "OPS" }, "state": { "type": "completed" } } },
            { "id": "r2", "type": "blocks", "issue": { "id": "b2", "identifier": "ENG-10", "team": { "key": "ENG" }, "state": { "type": "canceled" } } },
            { "id": "r3", "type": "blocks", "issue": { "id": "b3", "identifier": "ENG-3", "team": { "key": "ENG" }, "state": { "type": "completed" } } },
            { "id": "r4", "type": "related", "issue": { "id": "b4", "identifier": "ENG-4", "team": { "key": "ENG" }, "state": { "type": "started" } } },
            { "id": "r5", "type": "blocks", "issue": null }
        ]);
        let w = to_wire(&issue(v.clone()), &t, Some("autobuild"));
        assert_eq!(w.id, "ENG-5");
        assert_eq!(w.status, "in_progress");
        assert_eq!(w.priority, "high");
        assert_eq!(w.assignees, vec!["alice"]);
        assert_eq!(w.labels, vec!["Alpha", "Node", "zeta"]);
        assert_eq!(w.kind, "node");
        assert_eq!(w.parent_id.as_deref(), Some("ENG-2"));
        assert_eq!(w.blocked_by, vec!["ENG-3", "ENG-10", "OPS-1"]);
        assert_eq!(
            w.unresolved_blockers,
            vec!["ENG-10"],
            "canceled never resolves"
        );
        assert!(!w.blockers_resolved);
        assert_eq!(
            w.external_url.as_deref(),
            Some("https://linear.app/acme/issue/ENG-5")
        );

        // Cross-team or non-node parents read null.
        v["parent"]["team"]["key"] = json!("OPS");
        assert_eq!(to_wire(&issue(v.clone()), &t, None).parent_id, None);
        v["parent"]["team"]["key"] = json!("ENG");
        v["parent"]["labels"]["nodes"] = json!([{ "name": "Node" }]);
        assert_eq!(to_wire(&issue(v), &t, None).parent_id, None);
    }
}
