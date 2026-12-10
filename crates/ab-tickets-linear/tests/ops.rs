//! In-process `ticket.list/get/validate/search`, writes, blockers and the
//! client's error mapping against the stateful mock (tickets.md §6).

mod support;

use ab_ticket_protocol::{
    AdapterInitConfig, ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_NOT_FOUND, ERR_RATE_LIMITED,
    ERR_UNSUPPORTED_CAPABILITY, TicketBlockerParams, TicketCreateParams, TicketGetParams,
    TicketListParams, TicketSearchParams, TicketUpdateParams,
};
use serde_json::json;
use support::mock_linear::{KEY, MLabel};
use support::{H, base_config};

fn scoped() -> AdapterInitConfig {
    AdapterInitConfig {
        scope_label: Some("ab".into()),
        ..base_config()
    }
}

fn create(title: &str, status: &str) -> TicketCreateParams {
    TicketCreateParams {
        title: title.into(),
        body: format!("{title} body"),
        status: status.into(),
        target_branch: None,
        labels: vec![],
        priority: None,
        assignees: vec![],
        blocked_by: vec![],
        kind: None,
        parent_id: None,
    }
}

fn upd(id: &str) -> TicketUpdateParams {
    TicketUpdateParams {
        id: id.into(),
        ..TicketUpdateParams::default()
    }
}

fn list(h: &H, cfg: AdapterInitConfig, status: Option<&str>, closed: bool) -> Vec<String> {
    h.ctx_with(cfg)
        .list(TicketListParams {
            status: status.map(str::to_string),
            include_closed: closed,
        })
        .unwrap()
        .tickets
        .into_iter()
        .map(|t| t.id)
        .collect()
}

// --- reads ---

#[test]
fn list_excludes_closed_archived_open_and_other_teams() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "open", "Todo", &[]);
        m.add("ENG", "done", "Done", &[]);
        let a = m.add("ENG", "archived open", "Todo", &[]);
        m.issue_mut(&a).archived = true;
        let d = m.add("ENG", "archived done", "Done", &[]);
        m.issue_mut(&d).archived = true;
        let t = m.add("ENG", "trashed", "Todo", &[]);
        m.issue_mut(&t).trashed = true;
        m.add("OPS", "other team", "Todo", &[]);
    }
    assert_eq!(list(&h, base_config(), None, false), ["ENG-1"]);
    assert_eq!(
        h.mock.lock().last_vars("AbIssueList")["includeArchived"],
        false
    );
    assert_eq!(
        h.mock.lock().last_vars("AbIssueList")["filter"]["state"],
        json!({ "type": { "nin": ["completed", "canceled"] } })
    );
    // Closed listings include archived closed issues (Linear auto-archives).
    assert_eq!(
        list(&h, base_config(), None, true),
        ["ENG-1", "ENG-2", "ENG-4"]
    );
    assert_eq!(
        h.mock.lock().last_vars("AbIssueList")["includeArchived"],
        true
    );
    assert_eq!(
        list(&h, base_config(), Some("done"), false),
        ["ENG-2", "ENG-4"]
    );
    assert_eq!(
        h.mock.lock().last_vars("AbIssueList")["includeArchived"],
        true
    );
    // Open status filters do not include archived issues.
    assert_eq!(list(&h, base_config(), Some("ready"), false), ["ENG-1"]);
    assert_eq!(
        h.mock.lock().last_vars("AbIssueList")["includeArchived"],
        false
    );
    assert_eq!(
        h.mock.lock().last_vars("AbIssueList")["filter"]["state"],
        json!({ "id": { "in": ["eng-todo"] } })
    );
}

#[test]
fn list_maps_states_priority_and_hides_managed_labels() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        for st in [
            "Triage",
            "Backlog",
            "Todo",
            "In Progress",
            "In Review",
            "Done",
            "Canceled",
            "Duplicate",
        ] {
            m.add("ENG", st, st, &[]);
        }
        let x = m.add("ENG", "labelled", "Todo", &["ab", "Bug", "node"]);
        m.issue_mut(&x).priority = 2;
    }
    let t = h
        .ctx_with(scoped())
        .list(TicketListParams {
            status: None,
            include_closed: true,
        })
        .unwrap()
        .tickets;
    // Only the scoped issue is listed; the scope and node labels are hidden.
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].labels, ["Bug"]);
    assert_eq!(t[0].kind, "node");
    assert_eq!(t[0].priority, "high");
    let t = h
        .ctx()
        .list(TicketListParams {
            status: None,
            include_closed: true,
        })
        .unwrap()
        .tickets;
    let st: Vec<&str> = t.iter().map(|t| t.status.as_str()).collect();
    assert_eq!(
        st,
        [
            "triage",
            "icebox",
            "ready",
            "in_progress",
            "in_progress",
            "done",
            "closed",
            "closed",
            "ready"
        ]
    );
    assert_eq!(
        t[0].external_url.as_deref(),
        Some("https://linear.app/acme/issue/eng-1")
    );
}

#[test]
fn list_follows_truncated_labels_and_relations() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        let labels: Vec<String> = (0..25).map(|i| format!("l{i:02}")).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let x = m.add("ENG", "many", "Todo", &refs);
        for i in 0..23 {
            let b = m.add("ENG", &format!("blocker {i}"), "Done", &[]);
            m.block(&b, &x);
        }
        let open = m.add("OPS", "open blocker", "Todo", &[]);
        m.block(&open, &x);
    }
    let t = h
        .ctx()
        .get(TicketGetParams { id: "ENG-1".into() })
        .unwrap()
        .ticket
        .unwrap();
    assert_eq!(t.labels.len(), 25);
    assert_eq!(t.blocked_by.len(), 24);
    assert!(!t.blockers_resolved);
    assert_eq!(t.unresolved_blockers, ["OPS-1"]);
    let m = h.mock.lock();
    assert_eq!(m.count("AbIssueLabels"), 1);
    assert_eq!(m.count("AbIssueRelations"), 1);
}

/// 24 filler labels and then the scope label `ab`, past the first
/// 20-label page.
fn scope_label_last() -> Vec<String> {
    let mut labels: Vec<String> = (0..24).map(|i| format!("l{i:02}")).collect();
    labels.push("ab".into());
    labels
}

#[test]
fn scope_label_past_the_first_label_page_stays_in_scope() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        let labels = scope_label_last();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        m.add("ENG", "needle many", "Todo", &refs);
        m.add("ENG", "needle few", "Todo", &["ab"]);
    }
    assert_eq!(list(&h, scoped(), None, false), ["ENG-1", "ENG-2"]);
    assert_eq!(list(&h, scoped(), Some("ready"), false), ["ENG-1", "ENG-2"]);
    let r = h
        .ctx_with(scoped())
        .search(TicketSearchParams {
            query: "needle".into(),
            status: None,
            limit: None,
        })
        .unwrap();
    let mut ids: Vec<String> = r.tickets.iter().map(|t| t.id.clone()).collect();
    ids.sort();
    assert_eq!(ids, ["ENG-1", "ENG-2"]);
    let many = r.tickets.iter().find(|t| t.id == "ENG-1").unwrap();
    assert_eq!(many.labels.len(), 24, "every non-scope label is read");
}

#[test]
fn unreadable_label_pages_omit_the_issue_from_scoped_listings() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        let labels = scope_label_last();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        m.add("ENG", "many", "Todo", &refs);
        m.add("ENG", "few", "Todo", &["ab"]);
        m.force("AbIssueLabels", 502, json!({}), &[]);
    }
    let r = h
        .ctx_with(scoped())
        .list(TicketListParams::default())
        .unwrap();
    let ids: Vec<&str> = r.tickets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["ENG-2"]);
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d.contains("ENG-1") && d.contains("could not read labels")),
        "{r:?}"
    );
}

#[test]
fn get_follows_the_lookup_table() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "live", "Todo", &["ab"]);
        let a = m.add("ENG", "archived open", "Todo", &["ab"]);
        m.issue_mut(&a).archived = true;
        let t = m.add("ENG", "trashed", "Todo", &["ab"]);
        m.issue_mut(&t).trashed = true;
        let d = m.add("ENG", "archived done", "Done", &["ab"]);
        m.issue_mut(&d).archived = true;
        m.add("ENG", "unscoped", "Todo", &[]);
        let mv = m.add("ENG", "moved", "Todo", &["ab"]);
        m.move_team(&mv, "OPS");
        m.add("OPS", "foreign", "Todo", &[]);
    }
    let ctx = h.ctx_with(scoped());
    let get = |id: &str| ctx.get(TicketGetParams { id: id.into() });
    let r = get("eng-1").unwrap();
    assert_eq!(r.ticket.unwrap().id, "ENG-1");
    assert_eq!(get("1").unwrap().ticket.unwrap().id, "ENG-1");
    let r = get("ENG-2").unwrap();
    assert!(r.ticket.is_none());
    assert!(r.diagnostics[0].contains("archived"), "{r:?}");
    let r = get("ENG-3").unwrap();
    assert!(r.ticket.is_none() && r.diagnostics.is_empty());
    assert_eq!(get("ENG-4").unwrap().ticket.unwrap().status, "done");
    assert_eq!(get("ENG-5").unwrap_err().code, ERR_NOT_FOUND);
    let r = get("ENG-6").unwrap();
    assert!(r.ticket.is_none());
    assert!(
        r.diagnostics[0].contains("moved to another team (now OPS-1)"),
        "{r:?}"
    );
    let r = get("ENG-99").unwrap();
    assert!(r.ticket.is_none());
    assert_eq!(r.resolved_id.as_deref(), Some("ENG-99"));
    let e = get("OPS-2").unwrap_err();
    assert_eq!(e.code, ERR_NOT_FOUND);
    assert!(e.message.contains("belongs to team OPS"), "{e:?}");
    assert_eq!(get("#5").unwrap_err().code, ERR_INVALID_INPUT);
    assert_eq!(get("ENG-0").unwrap_err().code, ERR_INVALID_INPUT);
}

#[test]
fn ready_assignee_filters_ready_listings_and_diagnoses_unassigned() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        let a = m.add("ENG", "mine", "Todo", &[]);
        m.assign(&a, Some("bob"));
        m.add("ENG", "nobody's", "Todo", &[]);
        let c = m.add("ENG", "alice's", "Todo", &[]);
        m.assign(&c, Some("alice"));
    }
    let cfg = AdapterInitConfig {
        ready_assignee: Some("bob".into()),
        ..base_config()
    };
    assert_eq!(list(&h, cfg.clone(), Some("ready"), false), ["ENG-1"]);
    // Ready listings filter by assignee but still diagnose what they drop.
    let r = h
        .ctx_with(cfg.clone())
        .list(TicketListParams {
            status: Some("ready".into()),
            include_closed: false,
        })
        .unwrap();
    assert_eq!(r.tickets.len(), 1);
    assert_eq!(r.diagnostics.len(), 1, "{:?}", r.diagnostics);
    assert!(
        r.diagnostics[0].contains("ENG-2") && r.diagnostics[0].contains("ready but unassigned")
    );
    let r = h.ctx_with(cfg).list(TicketListParams::default()).unwrap();
    assert_eq!(r.tickets.len(), 3, "unfiltered listings stay complete");
    assert_eq!(r.diagnostics.len(), 1, "{:?}", r.diagnostics);
    assert!(
        r.diagnostics[0].contains("ENG-2") && r.diagnostics[0].contains("ready but unassigned")
    );
    // `me` resolves to the viewer's display name.
    let me = AdapterInitConfig {
        ready_assignee: Some("me".into()),
        ..base_config()
    };
    assert_eq!(list(&h, me, Some("ready"), false), ["ENG-3"]);
}

#[test]
fn validate_runs_ordered_checks() {
    let h = H::new();
    let v = h.ctx().validate();
    assert!(v.ok, "{v:?}");
    assert!(
        v.warnings.iter().any(|w| w.contains("`node` label")),
        "{v:?}"
    );

    let mut nokey = H::new();
    nokey.env.clear();
    let v = nokey.ctx().validate();
    assert!(!v.ok);
    assert!(v.errors[0].contains("LINEAR_API_KEY"), "{v:?}");
    assert!(nokey.mock.lock().log.is_empty());

    let bad = AdapterInitConfig {
        adapter: json!({ "team_key": "NOPE" }),
        ..base_config()
    };
    let v = h.ctx_with(bad).validate();
    assert!(!v.ok);
    assert!(v.errors[0].contains("NOPE"), "{v:?}");

    let email = AdapterInitConfig {
        ready_assignee: Some("bob@example.com".into()),
        ..base_config()
    };
    let v = h.ctx_with(email).validate();
    assert!(!v.ok);
    assert!(
        v.errors
            .iter()
            .any(|e| e.contains("is an email; set it to the display name `bob`")),
        "{v:?}"
    );

    let unknown = AdapterInitConfig {
        ready_assignee: Some("carol".into()),
        create_assignee: Some("dave".into()),
        ..base_config()
    };
    let v = h.ctx_with(unknown).validate();
    assert!(v.errors.iter().any(|e| e.contains("carol")), "{v:?}");
    assert!(v.errors.iter().any(|e| e.contains("dave")), "{v:?}");

    let state = AdapterInitConfig {
        adapter: json!({ "team_key": "ENG", "state_map": { "ready": "Nope" } }),
        ..base_config()
    };
    let v = h.ctx_with(state.clone()).validate();
    assert!(
        !v.ok && v.errors.iter().any(|e| e.contains("Nope")),
        "{v:?}"
    );
    // A bad state_map blocks every other operation.
    let e = h
        .ctx_with(state)
        .list(TicketListParams::default())
        .unwrap_err();
    assert_eq!(e.code, ERR_INVALID_INPUT);

    // A misspelled node label is an error; scope / ready labels warn.
    h.mock.lock().labels.push(MLabel {
        id: "label-Node".into(),
        name: "Node".into(),
        team_id: None,
        is_group: false,
    });
    let cfg = AdapterInitConfig {
        ready_labels: vec!["agent".into()],
        ..scoped()
    };
    let v = h.ctx_with(cfg).validate();
    assert!(
        v.errors.iter().any(|e| e.contains("exactly `node`")),
        "{v:?}"
    );
    assert!(
        v.warnings.iter().any(|w| w.contains("scope label `ab`")),
        "{v:?}"
    );
    assert!(
        v.warnings.iter().any(|w| w.contains("ready label `agent`")),
        "{v:?}"
    );
    assert!(
        h.mock.lock().mutations().is_empty(),
        "validate is read-only"
    );
}

#[test]
fn labels_lookup_is_team_or_workspace_only() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        // A same-named OPS label must not be used for ENG.
        m.label("OPS", "bug");
        m.add("ENG", "x", "Todo", &[]);
    }
    let mut p = create("new", "triage");
    p.labels = vec!["bug".into()];
    let t = h.ctx().create(p).unwrap().ticket;
    assert_eq!(t.labels, ["bug"]);
    let m = h.mock.lock();
    assert_eq!(m.count("AbLabelCreate"), 1);
    assert_eq!(m.last_vars("AbLabelCreate")["input"]["teamId"], "team-eng");
    assert_eq!(m.last_vars("AbLabels")["teamId"], "team-eng");
}

#[test]
fn label_groups_are_refused() {
    let h = H::new();
    h.mock.lock().labels.push(MLabel {
        id: "label-group".into(),
        name: "Area".into(),
        team_id: None,
        is_group: true,
    });
    let mut p = create("new", "triage");
    p.labels = vec!["area".into()];
    let e = h.ctx().create(p).unwrap_err();
    assert_eq!(e.code, ERR_INVALID_INPUT);
    assert!(h.mock.lock().mutations().is_empty());
}

// --- users ---

#[test]
fn assignees_resolve_by_me_display_name_or_email() {
    let h = H::new();
    let ctx = h.ctx();
    for (input, want) in [("me", "alice"), ("bob", "bob"), ("BOB@example.com", "bob")] {
        let mut p = create(input, "triage");
        p.assignees = vec![input.into()];
        assert_eq!(ctx.create(p).unwrap().ticket.assignees, [want]);
    }
    let mut p = create("x", "triage");
    p.assignees = vec!["carol".into()];
    assert_eq!(ctx.create(p).unwrap_err().code, ERR_INVALID_INPUT);
    let mut p = create("x", "triage");
    p.assignees = vec!["alice".into(), "bob".into()];
    let e = ctx.create(p).unwrap_err();
    assert!(e.message.contains("single assignee"), "{e:?}");
    // create_assignee is the default.
    let ctx = h.ctx_with(AdapterInitConfig {
        create_assignee: Some("bob".into()),
        ..base_config()
    });
    assert_eq!(
        ctx.create(create("y", "triage")).unwrap().ticket.assignees,
        ["bob"]
    );
}

// --- writes ---

#[test]
fn create_writes_one_issue_with_everything() {
    let h = H::new();
    let ctx = h.ctx_with(AdapterInitConfig {
        create_labels: vec!["agent".into(), "ab".into()],
        ..scoped()
    });
    let mut p = create("Hello", "ready");
    p.labels = vec!["Bug".into(), "bug".into(), "ab".into()];
    p.priority = Some("urgent".into());
    let t = ctx.create(p).unwrap().ticket;
    assert_eq!(t.id, "ENG-1");
    assert_eq!(t.status, "ready");
    assert_eq!(t.priority, "urgent");
    assert_eq!(t.labels, ["agent", "Bug"]);
    let m = h.mock.lock();
    assert_eq!(
        m.mutations(),
        [
            "AbLabelCreate",
            "AbLabelCreate",
            "AbLabelCreate",
            "AbIssueCreate"
        ]
    );
    let input = &m.last_vars("AbIssueCreate")["input"];
    assert_eq!(input["stateId"], "eng-todo");
    assert_eq!(input["priority"], 1);
    assert_eq!(m.label_names("ENG-1"), ["Bug", "agent", "ab"]);
}

#[test]
fn create_ready_with_blockers_is_staged() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "blocker", "Todo", &[]);
        m.add("OPS", "foreign blocker", "Done", &[]);
    }
    let mut p = create("blocked", "ready");
    p.blocked_by = vec!["ENG-1".into(), "OPS-1".into(), "1".into()];
    let t = h.ctx().create(p).unwrap().ticket;
    assert_eq!(t.status, "ready");
    assert_eq!(t.blocked_by, ["ENG-1", "OPS-1"]);
    assert!(!t.blockers_resolved);
    let m = h.mock.lock();
    assert_eq!(
        m.mutations(),
        [
            "AbIssueCreate",
            "AbRelationCreate",
            "AbRelationCreate",
            "AbIssueUpdate"
        ]
    );
    assert_eq!(
        m.log.iter().find(|l| l.op == "AbIssueCreate").unwrap().vars["input"]["stateId"],
        "eng-triage"
    );
    assert_eq!(
        m.last_vars("AbIssueUpdate")["input"],
        json!({ "stateId": "eng-todo" })
    );
    let rel = &m
        .log
        .iter()
        .find(|l| l.op == "AbRelationCreate")
        .unwrap()
        .vars["input"];
    assert_eq!(rel["type"], "blocks");
    assert_eq!(rel["issueId"], m.issue("ENG-1").id);
    assert_eq!(rel["relatedIssueId"], m.issue("ENG-2").id);
    // The move's response already carries the relations: no re-read.
    assert_eq!(m.log.last().unwrap().op, "AbIssueUpdate");
}

#[test]
fn create_failure_after_the_issue_names_what_was_done() {
    let h = H::new();
    h.mock.lock().add("ENG", "blocker", "Todo", &[]);
    h.mock.lock().force(
        "AbRelationCreate",
        200,
        json!({ "errors": [{ "message": "boom" }] }),
        &[],
    );
    let mut p = create("blocked", "ready");
    p.blocked_by = vec!["ENG-1".into()];
    let e = h.ctx().create(p).unwrap_err();
    assert!(
        e.message.contains(
            "ENG-2 (https://linear.app/acme/issue/eng-2) was created and left in Triage, but"
        ),
        "{e:?}"
    );
}

#[test]
fn create_refusals_write_nothing() {
    let h = H::new();
    h.mock.lock().add("ENG", "work", "Todo", &[]);
    let ctx = h.ctx();
    let cases: Vec<(TicketCreateParams, i64)> = vec![
        (
            TicketCreateParams {
                labels: vec!["node".into()],
                ..create("x", "triage")
            },
            ERR_INVALID_INPUT,
        ),
        (
            TicketCreateParams {
                status: "bogus".into(),
                ..create("x", "triage")
            },
            ERR_INVALID_INPUT,
        ),
        (
            TicketCreateParams {
                title: " ".into(),
                ..create("x", "triage")
            },
            ERR_INVALID_INPUT,
        ),
        (
            TicketCreateParams {
                target_branch: Some("dev".into()),
                ..create("x", "triage")
            },
            ERR_UNSUPPORTED_CAPABILITY,
        ),
        (
            TicketCreateParams {
                parent_id: Some("ENG-1".into()),
                ..create("x", "triage")
            },
            ERR_INVALID_INPUT,
        ),
        (
            TicketCreateParams {
                parent_id: Some("OPS-1".into()),
                ..create("x", "triage")
            },
            ERR_INVALID_INPUT,
        ),
        (
            TicketCreateParams {
                blocked_by: vec!["ENG-77".into()],
                ..create("x", "triage")
            },
            ERR_INVALID_INPUT,
        ),
        (
            TicketCreateParams {
                kind: Some("epic".into()),
                ..create("x", "triage")
            },
            ERR_INVALID_INPUT,
        ),
        (
            TicketCreateParams {
                priority: Some("p0".into()),
                ..create("x", "triage")
            },
            ERR_INVALID_INPUT,
        ),
    ];
    for (p, code) in cases {
        let e = ctx.create(p.clone()).unwrap_err();
        assert_eq!(e.code, code, "{p:?}: {e:?}");
    }
    let e = ctx
        .create(TicketCreateParams {
            parent_id: Some("ENG-1".into()),
            ..create("x", "triage")
        })
        .unwrap_err();
    assert!(e.message.contains("promote it first"), "{e:?}");
    assert!(h.mock.lock().mutations().is_empty());
}

#[test]
fn create_node_and_child() {
    let h = H::new();
    let ctx = h.ctx();
    let n = ctx
        .create(TicketCreateParams {
            kind: Some("node".into()),
            ..create("node", "triage")
        })
        .unwrap()
        .ticket;
    assert_eq!(n.kind, "node");
    assert!(n.labels.is_empty());
    let c = ctx
        .create(TicketCreateParams {
            parent_id: Some(n.id.clone()),
            ..create("child", "triage")
        })
        .unwrap()
        .ticket;
    assert_eq!(c.parent_id.as_deref(), Some("ENG-1"));
    let m = h.mock.lock();
    assert_eq!(m.label_names("ENG-1"), ["node"]);
    assert_eq!(
        m.last_vars("AbIssueCreate")["input"]["parentId"],
        m.issue("ENG-1").id
    );
}

#[test]
fn update_sends_only_changed_fields_in_one_write() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        let x = m.add("ENG", "x", "Todo", &["keep", "drop"]);
        m.issue_mut(&x).priority = 0;
    }
    let ctx = h.ctx();
    // No-op: nothing written.
    let mut p = upd("ENG-1");
    p.title = Some("x".into());
    p.body = Some("x body".into());
    p.status = Some("ready".into());
    p.priority = Some("normal".into());
    p.labels = Some(vec!["KEEP".into(), "drop".into()]);
    p.assignees = Some(vec![]);
    p.kind = Some("work".into());
    p.parent_id = Some(None);
    ctx.update(p).unwrap();
    assert!(
        h.mock.lock().mutations().is_empty(),
        "{:?}",
        h.mock.lock().mutations()
    );

    let mut p = upd("ENG-1");
    p.title = Some("y".into());
    p.status = Some("in_progress".into());
    p.labels = Some(vec!["keep".into(), "new".into()]);
    p.assignees = Some(vec!["bob".into()]);
    let t = ctx.update(p).unwrap().ticket;
    assert_eq!(t.title, "y");
    assert_eq!(t.status, "in_progress");
    assert_eq!(t.labels, ["keep", "new"]);
    assert_eq!(t.assignees, ["bob"]);
    let m = h.mock.lock();
    assert_eq!(m.mutations(), ["AbLabelCreate", "AbIssueUpdate"]);
    let input = m.last_vars("AbIssueUpdate")["input"].clone();
    let keys: Vec<&String> = input.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "addedLabelIds",
            "assigneeId",
            "removedLabelIds",
            "stateId",
            "title"
        ]
    );
    // `in_progress` writes the first started state by position.
    assert_eq!(input["stateId"], "eng-progress");
}

#[test]
fn update_scope_loss_and_dropped_labels() {
    let h = H::new();
    h.mock.lock().add("ENG", "x", "Todo", &["ab", "a"]);
    let ctx = h.ctx_with(scoped());
    h.mock.lock().strip_label_once = Some("ab".into());
    let mut p = upd("ENG-1");
    p.labels = Some(vec!["a".into(), "b".into()]);
    let e = ctx.update(p).unwrap_err();
    assert_eq!(e.code, ERR_NOT_FOUND);
    assert!(e.message.contains("lost the scope label"), "{e:?}");

    h.mock.lock().add_label("ENG-1", "ab");
    h.mock.lock().drop_labels_once = true;
    let mut p = upd("ENG-1");
    p.labels = Some(vec!["c".into()]);
    let e = ctx.update(p).unwrap_err();
    assert_eq!(e.code, ERR_AUTH_OR_PERMISSION);
    assert!(e.message.contains("ENG-1 was updated, but"), "{e:?}");
}

#[test]
fn update_targets_must_be_ours_live_and_in_scope() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "unscoped", "Todo", &[]);
        let a = m.add("ENG", "archived", "Todo", &["ab"]);
        m.issue_mut(&a).archived = true;
        m.add("OPS", "foreign", "Todo", &["ab"]);
    }
    let ctx = h.ctx_with(scoped());
    for (id, needle) in [
        ("ENG-1", "out of scope"),
        ("ENG-2", "unarchive it first"),
        ("ENG-9", "not found"),
        ("OPS-1", "belongs to team OPS"),
    ] {
        let mut p = upd(id);
        p.title = Some("t".into());
        let e = ctx.update(p).unwrap_err();
        assert_eq!(e.code, ERR_NOT_FOUND, "{id}");
        assert!(e.message.contains(needle), "{id}: {e:?}");
    }
    assert!(h.mock.lock().mutations().is_empty());
}

#[test]
fn kind_promotion_demotion_and_parents() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "a", "Todo", &[]);
        m.add("ENG", "b", "Todo", &[]);
        m.add("ENG", "c", "Todo", &[]);
        let o = m.add("OPS", "foreign parent", "Todo", &["node"]);
        m.set_parent("ENG-3", Some(&o));
    }
    let ctx = h.ctx();
    let mut p = upd("ENG-1");
    p.kind = Some("node".into());
    assert_eq!(ctx.update(p).unwrap().ticket.kind, "node");
    let mut p = upd("ENG-2");
    p.parent_id = Some(Some("ENG-1".into()));
    assert_eq!(
        ctx.update(p).unwrap().ticket.parent_id.as_deref(),
        Some("ENG-1")
    );
    // A cycle is refused.
    let mut p = upd("ENG-2");
    p.kind = Some("node".into());
    ctx.update(p).unwrap();
    let mut p = upd("ENG-1");
    p.parent_id = Some(Some("ENG-2".into()));
    let e = ctx.update(p).unwrap_err();
    assert!(e.message.contains("cycle"), "{e:?}");
    // Self-parent.
    let mut p = upd("ENG-1");
    p.parent_id = Some(Some("ENG-1".into()));
    assert_eq!(ctx.update(p).unwrap_err().code, ERR_INVALID_INPUT);
    // Demoting a node with children is refused.
    let mut p = upd("ENG-1");
    p.kind = Some("work".into());
    let e = ctx.update(p).unwrap_err();
    assert!(e.message.contains("sub-issues"), "{e:?}");
    // A foreign Linear parent is reported, not overwritten.
    let mut p = upd("ENG-3");
    p.parent_id = Some(Some("ENG-1".into()));
    let e = ctx.update(p).unwrap_err();
    assert!(e.message.contains("remove it there first"), "{e:?}");
    // ...and clearing it is a no-op (it is not ours to clear).
    let mut p = upd("ENG-3");
    p.parent_id = Some(None);
    let before = h.mock.lock().mutations().len();
    ctx.update(p).unwrap();
    assert_eq!(h.mock.lock().mutations().len(), before);
    // Detach then demote.
    let mut p = upd("ENG-2");
    p.parent_id = Some(None);
    assert!(ctx.update(p).unwrap().ticket.parent_id.is_none());
    let mut p = upd("ENG-1");
    p.kind = Some("work".into());
    assert_eq!(ctx.update(p).unwrap().ticket.kind, "work");
    assert!(h.mock.lock().label_names("ENG-1").is_empty());
}

// --- relations ---

#[test]
fn blockers_add_remove_idempotently() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "target", "Todo", &[]);
        m.add("ENG", "blocker", "Todo", &[]);
        m.add("OPS", "foreign", "Done", &[]);
    }
    let ctx = h.ctx();
    let bp = |b: &str| TicketBlockerParams {
        id: "ENG-1".into(),
        blocker_id: b.into(),
    };
    let t = ctx.add_blocker(bp("2")).unwrap().ticket;
    assert_eq!(t.blocked_by, ["ENG-2"]);
    assert!(!t.blockers_resolved);
    ctx.add_blocker(bp("ENG-2")).unwrap();
    assert_eq!(h.mock.lock().count("AbRelationCreate"), 1, "idempotent");
    let t = ctx.add_blocker(bp("OPS-1")).unwrap().ticket;
    assert_eq!(t.blocked_by, ["ENG-2", "OPS-1"]);
    assert_eq!(
        ctx.add_blocker(bp("ENG-1")).unwrap_err().code,
        ERR_INVALID_INPUT
    );
    assert_eq!(
        ctx.add_blocker(bp("ENG-50")).unwrap_err().code,
        ERR_INVALID_INPUT
    );
    let t = ctx.remove_blocker(bp("ENG-2")).unwrap().ticket;
    assert_eq!(t.blocked_by, ["OPS-1"]);
    assert!(t.blockers_resolved);
    ctx.remove_blocker(bp("ENG-2")).unwrap();
    assert_eq!(
        h.mock.lock().count("AbRelationDelete"),
        1,
        "absent edge is a no-op"
    );
}

// --- search ---

#[test]
fn search_filters_and_keeps_rank() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        m.add("ENG", "needle one", "Todo", &["ab"]);
        m.add("ENG", "needle two", "Done", &["ab"]);
        m.add("ENG", "needle unscoped", "Todo", &[]);
        m.add("OPS", "needle other", "Todo", &["ab"]);
        let a = m.add("ENG", "needle archived", "Todo", &["ab"]);
        m.issue_mut(&a).archived = true;
        m.add("ENG", "haystack", "Todo", &["ab"]);
    }
    let ctx = h.ctx_with(scoped());
    let s = |q: &str, status: Option<&str>, limit: Option<u32>| {
        ctx.search(TicketSearchParams {
            query: q.into(),
            status: status.map(Into::into),
            limit,
        })
        .map(|r| r.tickets.into_iter().map(|t| t.id).collect::<Vec<_>>())
    };
    assert_eq!(s("needle", None, None).unwrap(), ["ENG-2", "ENG-1"]);
    assert_eq!(s("needle", Some("ready"), None).unwrap(), ["ENG-1"]);
    assert_eq!(s("needle", None, Some(1)).unwrap(), ["ENG-2"]);
    assert_eq!(s("  ", None, None).unwrap_err().code, ERR_INVALID_INPUT);
    assert_eq!(
        s("x", Some("nope"), None).unwrap_err().code,
        ERR_INVALID_INPUT
    );
}

#[test]
fn search_pages_are_bounded() {
    let h = H::new();
    {
        let mut m = h.mock.lock();
        for i in 0..80 {
            m.add("ENG", &format!("needle {i}"), "Todo", &[]);
        }
    }
    let r = h
        .ctx()
        .search(TicketSearchParams {
            query: "needle".into(),
            status: None,
            limit: Some(30),
        })
        .unwrap();
    assert_eq!(r.tickets.len(), 30);
    assert_eq!(h.mock.lock().count("AbSearch"), 2);
}

// --- client ---

#[test]
fn client_maps_errors_and_never_leaks_the_key() {
    let h = H::new();
    let ctx = h.ctx();
    let cases = [
        (
            400,
            json!({ "errors": [{ "message": format!("bad key {KEY}"), "extensions": { "code": "AUTHENTICATION_ERROR" } }] }),
            ERR_AUTH_OR_PERMISSION,
        ),
        (401, json!({}), ERR_AUTH_OR_PERMISSION),
        (
            200,
            json!({ "errors": [{ "message": "Forbidden", "extensions": { "code": "FORBIDDEN" } }] }),
            ERR_AUTH_OR_PERMISSION,
        ),
        (
            500,
            json!({ "error": KEY }),
            ab_ticket_protocol::ERR_UPSTREAM_ERROR,
        ),
        (
            200,
            json!({ "errors": [{ "message": "Argument Validation Error", "extensions": { "code": "INPUT_ERROR" } }] }),
            ERR_INVALID_INPUT,
        ),
        (429, json!({}), ERR_RATE_LIMITED),
    ];
    for (status, body, code) in cases {
        h.mock.lock().force("AbTeam", status, body.clone(), &[]);
        let e = h.ctx().list(TicketListParams::default()).unwrap_err();
        assert_eq!(e.code, code, "{status} {body}: {e:?}");
        assert!(!e.message.contains(KEY), "{e:?}");
        assert!(!format!("{e:?}").contains(KEY));
    }
    // A wrong key reaches Linear as-is (no `Bearer`) and is refused.
    let mut wrong = H::new();
    wrong
        .env
        .insert("LINEAR_API_KEY".into(), "lin_api_wrong".into());
    let e = wrong.ctx().list(TicketListParams::default()).unwrap_err();
    assert_eq!(e.code, ERR_AUTH_OR_PERMISSION);
    assert!(!e.message.contains("lin_api_wrong"));
    drop(ctx);
}

#[test]
fn rate_limits_carry_retry_after_and_cool_down() {
    let h = H::new();
    let reset = support::mock_linear::T0_MS + 42_000;
    h.mock.lock().force_rate_limit("AbTeam", reset);
    let ctx = h.ctx();
    let e = ctx.list(TicketListParams::default()).unwrap_err();
    assert_eq!(e.code, ERR_RATE_LIMITED);
    assert_eq!(e.retry_after_seconds(), Some(42));
    // During the cooldown no request is sent.
    let n = h.mock.lock().log.len();
    assert_eq!(
        ctx.list(TicketListParams::default()).unwrap_err().code,
        ERR_RATE_LIMITED
    );
    assert_eq!(h.mock.lock().log.len(), n);
    h.advance(std::time::Duration::from_secs(43));
    ctx.list(TicketListParams::default()).unwrap();
}
